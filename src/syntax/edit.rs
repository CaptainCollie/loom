//! Bounded highlighting of immutable editor snapshots, independent of disk saves.
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{self, Receiver, SyncSender},
    },
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use ratatui::style::Style;
use ropey::Rope;
use syntect::{
    easy::HighlightLines,
    highlighting::{HighlightState, Theme},
    parsing::ParseState,
};

use super::{CHECKPOINT_LIMIT, CONTEXT_LIMIT, LINE_LIMIT, RANGE_LIMIT, StyledRange};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Viewport {
    pub top: usize,
    pub height: usize,
    pub left: usize,
    pub width: usize,
}

#[derive(Debug)]
struct Request {
    text: Rope,
    revision: u64,
    view: Viewport,
    theme: Arc<Theme>,
    invalid_from: Option<usize>,
}

#[derive(Debug)]
struct Page {
    revision: u64,
    view: Viewport,
    theme: Arc<Theme>,
    rows: Vec<Vec<StyledRange>>,
}

#[derive(Debug)]
struct Client {
    requests: SyncSender<(u64, Request)>,
    results: Receiver<(u64, Result<Page, String>)>,
    generation: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    pending: Option<(u64, Request)>,
}

impl Client {
    fn start(path: PathBuf) -> std::io::Result<Self> {
        let (requests, incoming) = mpsc::sync_channel::<(u64, Request)>(1);
        let (outgoing, results) = mpsc::sync_channel(1);
        let generation = Arc::new(AtomicU64::new(0));
        let state = generation.clone();
        let closed = Arc::new(AtomicBool::new(false));
        let done = closed.clone();
        std::thread::Builder::new()
            .name("loom-editor-syntax".into())
            .spawn(move || {
                let mut engine = Engine::default();
                while let Ok((id, request)) = incoming.recv() {
                    let cancelled =
                        || done.load(Ordering::Relaxed) || state.load(Ordering::Relaxed) != id;
                    if cancelled() {
                        continue;
                    }
                    let result = engine
                        .highlight(&path, request, &cancelled)
                        .map_err(|error| format!("{error:#}"));
                    if !cancelled() && outgoing.send((id, result)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests,
            results,
            generation,
            closed,
            pending: None,
        })
    }

    fn cancel(&mut self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.pending = None;
    }

    fn request(&mut self, request: Request) {
        let id = self.generation.fetch_add(1, Ordering::Relaxed) + 1;
        self.pending = Some((id, request));
        self.flush();
    }

    fn flush(&mut self) {
        if let Some(request) = self.pending.take()
            && let Err(mpsc::TrySendError::Full(request)) = self.requests.try_send(request)
        {
            self.pending = Some(request);
        }
    }

    fn poll(&mut self) -> Option<Result<Page, String>> {
        self.flush();
        let mut latest = None;
        while let Ok((id, result)) = self.results.try_recv() {
            if id == self.generation.load(Ordering::Relaxed) {
                latest = Some(result);
            }
        }
        latest
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Relaxed);
        self.cancel();
    }
}

/// Scheduling and validity belong here; the TUI only supplies document changes and viewport.
#[derive(Debug)]
pub(crate) struct Highlighting {
    client: Option<Client>,
    theme: Option<Arc<Theme>>,
    view: Option<Viewport>,
    requested: Option<(u64, Viewport)>,
    invalid_from: Option<usize>,
    due: Instant,
    page: Option<Page>,
    pub notice: Option<String>,
}

impl Highlighting {
    pub fn new(path: PathBuf, theme: Option<Arc<Theme>>) -> Self {
        let (client, notice) = match Client::start(path) {
            Ok(client) => (Some(client), None),
            Err(error) => (None, Some(format!("Syntax worker unavailable: {error}"))),
        };
        Self {
            client,
            theme,
            view: None,
            requested: None,
            invalid_from: Some(0),
            due: Instant::now(),
            page: None,
            notice,
        }
    }

    pub fn theme(&self) -> Option<Arc<Theme>> {
        self.theme.clone()
    }

    pub fn set_theme(&mut self, theme: Option<Arc<Theme>>) {
        let same = match (&self.theme, &theme) {
            (Some(old), Some(new)) => Arc::ptr_eq(old, new),
            (None, None) => true,
            _ => false,
        };
        if !same {
            self.theme = theme;
            self.reset();
        }
    }

    pub fn reset(&mut self) {
        self.invalidate(0);
        self.due = Instant::now();
    }

    pub fn invalidate(&mut self, line: usize) {
        self.invalid_from = Some(
            self.invalid_from
                .map_or(line, |previous| previous.min(line)),
        );
        // Earlier lines are unchanged; retain their colors while the suffix is recomputed.
        if let Some(page) = &mut self.page {
            page.rows.truncate(line.saturating_sub(page.view.top));
        }
        self.requested = None;
        self.due = Instant::now() + Duration::from_millis(100);
        if let Some(client) = &mut self.client {
            client.cancel();
            self.notice = None;
        }
    }

    pub fn observe(&mut self, view: Viewport) {
        if self.view != Some(view) {
            self.view = Some(view);
            self.page = None;
            self.requested = None;
            self.due = Instant::now();
            if let Some(client) = &mut self.client {
                client.cancel();
            }
        }
    }

    pub fn cancel(&mut self) {
        self.requested = None;
        self.due = Instant::now();
        if let Some(client) = &mut self.client {
            client.cancel();
        }
    }

    pub fn poll(&mut self, text: &Rope, revision: u64) -> bool {
        let Some(client) = &mut self.client else {
            return false;
        };
        let mut changed = false;
        if let Some(result) = client.poll() {
            match result {
                Ok(page)
                    if page.revision == revision
                        && Some(page.view) == self.view
                        && self
                            .theme
                            .as_ref()
                            .is_some_and(|theme| Arc::ptr_eq(theme, &page.theme)) =>
                {
                    self.page = Some(page);
                    self.invalid_from = None;
                    self.notice = None;
                    changed = true;
                }
                Err(error) => {
                    self.notice = Some(error);
                    changed = true;
                }
                _ => {}
            }
        }
        if let (Some(theme), Some(view)) = (&self.theme, self.view)
            && view.height > 0
            && view.width > 0
            && self.requested != Some((revision, view))
            && Instant::now() >= self.due
        {
            client.request(Request {
                text: text.clone(),
                revision,
                view,
                theme: theme.clone(),
                invalid_from: self.invalid_from,
            });
            self.requested = Some((revision, view));
        }
        changed
    }

    pub fn base_style(&self) -> Style {
        super::base_style(self.theme.as_deref())
    }

    pub fn style_at(&self, line: usize, byte: usize) -> Style {
        self.page
            .as_ref()
            .and_then(|page| {
                line.checked_sub(page.view.top)
                    .and_then(|row| page.rows.get(row))
            })
            .and_then(|ranges| {
                let index = ranges.partition_point(|range| range.bytes.end <= byte);
                ranges
                    .get(index)
                    .filter(|range| range.bytes.contains(&byte))
            })
            .map_or_else(|| self.base_style(), |range| range.style)
    }
}

struct Checkpoint {
    line: usize,
    highlight: HighlightState,
    parse: ParseState,
}

#[derive(Default)]
struct Engine {
    revision: Option<u64>,
    theme: Option<Arc<Theme>>,
    syntax: Option<usize>,
    checkpoints: VecDeque<Checkpoint>,
}

impl Engine {
    fn highlight(
        &mut self,
        path: &Path,
        request: Request,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<Page> {
        let first = request.text.line(0);
        let first = if first.len_bytes() <= LINE_LIMIT {
            first.to_string()
        } else {
            String::new()
        };
        let syntax = super::syntax_index(path, &first);
        if self
            .theme
            .as_ref()
            .is_none_or(|theme| !Arc::ptr_eq(theme, &request.theme))
            || self.syntax != syntax
        {
            self.checkpoints.clear();
        } else if let Some(line) = request.invalid_from {
            self.checkpoints.retain(|checkpoint| checkpoint.line < line);
        } else if self.revision != Some(request.revision) {
            self.checkpoints.clear();
        }
        self.theme = Some(request.theme.clone());
        self.syntax = syntax;
        self.revision = Some(request.revision);
        let mut page = Page {
            revision: request.revision,
            view: request.view,
            theme: request.theme,
            rows: Vec::new(),
        };
        let Some(syntax) = syntax else {
            return Ok(page);
        };
        let set = super::syntaxes();
        let checkpoint = self
            .checkpoints
            .iter()
            .filter(|checkpoint| checkpoint.line <= request.view.top)
            .max_by_key(|checkpoint| checkpoint.line);
        let (mut line, mut highlighter) = match checkpoint {
            Some(checkpoint) => (
                checkpoint.line,
                HighlightLines::from_state(
                    &page.theme,
                    checkpoint.highlight.clone(),
                    checkpoint.parse.clone(),
                ),
            ),
            None => (0, HighlightLines::new(&set.syntaxes()[syntax], &page.theme)),
        };
        let started = Instant::now();
        let mut bytes = 0;
        let mut count = 0;
        let last = request
            .view
            .top
            .saturating_add(request.view.height)
            .min(request.text.len_lines());
        while line < last {
            ensure!(!cancelled(), "Cancelled");
            // Regex evaluation itself cannot be interrupted; budgets are checked between lines.
            ensure!(
                started.elapsed() < Duration::from_secs(2),
                "Syntax time budget exceeded; showing plain text"
            );
            let source = request.text.line(line);
            ensure!(
                source.len_bytes() <= LINE_LIMIT,
                "Syntax line exceeds 64 KiB; showing plain text"
            );
            bytes += source.len_bytes();
            ensure!(
                bytes <= CONTEXT_LIMIT,
                "Syntax context exceeds 8 MiB; showing plain text"
            );
            let text = source.to_string();
            let tokens = highlighter.highlight_line(&text, set)?;
            if line >= request.view.top {
                let mut offset = 0;
                let mut row: Vec<StyledRange> = Vec::new();
                for (style, token) in tokens {
                    let end = offset + token.len();
                    let style = super::style(style, &page.theme);
                    if end > offset {
                        if let Some(previous) =
                            row.last_mut().filter(|previous| previous.style == style)
                        {
                            previous.bytes.end = end;
                        } else {
                            count += 1;
                            ensure!(
                                count <= RANGE_LIMIT,
                                "Syntax ranges exceed 8 MiB; showing plain text"
                            );
                            row.push(StyledRange {
                                bytes: offset..end,
                                style,
                            });
                        }
                    }
                    offset = end;
                }
                page.rows.push(row);
            }
            line += 1;
            if line % 256 == 0 {
                let (highlight, parse) = highlighter.state();
                if !self
                    .checkpoints
                    .iter()
                    .any(|checkpoint| checkpoint.line == line)
                {
                    self.checkpoints.push_back(Checkpoint {
                        line,
                        highlight: highlight.clone(),
                        parse: parse.clone(),
                    });
                    while self.checkpoints.len() > CHECKPOINT_LIMIT {
                        self.checkpoints.pop_front();
                    }
                }
                highlighter = HighlightLines::from_state(&page.theme, highlight, parse);
            }
        }
        Ok(page)
    }
}
