use std::ops::Range;

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Clear, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::git::diff::{ComparisonMode, DiffText, FileDiff};

#[derive(Debug)]
pub(in crate::tui) struct Popup {
    pub(super) hunk: usize,
    pub(super) top: usize,
    left: usize,
    pub(super) height: usize,
}

impl Popup {
    pub fn new(hunk: usize) -> Self {
        Self {
            hunk,
            top: 0,
            left: 0,
            height: 1,
        }
    }

    pub fn handle_key(&mut self, key: KeyCode, rows: usize) {
        let max_top = rows.saturating_sub(self.height);
        self.top = match key {
            KeyCode::Up => self.top.saturating_sub(1),
            KeyCode::Down => self.top.saturating_add(1),
            KeyCode::PageUp => self.top.saturating_sub(self.height),
            KeyCode::PageDown => self.top.saturating_add(self.height),
            KeyCode::Home => 0,
            KeyCode::End => max_top,
            KeyCode::Left => {
                self.left = self.left.saturating_sub(1);
                self.top
            }
            KeyCode::Right => {
                self.left = self.left.saturating_add(1);
                self.top
            }
            _ => self.top,
        }
        .min(max_top);
    }
}

#[derive(Clone, Copy)]
enum Kind {
    Context,
    Deleted,
    Added,
}

struct Segment<'a> {
    text: &'a DiffText,
    lines: Range<usize>,
    kind: Kind,
}

impl Segment<'_> {
    fn missing_newline(&self) -> bool {
        !self.lines.is_empty()
            && self.lines.end == self.text.line_count()
            && self
                .text
                .line(self.lines.end - 1)
                .is_some_and(|line| !line.ends_with('\n'))
    }

    fn len(&self) -> usize {
        self.lines.len() + usize::from(self.missing_newline())
    }

    fn row(&self, offset: usize, mode: ComparisonMode) -> Option<(&str, char, Option<Color>)> {
        if offset == self.lines.len() && self.missing_newline() {
            let text = match (self.kind, mode) {
                (Kind::Deleted, ComparisonMode::Staged) => "No newline at end of file (HEAD)",
                (Kind::Deleted, _) | (_, ComparisonMode::Staged) => {
                    "No newline at end of file (index)"
                }
                _ => "No newline at end of file (worktree)",
            };
            return Some((text, '\\', Some(Color::Gray)));
        }
        if offset >= self.lines.len() {
            return None;
        }
        let line = self.text.line(self.lines.start + offset)?;
        let line = line
            .strip_suffix('\n')
            .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line));
        let (prefix, color) = match self.kind {
            Kind::Context => (' ', None),
            Kind::Deleted => ('-', Some(Color::Red)),
            Kind::Added => ('+', Some(Color::Green)),
        };
        Some((line, prefix, color))
    }
}

fn segments(diff: &FileDiff, index: usize) -> Option<[Segment<'_>; 4]> {
    let hunk = diff.hunks.get(index)?;
    let previous_end = index
        .checked_sub(1)
        .map_or(0, |index| diff.hunks[index].after.end);
    let next_start = diff
        .hunks
        .get(index + 1)
        .map_or(diff.after.line_count(), |hunk| hunk.after.start);
    Some([
        Segment {
            text: &diff.after,
            lines: hunk.after.start.saturating_sub(3).max(previous_end)..hunk.after.start,
            kind: Kind::Context,
        },
        Segment {
            text: &diff.before,
            lines: hunk.before.clone(),
            kind: Kind::Deleted,
        },
        Segment {
            text: &diff.after,
            lines: hunk.after.clone(),
            kind: Kind::Added,
        },
        Segment {
            text: &diff.after,
            lines: hunk.after.end..hunk.after.end.saturating_add(3).min(next_start),
            kind: Kind::Context,
        },
    ])
}

pub(super) fn row_count(diff: &FileDiff, hunk: usize) -> usize {
    segments(diff, hunk).map_or(0, |segments| segments.iter().map(Segment::len).sum())
}

pub(super) fn draw(
    frame: &mut Frame,
    area: Rect,
    popup: &Popup,
    diff: &FileDiff,
    style: Style,
    mode: ComparisonMode,
) -> (usize, usize) {
    frame.render_widget(Clear, area);
    frame.render_widget(Block::default().style(style), area);
    if area.width < 24 || area.height < 5 {
        frame.render_widget(
            Paragraph::new("Enlarge terminal. Esc: close").style(style),
            area,
        );
        return (1, popup.top);
    }
    let Some(segments) = segments(diff, popup.hunk) else {
        return (1, 0);
    };
    let hunk = &diff.hunks[popup.hunk];
    let range_start = |range: &Range<usize>| range.start + usize::from(!range.is_empty());
    let title = format!(
        "{} · -{},{} +{},{}",
        mode.label(),
        range_start(&hunk.before),
        hunk.before.len(),
        range_start(&hunk.after),
        hunk.after.len()
    );
    let rows: usize = segments.iter().map(Segment::len).sum();
    let height = usize::from(area.height.saturating_sub(2));
    let top = popup.top.min(rows.saturating_sub(height));
    let block = Block::bordered()
        .style(style)
        .title(title)
        .title_bottom(format!(
            "Block {}/{} · rows {}–{}/{}",
            popup.hunk + 1,
            diff.hunks.len(),
            top + 1,
            (top + height).min(rows),
            rows
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    for row in 0..height.min(rows.saturating_sub(top)) {
        let mut offset = top + row;
        let contents = segments.iter().find_map(|segment| {
            if offset < segment.len() {
                segment.row(offset, mode)
            } else {
                offset -= segment.len();
                None
            }
        });
        let Some((text, prefix, color)) = contents else {
            continue;
        };
        let row_style = color.map_or(style, |color| style.fg(color));
        let line = Line::from(vec![
            Span::styled(format!("{prefix} "), row_style),
            Span::styled(
                visible_text(text, popup.left, usize::from(inner.width.saturating_sub(2))),
                row_style,
            ),
        ]);
        frame.render_widget(
            Paragraph::new(line),
            Rect::new(inner.x, inner.y + row as u16, inner.width, 1),
        );
    }
    (height, top)
}

fn visible_text(text: &str, left: usize, width: usize) -> String {
    let right = left.saturating_add(width);
    let mut result = String::new();
    let mut column = 0_usize;
    for grapheme in text.graphemes(true) {
        if column >= right {
            break;
        }
        let (cells, replacement) = if grapheme == "\t" {
            (4 - column % 4, Some(' '))
        } else if grapheme.chars().any(char::is_control) {
            (1, Some('�'))
        } else {
            (grapheme.width(), None)
        };
        let end = column.saturating_add(cells);
        if end > left {
            let visible = end.min(right).saturating_sub(column.max(left));
            if let Some(ch) = replacement {
                result.extend(std::iter::repeat_n(ch, visible));
            } else if column < left || end > right {
                result.extend(std::iter::repeat_n(' ', visible));
            } else {
                result.push_str(grapheme);
            }
        }
        column = end;
    }
    result
}
