mod file_diff;
mod file_refresh;
mod folder_icons;
mod icons;
mod input;
mod reader;
mod svg_color;
mod syntax_picker;
mod theme;
mod theme_picker;
mod theme_store;
mod tree;
mod ui;
mod vsix;
use std::{collections::HashSet, io, path::PathBuf, time::Duration};

use crossterm::event::{EventStream, KeyCode, KeyEvent, KeyModifiers};
use futures_util::StreamExt;
use ratatui::{DefaultTerminal, layout::Rect, widgets::ListState};
use tokio::{
    select,
    time::{MissedTickBehavior, interval},
};

use crate::create_structure;
use crate::files::{create_directory, create_file, delete_entry};
use crate::git::{GitScan, GitSnapshot};
use input::TextInput;
use theme::IconTheme;
use theme_store::{ThemeId, ThemeStartup, ThemeStore};
use tree::TreeEntry;

#[derive(Debug)]
pub(crate) struct App {
    base_dir: PathBuf,
    expanded: HashSet<PathBuf>,
    visible: Vec<TreeEntry>,
    list_state: ListState,
    mode: Mode,
    exit: bool,
    error: Option<String>,
    refresh_error: Option<String>,
    theme_store: ThemeStore,
    icon_theme: IconTheme,
    selected_theme: Option<ThemeId>,
    syntax_catalog: Option<syntax_picker::Catalog>,
    git_scan: Option<GitScan>,
    git_snapshot: Option<GitSnapshot>,
    git_error: Option<String>,
    git_refresh_pending: bool,
    diff_jobs: file_diff::DiffJobs,
    diff_probes: file_diff::ProbeJobs,
    file_refresh: file_refresh::FileRefresh,
    reader_session: u64,
}

#[derive(Debug)]
enum Mode {
    Navigation,
    Create {
        kind: CreateKind,
        input: TextInput,
        directory: PathBuf,
    },
    ConfirmDelete {
        path: PathBuf,
        is_dir: bool,
        index: usize,
        confirm: bool,
    },
    Read(Box<reader::Reader>),
    ThemePicker(theme_picker::ThemePicker),
}

#[derive(Debug, Clone, Copy)]
enum CreateKind {
    File,
    Directory,
    Structure,
}

impl App {
    const TREE_REFRESH_INTERVAL: Duration = Duration::from_secs(1);
    const BACKGROUND_POLL_INTERVAL: Duration = Duration::from_millis(50);

    pub(crate) fn new(base_dir: PathBuf) -> anyhow::Result<Self> {
        Ok(Self::with_themes(base_dir, ThemeStore::open()?)?)
    }

    fn with_themes(base_dir: PathBuf, themes: ThemeStartup) -> io::Result<Self> {
        let mut app = Self {
            expanded: HashSet::from([base_dir.clone()]),
            base_dir,
            visible: Vec::new(),
            list_state: ListState::default(),
            mode: Mode::Navigation,
            exit: false,
            error: themes.warning,
            refresh_error: None,
            theme_store: themes.store,
            icon_theme: themes.theme,
            selected_theme: themes.selected,
            syntax_catalog: None,
            git_scan: None,
            git_snapshot: None,
            git_error: None,
            git_refresh_pending: false,
            diff_jobs: file_diff::DiffJobs::default(),
            diff_probes: file_diff::ProbeJobs::default(),
            file_refresh: file_refresh::FileRefresh::default(),
            reader_session: 0,
        };
        app.rebuild_visible()?;
        Ok(app)
    }

    pub(crate) async fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        let mut tree_interval = interval(Self::TREE_REFRESH_INTERVAL);
        tree_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut bg_interval = interval(Self::BACKGROUND_POLL_INTERVAL);
        bg_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut events = EventStream::new();
        self.request_git_refresh();

        terminal.draw(|frame| self.draw(frame))?;
        while !self.exit {
            select! {
                event = events.next() => {
                    match event {
                        Some(Ok(event)) => {
                            if let Some(key) = event.as_key_press_event() {
                                let (width, height) =
                                    crossterm::terminal::size()?;

                                self.handle_key_event(
                                    key,
                                    Rect::new(0, 0, width, height),
                                );
                            }
                        }
                        Some(Err(error)) => return Err(error),
                        None => self.exit(),
                    }
                }
                _ = bg_interval.tick() => {
                    self.poll_reader();
                    self.poll_themes();
                }
                _ = tree_interval.tick() => {
                    self.request_file_refresh();
                    self.request_reader_probe();
                    if !matches!(self.mode, Mode::Read(_)) {
                        self.refresh_tree();
                        self.request_git_refresh();
                    }
                }
                result = async {
                    match &mut self.git_scan {
                        Some(scan) => (&mut scan.task).await,
                        None => std::future::pending().await,
                    }
                } => {
                    self.git_scan = None;
                    if std::mem::take(&mut self.git_refresh_pending) {
                        // A local action invalidated this scan; keep the last applied snapshot.
                        self.request_git_refresh();
                    } else {
                        match result {
                            Ok(Ok(snapshot)) => {
                                self.git_snapshot = snapshot;
                                self.git_error = None;
                            }
                            Ok(Err(error)) => {
                                self.git_snapshot = None;
                                self.git_error = Some(format!("Git scan failed: {error:#}"));
                            }
                            Err(error) => {
                                self.git_snapshot = None;
                                self.git_error = Some(format!("Git task failed: {error}"));
                            }
                        }
                        self.refresh_tree();
                    }
                }
                completion = self.diff_jobs.next() => {
                    self.apply_reader_diff(completion);
                }
                completion = self.diff_probes.next() => {
                    self.apply_reader_probe(completion);
                }
                completion = self.file_refresh.next() => {
                    self.apply_file_refresh(completion);
                }
            };

            self.sync_reader_diff();
            if !self.exit {
                terminal.draw(|frame| self.draw(frame))?;
            }
        }
        Ok(())
    }

    fn request_git_refresh(&mut self) {
        if self.git_scan.is_none() && !self.exit {
            self.git_scan = Some(GitScan::start(self.base_dir.clone()));
        }
    }

    fn require_git_refresh(&mut self) {
        if self.exit {
            return;
        }
        if self.git_scan.is_some() {
            self.git_refresh_pending = true;
        } else {
            self.request_git_refresh();
        }
    }

    pub(crate) async fn shutdown_background(&mut self) -> Result<(), tokio::task::JoinError> {
        self.git_refresh_pending = false;
        self.diff_jobs.cancel();
        self.diff_probes.cancel();
        self.file_refresh.cancel();
        let git_result = if let Some(mut scan) = self.git_scan.take() {
            scan.cancel();
            // Cancellation deliberately discards the scan result, but task panics are reported.
            (&mut scan.task).await.map(|_| ())
        } else {
            Ok(())
        };
        let diff_result = self.diff_jobs.shutdown().await;
        let probe_result = self.diff_probes.shutdown().await;
        let file_result = self.file_refresh.shutdown().await;
        git_result
            .and(diff_result)
            .and(probe_result)
            .and(file_result)
    }

    fn handle_key_event(&mut self, key_event: KeyEvent, screen: Rect) {
        if matches!(key_event.code, KeyCode::Char('c' | 'C'))
            && key_event.modifiers.contains(KeyModifiers::CONTROL)
            && !key_event.modifiers.contains(KeyModifiers::ALT)
        {
            self.exit();
            return;
        }
        let text_input = (matches!(self.mode, Mode::Create { .. })
            || matches!(&self.mode, Mode::Read(reader) if reader.prompt.is_some()))
            && matches!(key_event.code, KeyCode::Char(ch) if !ch.is_control())
            && (!key_event
                .modifiers
                .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
                || key_event
                    .modifiers
                    .contains(KeyModifiers::CONTROL | KeyModifiers::ALT));
        if key_event
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
            && !text_input
        {
            return;
        }
        if matches!(self.mode, Mode::ConfirmDelete { .. }) && self.delete_dialog(screen).is_none() {
            if let Mode::ConfirmDelete { confirm, .. } = &mut self.mode {
                *confirm = false;
            }
            if !matches!(key_event.code, KeyCode::Esc) {
                return;
            }
        }
        let acknowledges_error = match &self.mode {
            Mode::Navigation => matches!(
                key_event.code,
                KeyCode::Char('q' | 'Q' | 'f' | 'd' | 's' | 't')
                    | KeyCode::Backspace
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Up
                    | KeyCode::Down
                    | KeyCode::Enter
            ),
            Mode::Create { .. } => matches!(
                key_event.code,
                KeyCode::Char(_)
                    | KeyCode::Backspace
                    | KeyCode::Left
                    | KeyCode::Right
                    | KeyCode::Enter
                    | KeyCode::Esc
            ),
            Mode::ConfirmDelete { .. } => matches!(
                key_event.code,
                KeyCode::Left | KeyCode::Right | KeyCode::Enter | KeyCode::Esc
            ),
            Mode::Read(_) => {
                matches!(key_event.code, KeyCode::Up | KeyCode::Down | KeyCode::Esc)
            }
            Mode::ThemePicker(_) => false,
        };
        if acknowledges_error {
            self.error = None;
        }
        match &self.mode {
            Mode::Navigation => self.handle_navigation_key(key_event),
            Mode::Create { .. } => self.handle_create_key(key_event),
            Mode::ConfirmDelete { .. } => self.handle_delete_key(key_event, screen),
            Mode::Read(_) => self.handle_read_key(key_event),
            Mode::ThemePicker(_) => self.handle_theme_key(key_event),
        }
    }

    fn handle_navigation_key(&mut self, key_event: KeyEvent) {
        match key_event.code {
            KeyCode::Char('q') | KeyCode::Char('Q') => self.exit(),
            KeyCode::Backspace => self.begin_deletion(),
            KeyCode::Char('f') => self.begin_creation(CreateKind::File),
            KeyCode::Char('d') => self.begin_creation(CreateKind::Directory),
            KeyCode::Char('s') => self.begin_creation(CreateKind::Structure),
            KeyCode::Char('t') => self.begin_theme_selection(),
            KeyCode::Left => {
                if let Some((path, is_dir)) =
                    self.selected_entry().map(|e| (e.path.clone(), e.is_dir))
                {
                    if is_dir && self.expanded.remove(&path) {
                        if let Err(error) = self.rebuild_visible() {
                            self.expanded.insert(path);
                            self.error = Some(error.to_string());
                        }
                    } else if let Some(parent) = path.parent()
                        && let Some(parent_idx) = self.visible.iter().position(|e| e.path == parent)
                    {
                        self.list_state.select(Some(parent_idx));
                    }
                }
            }
            KeyCode::Right => {
                if let Some((path, true)) =
                    self.selected_entry().map(|e| (e.path.clone(), e.is_dir))
                {
                    if self.expanded.insert(path.clone()) {
                        if let Err(error) = self.rebuild_visible() {
                            self.expanded.remove(&path);
                            self.error = Some(error.to_string());
                        }
                    } else if let Some(index) = self.list_state.selected()
                        && self
                            .visible
                            .get(index + 1)
                            .is_some_and(|entry| entry.path.parent() == Some(path.as_path()))
                    {
                        self.list_state.select(Some(index + 1));
                    }
                }
            }
            KeyCode::Down => {
                if !self.visible.is_empty() {
                    let next = self
                        .list_state
                        .selected()
                        .map_or(0, |index| index.saturating_add(1))
                        .min(self.visible.len() - 1);
                    self.list_state.select(Some(next));
                }
            }
            KeyCode::Up => {
                self.list_state.select_previous();
            }
            KeyCode::Enter => self.open_reader(),
            _ => {}
        }
    }

    fn begin_creation(&mut self, kind: CreateKind) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        if entry.origin.is_virtual() && entry.is_dir {
            self.error = Some("Restore this directory before creating entries inside it".into());
            return;
        }
        let directory = if entry.is_dir {
            Some(entry.path.clone())
        } else {
            entry.path.parent().map(std::path::Path::to_path_buf)
        };
        if let Some(directory) = directory {
            if self
                .visible
                .iter()
                .any(|entry| entry.origin.is_virtual() && entry.path == directory)
            {
                self.error =
                    Some("Restore the parent directory before creating entries inside it".into());
                return;
            }
            self.error = None;
            self.mode = Mode::Create {
                kind,
                input: TextInput::default(),
                directory,
            };
        }
    }

    fn begin_deletion(&mut self) {
        let Some(entry) = self.selected_entry() else {
            return;
        };
        if entry.origin.is_virtual() {
            self.error = Some("This entry is already absent from disk".into());
            return;
        }
        if entry.path == self.base_dir {
            self.error = Some("Cannot delete the tree root".into());
            return;
        }
        self.mode = Mode::ConfirmDelete {
            path: entry.path.clone(),
            is_dir: entry.is_dir,
            index: self.list_state.selected().unwrap_or(0),
            confirm: false,
        };
        self.error = None;
    }

    fn handle_create_key(&mut self, key_event: KeyEvent) {
        match key_event.code {
            KeyCode::Enter => self.submit_creation(),
            KeyCode::Esc => {
                self.mode = Mode::Navigation;
                self.error = None;
            }
            _ => {
                let Mode::Create { input, .. } = &mut self.mode else {
                    return;
                };
                match key_event.code {
                    KeyCode::Char(ch) if !ch.is_control() => input.insert(ch),
                    KeyCode::Backspace => input.backspace(),
                    KeyCode::Left => input.move_left(),
                    KeyCode::Right => input.move_right(),
                    _ => {}
                }
            }
        }
    }

    fn handle_delete_key(&mut self, key_event: KeyEvent, _screen: Rect) {
        match key_event.code {
            KeyCode::Esc => self.mode = Mode::Navigation,
            KeyCode::Left | KeyCode::Right => {
                if let Mode::ConfirmDelete { confirm, .. } = &mut self.mode {
                    *confirm = key_event.code == KeyCode::Right;
                }
            }
            KeyCode::Enter => {
                if matches!(self.mode, Mode::ConfirmDelete { confirm: true, .. }) {
                    self.confirm_deletion();
                } else {
                    self.mode = Mode::Navigation;
                }
            }
            _ => {}
        }
    }

    fn submit_creation(&mut self) {
        let Mode::Create {
            kind,
            input,
            directory,
        } = &self.mode
        else {
            return;
        };
        let kind = *kind;
        let directory = directory.clone();
        let name = input.text();
        let result = match kind {
            CreateKind::File => create_file(&directory, name),
            CreateKind::Directory => create_directory(&directory, name),
            CreateKind::Structure => {
                if name.trim().is_empty() {
                    Err(anyhow::anyhow!("Structure pattern must not be empty"))
                } else {
                    create_structure(&directory, name, false).map(|()| directory.clone())
                }
            }
        };
        if result.is_ok() || matches!(kind, CreateKind::Structure) {
            self.require_git_refresh();
        }
        match result {
            Ok(path) => {
                self.mode = Mode::Navigation;
                self.error = None;
                self.expanded.insert(directory);
                match self.rebuild_visible() {
                    Ok(()) => {
                        let index = self.visible.iter().position(|entry| entry.path == path);
                        if let Some(index) = index {
                            self.list_state.select(Some(index));
                        }
                    }
                    Err(error) => {
                        self.error =
                            Some(format!("Entry created, but tree refresh failed: {error}"));
                    }
                }
            }
            Err(error) => {
                let message = format!("{error:#}");
                if matches!(kind, CreateKind::Structure) {
                    // A filesystem error may leave part of the structure created.
                    if let Err(refresh_error) = self.rebuild_visible() {
                        self.error =
                            Some(format!("{message}; tree refresh failed: {refresh_error}"));
                    } else {
                        self.error = Some(message);
                    }
                } else {
                    self.error = Some(message);
                }
            }
        }
    }

    fn confirm_deletion(&mut self) {
        let Mode::ConfirmDelete { path, index, .. } = &self.mode else {
            return;
        };
        let path = path.clone();
        let index = *index;
        let result = delete_entry(&self.base_dir, &path);
        self.require_git_refresh();
        let deleted = result.is_ok();
        self.error = result.err().map(|error| format!("{error:#}"));
        if deleted {
            self.expanded.retain(|entry| !entry.starts_with(&path));
        }
        self.mode = Mode::Navigation;
        match self.rebuild_visible() {
            Ok(()) if deleted => {
                self.list_state
                    .select(Some(index.min(self.visible.len() - 1)));
            }
            Ok(()) => {}
            Err(error) => {
                let refresh_error = format!("Tree refresh failed: {error}");
                self.error = Some(match self.error.take() {
                    Some(message) => format!("{message}; {refresh_error}"),
                    None => refresh_error,
                });
            }
        }
    }

    fn exit(&mut self) {
        self.file_refresh.cancel();
        self.diff_jobs.cancel();
        self.diff_probes.cancel();
        self.git_refresh_pending = false;
        if let Some(scan) = &self.git_scan {
            scan.cancel();
        }
        self.theme_store.cancel();
        if let Some(catalog) = &self.syntax_catalog {
            catalog.cancel();
        }
        if let Mode::Read(reader) = &mut self.mode {
            reader.viewer.cancel();
        }
        self.exit = true;
    }
}
