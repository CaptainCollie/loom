use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use std::sync::Arc;

mod comparison;
mod overview;

use super::{App, Mode, file_diff::DiffState, input::TextInput};
use crate::{
    git::diff::{
        ComparisonMode, DiffSkipReason, FileDiff, LineChangeKind, LineMarks, ReaderTarget,
    },
    viewer::{Snapshot, View, Viewer},
};

#[derive(Debug)]
pub(super) enum Prompt {
    Goto(TextInput),
    Search(TextInput),
}

#[derive(Debug)]
pub(super) struct Reader {
    pub(super) target: ReaderTarget,
    pub(super) open_deletion: bool,
    pub(super) comparison_mode: ComparisonMode,
    working_position: Option<ReaderPosition>,
    staged_position: Option<ReaderPosition>,
    pub(super) pending_staged: Option<ReaderPosition>,
    pub(super) session: u64,
    pub(super) diff: DiffState,
    pub(super) diff_watch: super::file_diff::DiffWatch,
    pub(super) viewer: Viewer,
    pub(super) search_version: Option<crate::file_metadata::FileVersion>,
    pub(super) prompt: Option<Prompt>,
    desired: (usize, usize),
    pub(super) syntax_picker: Option<super::syntax_picker::Picker>,
    pub(super) comparison: Option<comparison::Popup>,
}

#[derive(Debug, Clone)]
pub(super) struct ReaderPosition {
    pub(super) view: View,
    pub(super) query: String,
}

impl ReaderPosition {
    pub(super) fn capture(viewer: &Viewer) -> Self {
        Self {
            view: viewer.view(),
            query: viewer.query.clone(),
        }
    }
}

impl Reader {
    pub(super) fn replace_viewer(&mut self, mut viewer: Viewer) {
        viewer.set_syntax_theme(self.viewer.syntax_theme.clone());
        self.viewer.cancel();
        self.viewer = viewer;
        self.comparison = None;
    }
    pub(super) fn reset_diff(&mut self) {
        self.comparison = None;
        self.diff_watch = super::file_diff::DiffWatch::default();
        self.diff = DiffState::Waiting;
    }
    pub(super) fn invalidate_content(&mut self, message: String) {
        self.viewer.invalidate(message);
        self.reset_diff();
    }
    pub(super) fn resume_working(&mut self, session: u64) -> std::io::Result<()> {
        self.viewer.reopen()?;
        self.target = ReaderTarget::File;
        self.comparison_mode = ComparisonMode::WorkingTree;
        self.pending_staged = None;
        self.open_deletion = false;
        self.session = session;
        self.reset_diff();
        Ok(())
    }
    pub(super) fn clear_snapshot_content(&mut self) {
        if self.pending_staged.is_none() {
            self.pending_staged = Some(ReaderPosition::capture(&self.viewer));
        }
        let identity = match self.viewer.page.as_ref().map(|page| page.version) {
            Some(crate::viewer::ContentVersion::Snapshot(identity)) => identity,
            _ => 0,
        };
        match Viewer::open_snapshot(
            self.viewer.path.clone(),
            Snapshot {
                text: "".into(),
                identity,
            },
        ) {
            Ok(mut viewer) => {
                viewer.syntax_theme = self.viewer.syntax_theme.clone();
                if let Some(position) = &self.pending_staged {
                    let mut view = position.view.clone();
                    view.selected = 1;
                    view.top = 1;
                    viewer.restore(view, position.query.clone());
                }
                self.replace_viewer(viewer);
            }
            Err(error) => self.viewer.invalidate(error.to_string()),
        }
    }
    fn open_comparison(&mut self) {
        let Some(diff) = self.current_diff() else {
            return;
        };
        let Some(hunk) = diff.hunk_at(self.viewer.view().selected) else {
            self.diff_watch.message = Some("No Git change at this line".into());
            return;
        };
        self.comparison = Some(comparison::Popup::new(hunk));
    }

    fn jump_change(&mut self, backwards: bool) {
        let mut view = self.viewer.view();
        let Some(diff) = self.current_diff() else {
            let message = match &self.diff {
                DiffState::Waiting | DiffState::Loading(_) => return,
                DiffState::Skipped(DiffSkipReason::NoRepository) => {
                    "File is outside a Git repository"
                }
                DiffState::Skipped(DiffSkipReason::Ignored) => "File is ignored by Git",
                state => state.message().unwrap_or("Git diff is not ready"),
            };
            self.diff_watch.message = Some(message.into());
            return;
        };
        let Some(line) = diff.next_change(view.selected, backwards) else {
            self.diff_watch.message = Some("No Git changes".into());
            return;
        };
        view.selected = line;
        view.top = line.saturating_sub(view.height as u64 / 2).max(1);
        view.hit = None;
        self.viewer.load(view);
    }

    fn current_diff(&self) -> Option<&FileDiff> {
        let DiffState::Ready(diff) = &self.diff else {
            return None;
        };
        let page = self.viewer.page.as_ref()?;
        (!self.viewer.invalidated
            && page.format.byte_compatible()
            && !page.replacements
            && diff.request_id == self.diff_watch.generation
            && diff.path == self.viewer.path
            && diff.version == page.version)
            .then_some(diff.as_ref())
    }
}

impl App {
    pub(super) fn toggle_reader_comparison(&mut self) {
        let Mode::Read(reader) = &mut self.mode else {
            return;
        };
        if reader
            .viewer
            .page
            .as_ref()
            .is_some_and(|page| !page.format.byte_compatible() || page.replacements)
        {
            reader.diff_watch.message =
                Some("Git diff: unsupported encoding; showing decoded text".into());
            return;
        }
        if reader.comparison_mode == ComparisonMode::WorkingTree
            && matches!(
                reader.diff,
                DiffState::Skipped(DiffSkipReason::NoRepository)
            )
        {
            reader.diff_watch.message = Some("File is outside a Git repository".into());
            return;
        }
        let current = reader
            .pending_staged
            .clone()
            .filter(|_| reader.comparison_mode == ComparisonMode::Staged)
            .unwrap_or_else(|| ReaderPosition::capture(&reader.viewer));
        let staged = reader.comparison_mode == ComparisonMode::WorkingTree;
        let target = if staged {
            reader.staged_position.clone()
        } else {
            reader.working_position.clone()
        }
        .unwrap_or_else(|| ReaderPosition {
            view: current.view.clone(),
            query: String::new(),
        });
        let opened = if staged || reader.target == ReaderTarget::Deleted {
            Viewer::open_snapshot(
                reader.viewer.path.clone(),
                Snapshot {
                    text: "".into(),
                    identity: 0,
                },
            )
        } else {
            Viewer::open(reader.viewer.path.clone())
        };
        let mut viewer = match opened {
            Ok(viewer) => viewer,
            Err(error) => {
                reader.diff_watch.message = Some(error.to_string());
                return;
            }
        };
        let Some(session) = self.reader_session.checked_add(1) else {
            reader.diff_watch.message = Some("Reader session counter exhausted".into());
            return;
        };
        if staged {
            reader.working_position = Some(current);
            reader.pending_staged = Some(target.clone());
        } else {
            reader.staged_position = Some(current);
            reader.pending_staged = None;
        }
        viewer.syntax_theme = reader.viewer.syntax_theme.clone();
        let mut view = target.view;
        if staged || reader.target == ReaderTarget::Deleted {
            view.selected = 1;
            view.top = 1;
        }
        viewer.restore(view, target.query);
        reader.replace_viewer(viewer);
        reader.search_version = None;
        reader.session = session;
        self.reader_session = session;
        reader.comparison_mode = if staged {
            ComparisonMode::Staged
        } else {
            ComparisonMode::WorkingTree
        };
        reader.reset_diff();
        self.cancel_reader_jobs();
    }

    pub(super) fn open_reader(&mut self) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        if entry.is_dir {
            let path = entry.path.clone();
            if !Arc::make_mut(&mut self.tree.expanded).remove(&path) {
                Arc::make_mut(&mut self.tree.expanded).insert(path);
            }
            self.rebuild_visible();
            return;
        }
        let path = entry.path.clone();
        let target = if entry.origin.is_virtual() {
            ReaderTarget::Deleted
        } else {
            ReaderTarget::File
        };
        let comparison_mode = entry.origin.comparison_mode();
        self.open_reader_path(path, target, comparison_mode);
    }

    pub(super) fn open_reader_path(
        &mut self,
        path: std::path::PathBuf,
        target: ReaderTarget,
        comparison_mode: ComparisonMode,
    ) {
        self.open_reader_encoded(path, target, comparison_mode, None);
    }

    pub(super) fn open_reader_encoded(
        &mut self,
        path: std::path::PathBuf,
        target: ReaderTarget,
        comparison_mode: ComparisonMode,
        format: Option<crate::text::Format>,
    ) {
        self.ensure_syntax_catalog();
        let opened = if target == ReaderTarget::Deleted {
            Viewer::open_snapshot(
                path,
                Snapshot {
                    text: "".into(),
                    identity: 0,
                },
            )
        } else if let Some(format) = format {
            Viewer::open_encoded(path, format)
        } else {
            Viewer::open(path)
        };
        match opened {
            Ok(mut viewer) => {
                let Some(session) = self.reader_session.checked_add(1) else {
                    self.error = Some("Reader session counter exhausted".into());
                    return;
                };
                self.reader_session = session;
                if let Some(catalog) = &self.syntax_catalog {
                    viewer.set_syntax_theme(catalog.theme.clone());
                }
                self.mode = Mode::Read(Box::new(Reader {
                    target,
                    open_deletion: target == ReaderTarget::Deleted,
                    comparison_mode,
                    working_position: None,
                    staged_position: None,
                    pending_staged: None,
                    session,
                    diff: DiffState::Waiting,
                    diff_watch: super::file_diff::DiffWatch::default(),
                    viewer,
                    search_version: None,
                    prompt: None,
                    desired: (0, 0),
                    syntax_picker: None,
                    comparison: None,
                }))
            }
            Err(error) => self.error = Some(error.to_string()),
        }
    }

    pub(super) fn poll_reader(&mut self) -> bool {
        let mut changed = self.poll_syntax_catalog();
        let Mode::Read(reader) = &mut self.mode else {
            return changed;
        };
        changed |= reader.viewer.poll();
        if reader.search_version.is_some() && reader.viewer.invalidated {
            let message = reader
                .viewer
                .message
                .clone()
                .unwrap_or_else(|| "Cannot open search result".into());
            self.leave_reader();
            self.restart_search_with_message(format!("{message}; refreshing search"));
            return true;
        }
        if let Some(expected) = reader.search_version
            && let Some(page) = &reader.viewer.page
        {
            if page.version != crate::viewer::ContentVersion::File(expected) {
                self.restart_changed_search();
                return true;
            }
            if page.complete {
                reader.search_version = None;
            }
        }
        if reader.open_deletion
            && let Some(diff) = reader.current_diff()
        {
            let has_changes = !diff.hunks.is_empty();
            changed = true;
            reader.open_deletion = false;
            if has_changes {
                reader.comparison = Some(comparison::Popup::new(0));
            }
        }
        // The first request waits until draw has measured the actual viewport.
        if !reader.viewer.busy
            && !reader.viewer.invalidated
            && reader.viewer.viewport != reader.desired
        {
            changed = true;
            reader.viewer.viewport = reader.desired;
            reader.viewer.load(reader.viewer.view());
        }
        changed
    }

    pub(super) fn handle_read_key(&mut self, key: KeyEvent) {
        if let Mode::Read(reader) = &mut self.mode {
            reader.diff_watch.message = None;
        }
        if matches!(&self.mode,Mode::Read(reader) if reader.syntax_picker.is_some()) {
            self.handle_syntax_key(key);
            return;
        }
        let Mode::Read(reader) = &mut self.mode else {
            return;
        };
        if let Some(popup) = &reader.comparison {
            let hunk = popup.hunk;
            if key.code == KeyCode::Esc {
                reader.comparison = None;
            } else if let Some(diff) = reader.current_diff() {
                let rows = comparison::row_count(diff, hunk);
                if let Some(popup) = &mut reader.comparison {
                    popup.handle_key(key.code, rows);
                }
            }
            return;
        }
        if let Some(prompt) = &mut reader.prompt {
            if key.code == KeyCode::Esc {
                reader.prompt = None;
                return;
            }
            let input = match prompt {
                Prompt::Goto(input) | Prompt::Search(input) => input,
            };
            match key.code {
                KeyCode::Enter => {
                    let text = input.text().to_owned();
                    match prompt {
                        Prompt::Goto(_) => match text.parse::<u64>() {
                            Ok(number) if number > 0 => {
                                let mut view = reader.viewer.view();
                                view.selected = number;
                                view.top = number.saturating_sub(view.height as u64 / 2).max(1);
                                reader.viewer.load(view);
                                reader.prompt = None;
                            }
                            _ => {
                                reader.viewer.message = Some("Enter a positive line number".into())
                            }
                        },
                        Prompt::Search(_) => {
                            if text.is_empty() || text.contains(['\r', '\n']) {
                                reader.viewer.message =
                                    Some("Enter a nonempty single-line query".into());
                            } else {
                                reader.viewer.query = text;
                                reader.viewer.search(false, true);
                                reader.prompt = None;
                            }
                        }
                    }
                }
                KeyCode::Char(ch) if !ch.is_control() => input.insert(ch),
                KeyCode::Backspace => input.backspace(),
                KeyCode::Left => input.move_left(),
                KeyCode::Right => input.move_right(),
                _ => {}
            }
            return;
        }
        if key.code == KeyCode::Esc {
            if reader.viewer.busy {
                reader.viewer.cancel();
            } else if !reader.viewer.query.is_empty() {
                reader.viewer.query.clear();
                if let Some(position) = &mut reader.pending_staged {
                    position.query.clear();
                    position.view.hit = None;
                }
                let mut view = reader.viewer.view();
                view.hit = None;
                reader.viewer.load(view);
            } else {
                if let Some(catalog) = &self.syntax_catalog {
                    catalog.cancel();
                }
                self.leave_reader();
            }
            return;
        }
        if key.code == KeyCode::Char('t') {
            self.begin_syntax_selection();
            return;
        }
        if key.code == KeyCode::Tab {
            self.toggle_reader_comparison();
            return;
        }
        if reader.viewer.invalidated {
            return;
        }
        if reader.comparison_mode == ComparisonMode::Staged
            && (reader.pending_staged.is_some() || matches!(reader.diff, DiffState::Loading(_)))
        {
            return;
        }
        let mut view = reader.viewer.view();
        match key.code {
            KeyCode::Char('v') => {
                reader.open_comparison();
                return;
            }
            KeyCode::Char('g') => {
                reader.prompt = Some(Prompt::Goto(TextInput::default()));
                return;
            }
            KeyCode::Char('/') => {
                let mut input = TextInput::default();
                for ch in reader.viewer.query.chars() {
                    input.insert(ch);
                }
                reader.prompt = Some(Prompt::Search(input));
                return;
            }
            KeyCode::Char('n') => {
                if reader.viewer.query.is_empty() {
                    reader.jump_change(false);
                } else {
                    reader.viewer.search(false, false);
                }
                return;
            }
            KeyCode::Char('N') => {
                if reader.viewer.query.is_empty() {
                    reader.jump_change(true);
                } else {
                    reader.viewer.search(true, false);
                }
                return;
            }
            KeyCode::Home => {
                view.selected = 1;
                view.top = 1;
            }
            KeyCode::End => {
                reader.viewer.last();
                return;
            }
            KeyCode::Up => view.selected = view.selected.saturating_sub(1).max(1),
            KeyCode::Down => view.selected = view.selected.saturating_add(1),
            KeyCode::PageUp => {
                view.selected = view.selected.saturating_sub(view.height as u64).max(1)
            }
            KeyCode::PageDown => view.selected = view.selected.saturating_add(view.height as u64),
            KeyCode::Left => view.left = view.left.saturating_sub(1),
            KeyCode::Right => view.left = view.left.saturating_add(1),
            _ => return,
        }
        reader.viewer.load(view);
    }

    pub(super) fn draw_reader(&mut self, frame: &mut Frame, area: Rect) {
        let Mode::Read(reader) = &mut self.mode else {
            return;
        };
        let view = reader
            .viewer
            .page
            .as_ref()
            .map_or_else(|| reader.viewer.view(), |page| page.view.clone());
        let total = reader
            .viewer
            .page
            .as_ref()
            .and_then(|page| page.total)
            .map_or("?".to_owned(), |total| total.to_string());
        let mut status = if reader.viewer.busy {
            reader.viewer.progress()
        } else {
            let mut status = format!("Line {} / {total}", view.selected);
            if let Some(message) = reader
                .viewer
                .message
                .as_ref()
                .or(reader.viewer.syntax_message.as_ref())
            {
                status.push_str(" · ");
                status.push_str(message);
            }
            status
        };
        if let Some(page) = &reader.viewer.page {
            let fallback = if page.format.uncertain {
                " · uncertain encoding"
            } else {
                ""
            };
            let replaced = if page.replacements {
                " · � replacements"
            } else {
                ""
            };
            status = format!("{}{fallback}{replaced} · {status}", page.format.name());
        }
        if let Some(message) = reader
            .diff_watch
            .message
            .as_deref()
            .or_else(|| reader.diff.message())
        {
            status.push_str(" · ");
            status.push_str(message);
        }
        let block = Block::bordered()
            .title(format!(
                "{} · {}",
                reader.comparison_mode.label(),
                reader.viewer.path.display()
            ))
            .title_bottom(status);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let palette = reader.viewer.syntax_theme.as_deref();
        let background = palette.map(crate::syntax::background);
        let base_style = palette.map_or(Style::default(), |theme| {
            let bg = crate::syntax::background(theme);
            let mut style = Style::default().bg(crate::syntax::rgb(bg, bg));
            if let Some(fg) = theme.settings.foreground {
                style = style.fg(crate::syntax::rgb(fg, bg));
            }
            style
        });
        frame.render_widget(Block::default().style(base_style), inner);
        // Keep the page stable when opening or closing a command prompt.
        let [text_area, prompt_area] =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
        let last_number = view
            .top
            .saturating_add(u64::from(text_area.height))
            .saturating_sub(1)
            .max(1);
        let number_width = u16::try_from(last_number.to_string().len() + 1).unwrap_or(u16::MAX);
        // Reserve the gutter before diff arrives, keeping the text viewport stable.
        let overview_width = if text_area.width >= number_width.saturating_add(6) {
            2
        } else {
            0
        };
        let gutter_width = if text_area.width >= number_width.saturating_add(4) {
            3
        } else {
            0
        };
        let [git_area, numbers_area, body_area, overview_area] = Layout::horizontal([
            Constraint::Length(gutter_width),
            Constraint::Length(number_width),
            Constraint::Min(0),
            Constraint::Length(overview_width),
        ])
        .areas(text_area);
        reader.desired = (
            usize::from(text_area.height).max(1),
            usize::from(body_area.width).max(1),
        );
        let diff = reader.current_diff();
        let total = diff
            .map(|diff| diff.after.line_count().max(1) as u64)
            .or_else(|| reader.viewer.page.as_ref().and_then(|page| page.total));
        if let Some(page) = &reader.viewer.page {
            for (index, row) in page
                .rows
                .iter()
                .take(usize::from(text_area.height))
                .enumerate()
            {
                let y = text_area.y + index as u16;
                let current = row.number == page.view.selected;
                let style = if current {
                    palette
                        .and_then(|theme| theme.settings.line_highlight)
                        .zip(background)
                        .map_or(base_style.bg(Color::DarkGray), |(color, bg)| {
                            base_style.bg(crate::syntax::rgb(color, bg))
                        })
                } else {
                    base_style
                };
                frame.render_widget(
                    Block::default().style(style),
                    Rect::new(text_area.x, y, text_area.width, 1),
                );
                if git_area.width > 0
                    && let Some(diff) = diff
                {
                    frame.render_widget(
                        Paragraph::new(diff_gutter(diff.line_marks(row.number), style))
                            .style(style),
                        Rect::new(git_area.x, y, git_area.width, 1),
                    );
                }
                frame.render_widget(
                    Paragraph::new(row.number.to_string())
                        .right_aligned()
                        .style(if current {
                            style.fg(Color::Yellow).bold()
                        } else {
                            palette
                                .and_then(|theme| theme.settings.gutter_foreground)
                                .zip(background)
                                .map_or(style.fg(Color::Gray), |(color, bg)| {
                                    style.fg(crate::syntax::rgb(color, bg))
                                })
                        }),
                    Rect::new(numbers_area.x, y, numbers_area.width.saturating_sub(1), 1),
                );
                let ranges = reader
                    .viewer
                    .syntax_page
                    .as_ref()
                    .filter(|syntax| std::sync::Arc::ptr_eq(&syntax.page, page))
                    .and_then(|syntax| syntax.rows.get(index))
                    .map_or(&[][..], Vec::as_slice);
                let mut search = Style::default().fg(Color::Black).bg(Color::Yellow);
                if let (Some(theme), Some(bg)) = (palette, background) {
                    if let Some(color) = theme.settings.find_highlight {
                        search = search.bg(crate::syntax::rgb(color, bg));
                    }
                    if let Some(color) = theme.settings.find_highlight_foreground {
                        search = search.fg(crate::syntax::rgb(color, bg));
                    }
                }
                let line = styled_line(
                    &row.text,
                    ranges,
                    row.highlight.as_ref(),
                    style,
                    search,
                    current,
                );
                frame.render_widget(
                    Paragraph::new(line).style(style),
                    Rect::new(body_area.x, y, body_area.width, 1),
                );
            }
        } else {
            frame.render_widget(Paragraph::new("Loading file..."), body_area);
        }
        overview::draw(frame, overview_area, &view, total, diff, base_style);
        if let Some(prompt) = &reader.prompt {
            let (label, input) = match prompt {
                Prompt::Goto(input) => ("Line: ", input),
                Prompt::Search(input) => ("Search: ", input),
            };
            let available = usize::from(prompt_area.width).saturating_sub(label.len());
            let (visible, cursor) = input.visible(available);
            frame.render_widget(Paragraph::new(format!("{label}{visible}")), prompt_area);
            let x = label.len() + cursor;
            if prompt_area.height > 0 && x < usize::from(prompt_area.width) {
                frame.set_cursor_position((prompt_area.x + x as u16, prompt_area.y));
            }
        }
        if let Some(popup) = &reader.comparison {
            if let Some(diff) = reader.current_diff() {
                let (height, top) =
                    comparison::draw(frame, area, popup, diff, base_style, reader.comparison_mode);
                if let Some(popup) = &mut reader.comparison {
                    popup.height = height;
                    popup.top = top;
                }
            } else {
                reader.comparison = None;
            }
        }
    }
}

fn diff_gutter(marks: LineMarks, style: Style) -> Line<'static> {
    let change = match marks.change {
        Some(LineChangeKind::Added) => Span::styled("+", style.fg(Color::Green)),
        Some(LineChangeKind::Modified) => Span::styled("~", style.fg(Color::Yellow)),
        None => Span::raw(" "),
    };
    let deletion = match (marks.deleted_before, marks.deleted_after) {
        (true, true) => Span::styled("↕", style.fg(Color::Red)),
        (true, false) => Span::styled("▴", style.fg(Color::Red)),
        (false, true) => Span::styled("▾", style.fg(Color::Red)),
        (false, false) => Span::raw(" "),
    };
    Line::from(vec![change, deletion, Span::raw(" ")])
}

fn styled_line<'a>(
    text: &'a str,
    ranges: &[crate::syntax::StyledRange],
    hit: Option<&std::ops::Range<usize>>,
    base: Style,
    search: Style,
    current: bool,
) -> Line<'a> {
    let mut boundaries = vec![0, text.len()];
    for range in ranges {
        boundaries.extend([range.bytes.start, range.bytes.end]);
    }
    if let Some(hit) = hit {
        boundaries.extend([hit.start, hit.end]);
    }
    boundaries.retain(|&at| at <= text.len() && text.is_char_boundary(at));
    boundaries.sort_unstable();
    boundaries.dedup();
    let mut spans = Vec::new();
    let mut index = 0;
    for pair in boundaries.windows(2) {
        while index < ranges.len() && ranges[index].bytes.end <= pair[0] {
            index += 1;
        }
        let mut style = base;
        if let Some(range) = ranges
            .get(index)
            .filter(|range| range.bytes.start <= pair[0])
        {
            style = style.patch(range.style);
        }
        if current {
            style.bg = base.bg;
        }
        if hit.is_some_and(|hit| hit.start < pair[1] && hit.end > pair[0]) {
            style = style.patch(search);
        }
        spans.push(Span::styled(&text[pair[0]..pair[1]], style));
    }
    Line::from(spans)
}
