mod cache;
mod connection;
mod import;
mod watch;
mod worker;

use super::{App, Mode};
use cache::{Cache, Kind, Record, Validity, WatchId};
use std::{
    collections::HashSet,
    fs::Metadata,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::task::{JoinError, JoinHandle};

const TTL: Duration = Duration::from_secs(30);
const SELECT_DELAY: Duration = Duration::from_millis(300);
const EVENT_DELAY: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Hint {
    File(FileHint),
    Directory,
    Excluded,
    Virtual,
}
impl Hint {
    pub(super) fn from_metadata(metadata: &Metadata) -> Self {
        match cache::kind(metadata) {
            Kind::File(version) => Self::File(FileHint {
                version,
                observed: Instant::now(),
            }),
            Kind::Directory => Self::Directory,
            Kind::Excluded => Self::Excluded,
        }
    }
}
#[derive(Debug, Clone, Copy)]
pub(super) struct FileHint {
    version: crate::file_metadata::FileVersion,
    observed: Instant,
}
impl PartialEq for FileHint {
    fn eq(&self, other: &Self) -> bool {
        self.version == other.version
    }
}
impl Eq for FileHint {}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Selection {
    path: PathBuf,
    hint: Hint,
}

#[derive(Debug)]
pub(super) struct RenameSize {
    record: Record,
    dirty: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Task {
    Scan,
    Changes,
}

#[derive(Debug)]
enum Work {
    Scan(worker::Scan),
    Changes(Vec<worker::Change>),
}

#[derive(Debug)]
struct Job {
    selection: u64,
    root: PathBuf,
    cancelled: Arc<AtomicBool>,
    progress: Arc<worker::Progress>,
    task: JoinHandle<io::Result<Work>>,
    watch: Option<WatchId>,
    invalidated: bool,
    kind: Task,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}
#[derive(Debug)]
struct ConnectionJob {
    root: PathBuf,
    id: WatchId,
    cancelled: Arc<AtomicBool>,
    task: JoinHandle<io::Result<connection::Connection>>,
}
impl Drop for ConnectionJob {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}
pub(super) struct Completion(Completed);
enum Completed {
    Count {
        job: Job,
        result: Result<io::Result<Work>, JoinError>,
    },
    Connection {
        job: ConnectionJob,
        result: Result<io::Result<connection::Connection>, JoinError>,
    },
}

#[derive(Debug, Default)]
pub(super) struct Sizes {
    base: PathBuf,
    selected: Option<Selection>,
    selected_at: Option<Instant>,
    generation: u64,
    cache: Cache,
    active: Option<Job>,
    connecting: Option<ConnectionJob>,
    importing: Option<import::Import>,
    watcher: Option<watch::Guard>,
    watch_generation: u64,
    retiring: Vec<JoinHandle<()>>,
    due: Option<Instant>,
    full: bool,
    paused: bool,
    stopping: bool,
    error: Option<String>,
    warning: Option<String>,
    pending: HashSet<PathBuf>,
    uncertain: bool,
    reconcile: bool,
    rejected_parent: Option<(PathBuf, Instant)>,
    failed_watch: Option<(PathBuf, Instant)>,
}

fn related(left: &Path, right: &Path) -> bool {
    left.starts_with(right) || right.starts_with(left)
}

impl Sizes {
    fn invalidate(&mut self, path: &Path) {
        if let Some(history) = self.cache.invalidate(path) {
            self.retiring
                .push(tokio::task::spawn_blocking(move || drop(history)));
        }
    }
    fn retire(&mut self, watcher: watch::Guard) {
        self.retiring
            .push(tokio::task::spawn_blocking(move || drop(watcher)));
    }
    fn detach(&mut self) {
        if let Some(watcher) = self.watcher.take() {
            self.cancel_scope_import(watcher.id);
            self.retire(watcher);
        }
    }
    fn observed(&self, path: &Path) -> Option<WatchId> {
        self.watcher
            .as_ref()
            .filter(|watcher| path.starts_with(&watcher.root))
            .map(|watcher| watcher.id)
    }
    fn verified(&self, path: &Path, record: &Record) -> bool {
        if self.cache.invalidated(path, record)
            || !record.published()
            || self
                .importing
                .as_ref()
                .is_some_and(|import| path.starts_with(&import.root))
        {
            return false;
        }
        match record.validity {
            Validity::Metadata => {
                matches!(record.kind, Kind::File(_)) && record.checked.elapsed() < TTL
            }
            Validity::Watched(id) => self.observed(path) == Some(id),
            _ => false,
        }
    }
    fn needs_scan(&self, entry: &Selection) -> bool {
        if matches!(entry.hint, Hint::Virtual | Hint::Excluded) {
            return false;
        }
        self.cache.get(&entry.path).is_none_or(|record| {
            self.cache.invalidated(&entry.path, record)
                || !self.verified(&entry.path, record) && record.checked.elapsed() >= TTL
        })
    }
    fn select(&mut self, selected: Option<Selection>) {
        // Drain events before changing the foreground path; inactive cached folders
        // must retain invalidations even when their pending foreground work is dropped.
        self.poll_watcher(None);
        let same = self
            .selected
            .as_ref()
            .map(|entry| (&entry.path, std::mem::discriminant(&entry.hint)))
            == selected
                .as_ref()
                .map(|entry| (&entry.path, std::mem::discriminant(&entry.hint)));
        self.update_file_hint(selected.as_ref());
        if same {
            self.selected = selected;
            return;
        }
        if let Some(job) = &self.active {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        self.cancel_count_import();
        if let Some(job) = &self.connecting
            && selected
                .as_ref()
                .is_some_and(|entry| !entry.path.starts_with(&job.root))
        {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        if selected.as_ref().is_some_and(|entry| {
            self.watcher
                .as_ref()
                .is_some_and(|watcher| !entry.path.starts_with(&watcher.root))
        }) {
            self.detach();
        }
        self.generation = self.generation.wrapping_add(1);
        self.selected_at = selected.as_ref().map(|_| Instant::now());
        self.pending.clear();
        self.uncertain = false;
        self.reconcile = false;
        self.error = None;
        self.paused = false;
        self.full = false;
        self.due = None;
        self.selected = selected;
        if let Some(entry) = &self.selected {
            self.cache.touch(&entry.path);
            if self.needs_scan(entry) {
                let delay = if self
                    .cache
                    .get(&entry.path)
                    .is_some_and(|record| self.cache.invalidated(&entry.path, record))
                {
                    EVENT_DELAY
                } else {
                    SELECT_DELAY
                };
                self.due = Some(Instant::now() + delay);
            }
        }
    }
    fn update_file_hint(&mut self, selected: Option<&Selection>) {
        let Some(Selection {
            path,
            hint: Hint::File(hint),
        }) = selected
        else {
            return;
        };
        if let Some(record) = self.cache.get(path) {
            if hint.observed <= record.checked
                || self.cache.invalidated(path, record)
                || !record.published()
            {
                return;
            }
            if record.kind != Kind::File(hint.version) {
                self.cache.invalidate_parents(path);
                self.cache.lose_index();
            }
        }
        let mut record = Record::new(hint.version.length, Kind::File(hint.version), true);
        record.checked = hint.observed;
        record.validity = self
            .watcher
            .as_ref()
            .filter(|guard| path.starts_with(&guard.root) && hint.observed >= guard.started)
            .map_or(Validity::Metadata, |guard| Validity::Watched(guard.id));
        if self.cache.insert(path.clone(), record) {
            self.cache.lose_index();
        }
    }
    pub(super) fn request_full(&mut self) {
        if self
            .selected
            .as_ref()
            .is_none_or(|entry| matches!(entry.hint, Hint::Virtual | Hint::Excluded))
        {
            return;
        }
        if let Some(job) = &self.active {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        self.full = true;
        self.cancel_import();
        if let Some(job) = &self.connecting {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        self.paused = false;
        self.error = None;
        self.due = Some(Instant::now());
    }
    pub(super) fn cancel_count(&mut self) {
        self.cancel_import();
        if let Some(job) = &self.active {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        self.due = None;
        self.full = false;
        self.paused = true;
        self.error = Some("Cancelled".into());
    }
    pub(super) fn cancel(&mut self) {
        self.stopping = true;
        self.select(None);
        if let Some(job) = &self.active {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        self.cancel_import();
        if let Some(job) = &self.connecting {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        self.detach();
    }
    pub(super) fn notify_changed(&mut self, path: &Path) {
        self.invalidate(path);
        if let Some(import) = &self.importing
            && related(&import.root, path)
        {
            import.proof.invalidate();
        }
        if let Some(job) = &mut self.active
            && related(&job.root, path)
        {
            job.invalidated = true;
        }
        if self
            .selected
            .as_ref()
            .is_some_and(|entry| related(&entry.path, path))
        {
            self.uncertain = true;
            self.reconcile = false;
            self.schedule(EVENT_DELAY);
        }
    }
    pub(super) fn prepare_rename(&mut self, path: &Path) -> Option<RenameSize> {
        self.poll_watcher(None);
        let snapshot = self.cache.get(path).map(|record| RenameSize {
            record: record.clone(),
            dirty: self.cache.invalidated(path, record)
                || !record.published()
                || self
                    .importing
                    .as_ref()
                    .is_some_and(|import| related(&import.root, path)),
        });
        if self
            .importing
            .as_ref()
            .is_some_and(|import| related(&import.root, path))
        {
            self.cancel_import();
        }
        if let Some(job) = &self.active
            && related(&job.root, path)
        {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        if let Some(job) = &self.connecting
            && related(&job.root, path)
        {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        if self
            .watcher
            .as_ref()
            .is_some_and(|guard| guard.root.starts_with(path))
        {
            self.detach();
        }
        snapshot
    }
    pub(super) fn notify_renamed(&mut self, old: &Path, new: &Path, snapshot: Option<RenameSize>) {
        self.poll_watcher(None);
        let snapshot = snapshot.map(|mut snapshot| {
            snapshot.dirty |= snapshot.record.invalidated()
                || self
                    .cache
                    .get(old)
                    .is_some_and(|record| self.cache.invalidated(old, record));
            snapshot
        });
        self.notify_changed(old);
        self.notify_changed(new);
        self.cache.remove(old);
        self.cache.remove(new);
        if let Some(mut snapshot) = snapshot {
            snapshot.record.validity = if snapshot.dirty {
                Validity::Invalidated
            } else {
                Validity::Unobserved
            };
            snapshot.record.indexed = false;
            snapshot.record.proof = None;
            if self.cache.insert(new.to_owned(), snapshot.record) {
                self.cache.lose_index();
            }
        }
    }
    fn schedule(&mut self, delay: Duration) {
        let due = Instant::now() + delay;
        self.due = Some(self.due.map_or(due, |previous| previous.min(due)));
    }
    pub(super) async fn next(&mut self) -> Completion {
        tokio::select! {
            result = async { match &mut self.active { Some(job) => (&mut job.task).await, None => std::future::pending().await } } => {
                let job = self.active.take().expect("count job completed");
                Completion(Completed::Count { job, result })
            }
            result = async { match &mut self.connecting { Some(job) => (&mut job.task).await, None => std::future::pending().await } } => {
                let job = self.connecting.take().expect("connection job completed");
                Completion(Completed::Connection { job, result })
            }
        }
    }
    fn launch(
        &mut self,
        root: PathBuf,
        kind: Task,
        watch: Option<WatchId>,
        work: impl FnOnce(&AtomicBool, &worker::Progress) -> io::Result<Work> + Send + 'static,
    ) {
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let progress = worker::progress();
        let output = Arc::clone(&progress);
        let task = tokio::task::spawn_blocking(move || work(&flag, &output));
        self.active = Some(Job {
            selection: self.generation,
            root,
            cancelled,
            progress,
            task,
            watch,
            invalidated: false,
            kind,
        });
    }
    fn start_scan(&mut self, full: bool) {
        let Some(selected) = &self.selected else {
            return;
        };
        let root = selected.path.clone();
        let input = root.clone();
        let watch = self.observed(&root);
        self.launch(root, Task::Scan, watch, move |flag, progress| {
            worker::scan(&input, full, flag, progress).map(Work::Scan)
        });
    }
    fn start_changes(&mut self) {
        let Some(selected) = &self.selected else {
            return;
        };
        let root = selected.path.clone();
        let paths = self
            .pending
            .iter()
            .filter(|path| {
                !path
                    .ancestors()
                    .skip(1)
                    .any(|parent| self.pending.contains(parent))
            })
            .map(|path| (path.clone(), self.cache.get(path).map(|record| record.kind)))
            .collect();
        let watch = self.observed(&root);
        self.launch(root, Task::Changes, watch, move |flag, progress| {
            worker::inspect(paths, flag, progress).map(Work::Changes)
        });
    }
    fn parent_scope(&self, selected: &Selection) -> PathBuf {
        if selected.path == self.base {
            return self.base.clone();
        }
        selected
            .path
            .parent()
            .filter(|parent| parent.starts_with(&self.base))
            .unwrap_or(&self.base)
            .to_owned()
    }
    fn start_connection(&mut self) {
        let Some(selected) = &self.selected else {
            return;
        };
        if matches!(selected.hint, Hint::Virtual | Hint::Excluded) {
            return;
        }
        let parent = self.parent_scope(selected);
        if self
            .failed_watch
            .as_ref()
            .is_some_and(|(path, checked)| path == &parent && checked.elapsed() < TTL)
        {
            return;
        }
        let eligible = |path: &Path| {
            self.cache.get(path).is_some_and(|record| {
                record.kind == Kind::Directory
                    && record.bounded
                    && !self.cache.invalidated(path, record)
                    && record.published()
                    && record.checked.elapsed() < TTL
            })
        };
        let parent_ready = eligible(&parent);
        let fallback_ready = selected.hint == Hint::Directory && eligible(&selected.path);
        let parent_rejected = self
            .rejected_parent
            .as_ref()
            .is_some_and(|(path, checked)| path == &parent && checked.elapsed() < TTL);
        if parent == selected.path && !parent_ready {
            return;
        }
        if parent_rejected && !parent_ready && !fallback_ready {
            return;
        }
        self.watch_generation = self.watch_generation.wrapping_add(1).max(1);
        let id = WatchId::new(self.watch_generation).expect("nonzero watch generation");
        let request = connection::Request {
            parent: parent.clone(),
            selected: selected.path.clone(),
            parent_ready,
            parent_rejected,
            fallback_ready,
            id,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let task = tokio::task::spawn_blocking(move || {
            connection::prepare(request, &flag, &worker::Progress::default())
        });
        self.connecting = Some(ConnectionJob {
            root: parent,
            id,
            cancelled,
            task,
        });
    }
    fn poll_watcher(&mut self, mut completed: Option<&mut Job>) {
        let Some(watcher) = &self.watcher else {
            return;
        };
        let root = watcher.root.clone();
        let batch = watcher.poll();
        if !batch.changed {
            return;
        }
        if let Some(job) = &mut self.active {
            job.invalidated |= batch.affects(&job.root);
        }
        if let Some(import) = &self.importing
            && batch.affects(&import.root)
        {
            import.proof.invalidate();
        }
        if let Some(job) = &mut completed {
            job.invalidated |= batch.affects(&job.root);
        }
        let affects_selected = self
            .selected
            .as_ref()
            .is_some_and(|entry| batch.affects(&entry.path));
        if affects_selected && self.pending.is_empty() && !self.uncertain {
            self.reconcile = self.selected.as_ref().is_some_and(|entry| {
                self.cache.get(&entry.path).is_some_and(|record| {
                    record.complete
                        && self.cache.has_index(record)
                        && self.verified(&entry.path, record)
                })
            });
        }
        if batch.uncertain || batch.root_changed {
            self.invalidate(&root);
            self.uncertain |= affects_selected;
        } else {
            for path in &batch.paths {
                self.invalidate(path);
            }
        }
        if let Some(selected) = &self.selected {
            for path in &batch.paths {
                if path == &selected.path || selected.path.starts_with(path) {
                    self.uncertain = true;
                } else if path.starts_with(&selected.path) {
                    if self.pending.len() < 4096 {
                        self.pending.insert(path.clone());
                    } else {
                        self.uncertain = true;
                    }
                }
            }
        }
        let detach = batch.root_changed || batch.error.is_some();
        if let Some(error) = batch.error {
            self.warning = Some(format!("Watching: {error}"));
            self.failed_watch = Some((root.clone(), Instant::now()));
        }
        if detach {
            self.invalidate(&root);
            self.reconcile = false;
            self.detach();
        }
        if affects_selected {
            self.schedule(EVENT_DELAY);
        }
    }
    fn poll(&mut self) {
        self.retiring.retain(|task| !task.is_finished());
        self.poll_watcher(None);
        if self.stopping || self.paused || self.active.is_some() || self.importing.is_some() {
            return;
        }
        let Some(selected) = self.selected.clone() else {
            return;
        };
        if self.due.is_none() && self.needs_scan(&selected) {
            self.schedule(SELECT_DELAY);
        }
        if self.due.is_some_and(|due| Instant::now() >= due) {
            if !self.full && self.connecting.is_some() {
                return;
            }
            self.due = None;
            let full = std::mem::take(&mut self.full);
            if !full && self.reconcile && !self.uncertain && !self.pending.is_empty() {
                self.start_changes();
            } else {
                self.pending.clear();
                self.uncertain = false;
                self.reconcile = false;
                self.start_scan(full);
            }
            return;
        }
        if self.watcher.is_none()
            && self.connecting.is_none()
            && self
                .selected_at
                .is_some_and(|at| at.elapsed() >= SELECT_DELAY)
        {
            self.start_connection();
        }
    }
    fn apply_connection(&mut self, job: &ConnectionJob, connection: connection::Connection) {
        if let Some(parent) = connection.rejected {
            self.rejected_parent = Some((parent, Instant::now()));
        }
        let current = !self.stopping
            && job.id.get() == self.watch_generation
            && !job.cancelled.load(Ordering::Relaxed);
        if let Some(watcher) = connection.watcher {
            if !current
                || self
                    .selected
                    .as_ref()
                    .is_some_and(|entry| !entry.path.starts_with(&watcher.root))
            {
                self.retire(watcher);
                return;
            }
            let root = watcher.root.clone();
            let id = watcher.id;
            self.detach();
            self.watcher = Some(watcher);
            self.failed_watch = None;
            self.warning = connection.warning;
            if self
                .rejected_parent
                .as_ref()
                .is_some_and(|(path, _)| path == &root)
            {
                self.rejected_parent = None;
            }
            if let Some(baseline) = connection.baseline {
                self.begin_scan_import(
                    root.clone(),
                    baseline,
                    Some(id),
                    false,
                    import::Owner::Scope(id),
                );
            }
            self.poll_watcher(None);
            if !self.paused
                && !self.full
                && self
                    .selected
                    .as_ref()
                    .is_some_and(|entry| !self.needs_scan(entry))
            {
                self.due = None;
                self.error = None;
            }
        } else if current {
            self.failed_watch = Some((job.root.clone(), Instant::now()));
            self.warning = connection.warning;
        }
    }
    pub(super) fn apply(&mut self, completion: Completion) {
        let (mut job, result) = match completion.0 {
            Completed::Connection { job, result } => {
                match result {
                    Ok(Ok(connection)) => self.apply_connection(&job, connection),
                    error if !job.cancelled.load(Ordering::Relaxed) && !self.stopping => {
                        self.failed_watch = Some((job.root.clone(), Instant::now()));
                        self.warning = Some(match error {
                            Err(error) => error.to_string(),
                            Ok(Err(error)) => error.to_string(),
                            _ => unreachable!(),
                        });
                    }
                    _ => {}
                }
                return;
            }
            Completed::Count { job, result } => (job, result),
        };
        self.poll_watcher(Some(&mut job));
        let current = !self.stopping
            && self.generation == job.selection
            && !job.cancelled.load(Ordering::Relaxed)
            && self
                .selected
                .as_ref()
                .is_some_and(|entry| entry.path == job.root);
        if !current {
            self.retiring
                .push(tokio::task::spawn_blocking(move || drop(result)));
            return;
        }
        let watch = job.watch.filter(|id| self.observed(&job.root) == Some(*id));
        let owner = import::Owner::Count(job.selection);
        match result {
            Ok(Ok(Work::Scan(scan))) => {
                self.begin_scan_import(job.root.clone(), scan, watch, job.invalidated, owner);
                self.pending.clear();
                self.uncertain = false;
                self.reconcile = false;
            }
            Ok(Ok(Work::Changes(changes))) => {
                self.begin_changes_import(job.root.clone(), changes, watch, job.invalidated, owner);
            }
            error => {
                self.invalidate(&job.root);
                self.error = Some(match error {
                    Err(error) => error.to_string(),
                    Ok(Err(error)) => error.to_string(),
                    _ => unreachable!(),
                });
                if job.kind == Task::Changes {
                    self.pending.clear();
                    self.uncertain = true;
                    self.reconcile = false;
                    self.schedule(EVENT_DELAY);
                } else {
                    self.due = Some(Instant::now() + TTL);
                }
            }
        }
    }
    pub(super) fn display(&self) -> Option<String> {
        let selected = self.selected.as_ref()?;
        if matches!(selected.hint, Hint::Virtual | Hint::Excluded) {
            return Some("—".into());
        }
        if self
            .importing
            .as_ref()
            .is_some_and(|import| selected.path.starts_with(&import.root))
        {
            return Some("Applying…".into());
        }
        if let Some(job) = self.active.as_ref().filter(|job| {
            job.selection == self.generation && !job.cancelled.load(Ordering::Relaxed)
        }) {
            return Some(format!(
                "Counting… {} · {} entries",
                bytes(job.progress.bytes.load(Ordering::Relaxed)),
                job.progress.entries.load(Ordering::Relaxed)
            ));
        }
        if let Some(error) = &self.error {
            return Some(error.clone());
        }
        let Some(record) = self.cache.get(&selected.path) else {
            return Some("Size: pending".into());
        };
        let approximate = !self.verified(&selected.path, record);
        let size = format!(
            "{}{}{}",
            if approximate { "≈" } else { "" },
            if !record.complete { "≥" } else { "" },
            bytes(record.bytes)
        );
        let mut text = if !record.complete {
            format!("{size} · incomplete")
        } else if self.cache.invalidated(&selected.path, record) {
            format!("{size} · changed")
        } else {
            size
        };
        if let Some(warning) = &self.warning {
            text.push_str(" · ");
            text.push_str(warning);
        }
        Some(text)
    }
    pub(super) async fn shutdown(&mut self) -> Result<(), JoinError> {
        self.cancel();
        let mut result = Ok(());
        if let Some(mut job) = self.active.take()
            && let Err(error) = (&mut job.task).await
        {
            result = Err(error);
        }
        if let Some(mut job) = self.connecting.take() {
            match (&mut job.task).await {
                Ok(Ok(connection)) => {
                    if let Some(watcher) = connection.watcher {
                        self.retire(watcher);
                    }
                }
                Err(error) => result = Err(error),
                _ => {}
            }
        }
        let mut retire_result = Ok(());
        for task in self.retiring.drain(..) {
            if let Err(error) = task.await {
                retire_result = Err(error);
            }
        }
        result.and(retire_result)
    }
}
fn bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{size:.1} {}", UNITS[unit])
    }
}
impl App {
    pub(super) fn sync_sizes(&mut self) {
        if self.sizes.base.as_os_str().is_empty() {
            self.sizes.base.clone_from(&self.base_dir);
        }
        let selected = if !self.exit
            && matches!(self.mode, Mode::Navigation)
            && self.selection_after_refresh.is_none()
        {
            self.selected_entry().map(|entry| Selection {
                path: entry.path.clone(),
                hint: entry.size_hint,
            })
        } else {
            None
        };
        self.sizes.select(selected);
        self.sizes.poll();
    }
}
