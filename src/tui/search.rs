use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, List, ListItem, ListState, Paragraph, Wrap},
};
use tokio::task::JoinHandle;
use unicode_width::UnicodeWidthStr;

use super::{App, Mode, input::TextInput};
use crate::{file_metadata::FileVersion, search as engine};

const BLOCK_LIMIT: usize = 10_000;
const DELAY: Duration = Duration::from_millis(250);

#[derive(Debug)]
struct FileRow {
    path: PathBuf,
    prefix: String,
    hit: Option<usize>,
}

#[derive(Debug)]
struct Session {
    kind: engine::Kind,
    input: TextInput,
    regex: bool,
    case_sensitive: bool,
    generation: u64,
    revision: u64,
    projected: u64,
    due: Option<Instant>,
    hits: Vec<engine::Hit>,
    rows: Arc<[FileRow]>,
    first: u64,
    state: engine::State,
    progress: engine::Progress,
    message: Option<String>,
    selected: usize,
    offset: usize,
    height: usize,
    width: usize,
    saved_selection: Option<PathBuf>,
    saved_offset: usize,
    stopped: bool,
    resume_on_return: bool,
}

#[derive(Debug)]
struct Projection {
    generation: u64,
    revision: u64,
    cancelled: Arc<AtomicBool>,
    task: JoinHandle<Vec<FileRow>>,
}

#[derive(Debug)]
struct Opening {
    cancelled: bool,
    generation: u64,
    hit: engine::Hit,
    task: JoinHandle<std::io::Result<bool>>,
}

#[derive(Debug, Default)]
pub(super) struct Search {
    client: Option<engine::Client>,
    session: Option<Session>,
    projection: Option<Projection>,
    opening: Option<Opening>,
}

impl Search {
    pub(super) fn active(&self) -> bool {
        self.session.is_some()
    }

    pub(super) fn cancel(&mut self) {
        if let Some(job) = &mut self.opening {
            job.cancelled = true;
        }
        if let Some(client) = &mut self.client {
            client.cancel();
        }
        if let Some(projection) = &self.projection {
            projection.cancelled.store(true, Ordering::Relaxed);
        }
        if let Some(session) = &mut self.session {
            session.due = None;
        }
    }

    pub(super) async fn shutdown(&mut self) -> std::io::Result<()> {
        self.cancel();
        let client_result = match &mut self.client {
            Some(client) => client.shutdown().await,
            None => Ok(()),
        };
        if let Some(job) = self.projection.take() {
            let _ = job.task.await;
        }
        if let Some(job) = self.opening.take() {
            let _ = job.task.await;
        }
        client_result
    }
}

impl App {
    pub(super) fn begin_search(&mut self, kind: engine::Kind) {
        if self.file_ops.busy() {
            self.error = Some("A file operation is already running; Esc cancels it".into());
            return;
        }
        if self.search.client.is_none() {
            match engine::Client::start() {
                Ok(client) => self.search.client = Some(client),
                Err(error) => {
                    self.error = Some(format!("Cannot start search: {error}"));
                    return;
                }
            }
        }
        self.search.session = Some(Session {
            kind,
            input: TextInput::default(),
            regex: false,
            case_sensitive: kind == engine::Kind::Content,
            generation: 0,
            revision: 0,
            projected: 0,
            due: None,
            hits: Vec::new(),
            rows: Arc::from([]),
            first: 1,
            state: engine::State::Finished,
            progress: engine::Progress::default(),
            message: None,
            selected: 0,
            offset: 0,
            height: 1,
            width: 80,
            saved_selection: self.selected_entry().map(|entry| entry.path.clone()),
            saved_offset: self.tree.list_state.offset(),
            stopped: false,
            resume_on_return: false,
        });
        self.mode = Mode::Search;
        self.error = None;
    }

    fn restart_search(&mut self, message: Option<String>) {
        self.search.cancel();
        let Some(session) = &mut self.search.session else {
            return;
        };
        let old = std::mem::take(&mut session.hits);
        let rows = std::mem::replace(&mut session.rows, Arc::from([]));
        self.tree.retire((old, rows));
        session.generation = 0;
        session.revision = session.revision.wrapping_add(1);
        session.projected = session.revision;
        session.first = 1;
        session.selected = 0;
        session.offset = 0;
        session.progress = engine::Progress::default();
        session.stopped = false;
        session.message = message;
        session.state = engine::State::Finished;
        session.due = (!session.input.text().is_empty()).then(|| Instant::now() + DELAY);
    }

    fn close_search(&mut self, selected: Option<PathBuf>) {
        self.search.cancel();
        let Some(session) = self.search.session.take() else {
            return;
        };
        self.mode = Mode::Navigation;
        if let Some(path) = selected {
            self.navigation.reveal = Some(path.clone());
            for parent in path
                .ancestors()
                .skip(1)
                .take_while(|path| path.starts_with(&self.base_dir))
            {
                Arc::make_mut(&mut self.tree.expanded).insert(parent.to_owned());
            }
            self.selection_after_refresh = Some(path);
        } else {
            self.selection_after_refresh = session.saved_selection.clone();
            *self.tree.list_state.offset_mut() = session.saved_offset;
        }
        self.tree.retire(session);
        self.require_git_refresh();
        self.rebuild_visible();
    }

    pub(super) fn handle_search_key(&mut self, key: KeyEvent) {
        let Some(session) = &mut self.search.session else {
            return;
        };
        match key.code {
            KeyCode::Esc => {
                if let Some(job) = &mut self.search.opening {
                    job.cancelled = true;
                }
                if session.kind == engine::Kind::Content
                    && !session.stopped
                    && (session.due.is_some() || session.state == engine::State::Running)
                {
                    session.due = None;
                    session.stopped = true;
                    session.state = engine::State::Paused;
                    if let Some(client) = &mut self.search.client {
                        client.pause();
                    }
                } else {
                    self.close_search(None);
                }
            }
            KeyCode::Enter => self.open_search_result(),
            KeyCode::F(6) => {
                if session.input.text().is_empty() || session.due.is_some() {
                    return;
                }
                if session.generation == 0 {
                    session.stopped = false;
                    session.due = Some(Instant::now());
                } else if matches!(
                    session.state,
                    engine::State::PageComplete | engine::State::Paused
                ) {
                    session.stopped = false;
                    session.message = None;
                    session.state = engine::State::Running;
                    if let Some(client) = &mut self.search.client {
                        client.more();
                    }
                }
            }
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                let count = if session.kind == engine::Kind::Files {
                    session.rows.len()
                } else {
                    session.hits.len()
                };
                let amount = if matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) {
                    session.height.max(1)
                } else {
                    1
                };
                session.selected = if matches!(key.code, KeyCode::Up | KeyCode::PageUp) {
                    session.selected.saturating_sub(amount)
                } else {
                    session
                        .selected
                        .saturating_add(amount)
                        .min(count.saturating_sub(1))
                };
            }
            KeyCode::F(3) if session.kind == engine::Kind::Content => {
                session.regex = !session.regex;
                self.restart_search(None);
            }
            KeyCode::F(4) if session.kind == engine::Kind::Content => {
                session.case_sensitive = !session.case_sensitive;
                self.restart_search(None);
            }
            KeyCode::Left => session.input.move_left(),
            KeyCode::Right => session.input.move_right(),
            KeyCode::Backspace => {
                let before = session.input.text().len();
                session.input.backspace();
                if before != session.input.text().len() {
                    self.restart_search(None);
                }
            }
            KeyCode::Char(ch) if !ch.is_control() => {
                if session.input.text().len() + ch.len_utf8() > 65536 {
                    session.message = Some("Search query exceeds 64 KiB".into());
                    return;
                }
                session.input.insert(ch);
                self.restart_search(None);
            }
            _ => {}
        }
    }

    fn open_search_result(&mut self) {
        if self.search.opening.is_some() {
            return;
        }
        let Some(session) = &self.search.session else {
            return;
        };
        if session.kind == engine::Kind::Files {
            if let Some(path) = session
                .rows
                .get(session.selected)
                .filter(|row| row.hit.is_some())
                .map(|row| row.path.clone())
            {
                self.close_search(Some(path));
            }
            return;
        }
        let Some(hit) = session.hits.get(session.selected).cloned() else {
            return;
        };
        let Some(content) = &hit.content else { return };
        let path = hit.path.clone();
        let expected = content.version;
        self.search.opening = Some(Opening {
            cancelled: false,
            generation: session.generation,
            hit,
            task: tokio::task::spawn_blocking(move || {
                let metadata = std::fs::symlink_metadata(path)?;
                Ok(crate::file_metadata::regular(&metadata)
                    && FileVersion::from_metadata(&metadata) == expected)
            }),
        });
    }

    pub(super) async fn poll_search(&mut self) -> bool {
        let mut dirty = false;
        let due = matches!(self.mode, Mode::Search)
            && self
                .search
                .session
                .as_ref()
                .and_then(|session| session.due)
                .is_some_and(|at| Instant::now() >= at);
        if due
            && let (Some(session), Some(client)) =
                (&mut self.search.session, &mut self.search.client)
        {
            session.due = None;
            session.generation = client.reset(engine::Options {
                root: self.base_dir.clone(),
                query: session.input.text().to_owned(),
                kind: session.kind,
                regex: session.regex,
                case_sensitive: session.case_sensitive,
            });
            session.state = engine::State::Running;
            dirty = true;
        }
        while let Some(event) = self.search.client.as_mut().and_then(engine::Client::poll) {
            let Some(session) = &mut self.search.session else {
                continue;
            };
            if event.generation != session.generation {
                continue;
            }
            dirty = true;
            if !event.hits.is_empty() {
                for hit in event.hits {
                    if session.hits.len() == BLOCK_LIMIT {
                        session.first += session.hits.len() as u64;
                        let old = std::mem::take(&mut session.hits);
                        let rows = std::mem::replace(&mut session.rows, Arc::from([]));
                        self.tree.retire((old, rows));
                        session.selected = 0;
                        session.offset = 0;
                    }
                    session.hits.push(hit);
                }
                session.revision = session.revision.wrapping_add(1);
            }
            session.progress = event.progress;
            session.state = if session.stopped && event.state == engine::State::Running {
                engine::State::Paused
            } else {
                event.state
            };
        }
        if self
            .search
            .projection
            .as_ref()
            .is_some_and(|job| job.task.is_finished())
            && let Some(job) = self.search.projection.take()
        {
            match job.task.await {
                Ok(rows) => {
                    if let Some(session) = &mut self.search.session
                        && session.generation == job.generation
                        && session.revision == job.revision
                    {
                        let selected = session
                            .rows
                            .get(session.selected)
                            .map(|row| row.path.clone());
                        session.selected = selected
                            .as_ref()
                            .and_then(|path| rows.iter().position(|row| &row.path == path))
                            .unwrap_or_else(|| {
                                rows.iter().position(|row| row.hit.is_some()).unwrap_or(0)
                            });
                        let old = std::mem::replace(&mut session.rows, rows.into());
                        self.tree.retire(old);
                        session.projected = job.revision;
                        dirty = true;
                    } else {
                        self.tree.retire(rows);
                    }
                }
                Err(error) => {
                    if let Some(session) = &mut self.search.session {
                        session.message = Some(format!("Cannot build filtered tree: {error}"));
                        session.projected = session.revision;
                        dirty = true;
                    }
                }
            }
        }
        if self.search.projection.is_none()
            && let Some(session) = &self.search.session
            && session.kind == engine::Kind::Files
            && session.revision != session.projected
        {
            let paths = session.hits.iter().map(|hit| hit.path.clone()).collect();
            let root = self.base_dir.clone();
            let cancelled = Arc::new(AtomicBool::new(false));
            let flag = cancelled.clone();
            self.search.projection = Some(Projection {
                generation: session.generation,
                revision: session.revision,
                cancelled,
                task: tokio::task::spawn_blocking(move || file_rows(&root, paths, &flag)),
            });
        }
        if self
            .search
            .opening
            .as_ref()
            .is_some_and(|job| job.task.is_finished())
            && let Some(job) = self.search.opening.take()
        {
            let result = job.task.await;
            if !job.cancelled
                && matches!(self.mode, Mode::Search)
                && self
                    .search
                    .session
                    .as_ref()
                    .is_some_and(|session| session.generation == job.generation)
            {
                dirty = true;
                match result {
                    Ok(Ok(true)) => self.show_search_hit(job.hit),
                    Ok(Ok(false)) => {
                        self.restart_search(Some("File changed; refreshing search".into()))
                    }
                    Ok(Err(error)) => {
                        self.restart_search(Some(format!("{error}; refreshing search")))
                    }
                    Err(error) => {
                        if let Some(session) = &mut self.search.session {
                            session.message = Some(error.to_string());
                        }
                    }
                }
            }
        }
        dirty
    }

    fn show_search_hit(&mut self, hit: engine::Hit) {
        let Some(content) = hit.content else { return };
        let Some(session) = &mut self.search.session else {
            return;
        };
        session.resume_on_return = session.state == engine::State::Running && !session.stopped;
        let height = session.height.max(1);
        let width = session.width.max(1);
        if let Some(client) = &mut self.search.client {
            client.pause();
        }
        self.open_reader_encoded(
            hit.path,
            crate::git::diff::ReaderTarget::File,
            crate::git::diff::ComparisonMode::WorkingTree,
            Some(content.format),
        );
        if let Mode::Read(reader) = &mut self.mode {
            reader.search_version = Some(content.version);
            reader.viewer.viewport = (height, width);
            reader.viewer.load(crate::viewer::View {
                selected: content.line,
                top: content.line.saturating_sub(height as u64 / 2).max(1),
                left: content.column.saturating_sub(width as u64 / 3),
                height,
                width,
                hit: Some(crate::viewer::Hit {
                    query: String::new(),
                    line: content.line,
                    bytes: content.bytes,
                    column: content.column,
                    end_column: content.end_column,
                }),
            });
        } else {
            if let Some(session) = &mut self.search.session {
                session.message = self.error.take();
            }
            if let Some(client) = &mut self.search.client {
                client.resume();
            }
        }
    }

    pub(super) fn leave_reader(&mut self) {
        if let Some(session) = &mut self.search.session {
            self.mode = Mode::Search;
            if session.resume_on_return
                && !session.stopped
                && let Some(client) = &mut self.search.client
            {
                client.resume();
                if session.state == engine::State::Paused {
                    session.state = engine::State::Running;
                }
            }
            session.resume_on_return = false;
        } else {
            self.mode = Mode::Navigation;
            self.require_git_refresh();
            self.refresh_tree();
        }
        self.cancel_reader_jobs();
    }

    pub(super) fn restart_search_with_message(&mut self, message: String) {
        self.restart_search(Some(message));
    }

    pub(super) fn restart_changed_search(&mut self) {
        self.leave_reader();
        self.restart_search(Some("File changed; refreshing search".into()));
    }

    pub(super) fn search_hints(&self) -> &'static [(&'static str, &'static str)] {
        if self
            .search
            .session
            .as_ref()
            .is_some_and(|session| session.kind == engine::Kind::Content)
        {
            &[
                ("Up/Down", "results"),
                ("PgUp/PgDn", "page"),
                ("Enter", "read"),
                ("F3", "regex"),
                ("F4", "case"),
                ("F6", "more"),
                ("Esc", "stop/back"),
                ("Ctrl+C", "quit"),
            ]
        } else {
            &[
                ("Up/Down", "results"),
                ("PgUp/PgDn", "page"),
                ("Enter", "reveal"),
                ("F6", "more"),
                ("Esc", "back"),
                ("Ctrl+C", "quit"),
            ]
        }
    }

    pub(super) fn draw_search(&mut self, frame: &mut Frame, area: Rect) {
        let [prompt_area, result_area, status_area] = Layout::vertical([
            Constraint::Length(3),
            Constraint::Min(0),
            Constraint::Length(2),
        ])
        .areas(area);
        let original = self.search.session.as_ref().is_some_and(|session| {
            session.kind == engine::Kind::Files && session.input.text().is_empty()
        });
        if original {
            self.draw_tree(frame, result_area);
        }
        let Some(session) = &mut self.search.session else {
            return;
        };
        let title = if session.kind == engine::Kind::Files {
            " Find file ".to_owned()
        } else {
            format!(
                " Find text · Regex: {} [F3] · Case: {} [F4] ",
                if session.regex { "on" } else { "off" },
                if session.case_sensitive { "on" } else { "off" }
            )
        };
        let prompt = Block::bordered().title(title);
        let inner = prompt.inner(prompt_area);
        frame.render_widget(prompt, prompt_area);
        if inner.width > 0 && inner.height > 0 {
            let (visible, cursor) = session.input.visible(inner.width as usize);
            frame.render_widget(Paragraph::new(clean_text(visible)), inner);
            frame.set_cursor_position((inner.x + cursor as u16, inner.y));
        }
        let block = Block::bordered().title(self.base_dir.display().to_string());
        let inner = block.inner(result_area);
        session.height = inner.height as usize;
        session.width = inner.width as usize;
        if !original {
            let count = if session.kind == engine::Kind::Files {
                session.rows.len()
            } else {
                session.hits.len()
            };
            session.selected = session.selected.min(count.saturating_sub(1));
            let height = session.height;
            if session.selected < session.offset {
                session.offset = session.selected;
            }
            if session.selected >= session.offset.saturating_add(height.max(1)) {
                session.offset = session.selected.saturating_sub(height.saturating_sub(1));
            }
            session.offset = session.offset.min(count.saturating_sub(height));
            let width = inner.width.saturating_sub(2) as usize;
            let items: Vec<ListItem> = (session.offset..count)
                .take(height)
                .map(|index| {
                    let line = if session.kind == engine::Kind::Files {
                        let row = &session.rows[index];
                        let is_dir = row.hit.is_none();
                        let entry = super::tree::TreeEntry {
                            path: row.path.clone(),
                            prefix: row.prefix.clone(),
                            name: clean_text(
                                &row.path
                                    .file_name()
                                    .unwrap_or(row.path.as_os_str())
                                    .to_string_lossy(),
                            ),
                            is_dir,
                            read_error: None,
                            size_hint: super::sizes::Hint::Virtual,
                            origin: super::tree::EntryOrigin::Filesystem,
                            icon: super::icons::icon_for(
                                &row.path,
                                is_dir,
                                is_dir,
                                row.path == self.base_dir,
                                &self.icon_theme,
                            ),
                            git_summary: self
                                .git_snapshot
                                .as_ref()
                                .map(|git| git.summary_for(&row.path, is_dir))
                                .unwrap_or_default(),
                        };
                        super::ui::tree_line(&entry, width)
                    } else {
                        content_line(&self.base_dir, &session.hits[index], width)
                    };
                    ListItem::new(line)
                })
                .collect();
            let mut state = ListState::default().with_selected(
                (count > 0).then_some(session.selected.saturating_sub(session.offset)),
            );
            frame.render_stateful_widget(
                List::new(items)
                    .block(block)
                    .highlight_symbol("> ")
                    .highlight_style(Style::default().bg(Color::DarkGray)),
                result_area,
                &mut state,
            );
        }
        let state = if session.due.is_some() {
            "Waiting…"
        } else {
            match &session.state {
                engine::State::Running => "Searching…",
                engine::State::Paused => "Stopped · F6 continues",
                engine::State::PageComplete => "F6: more",
                engine::State::Finished => "Complete",
                engine::State::Failed(_) => "Error",
            }
        };
        let range = if session.hits.is_empty() {
            "0 results".into()
        } else {
            format!(
                "{}–{}",
                session.first,
                session.first + session.hits.len() as u64 - 1
            )
        };
        let detail = match &session.state {
            engine::State::Failed(message) => Some(message.as_str()),
            _ => session.message.as_deref(),
        };
        let status = format!(
            "{range} · {state} · {} decoding warnings · {} files · {} skipped · {} long lines · {} errors",
            session.progress.decoding_errors,
            session.progress.files,
            session.progress.skipped,
            session.progress.long_lines,
            session.progress.errors,
        );
        let status = if let Some(detail) = detail {
            let detail = detail
                .lines()
                .rfind(|line| !line.trim().is_empty())
                .unwrap_or(detail);
            format!(
                "{}\n{status}",
                super::ui::text_prefix(&clean_text(detail), status_area.width as usize)
            )
        } else {
            status
        };
        frame.render_widget(
            Paragraph::new(status).wrap(Wrap { trim: false }),
            status_area,
        );
    }
}

fn file_rows(root: &Path, paths: Vec<PathBuf>, cancelled: &AtomicBool) -> Vec<FileRow> {
    let mut nodes = BTreeMap::new();
    nodes.insert(root.to_owned(), None);
    for (index, path) in paths.into_iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return Vec::new();
        }
        if !path.starts_with(root) {
            continue;
        }
        nodes.insert(path.clone(), Some(index));
        for parent in path
            .ancestors()
            .skip(1)
            .take_while(|parent| parent.starts_with(root))
        {
            nodes.entry(parent.to_owned()).or_insert(None);
        }
    }
    let mut children: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for path in nodes.keys().filter(|path| path.as_path() != root) {
        if let Some(parent) = path.parent() {
            children
                .entry(parent.to_owned())
                .or_default()
                .push(path.clone());
        }
    }
    let mut rows = vec![FileRow {
        path: root.to_owned(),
        prefix: String::new(),
        hit: None,
    }];
    let mut stack = Vec::new();
    if let Some(found) = children.remove(root) {
        let count = found.len();
        for (index, child) in found.into_iter().enumerate().rev() {
            stack.push((child, String::new(), index + 1 == count));
        }
    }
    while let Some((path, prefix, last)) = stack.pop() {
        if cancelled.load(Ordering::Relaxed) {
            return Vec::new();
        }
        rows.push(FileRow {
            hit: nodes.get(&path).copied().flatten(),
            path: path.clone(),
            prefix: format!("{prefix}{}", if last { "└── " } else { "├── " }),
        });
        if let Some(found) = children.remove(&path) {
            let count = found.len();
            let prefix = format!("{prefix}{}", if last { "    " } else { "│   " });
            for (index, child) in found.into_iter().enumerate().rev() {
                stack.push((child, prefix.clone(), index + 1 == count));
            }
        }
    }
    rows
}

fn clean_text(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { '�' } else { ch })
        .collect()
}

fn content_line(root: &Path, hit: &engine::Hit, width: usize) -> Line<'static> {
    let path = hit.path.strip_prefix(root).unwrap_or(&hit.path);
    let Some(content) = &hit.content else {
        return Line::raw(clean_text(&path.display().to_string()));
    };
    let path = clean_text(&path.display().to_string());
    let suffix = format!(":{} — ", content.line);
    let prefix_width = width.saturating_sub(16).min(width / 2);
    let path_width = prefix_width.saturating_sub(suffix.width());
    let path = if path.width() > path_width {
        format!(
            "{}…",
            super::ui::text_prefix(&path, path_width.saturating_sub(1))
        )
    } else {
        path
    };
    let prefix = format!("{path}{suffix}");
    let mut spans = vec![Span::styled(prefix, Style::default().fg(Color::Cyan))];
    let mut cursor = 0;
    for range in &content.ranges {
        if range.start < cursor
            || range.end > content.snippet.len()
            || !content.snippet.is_char_boundary(range.start)
            || !content.snippet.is_char_boundary(range.end)
        {
            continue;
        }
        spans.push(Span::raw(content.snippet[cursor..range.start].to_owned()));
        spans.push(Span::styled(
            content.snippet[range.clone()].to_owned(),
            Style::default().fg(Color::Black).bg(Color::Yellow),
        ));
        cursor = range.end;
    }
    spans.push(Span::raw(content.snippet[cursor..].to_owned()));
    Line::from(spans)
}
