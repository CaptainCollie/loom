mod search;
use std::{
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Instant,
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};
use tokio::task::JoinHandle;
use unicode_width::UnicodeWidthStr;

use super::{App, Mode};
use crate::{
    editor::{
        Document,
        config::{self, Config, Editor, ExternalMode},
        storage::{self, Loaded, Version},
    },
    git::diff::{ComparisonMode, ReaderTarget},
};

#[derive(Debug, Clone, Copy)]
enum Prompt {
    CloseFailed,
    Reload,
}

#[derive(Debug)]
struct Save {
    revision: u64,
    task: JoinHandle<io::Result<Version>>,
}

#[derive(Debug)]
pub(super) struct Editing {
    path: PathBuf,
    return_mode: Box<Mode>,
    document: Option<Document>,
    loading: Option<JoinHandle<io::Result<Loaded>>>,
    cancelled: Arc<AtomicBool>,
    progress: Arc<AtomicU64>,
    displayed_progress: u64,
    save: Option<Save>,
    check: Option<JoinHandle<io::Result<()>>>,
    next_check: Instant,
    next_save: Instant,
    save_requested: bool,
    closing: Option<bool>,
    prompt: Option<Prompt>,
    message: Option<String>,
    blocked: bool,
    height: usize,
    line: u64,
    recovery: Option<crate::editor::recovery::Client>,
    recovery_notice: Option<String>,
    recovery_due: Instant,
    recovery_key: Option<(u64, u64)>,
    recovery_close: Option<u64>,
    recovery_source: Option<crate::editor::recovery::Draft>,
    recovery_removal: Option<JoinHandle<io::Result<()>>>,
    pub(super) search: search::Panel,
    pub(super) highlighting: crate::syntax::edit::Highlighting,
}

impl Editing {
    fn recovery_snapshot(&self, dirty: bool) -> Option<crate::editor::recovery::Snapshot> {
        let document = self.document.as_ref()?;
        Some(crate::editor::recovery::Snapshot {
            path: self.path.clone(),
            text: document.text().clone(),
            format: document.format,
            version: document.version,
            newline: document.newline,
            revision: document.revision(),
            dirty,
        })
    }
    fn retire_recovery_source(&mut self) {
        if let Some(draft) = self.recovery_source.take() {
            self.recovery_removal = Some(tokio::task::spawn_blocking(move || draft.discard()));
        }
    }
    fn discard_recovery(&mut self) {
        if let Some(snapshot) = self.recovery_snapshot(false)
            && let Some(client) = &mut self.recovery
        {
            self.recovery_close = Some(client.submit(snapshot));
        }
        self.recovery_key = None;
        self.retire_recovery_source();
    }
    fn new(
        path: PathBuf,
        line: u64,
        return_mode: Mode,
        theme: Option<Arc<syntect::highlighting::Theme>>,
        restored: Option<(
            crate::editor::recovery::Draft,
            crate::editor::storage::Loaded,
        )>,
    ) -> Self {
        let highlighting = crate::syntax::edit::Highlighting::new(path.clone(), theme);
        let (recovery, recovery_notice) = match crate::editor::recovery::Client::start() {
            Ok(client) => (Some(client), None),
            Err(error) => (None, Some(format!("Recovery unavailable: {error}"))),
        };
        let mut editing = Self {
            path,
            line,
            return_mode: Box::new(return_mode),
            document: None,
            loading: None,
            cancelled: Arc::new(AtomicBool::new(false)),
            progress: Arc::new(AtomicU64::new(0)),
            displayed_progress: 0,
            save: None,
            check: None,
            next_check: Instant::now(),
            next_save: Instant::now(),
            save_requested: false,
            closing: None,
            prompt: None,
            message: None,
            blocked: false,
            height: 1,
            highlighting,
            search: search::Panel::default(),
            recovery,
            recovery_notice,
            recovery_due: Instant::now(),
            recovery_key: None,
            recovery_close: None,
            recovery_source: None,
            recovery_removal: None,
        };
        if let Some((draft, loaded)) = restored {
            let mut document = Document::new(
                loaded.text,
                loaded.version,
                loaded.format,
                loaded.newline,
                line,
            );
            document.mark_unsaved();
            editing.document = Some(document);
            editing.recovery_source = Some(draft);
        } else {
            editing.load();
        }
        editing
    }

    fn load(&mut self) {
        self.highlighting.reset();
        self.search.reset();
        let path = self.path.clone();
        let cancelled = self.cancelled.clone();
        let progress = self.progress.clone();
        self.message = None;
        self.blocked = false;
        self.progress.store(0, Ordering::Relaxed);
        self.loading = Some(tokio::task::spawn_blocking(move || {
            storage::load(&path, &cancelled, &progress)
        }));
    }

    pub(super) fn request_close(&mut self, quit: bool) {
        self.closing = Some(quit);
        self.highlighting.cancel();
        self.search.cancel();
        self.cancelled.store(true, Ordering::Relaxed);
        if self.blocked && self.document.as_ref().is_some_and(Document::dirty) {
            self.prompt = Some(Prompt::CloseFailed);
        } else {
            self.save_requested = true;
        }
    }

    fn retry(&mut self) {
        self.blocked = false;
        self.message = None;
        self.save_requested = true;
        self.prompt = None;
    }

    fn start_save(&mut self) {
        let Some(document) = &self.document else {
            return;
        };
        if !document.dirty() {
            self.save_requested = false;
            return;
        }
        if self.save.is_some() || !document.dirty() || self.blocked {
            return;
        }
        // A cheap persistent snapshot keeps input independent of the worker.
        let text = document.text().clone();
        let revision = document.revision();
        let version = document.version;
        let format = document.format;
        let path = self.path.clone();
        self.save_requested = false;
        self.save = Some(Save {
            revision,
            task: tokio::task::spawn_blocking(move || storage::save(&path, &text, format, version)),
        });
    }

    pub fn paste(&mut self, text: &str) {
        if self.closing.is_some() || self.prompt.is_some() {
            return;
        }
        if self.search.is_open() {
            self.search.paste(text);
            return;
        }
        if let Some(document) = &mut self.document {
            let normalized = text
                .replace("\r\n", "\n")
                .replace('\r', "\n")
                .replace('\n', document.newline);
            document.insert(&normalized);
            self.search.document_changed();
            if let Some(line) = document.take_changed_line() {
                self.highlighting.invalidate(line);
            }
            self.blocked = false;
            self.message = None;
        }
    }
}

#[derive(Debug)]
pub(super) struct External {
    program: String,
    args: Vec<std::ffi::OsString>,
    mode: ExternalMode,
    path: PathBuf,
}

impl App {
    pub(super) fn poll_external(&mut self) -> bool {
        let mut changed = false;
        while let Some(result) = self.external_jobs.try_join_next() {
            match result {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => {
                    self.error = Some(format!("External editor exited with {status}"))
                }
                Ok(Err(error)) => self.error = Some(format!("External editor failed: {error}")),
                Err(error) => self.error = Some(format!("External editor task failed: {error}")),
            }
            changed = true;
        }
        changed
    }

    pub(super) async fn shutdown_editor(&mut self) -> io::Result<()> {
        let Mode::Edit(editing) = &mut self.mode else {
            return Ok(());
        };
        editing.cancelled.store(true, Ordering::Relaxed);
        if let Some(task) = editing.loading.take() {
            let _ = task.await;
        }
        if let Some(task) = editing.check.take() {
            let _ = task.await;
        }
        let mut failure = None;
        if let Some(job) = editing.save.take() {
            match job
                .task
                .await
                .map_err(io::Error::other)
                .and_then(|result| result)
            {
                Ok(version) => {
                    if let Some(document) = &mut editing.document {
                        document.version = version;
                        document.saved_revision = job.revision;
                    }
                }
                Err(error) => failure = Some(error),
            }
        }
        if let Some(document) = &editing.document
            && document.dirty()
        {
            let path = editing.path.clone();
            let text = document.text().clone();
            let format = document.format;
            let version = document.version;
            match tokio::task::spawn_blocking(move || storage::save(&path, &text, format, version))
                .await
                .map_err(io::Error::other)
                .and_then(|result| result)
            {
                Ok(version) => {
                    if let Some(document) = &mut editing.document {
                        document.version = version;
                        document.saved_revision = document.revision();
                    }
                }
                Err(error) => failure = Some(error),
            }
        }
        if let Some(snapshot) =
            editing.recovery_snapshot(editing.document.as_ref().is_some_and(Document::dirty))
            && let Some(client) = editing.recovery.take()
            && let Err(error) = tokio::task::spawn_blocking(move || client.finish(snapshot))
                .await
                .map_err(io::Error::other)
                .and_then(|result| result)
        {
            failure = Some(error);
        }
        if editing
            .document
            .as_ref()
            .is_some_and(|document| !document.dirty())
        {
            editing.retire_recovery_source();
        }
        if let Some(task) = editing.recovery_removal.take()
            && let Err(error) = task
                .await
                .map_err(io::Error::other)
                .and_then(|result| result)
        {
            failure = Some(error);
        }
        failure.map_or(Ok(()), Err)
    }

    pub(super) fn open_recovered(
        &mut self,
        draft: crate::editor::recovery::Draft,
        loaded: storage::Loaded,
        path: PathBuf,
    ) {
        let config_dir = self
            .theme_store
            .directory()
            .parent()
            .unwrap_or(self.theme_store.directory());
        match Config::load(config_dir) {
            Ok(config) => self.editor_autosave = config.autosave,
            Err(error) => {
                self.error = Some(format!(
                    "Cannot restore with invalid editor settings: {error:#}"
                ));
                return;
            }
        }
        self.ensure_syntax_catalog();
        let theme = self.syntax_catalog.as_ref().map_or_else(
            || Some(crate::syntax::themes::builtin()),
            |catalog| catalog.theme.clone(),
        );
        self.navigation.reveal = Some(path.clone());
        for parent in path
            .ancestors()
            .skip(1)
            .take_while(|path| path.starts_with(&self.base_dir))
        {
            std::sync::Arc::make_mut(&mut self.tree.expanded).insert(parent.to_owned());
        }
        self.selection_after_refresh = Some(path.clone());
        let mut editing = Editing::new(path, 1, Mode::Navigation, theme, Some((draft, loaded)));
        editing.next_save = Instant::now() + self.editor_autosave.interval();
        self.mode = Mode::Edit(Box::new(editing));
    }

    pub(super) fn begin_editing(&mut self) {
        if self.file_ops.busy() {
            self.error = Some("Wait for the current file operation".into());
            return;
        }
        let (path, line) = match &self.mode {
            Mode::Navigation => {
                let Some(entry) = self.selected_entry() else {
                    return;
                };
                if entry.is_dir || entry.origin.is_virtual() {
                    self.error = Some("Select an existing file to edit".into());
                    return;
                }
                (entry.path.clone(), 1)
            }
            Mode::Read(reader)
                if reader.prompt.is_none()
                    && reader.comparison.is_none()
                    && reader.syntax_picker.is_none() =>
            {
                if reader.target != ReaderTarget::File
                    || reader.comparison_mode != ComparisonMode::WorkingTree
                {
                    self.error = Some(
                        "Historical content cannot be edited; switch to the working file".into(),
                    );
                    return;
                }
                (reader.viewer.path.clone(), reader.viewer.view().selected)
            }
            _ => return,
        };
        let config_dir = self
            .theme_store
            .directory()
            .parent()
            .unwrap_or(self.theme_store.directory());
        let settings = match Config::load(config_dir) {
            Ok(config) => config,
            Err(error) => {
                self.error = Some(format!("{error:#}"));
                return;
            }
        };
        match settings.editor {
            Editor::Builtin => {
                self.ensure_syntax_catalog();
                let theme = match &self.mode {
                    Mode::Read(reader) => reader.viewer.syntax_theme.clone(),
                    _ => self.syntax_catalog.as_ref().map_or_else(
                        || Some(crate::syntax::themes::builtin()),
                        |catalog| catalog.theme.clone(),
                    ),
                };
                self.editor_autosave = settings.autosave;
                self.cancel_reader_jobs();
                let previous = std::mem::replace(&mut self.mode, Mode::Navigation);
                self.mode = Mode::Edit(Box::new(Editing::new(path, line, previous, theme, None)));
            }
            Editor::External {
                program,
                args,
                mode,
            } => {
                self.external = Some(External {
                    program,
                    args: config::arguments(&args, &path, line),
                    mode,
                    path,
                });
            }
        }
        self.error = None;
    }

    pub(super) fn handle_editor_key(&mut self, mut key: KeyEvent) {
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT)
            && let KeyCode::Char(ch) = key.code
        {
            key.code = KeyCode::Char(control_character(ch));
        }
        let Mode::Edit(editing) = &mut self.mode else {
            return;
        };
        if let Some(prompt) = editing.prompt {
            match (prompt, key.code) {
                (_, KeyCode::Esc | KeyCode::Char('c')) => {
                    editing.prompt = None;
                    editing.closing = None;
                }
                (Prompt::CloseFailed, KeyCode::Char('r')) => editing.retry(),
                (Prompt::CloseFailed, KeyCode::Char('d')) => {
                    if editing.save.is_none() && editing.loading.is_none() {
                        if let Some(document) = &mut editing.document {
                            document.saved_revision = document.revision();
                        }
                        editing.blocked = false;
                        editing.prompt = None;
                    }
                }
                (Prompt::Reload, KeyCode::Char('r'))
                    if editing.save.is_none() && editing.check.is_none() =>
                {
                    editing.discard_recovery();
                    editing.document = None;
                    editing.prompt = None;
                    editing.closing = None;
                    editing.cancelled.store(false, Ordering::Relaxed);
                    editing.load();
                }
                _ => {}
            }
            return;
        }
        if editing.closing.is_none()
            && let Some(document) = &mut editing.document
        {
            let before = document.revision();
            if editing
                .search
                .handle(key, document, &mut self.editor_clipboard)
            {
                if document.revision() != before {
                    if let Some(line) = document.take_changed_line() {
                        editing.highlighting.invalidate(line);
                    }
                    editing.blocked = false;
                    editing.message = None;
                }
                return;
            }
        }
        if key.code == KeyCode::Esc {
            editing.request_close(false);
            return;
        }
        if editing.closing.is_some() {
            return;
        }
        let control = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);
        if control && key.code == KeyCode::Char('s') {
            editing.retry();
            return;
        }
        if control && key.code == KeyCode::Char('q') {
            editing.request_close(true);
            return;
        }
        if control && key.code == KeyCode::Char('r') {
            if editing.save.is_some() {
                editing.message = Some("Wait for the current save before reloading".into());
            } else if editing.loading.is_none() {
                editing.prompt = Some(Prompt::Reload);
            }
            return;
        }
        let Some(document) = &mut editing.document else {
            return;
        };
        let before = document.revision();
        let extend = key.modifiers.contains(KeyModifiers::SHIFT);
        if control {
            match key.code {
                KeyCode::Char('a') => document.select_all(),
                KeyCode::Char('c') => self.editor_clipboard = document.selected(),
                KeyCode::Char('x') => {
                    self.editor_clipboard = document.selected();
                    document.insert("");
                }
                KeyCode::Char('v') => document.insert(&self.editor_clipboard),
                KeyCode::Char('z') => document.undo(false),
                KeyCode::Char('y') => document.undo(true),
                KeyCode::Home => document.home_end(false, true, extend),
                KeyCode::End => document.home_end(true, true, extend),
                _ => {}
            }
        } else if !key.modifiers.contains(KeyModifiers::ALT)
            || key.modifiers.contains(KeyModifiers::CONTROL)
        {
            match key.code {
                KeyCode::Char(ch) if !ch.is_control() => {
                    document.insert(ch.encode_utf8(&mut [0; 4]))
                }
                KeyCode::Enter => document.insert(document.newline),
                KeyCode::Tab => document.insert("\t"),
                KeyCode::Backspace => document.erase(true),
                KeyCode::Delete => document.erase(false),
                KeyCode::Left => document.horizontal(false, extend),
                KeyCode::Right => document.horizontal(true, extend),
                KeyCode::Up => document.vertical(-1, extend),
                KeyCode::Down => document.vertical(1, extend),
                KeyCode::PageUp => document.vertical(-(editing.height as isize), extend),
                KeyCode::PageDown => document.vertical(editing.height as isize, extend),
                KeyCode::Home => document.home_end(false, false, extend),
                KeyCode::End => document.home_end(true, false, extend),
                _ => {}
            }
        }
        if document.revision() != before {
            editing.search.document_changed();
            if let Some(line) = document.take_changed_line() {
                editing.highlighting.invalidate(line);
            }
            editing.blocked = false;
            editing.message = None;
        }
    }

    pub(super) async fn poll_editor(&mut self) -> bool {
        let Mode::Edit(editing) = &mut self.mode else {
            return false;
        };
        let progress = editing.progress.load(Ordering::Relaxed);
        let mut changed = progress != editing.displayed_progress;
        editing.displayed_progress = progress;
        let mut saved = None;
        if editing
            .loading
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
            && let Some(task) = editing.loading.take()
        {
            changed = true;
            match task.await {
                Ok(Ok(loaded)) => {
                    editing.recovery_close = None;
                    editing.document = Some(Document::new(
                        loaded.text,
                        loaded.version,
                        loaded.format,
                        loaded.newline,
                        editing.line,
                    ));
                    editing.next_save = Instant::now() + self.editor_autosave.interval();
                }
                Ok(Err(error))
                    if error.kind() == io::ErrorKind::Interrupted && editing.closing.is_some() => {}
                result => editing.message = Some(job_error(result)),
            }
        }
        if editing.check.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(task) = editing.check.take()
        {
            changed = true;
            match task.await {
                Ok(Ok(())) => {}
                result => {
                    editing.blocked = true;
                    editing.message = Some(job_error(result));
                }
            }
        }
        if editing
            .save
            .as_ref()
            .is_some_and(|job| job.task.is_finished())
            && let Some(job) = editing.save.take()
        {
            changed = true;
            match job.task.await {
                Ok(Ok(version)) => {
                    if let Some(document) = &mut editing.document {
                        document.version = version;
                        document.saved_revision = job.revision;
                    }
                    editing.retire_recovery_source();
                    saved = Some(editing.path.clone());
                    editing.message = None;
                }
                result => {
                    editing.message = Some(job_error(result));
                    editing.blocked = true;
                    if editing.closing.is_some() {
                        editing.prompt = Some(Prompt::CloseFailed);
                    }
                }
            }
            editing.next_check = Instant::now() + std::time::Duration::from_secs(1);
        }
        let now = Instant::now();
        if now >= editing.next_save {
            editing.next_save = now + self.editor_autosave.interval();
            if self.editor_autosave.enabled
                && !editing.blocked
                && editing.prompt.is_none()
                && editing.document.as_ref().is_some_and(Document::dirty)
            {
                editing.save_requested = true;
            }
        }
        if editing.closing.is_some()
            && editing.blocked
            && editing.document.as_ref().is_some_and(Document::dirty)
        {
            editing.prompt = Some(Prompt::CloseFailed);
        }
        if editing.save.is_none()
            && editing.check.is_none()
            && editing.save_requested
            && editing.prompt.is_none()
        {
            editing.start_save();
            changed |= editing.save.is_some();
        }
        if now >= editing.next_check
            && editing.check.is_none()
            && editing.save.is_none()
            && !editing.blocked
            && let Some(document) = &editing.document
        {
            editing.next_check = now + std::time::Duration::from_secs(1);
            let version = document.version;
            let path = editing.path.clone();
            editing.check = Some(tokio::task::spawn_blocking(move || {
                version.check(&path).map(|_| ())
            }));
        }
        if editing.closing.is_none()
            && let Some(document) = &mut editing.document
        {
            if let Some(line) = document.take_changed_line() {
                editing.highlighting.invalidate(line);
            }
            let before = document.revision();
            changed |= editing.search.poll(document);
            if document.revision() != before {
                if let Some(line) = document.take_changed_line() {
                    editing.highlighting.invalidate(line);
                }
                editing.blocked = false;
                editing.message = None;
            }
            changed |= editing
                .highlighting
                .poll(document.text(), document.revision());
        }
        if let Some(client) = &mut editing.recovery {
            changed |= client.poll();
        }
        if editing
            .recovery_removal
            .as_ref()
            .is_some_and(JoinHandle::is_finished)
            && let Some(task) = editing.recovery_removal.take()
        {
            match task.await {
                Ok(Ok(())) => {}
                result => editing.recovery_notice = Some(job_error(result)),
            }
            changed = true;
        }
        if Instant::now() >= editing.recovery_due || saved.is_some() {
            editing.recovery_due = Instant::now() + std::time::Duration::from_secs(1);
            if let Some(document) = &editing.document {
                let key = (document.revision(), document.saved_revision);
                if (editing.recovery_key != Some(key)
                    || editing
                        .recovery
                        .as_ref()
                        .is_some_and(|client| client.notice.is_some()))
                    && (document.dirty() || editing.recovery_key.is_some())
                {
                    if let Some(snapshot) = editing.recovery_snapshot(document.dirty())
                        && let Some(client) = &mut editing.recovery
                    {
                        client.submit(snapshot);
                    }
                    editing.recovery_key = Some(key);
                }
            }
        }
        let close = editing.closing.filter(|_| {
            editing.loading.is_none()
                && editing.save.is_none()
                && editing.check.is_none()
                && editing.prompt.is_none()
                && editing
                    .document
                    .as_ref()
                    .is_none_or(|document| !document.dirty())
        });
        let close = if close.is_some() {
            editing.retire_recovery_source();
            if editing.recovery_close.is_none()
                && let Some(snapshot) = editing.recovery_snapshot(false)
                && let Some(client) = &mut editing.recovery
            {
                editing.recovery_close = Some(client.submit(snapshot));
            }
            close.filter(|_| {
                editing.recovery_removal.is_none()
                    && editing.recovery_close.is_none_or(|id| {
                        editing
                            .recovery
                            .as_ref()
                            .is_none_or(|client| client.finished(id))
                    })
            })
        } else {
            None
        };
        if let Some(path) = saved {
            self.sizes.notify_changed(&path);
            self.require_git_refresh();
            self.refresh_tree();
        }
        if let Some(quit) = close {
            self.finish_editing(quit);
            changed = true;
        }
        changed
    }

    fn finish_editing(&mut self, quit: bool) {
        let Mode::Edit(editing) = std::mem::replace(&mut self.mode, Mode::Navigation) else {
            return;
        };
        let recovery_notice = editing.recovery_notice.clone().or_else(|| {
            editing
                .recovery
                .as_ref()
                .and_then(|client| client.notice.clone())
        });
        let theme = editing.highlighting.theme();
        self.mode = *editing.return_mode;
        if let Mode::Read(reader) = &mut self.mode {
            reader.viewer.set_syntax_theme(theme);
            let view = reader.viewer.view();
            if let Err(error) = reader.viewer.reopen() {
                reader.viewer.invalidate(error.to_string());
            } else {
                reader.viewer.load(view);
            }
            reader.reset_diff();
        }
        if let Some(notice) = recovery_notice {
            self.error = Some(notice);
        }
        self.recovery.refresh(self.base_dir.clone());
        self.request_file_refresh();
        self.require_git_refresh();
        self.refresh_tree();
        if quit {
            self.exit();
        }
    }

    pub(super) async fn run_external(
        &mut self,
        terminal: &mut ratatui::DefaultTerminal,
    ) -> io::Result<()> {
        let Some(external) = self.external.take() else {
            return Ok(());
        };
        let result = match crate::file_metadata::open_regular(&external.path) {
            Err(error) => Err(error),
            Ok(_) => match external.mode {
                ExternalMode::Gui => {
                    let mut command = tokio::process::Command::new(&external.program);
                    command
                        .args(&external.args)
                        .current_dir(&self.base_dir)
                        .stdin(std::process::Stdio::null())
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null());
                    command.spawn().map(|mut child| {
                        self.external_jobs.spawn(async move { child.wait().await });
                    })
                }
                ExternalMode::Terminal => {
                    ratatui::restore();
                    let result = tokio::process::Command::new(&external.program)
                        .args(&external.args)
                        .current_dir(&self.base_dir)
                        .status()
                        .await;
                    *terminal = ratatui::try_init()?;
                    crossterm::execute!(io::stdout(), crossterm::event::EnableBracketedPaste)?;
                    result.and_then(|status| {
                        if status.success() {
                            Ok(())
                        } else {
                            Err(io::Error::other(format!("Editor exited with {status}")))
                        }
                    })
                }
            },
        };
        if let Err(error) = result {
            self.error = Some(format!("Cannot run external editor: {error}"));
        }
        self.sizes.notify_changed(&external.path);
        self.require_git_refresh();
        self.refresh_tree();
        if let Mode::Read(reader) = &mut self.mode {
            let view = reader.viewer.view();
            if let Err(error) = reader.viewer.reopen() {
                reader.viewer.invalidate(error.to_string());
            } else {
                reader.viewer.load(view);
            }
            reader.reset_diff();
        }
        Ok(())
    }

    pub(super) fn draw_editor(&mut self, frame: &mut Frame, area: Rect) {
        let Mode::Edit(editing) = &mut self.mode else {
            return;
        };
        let [content, search_area, status] = Layout::vertical([
            Constraint::Min(0),
            Constraint::Length(editing.search.height()),
            Constraint::Length(2),
        ])
        .areas(area);
        let block = Block::bordered().title(editing.path.display().to_string());
        let inner = block.inner(content);
        frame.render_widget(block, content);
        editing.height = usize::from(inner.height).max(1);
        let mut cursor_position = None;
        if let Some(document) = &mut editing.document {
            let row = document.row();
            if row < document.top {
                document.top = row;
            }
            if row >= document.top.saturating_add(editing.height) {
                document.top = row + 1 - editing.height;
            }
            let column = document.column();
            let width = usize::from(inner.width);
            if column < document.left {
                document.left = column;
            }
            // Char offsets bound work on long lines; final placement accounts for cell widths.
            let mut probe =
                (document.text().line_to_char(row) + document.left).min(document.cursor());
            let mut visible_cells = 0;
            while probe < document.cursor() && visible_cells < width {
                let next = document.boundary(probe, true);
                if next <= probe {
                    break;
                }
                visible_cells += display_width(
                    &document.text().slice(probe..next).to_string(),
                    visible_cells,
                );
                probe = next;
            }
            if visible_cells >= width.saturating_sub(1).max(1) {
                document.left = column;
                let mut at = document.cursor();
                let mut cells = 0;
                while at > document.text().line_to_char(row) && cells < width / 2 {
                    let previous = document.boundary(at, false);
                    let grapheme = document.text().slice(previous..at).to_string();
                    cells += display_width(&grapheme, cells);
                    document.left = previous - document.text().line_to_char(row);
                    at = previous;
                }
            }
            editing.highlighting.observe(crate::syntax::edit::Viewport {
                top: document.top,
                height: editing.height,
                left: document.left,
                width,
            });
            let base_style = editing.highlighting.base_style();
            let selection = document.selection();
            let mut lines = Vec::new();
            let mut search_view = Vec::new();
            for line_index in
                document.top..(document.top + editing.height).min(document.text().len_lines())
            {
                let start = document.text().line_to_char(line_index);
                let end = document.line_end(line_index);
                let line_byte = document.text().char_to_byte(start);
                let mut at = (start + document.left).min(end);
                if at < end && at > start {
                    at = document
                        .boundary(document.boundary(at, false), true)
                        .min(end);
                }
                let visible_start = at;
                let mut spans = Vec::new();
                let mut cells = 0;
                loop {
                    if line_index == row && at == document.cursor() && cells < width {
                        cursor_position = Some(Position::new(
                            inner.x + cells as u16,
                            inner.y + (line_index - document.top) as u16,
                        ));
                    }
                    if at >= end || cells >= width {
                        if at >= end
                            && cells < width
                            && let Some(style) = editing
                                .search
                                .mark(at..start + document.text().line(line_index).len_chars())
                        {
                            spans.push(Span::styled(" ", style));
                        }
                        break;
                    }
                    let next = document.boundary(at, true).min(end);
                    if next <= at {
                        break;
                    }
                    let grapheme = document.text().slice(at..next).to_string();
                    let occupied = display_width(&grapheme, cells);
                    if cells + occupied > width {
                        break;
                    }
                    let text = if grapheme == "\t" {
                        " ".repeat(occupied)
                    } else if grapheme.chars().any(char::is_control) {
                        "�".into()
                    } else {
                        grapheme
                    };
                    let syntax_style = editing
                        .highlighting
                        .style_at(line_index, document.text().char_to_byte(at) - line_byte);
                    let syntax_style = editing
                        .search
                        .mark(at..next)
                        .map_or(syntax_style, |mark| syntax_style.patch(mark));
                    let style = if at < selection.end && next > selection.start {
                        syntax_style.patch(Style::default().bg(Color::Blue).fg(Color::White))
                    } else {
                        syntax_style
                    };
                    spans.push(Span::styled(text, style));
                    cells += occupied;
                    at = next;
                }
                let visible_end = if at >= end && cells < width {
                    start + document.text().line(line_index).len_chars()
                } else {
                    at
                };
                search_view.push(visible_start..visible_end);
                lines.push(Line::from(spans));
            }
            editing.search.observe(search_view);
            frame.render_widget(Paragraph::new(lines).style(base_style), inner);
            let state = if editing.save.is_some() {
                "Saving"
            } else if editing.blocked {
                "Save error"
            } else if document.dirty() {
                "Modified"
            } else {
                "Saved"
            };
            let info = format!(
                "{} | {}:{} | {state}",
                document.format.name(),
                row + 1,
                column + 1
            );
            let message = editing
                .message
                .as_deref()
                .or(editing.recovery_notice.as_deref())
                .or(editing
                    .recovery
                    .as_ref()
                    .and_then(|client| client.notice.as_deref()))
                .or(editing.highlighting.notice.as_deref())
                .unwrap_or("");
            frame.render_widget(
                Paragraph::new(vec![
                    Line::raw(info),
                    Line::styled(message, Style::default().fg(Color::Red)),
                ]),
                status,
            );
        } else {
            let message = editing.message.clone().unwrap_or_else(|| {
                format!(
                    "Loading… {} bytes decoded; Esc cancels",
                    editing.progress.load(Ordering::Relaxed)
                )
            });
            frame.render_widget(Paragraph::new(message), inner);
        }
        editing.search.draw(frame, search_area);
        if let Some(prompt) = editing.prompt {
            let text = match prompt {
                Prompt::CloseFailed => "Save failed: r retry | d close without saving | Esc cancel",
                Prompt::Reload => "Reload and discard unsaved changes? r reload | Esc cancel",
            };
            frame.render_widget(
                Paragraph::new(text).style(Style::default().fg(Color::Yellow)),
                status,
            );
        } else if editing.closing.is_none()
            && !editing.search.is_open()
            && editing.loading.is_none()
            && let Some(position) = cursor_position
        {
            frame.set_cursor_position(position);
        }
    }
}

fn display_width(grapheme: &str, column: usize) -> usize {
    if grapheme == "\t" {
        4 - column % 4
    } else if grapheme.chars().any(char::is_control) {
        1
    } else {
        grapheme.width()
    }
}

fn control_character(ch: char) -> char {
    // Windows resolves control keys through the active keyboard layout.
    #[cfg(windows)]
    let ch = match ch {
        'ф' | 'Ф' => 'a',
        'с' | 'С' => 'c',
        'ч' | 'Ч' => 'x',
        'м' | 'М' => 'v',
        'я' | 'Я' => 'z',
        'н' | 'Н' => 'y',
        'ы' | 'Ы' => 's',
        'а' | 'А' => 'f',
        'р' | 'Р' => 'h',
        'к' | 'К' => 'r',
        'й' | 'Й' => 'q',
        _ => ch,
    };
    ch.to_ascii_lowercase()
}

fn job_error<T>(result: Result<io::Result<T>, tokio::task::JoinError>) -> String {
    match result {
        Ok(Err(error)) => error.to_string(),
        Err(error) => format!("Editor task failed: {error}"),
        Ok(Ok(_)) => "Unexpected editor result".into(),
    }
}
