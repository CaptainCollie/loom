use super::{App, CreateKind, Mode};
use crate::files::transfer::{self, KindOfTransfer, Progress};
use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::task::{JoinError, JoinHandle};

#[derive(Debug)]
pub(super) enum Operation {
    Create {
        directory: PathBuf,
        name: String,
        kind: CreateKind,
    },
    Delete {
        paths: Vec<PathBuf>,
    },
    Transfer {
        clipboard: super::selection::Clipboard,
        directory: PathBuf,
        expanded: Arc<HashSet<PathBuf>>,
        sizes: Vec<(PathBuf, Option<super::sizes::RenameSize>)>,
    },
    Rename {
        path: PathBuf,
        name: String,
        expanded: Arc<HashSet<PathBuf>>,
        size: Option<super::sizes::RenameSize>,
    },
}

#[derive(Debug, Clone)]
enum Change {
    CreatedIn(PathBuf),
    Batch(Vec<PathBuf>),
    Renamed(PathBuf),
}

#[derive(Debug)]
enum Outcome {
    Created(PathBuf),
    Deleted {
        paths: Vec<PathBuf>,
        error: Option<String>,
    },
    Transferred {
        report: transfer::Report,
        kind: KindOfTransfer,
        expanded: Arc<HashSet<PathBuf>>,
        sizes: Vec<(PathBuf, Option<super::sizes::RenameSize>)>,
    },
    Renamed {
        from: PathBuf,
        to: PathBuf,
        expanded: Arc<HashSet<PathBuf>>,
        size: Option<super::sizes::RenameSize>,
    },
}

#[derive(Debug)]
struct Job {
    task: JoinHandle<anyhow::Result<Outcome>>,
    cancelled: Arc<AtomicBool>,
    selection: Option<PathBuf>,
    change: Change,
    progress: Arc<Progress>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

#[derive(Debug, Default)]
pub(super) struct FileOps {
    active: Option<Job>,
}

pub(super) struct Completion {
    result: Result<anyhow::Result<Outcome>, JoinError>,
    selection: Option<PathBuf>,
    change: Change,
}

impl FileOps {
    pub fn busy(&self) -> bool {
        self.active.is_some()
    }
    pub fn progress(&self) -> Option<(u64, u64)> {
        self.active.as_ref().map(|job| {
            (
                job.progress.items.load(Ordering::Relaxed),
                job.progress.bytes.load(Ordering::Relaxed),
            )
        })
    }
    pub fn cancel(&self) {
        if let Some(job) = &self.active {
            job.cancelled.store(true, Ordering::Relaxed);
        }
    }
    fn start(&mut self, base: PathBuf, operation: Operation, selection: Option<PathBuf>) {
        let change = match &operation {
            Operation::Create { directory, .. } => Change::CreatedIn(directory.clone()),
            Operation::Delete { paths } => Change::Batch(paths.clone()),
            Operation::Transfer {
                clipboard,
                directory,
                ..
            } => {
                let mut paths = clipboard.paths.clone();
                paths.push(directory.clone());
                Change::Batch(paths)
            }
            Operation::Rename { path, .. } => Change::Renamed(path.clone()),
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let progress = Arc::new(Progress::default());
        let worker_progress = progress.clone();
        let task = tokio::task::spawn_blocking(move || {
            use crate::files;
            match operation {
                Operation::Delete { paths } => {
                    let mut deleted = Vec::new();
                    let mut error = None;
                    for path in transfer::top_level(paths) {
                        if let Err(failure) = files::delete_entry(&base, &path, &flag) {
                            error = Some(format!("{failure:#}; {} item(s) deleted", deleted.len()));
                            break;
                        }
                        deleted.push(path);
                        worker_progress.items.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(Outcome::Deleted {
                        paths: deleted,
                        error,
                    })
                }
                Operation::Transfer {
                    clipboard,
                    directory,
                    expanded,
                    sizes,
                } => {
                    let report = transfer::transfer(
                        &clipboard.root,
                        &base,
                        clipboard.paths,
                        &directory,
                        clipboard.kind,
                        &flag,
                        &worker_progress,
                    )?;
                    let expanded = if clipboard.kind == KindOfTransfer::Move {
                        Arc::new(
                            expanded
                                .iter()
                                .map(|entry| {
                                    report
                                        .completed
                                        .iter()
                                        .find_map(|(from, to)| {
                                            entry
                                                .strip_prefix(from)
                                                .ok()
                                                .map(|relative| to.join(relative))
                                        })
                                        .unwrap_or_else(|| entry.clone())
                                })
                                .collect(),
                        )
                    } else {
                        expanded
                    };
                    Ok(Outcome::Transferred {
                        report,
                        kind: clipboard.kind,
                        expanded,
                        sizes,
                    })
                }
                Operation::Rename {
                    path,
                    name,
                    expanded,
                    size,
                } => {
                    let to = files::rename_entry(&base, &path, &name, &flag)?;
                    let renamed = expanded
                        .iter()
                        .map(|entry| {
                            entry
                                .strip_prefix(&path)
                                .map_or_else(|_| entry.clone(), |relative| to.join(relative))
                        })
                        .collect();
                    Ok(Outcome::Renamed {
                        from: path,
                        to,
                        expanded: Arc::new(renamed),
                        size,
                    })
                }
                Operation::Create {
                    directory,
                    name,
                    kind,
                } => {
                    anyhow::ensure!(!flag.load(Ordering::Relaxed), "Operation cancelled");
                    files::validate_creation_directory(&base, &directory)?;
                    let path = match kind {
                        CreateKind::File => files::create_file(&base, &directory, &name)?,
                        CreateKind::Directory => files::create_directory(&base, &directory, &name)?,
                        CreateKind::Structure => {
                            anyhow::ensure!(
                                !name.trim().is_empty(),
                                "Structure pattern must not be empty"
                            );
                            let nodes = crate::parser::parse(&name)?;
                            files::apply_tree_cancellable(&directory, &nodes, false, &flag)?;
                            directory
                        }
                    };
                    Ok(Outcome::Created(path))
                }
            }
        });
        self.active = Some(Job {
            task,
            cancelled,
            selection,
            change,
            progress,
        });
    }
    pub async fn next(&mut self) -> Completion {
        let Some(job) = &mut self.active else {
            return std::future::pending().await;
        };
        let result = (&mut job.task).await;
        let selection = job.selection.clone();
        let change = job.change.clone();
        self.active = None;
        Completion {
            result,
            selection,
            change,
        }
    }
    pub async fn shutdown(&mut self) -> Result<(), JoinError> {
        self.cancel();
        if let Some(mut job) = self.active.take() {
            let _ = (&mut job.task).await?;
        }
        Ok(())
    }
}

impl App {
    pub(super) fn start_file_operation(&mut self, operation: Operation) {
        if self.file_ops.busy() {
            self.error = Some("A file operation is already running; Esc cancels it".into());
            return;
        }
        let selection = self.selected_entry().map(|entry| entry.path.clone());
        self.file_ops
            .start(self.base_dir.clone(), operation, selection);
        self.error = None;
        if !matches!(self.mode, Mode::Rename { .. }) {
            self.mode = Mode::Navigation;
        }
    }
    pub(super) fn apply_file_operation(&mut self, completion: Completion) {
        let affected = match (&completion.result, &completion.change) {
            (Ok(Ok(Outcome::Created(path))), Change::CreatedIn(_)) => vec![path.clone()],
            (_, Change::CreatedIn(path) | Change::Renamed(path)) => vec![path.clone()],
            (_, Change::Batch(paths)) => paths.clone(),
        };
        let mut renamed = false;
        match completion.result {
            Ok(Ok(Outcome::Renamed {
                from,
                to,
                expanded,
                size,
            })) => {
                self.sizes.notify_renamed(&from, &to, size);
                self.forget_paths(std::slice::from_ref(&from));
                self.tree.renamed(expanded);
                self.selection_after_refresh = Some(to);
                self.mode = Mode::Navigation;
                self.error = None;
                renamed = true;
            }
            Ok(Ok(Outcome::Transferred {
                report,
                kind,
                expanded,
                mut sizes,
            })) => {
                if kind == KindOfTransfer::Move {
                    self.tree.renamed(expanded);
                    for (from, to) in &report.completed {
                        let size = sizes
                            .iter_mut()
                            .find(|(path, _)| path == from)
                            .and_then(|(_, size)| size.take());
                        self.sizes.notify_renamed(from, to, size);
                    }
                    let moved: Vec<_> = report
                        .completed
                        .iter()
                        .map(|(from, _)| from.clone())
                        .collect();
                    self.forget_paths(&moved);
                }
                if let Some((_, to)) = report.completed.first() {
                    if let Some(parent) = to.parent() {
                        Arc::make_mut(&mut self.tree.expanded).insert(parent.to_owned());
                    }
                    self.navigation.reveal = Some(to.clone());
                    self.selection_after_refresh = Some(to.clone());
                }
                self.error = report.error;
            }
            Ok(Ok(Outcome::Deleted { paths, error })) => {
                Arc::make_mut(&mut self.tree.expanded)
                    .retain(|entry| !paths.iter().any(|path| entry.starts_with(path)));
                self.forget_paths(&paths);
                self.error = error;
            }
            Ok(Ok(outcome)) => {
                self.error = None;
                if self.selected_entry().map(|entry| &entry.path) == completion.selection.as_ref() {
                    if let Change::CreatedIn(directory) = completion.change {
                        Arc::make_mut(&mut self.tree.expanded).insert(directory);
                    }
                    self.selection_after_refresh = match outcome {
                        Outcome::Created(path) => Some(path),
                        _ => None,
                    };
                }
            }
            Ok(Err(error)) => self.error = Some(format!("{error:#}")),
            Err(error) => self.error = Some(format!("File operation failed: {error}")),
        }
        if !renamed {
            for path in affected {
                self.sizes.notify_changed(&path);
            }
        }
        self.require_git_refresh();
        self.rebuild_visible();
    }
}
