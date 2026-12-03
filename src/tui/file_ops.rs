use super::{App, CreateKind, Mode};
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
        path: PathBuf,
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
    Deleted(PathBuf),
    Renamed(PathBuf),
}

#[derive(Debug)]
enum Outcome {
    Created(PathBuf),
    Deleted,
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
    pub fn cancel(&self) {
        if let Some(job) = &self.active {
            job.cancelled.store(true, Ordering::Relaxed);
        }
    }
    fn start(&mut self, base: PathBuf, operation: Operation, selection: Option<PathBuf>) {
        let change = match &operation {
            Operation::Create { directory, .. } => Change::CreatedIn(directory.clone()),
            Operation::Delete { path } => Change::Deleted(path.clone()),
            Operation::Rename { path, .. } => Change::Renamed(path.clone()),
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancelled);
        let task = tokio::task::spawn_blocking(move || {
            use crate::files;
            match operation {
                Operation::Delete { path } => {
                    files::delete_entry(&base, &path, &flag)?;
                    Ok(Outcome::Deleted)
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
            (Ok(Ok(Outcome::Created(path))), Change::CreatedIn(_)) => path.clone(),
            (_, Change::CreatedIn(path) | Change::Deleted(path) | Change::Renamed(path)) => {
                path.clone()
            }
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
                self.tree.renamed(expanded);
                self.selection_after_refresh = Some(to);
                self.mode = Mode::Navigation;
                self.error = None;
                renamed = true;
            }
            Ok(Ok(outcome)) => {
                self.error = None;
                if let Change::Deleted(path) = &completion.change {
                    Arc::make_mut(&mut self.tree.expanded).retain(|entry| !entry.starts_with(path));
                }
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
            self.sizes.notify_changed(&affected);
        }
        self.require_git_refresh();
        self.rebuild_visible();
    }
}
