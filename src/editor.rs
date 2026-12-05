pub(crate) mod config;
pub(crate) mod recovery;
pub(crate) mod search;
pub(crate) mod storage;

use std::ops::Range;

use ropey::{Rope, RopeSlice};
use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete};

use crate::text::Format;
use storage::Version;

#[derive(Debug, Clone)]
struct State {
    text: Rope,
    cursor: usize,
    anchor: Option<usize>,
    revision: u64,
}

#[derive(Debug)]
struct HistoryEntry {
    state: State,
    line: usize,
}

#[derive(Debug)]
pub(crate) struct Document {
    state: State,
    undo: Vec<HistoryEntry>,
    redo: Vec<HistoryEntry>,
    next_revision: u64,
    pub saved_revision: u64,
    pub version: Version,
    pub format: Format,
    pub newline: &'static str,
    pub top: usize,
    pub left: usize,
    preferred_column: Option<usize>,
    changed_line: Option<usize>,
}

impl Document {
    pub fn new(
        text: Rope,
        version: Version,
        format: Format,
        newline: &'static str,
        line: u64,
    ) -> Self {
        let row = usize::try_from(line.saturating_sub(1))
            .unwrap_or(usize::MAX)
            .min(text.len_lines().saturating_sub(1));
        let cursor = text.line_to_char(row);
        Self {
            state: State {
                text,
                cursor,
                anchor: None,
                revision: 0,
            },
            undo: Vec::new(),
            redo: Vec::new(),
            next_revision: 1,
            saved_revision: 0,
            version,
            format,
            newline,
            top: row,
            left: 0,
            preferred_column: None,
            changed_line: Some(0),
        }
    }

    pub fn text(&self) -> &Rope {
        &self.state.text
    }
    pub fn cursor(&self) -> usize {
        self.state.cursor
    }
    pub fn revision(&self) -> u64 {
        self.state.revision
    }
    pub fn mark_unsaved(&mut self) {
        self.saved_revision = u64::MAX;
    }

    pub fn dirty(&self) -> bool {
        self.revision() != self.saved_revision
    }
    pub fn take_changed_line(&mut self) -> Option<usize> {
        self.changed_line.take()
    }
    fn note_change(&mut self, line: usize) {
        self.changed_line = Some(
            self.changed_line
                .map_or(line, |previous| previous.min(line)),
        );
    }
    pub fn row(&self) -> usize {
        self.text().char_to_line(self.cursor())
    }
    pub fn column(&self) -> usize {
        self.cursor() - self.text().line_to_char(self.row())
    }
    pub fn selection(&self) -> Range<usize> {
        let anchor = self.state.anchor.unwrap_or(self.cursor());
        anchor.min(self.cursor())..anchor.max(self.cursor())
    }
    pub fn selected(&self) -> String {
        self.text().slice(self.selection()).to_string()
    }
    pub fn select_all(&mut self) {
        self.state.anchor = Some(0);
        self.state.cursor = self.text().len_chars();
    }

    pub fn insert(&mut self, text: &str) {
        if text.is_empty() && self.selection().is_empty() {
            return;
        }
        let range = self.selection();
        let line = self.text().char_to_line(range.start);
        self.undo.push(HistoryEntry {
            state: self.state.clone(),
            line,
        });
        self.redo.clear();
        self.state.text.remove(range.clone());
        self.state.text.insert(range.start, text);
        self.state.cursor = range.start + text.chars().count();
        if self.state.cursor > 0 {
            let previous = self.boundary(self.state.cursor, false);
            self.state.cursor = self.boundary(previous, true);
        }
        self.state.anchor = None;
        self.state.revision = self.next_revision;
        self.next_revision += 1;
        self.preferred_column = None;
        self.note_change(line);
    }

    /// Apply a prepared operation atomically, retaining one history entry.
    pub fn replace_text(&mut self, expected: u64, text: Rope, first: usize) -> bool {
        if self.revision() != expected {
            return false;
        }
        let line = self.text().char_to_line(first.min(self.text().len_chars()));
        self.undo.push(HistoryEntry {
            state: self.state.clone(),
            line,
        });
        self.redo.clear();
        self.state.text = text;
        self.move_to(first, false);
        self.state.anchor = None;
        self.state.revision = self.next_revision;
        self.next_revision += 1;
        self.preferred_column = None;
        self.note_change(line);
        true
    }

    pub fn erase(&mut self, backward: bool) {
        if self.selection().is_empty() {
            let other = self.boundary(self.cursor(), !backward);
            self.state.anchor = Some(other);
        }
        self.insert("");
    }

    pub fn undo(&mut self, redo: bool) {
        let (source, dest) = if redo {
            (&mut self.redo, &mut self.undo)
        } else {
            (&mut self.undo, &mut self.redo)
        };
        if let Some(entry) = source.pop() {
            dest.push(HistoryEntry {
                state: std::mem::replace(&mut self.state, entry.state),
                line: entry.line,
            });
            self.preferred_column = None;
            self.note_change(entry.line);
        }
    }

    pub fn move_to(&mut self, target: usize, extend: bool) {
        if extend {
            self.state.anchor.get_or_insert(self.state.cursor);
        } else {
            self.state.anchor = None;
        }
        let target = target.min(self.text().len_chars());
        let previous = self.boundary(target, false);
        let next = self.boundary(previous, true);
        self.state.cursor = if next > target { previous } else { target };
    }

    pub fn horizontal(&mut self, right: bool, extend: bool) {
        let range = self.selection();
        let target = if !extend && !range.is_empty() {
            if right { range.end } else { range.start }
        } else {
            self.boundary(self.cursor(), right)
        };
        self.move_to(target, extend);
        self.preferred_column = None;
    }

    pub fn vertical(&mut self, delta: isize, extend: bool) {
        let column = *self.preferred_column.get_or_insert(self.column());
        let row = self
            .row()
            .saturating_add_signed(delta)
            .min(self.text().len_lines() - 1);
        let start = self.text().line_to_char(row);
        let end = self.line_end(row);
        let candidate = start.saturating_add(column).min(end);
        let previous = self.boundary(candidate, false).max(start);
        let next = self.boundary(previous, true);
        let target = if next <= candidate { next } else { previous };
        self.move_to(target, extend);
    }

    pub fn home_end(&mut self, end: bool, whole: bool, extend: bool) {
        let target = match (whole, end) {
            (true, true) => self.text().len_chars(),
            (true, false) => 0,
            (false, true) => self.line_end(self.row()),
            (false, false) => self.text().line_to_char(self.row()),
        };
        self.move_to(target, extend);
        self.preferred_column = None;
    }

    pub fn line_end(&self, row: usize) -> usize {
        let start = self.text().line_to_char(row);
        let line = self.text().line(row);
        let mut end = start + line.len_chars();
        if end > start && self.text().char(end - 1) == '\n' {
            end -= 1;
        }
        if end > start && self.text().char(end - 1) == '\r' {
            end -= 1;
        }
        end
    }

    pub fn boundary(&self, at: usize, forward: bool) -> usize {
        boundary(self.text().slice(..), at, forward)
    }
}

// Supply rope chunks and pre-context without materializing even a very long line.
fn boundary(text: RopeSlice<'_>, at: usize, forward: bool) -> usize {
    let byte = text.char_to_byte(at);
    let mut cursor = GraphemeCursor::new(byte, text.len_bytes(), true);
    let mut lookup = if forward {
        byte
    } else {
        byte.saturating_sub(1)
    };
    loop {
        let (chunk, start, _, _) = text.chunk_at_byte(lookup);
        let result = if forward {
            cursor.next_boundary(chunk, start)
        } else {
            cursor.prev_boundary(chunk, start)
        };
        match result {
            Ok(Some(offset)) => return text.byte_to_char(offset),
            Ok(None) => return if forward { text.len_chars() } else { 0 },
            Err(GraphemeIncomplete::PreContext(end)) => {
                let (context, start, _, _) = text.chunk_at_byte(end.saturating_sub(1));
                cursor.provide_context(&context[..end - start], start);
            }
            Err(GraphemeIncomplete::NextChunk) => lookup = start + chunk.len(),
            Err(GraphemeIncomplete::PrevChunk) => lookup = start.saturating_sub(1),
            Err(GraphemeIncomplete::InvalidOffset) => return at,
        }
    }
}
