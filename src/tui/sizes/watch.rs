use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver, TrySendError},
    },
};

use super::cache::WatchId;
use notify::{
    Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, event::ModifyKind,
};

fn root_metadata(event: &Event, root: &Path) -> bool {
    // ReadDirectoryChangesW reports directory metadata changes as Modify(Any).
    let metadata = matches!(event.kind, EventKind::Modify(ModifyKind::Metadata(_)))
        || (cfg!(windows) && matches!(event.kind, EventKind::Modify(ModifyKind::Any)));
    !event.need_rescan()
        && metadata
        && !event.paths.is_empty()
        && event.paths.iter().all(|path| root.starts_with(path))
}

pub(super) struct Guard {
    pub root: PathBuf,
    pub id: WatchId,
    pub started: std::time::Instant,
    _watcher: RecommendedWatcher,
    events: Receiver<notify::Result<Event>>,
    overflow: Arc<AtomicBool>,
}

impl std::fmt::Debug for Guard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SizeWatcher").finish_non_exhaustive()
    }
}

#[derive(Default)]
pub(super) struct Batch {
    pub paths: HashSet<PathBuf>,
    pub uncertain: bool,
    pub error: Option<String>,
    pub changed: bool,
    pub root_changed: bool,
}

impl Guard {
    pub fn start(root: &Path, id: WatchId) -> notify::Result<Self> {
        if crate::file_metadata::kind(&std::fs::symlink_metadata(root)?)
            != crate::file_metadata::Kind::Directory
        {
            return Err(notify::Error::generic(
                "Only regular directories can be watched",
            ));
        }
        let (tx, events) = mpsc::sync_channel(4096);
        let overflow = Arc::new(AtomicBool::new(false));
        let full = Arc::clone(&overflow);
        let watched = root.to_owned();
        let mut watcher = RecommendedWatcher::new(
            move |result: notify::Result<Event>| {
                if let Ok(event) = &result {
                    // Root metadata does not change the sum or invalidate the watch.
                    if matches!(event.kind, EventKind::Access(_)) || root_metadata(event, &watched)
                    {
                        return;
                    }
                    if !event.need_rescan()
                        && !event.paths.is_empty()
                        && !event
                            .paths
                            .iter()
                            .any(|path| path.starts_with(&watched) || watched.starts_with(path))
                    {
                        return;
                    }
                }
                if let Err(TrySendError::Full(_)) = tx.try_send(result) {
                    full.store(true, Ordering::Relaxed);
                }
            },
            Config::default().with_follow_symlinks(false),
        )?;
        watcher.watch(root, RecursiveMode::Recursive)?;
        if let Some(parent) = root.parent() {
            watcher.watch(parent, RecursiveMode::NonRecursive)?;
        }
        Ok(Self {
            root: root.to_owned(),
            id,
            started: std::time::Instant::now(),
            _watcher: watcher,
            events,
            overflow,
        })
    }

    pub fn poll(&self) -> Batch {
        let root = self.root.as_path();
        let mut batch = Batch {
            uncertain: self.overflow.swap(false, Ordering::Relaxed),
            ..Batch::default()
        };
        batch.changed = batch.uncertain;
        for _ in 0..4096 {
            let Ok(result) = self.events.try_recv() else {
                break;
            };
            batch.changed = true;
            match result {
                Ok(event) => {
                    let rescan = event.need_rescan();
                    let replaced = matches!(
                        event.kind,
                        EventKind::Create(_)
                            | EventKind::Remove(_)
                            | EventKind::Modify(ModifyKind::Name(_))
                    );
                    batch.uncertain |= rescan
                        || event.paths.is_empty()
                        || matches!(event.kind, EventKind::Any | EventKind::Other);
                    for path in event.paths {
                        if path == root || root.starts_with(&path) {
                            batch.uncertain = true;
                            batch.root_changed |= replaced || rescan;
                        }
                        if path.starts_with(root) {
                            batch.paths.insert(path);
                        }
                    }
                }
                Err(error) => {
                    batch.uncertain = true;
                    batch.error = Some(error.to_string());
                }
            }
        }
        batch
    }
}

impl Batch {
    pub fn affects(&self, path: &Path) -> bool {
        self.uncertain
            || self.root_changed
            || self
                .paths
                .iter()
                .any(|changed| changed.starts_with(path) || path.starts_with(changed))
    }
}
