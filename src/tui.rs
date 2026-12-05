mod editor;
mod file_diff;
mod file_ops;
mod file_refresh;
mod folder_icons;
mod icons;
mod input;
pub(crate) mod navigation;
mod preferences;
mod reader;
mod recovery;
mod search;
mod selection;
mod sizes;
mod svg_color;
mod syntax_picker;
mod theme;
mod theme_picker;
mod theme_store;
mod tree;
mod ui;
mod vsix;
use std::{io, path::PathBuf, sync::Arc, time::Duration};

use crossterm::event::{EventStream, KeyCode, KeyEvent, KeyModifiers};
use futures_util::StreamExt;
use ratatui::{DefaultTerminal, layout::Rect};
use tokio::{
    select,
    time::{MissedTickBehavior, interval},
};

use crate::git::{GitScan, GitSnapshot};
use input::TextInput;
use theme::IconTheme;
use theme_store::{ThemeId, ThemeStartup, ThemeStore};
use tree::TreeState;

#[derive(Debug)]
pub(crate) struct App {
    base_dir: PathBuf,
    navigation: navigation::Navigation,
    recovery: recovery::Catalog,
    tree: TreeState,
    file_ops: file_ops::FileOps,
    selection: selection::Selection,
    selection_after_refresh: Option<PathBuf>,
    mode: Mode,
    exit: bool,
    error: Option<String>,
    refresh_error: Option<String>,
    theme_store: ThemeStore,
    icon_theme: Arc<IconTheme>,
    selected_theme: Option<ThemeId>,
    preferences: preferences::Preferences,
    syntax_catalog: Option<syntax_picker::Catalog>,
    git_scan: Option<GitScan>,
    git_snapshot: Option<Arc<GitSnapshot>>,
    git_error: Option<String>,
    git_refresh_pending: bool,
    diff_jobs: file_diff::DiffJobs,
    diff_probes: file_diff::ProbeJobs,
    file_refresh: file_refresh::FileRefresh,
    reader_session: u64,
    sizes: sizes::Sizes,
    search: search::Search,
    editor_autosave: crate::editor::config::Autosave,
    editor_clipboard: String,
    external: Option<editor::External>,
    external_jobs: tokio::task::JoinSet<io::Result<std::process::ExitStatus>>,
}

#[derive(Debug)]
enum Mode {
    Navigation,
    Recovery,
    ChangeRoot {
        input: TextInput,
    },
    Search,
    Rename {
        path: PathBuf,
        input: TextInput,
    },
    Create {
        kind: CreateKind,
        input: TextInput,
        directory: PathBuf,
    },
    ConfirmDelete {
        paths: Vec<PathBuf>,
        confirm: bool,
    },
    Read(Box<reader::Reader>),
    Edit(Box<editor::Editing>),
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
        let icon_theme = Arc::new(themes.theme);
        let tree = TreeState::new(&base_dir, &icon_theme);
        let mut app = Self {
            tree,
            file_ops: file_ops::FileOps::default(),
            selection: selection::Selection::default(),
            selection_after_refresh: None,
            base_dir,
            navigation: navigation::Navigation::default(),
            recovery: recovery::Catalog::default(),
            mode: Mode::Navigation,
            exit: false,
            error: themes.warning,
            refresh_error: None,
            theme_store: themes.store,
            icon_theme,
            selected_theme: themes.selected,
            preferences: preferences::Preferences::default(),
            syntax_catalog: None,
            git_scan: None,
            git_snapshot: None,
            git_error: None,
            git_refresh_pending: false,
            diff_jobs: file_diff::DiffJobs::default(),
            diff_probes: file_diff::ProbeJobs::default(),
            file_refresh: file_refresh::FileRefresh::default(),
            reader_session: 0,
            sizes: sizes::Sizes::default(),
            search: search::Search::default(),
            editor_autosave: crate::editor::config::Autosave::default(),
            editor_clipboard: String::new(),
            external: None,
            external_jobs: tokio::task::JoinSet::new(),
        };
        app.rebuild_visible();
        app.recovery.refresh(app.base_dir.clone());
        Ok(app)
    }

    pub(crate) async fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        let mut tree_interval = interval(Self::TREE_REFRESH_INTERVAL);
        tree_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        let mut bg_interval = interval(Self::BACKGROUND_POLL_INTERVAL);
        bg_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        crossterm::execute!(io::stdout(), crossterm::event::EnableBracketedPaste)?;
        let mut events = EventStream::new();
        self.request_git_refresh();
        self.sync_sizes();

        terminal.draw(|frame| self.draw(frame))?;
        let mut last_size = self.sizes.display();
        let mut last_progress = None;
        let mut last_file_progress = None;
        let mut pending_draw = false;
        let mut last_draw = std::time::Instant::now();
        while !self.exit {
            let mut dirty = false;
            let mut input = false;
            let importing = self.sizes.import_pending();
            select! {
                event = events.next() => {
                    match event {
                        Some(Ok(event)) => {
                            dirty = true;
                            input = true;
                            if let crossterm::event::Event::Paste(text) = &event
                                && let Mode::Edit(editing) = &mut self.mode {
                                editing.paste(text);
                            } else if let crossterm::event::Event::Paste(text) = &event
                                && matches!(self.mode, Mode::ChangeRoot { .. }) {
                                if !self.navigation.busy() && let Mode::ChangeRoot { input } = &mut self.mode {
                                    let value: String = text.chars().filter(|ch| !ch.is_control()).collect();
                                    input.insert_text(&value);
                                }
                            } else if let crossterm::event::Event::Paste(text) = &event
                                && (matches!(self.mode, Mode::Create { .. } | Mode::Rename { .. } | Mode::ChangeRoot { .. } | Mode::Search)
                                    || matches!(&self.mode, Mode::Read(reader) if reader.prompt.is_some())) {
                                for ch in text.chars().filter(|ch| !ch.is_control()) {
                                    self.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE), Rect::default());
                                }
                            }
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
                    dirty |= self.poll_navigation().await;
                    dirty |= self.poll_editor().await;
                    dirty |= self.poll_recovery().await;
                    dirty |= self.poll_external();
                    dirty |= self.poll_reader();
                    dirty |= self.poll_themes();
                    dirty |= self.poll_search().await;
                }
                _ = tree_interval.tick() => {
                    self.request_file_refresh();
                    self.request_reader_probe();
                    if !matches!(self.mode, Mode::Read(_) | Mode::Edit(_)) {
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
                    let previous_error = self.git_error.clone();
                    self.git_scan = None;
                    if std::mem::take(&mut self.git_refresh_pending) {
                        // A local action invalidated this scan; keep the last applied snapshot.
                        self.tree.retire(result);
                        self.request_git_refresh();
                    } else {
                        let previous = self.git_snapshot.take();
                        match result {
                            Ok(Ok(snapshot)) => {
                                self.git_snapshot = snapshot.map(Arc::new);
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
                        self.tree.retire(previous);
                        self.refresh_tree();
                    }
                    dirty |= previous_error != self.git_error;
                }
                completion = self.diff_jobs.next() => {
                    dirty = true;
                    self.apply_reader_diff(completion);
                }
                completion = self.diff_probes.next() => {
                    dirty = true;
                    self.apply_reader_probe(completion);
                }
                completion = self.file_refresh.next() => {
                    dirty = true;
                    self.apply_file_refresh(completion);
                }
                completion = self.tree.next() => {
                    dirty |= self.apply_tree_snapshot(completion);
                }
                completion = self.file_ops.next() => {
                    dirty = true;
                    self.apply_file_operation(completion);
                }
                completion = self.preferences.next() => {
                    dirty = true;
                    self.apply_preference_save(completion);
                }
                completion = self.sizes.next() => {
                    dirty = true;
                    self.sizes.apply(completion);
                }
                _ = tokio::task::yield_now(), if importing => {
                    self.sizes.apply_import_chunk();
                }
            };

            if self.external.is_some() {
                drop(events);
                self.run_external(terminal).await?;
                events = EventStream::new();
                dirty = true;
            }
            self.sync_reader_diff();
            self.sync_sizes();
            let size = self.sizes.display();
            dirty |= size != last_size;
            last_size = size;
            let progress = match &self.mode {
                Mode::Read(reader) if reader.viewer.busy => Some(reader.viewer.progress()),
                _ => None,
            };
            dirty |= progress != last_progress;
            last_progress = progress;
            let file_progress = self.file_ops.progress();
            dirty |= file_progress != last_file_progress;
            last_file_progress = file_progress;
            pending_draw |= dirty;
            if !self.exit
                && pending_draw
                && (input || last_draw.elapsed() >= Duration::from_millis(50))
            {
                terminal.draw(|frame| self.draw(frame))?;
                pending_draw = false;
                last_draw = std::time::Instant::now();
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

    pub(crate) async fn shutdown_background(&mut self) -> anyhow::Result<()> {
        let recovery_result = self.recovery.shutdown().await;
        let navigation_result = self.navigation.shutdown().await;
        let editor_result = self.shutdown_editor().await;
        let paste_result =
            crossterm::execute!(io::stdout(), crossterm::event::DisableBracketedPaste);
        self.git_refresh_pending = false;
        self.cancel_reader_jobs();
        self.sizes.cancel();
        self.tree.cancel();
        self.file_ops.cancel();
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
        let size_result = self.sizes.shutdown().await;
        let tree_result = self.tree.shutdown().await;
        let operation_result = self.file_ops.shutdown().await;
        let preferences_result = self.preferences.shutdown().await;
        let search_result = self.search.shutdown().await;
        git_result
            .and(diff_result)
            .and(probe_result)
            .and(file_result)
            .and(size_result)
            .and(tree_result)
            .and(operation_result)?;
        recovery_result?;
        navigation_result?;
        editor_result?;
        paste_result?;
        search_result?;
        preferences_result
    }

    fn handle_key_event(&mut self, key_event: KeyEvent, screen: Rect) {
        if matches!(self.mode, Mode::Edit(_)) {
            self.handle_editor_key(key_event);
            return;
        }
        if key_event.code == KeyCode::Char('i')
            && key_event.modifiers.is_empty()
            && (matches!(self.mode, Mode::Navigation)
                || matches!(&self.mode, Mode::Read(reader) if reader.prompt.is_none()
                    && reader.comparison.is_none() && reader.syntax_picker.is_none()))
        {
            self.begin_editing();
            return;
        }
        if key_event.code == KeyCode::Esc && self.file_ops.busy() {
            self.file_ops.cancel();
            return;
        }
        if matches!(key_event.code, KeyCode::Char('c' | 'C'))
            && key_event.modifiers.contains(KeyModifiers::CONTROL)
            && !key_event.modifiers.contains(KeyModifiers::ALT)
        {
            self.exit();
            return;
        }
        if matches!(self.mode, Mode::Rename { .. }) && self.file_ops.busy() {
            return;
        }
        // Windows reports Ctrl+F as Ctrl+а with the Russian keyboard layout.
        let find_text = matches!(key_event.code, KeyCode::Char('f' | 'F'))
            || cfg!(windows) && matches!(key_event.code, KeyCode::Char('а' | 'А'));
        if matches!(self.mode, Mode::Navigation)
            && find_text
            && key_event.modifiers == KeyModifiers::CONTROL
        {
            self.begin_search(crate::search::Kind::Content);
            return;
        }
        let text_input = (matches!(
            self.mode,
            Mode::Create { .. } | Mode::Rename { .. } | Mode::ChangeRoot { .. } | Mode::Search
        ) || matches!(&self.mode, Mode::Read(reader) if reader.prompt.is_some()))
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
                    | KeyCode::F(2)
            ),
            Mode::Create { .. } | Mode::Rename { .. } | Mode::ChangeRoot { .. } => matches!(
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
            Mode::Edit(_) | Mode::ThemePicker(_) => false,
            Mode::Recovery | Mode::Search => false,
        };
        if acknowledges_error {
            self.error = None;
        }
        match &self.mode {
            Mode::Navigation => self.handle_navigation_key(key_event),
            Mode::Recovery => self.handle_recovery_key(key_event),
            Mode::ChangeRoot { .. } => self.handle_root_key(key_event),
            Mode::Create { .. } => self.handle_create_key(key_event),
            Mode::Rename { .. } => self.handle_rename_key(key_event),
            Mode::ConfirmDelete { .. } => self.handle_delete_key(key_event, screen),
            Mode::Read(_) => self.handle_read_key(key_event),
            Mode::Edit(_) => self.handle_editor_key(key_event),
            Mode::ThemePicker(_) => self.handle_theme_key(key_event),
            Mode::Search => self.handle_search_key(key_event),
        }
    }

    fn handle_navigation_key(&mut self, key_event: KeyEvent) {
        match key_event.code {
            KeyCode::Char(' ') => self.toggle_mark(),
            KeyCode::Char('A') => self.mark_visible(),
            KeyCode::Char('y') => self.capture_files(crate::files::transfer::KindOfTransfer::Copy),
            KeyCode::Char('x') => self.capture_files(crate::files::transfer::KindOfTransfer::Move),
            KeyCode::Char('p') => self.paste_files(),
            KeyCode::Char('R') => self.open_recovery(),
            KeyCode::Char('g') => self.begin_root_prompt(),
            KeyCode::Char('u') => {
                if let Some(parent) = self.base_dir.parent() {
                    self.open_root(parent.to_owned(), Some(self.base_dir.clone()));
                }
            }
            KeyCode::Char('o') => {
                if let Some(entry) = self.selected_entry()
                    && entry.is_dir
                    && !entry.origin.is_virtual()
                {
                    self.open_root(entry.path.clone(), None);
                }
            }
            KeyCode::Char('h') => {
                self.navigation.filters.hidden = !self.navigation.filters.hidden;
                self.navigation.reveal = None;
                self.rebuild_visible();
            }
            KeyCode::Char('I') => {
                self.navigation.filters.ignored = !self.navigation.filters.ignored;
                self.navigation.reveal = None;
                self.rebuild_visible();
            }
            KeyCode::Char('/') => self.begin_search(crate::search::Kind::Files),
            KeyCode::Char('r') => {
                self.sync_sizes();
                self.sizes.request_full();
            }
            KeyCode::Esc => {
                if self.file_ops.busy() {
                    self.file_ops.cancel();
                } else if !self.selection.marked.is_empty() {
                    self.selection.marked.clear();
                } else if self.selection.clipboard.is_some() {
                    self.selection.clipboard = None;
                } else {
                    self.sizes.cancel_count();
                }
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => self.exit(),
            KeyCode::Backspace => self.begin_deletion(),
            KeyCode::F(2) => self.begin_rename(),
            KeyCode::Char('f') => self.begin_creation(CreateKind::File),
            KeyCode::Char('d') => self.begin_creation(CreateKind::Directory),
            KeyCode::Char('s') => self.begin_creation(CreateKind::Structure),
            KeyCode::Char('t') => self.begin_theme_selection(),
            KeyCode::Left => {
                if let Some((path, is_dir)) =
                    self.selected_entry().map(|e| (e.path.clone(), e.is_dir))
                {
                    if is_dir && Arc::make_mut(&mut self.tree.expanded).remove(&path) {
                        self.rebuild_visible();
                    } else if let Some(parent) = path.parent()
                        && let Some(parent_idx) = self.tree.lookup(parent)
                    {
                        self.tree.list_state.select(Some(parent_idx));
                    }
                }
            }
            KeyCode::Right => {
                if let Some((path, true)) =
                    self.selected_entry().map(|e| (e.path.clone(), e.is_dir))
                {
                    if Arc::make_mut(&mut self.tree.expanded).insert(path.clone()) {
                        self.rebuild_visible();
                    } else if let Some(index) = self.tree.list_state.selected()
                        && self
                            .tree
                            .visible
                            .get(index + 1)
                            .is_some_and(|entry| entry.path.parent() == Some(path.as_path()))
                    {
                        self.tree.list_state.select(Some(index + 1));
                    }
                }
            }
            KeyCode::Down => {
                if !self.tree.visible.is_empty() {
                    let next = self
                        .tree
                        .list_state
                        .selected()
                        .map_or(0, |index| index.saturating_add(1))
                        .min(self.tree.visible.len() - 1);
                    self.tree.list_state.select(Some(next));
                }
            }
            KeyCode::Up => {
                self.tree.list_state.select_previous();
            }
            KeyCode::Enter => self.open_reader(),
            _ => {}
        }
    }

    fn begin_rename(&mut self) {
        if self.file_ops.busy() {
            self.error = Some("A file operation is already running; Esc cancels it".into());
            return;
        }
        let Some(entry) = self.selected_entry() else {
            return;
        };
        if entry.origin.is_virtual() || entry.path == self.base_dir {
            self.error = Some("Cannot rename the tree root or an entry absent from disk".into());
            return;
        }
        let Some(name) = entry.path.file_name().and_then(|name| name.to_str()) else {
            self.error = Some("Cannot edit a name that is not valid UTF-8".into());
            return;
        };
        self.mode = Mode::Rename {
            path: entry.path.clone(),
            input: TextInput::from_text(name.to_owned()),
        };
        self.error = None;
    }

    fn handle_rename_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.mode = Mode::Navigation;
                self.error = None;
            }
            KeyCode::Enter => {
                let Mode::Rename { path, input } = &self.mode else {
                    return;
                };
                if path.file_name().is_some_and(|name| name == input.text()) {
                    self.mode = Mode::Navigation;
                    return;
                }
                let path = path.clone();
                let name = input.text().to_owned();
                let size = self.sizes.prepare_rename(&path);
                self.start_file_operation(file_ops::Operation::Rename {
                    path,
                    name,
                    expanded: Arc::clone(&self.tree.expanded),
                    size,
                });
            }
            _ => {
                let Mode::Rename { input, .. } = &mut self.mode else {
                    return;
                };
                match key.code {
                    KeyCode::Char(ch) if !ch.is_control() => input.insert(ch),
                    KeyCode::Backspace => input.backspace(),
                    KeyCode::Left => input.move_left(),
                    KeyCode::Right => input.move_right(),
                    _ => {}
                }
            }
        }
    }

    fn begin_creation(&mut self, kind: CreateKind) {
        if self.file_ops.busy() {
            self.error = Some("A file operation is already running; Esc cancels it".into());
            return;
        }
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
                .tree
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
        if self.file_ops.busy() {
            self.error = Some("A file operation is already running; Esc cancels it".into());
            return;
        }
        let paths = self.operation_targets();
        if paths.is_empty() {
            self.error = Some("Select existing entries below the tree root".into());
            return;
        }
        self.mode = Mode::ConfirmDelete {
            paths,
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
        let operation = file_ops::Operation::Create {
            directory: directory.clone(),
            name: input.text().to_owned(),
            kind: *kind,
        };
        self.start_file_operation(operation);
    }

    fn confirm_deletion(&mut self) {
        let Mode::ConfirmDelete { paths, .. } = &self.mode else {
            return;
        };
        self.start_file_operation(file_ops::Operation::Delete {
            paths: paths.clone(),
        });
    }

    pub(super) fn cancel_reader_jobs(&mut self) {
        self.file_refresh.cancel();
        self.diff_jobs.cancel();
        self.diff_probes.cancel();
    }

    fn exit(&mut self) {
        self.navigation.cancel();
        self.recovery.cancel();
        if let Mode::Edit(editing) = &mut self.mode {
            editing.request_close(true);
            return;
        }
        self.search.cancel();
        self.tree.cancel();
        self.file_ops.cancel();
        self.sizes.cancel();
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
