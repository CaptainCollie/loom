use super::{TreeEntry, source::TreeSource};
use crate::{
    git::GitSnapshot,
    tui::{icons::icon_for, sizes::Hint, theme::IconTheme},
};
use std::{
    collections::{HashMap, HashSet},
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::task::{JoinError, JoinHandle};

#[derive(Debug, Clone)]
pub(super) struct Request {
    pub base: PathBuf,
    pub expanded: Arc<HashSet<PathBuf>>,
    pub git: Option<Arc<GitSnapshot>>,
    pub theme: Arc<IconTheme>,
    pub previous: Arc<[TreeEntry]>,
    pub generation: u64,
    pub filters: super::super::navigation::Filters,
    pub reveal: Option<PathBuf>,
}

#[derive(Debug)]
pub(super) struct Snapshot {
    pub entries: Arc<[TreeEntry]>,
    pub index: HashMap<PathBuf, usize>,
}

#[derive(Debug)]
pub(super) struct Update {
    pub snapshot: Option<Snapshot>,
    pub warning: Option<String>,
}

#[derive(Debug)]
struct Job {
    request: Request,
    flag: Arc<AtomicBool>,
    task: JoinHandle<io::Result<Update>>,
}
impl Drop for Job {
    fn drop(&mut self) {
        self.flag.store(true, Ordering::Relaxed);
    }
}

pub(in crate::tui) struct Completion {
    pub(super) request: Request,
    pub(super) result: Result<io::Result<Update>, JoinError>,
}

#[derive(Debug, Default)]
pub(super) struct Jobs {
    active: Option<Job>,
    pending: Option<Request>,
    retiring: Vec<JoinHandle<()>>,
}

impl Jobs {
    pub fn retire(&mut self, value: impl Send + 'static) {
        self.retiring.retain(|task| !task.is_finished());
        self.retiring
            .push(tokio::task::spawn_blocking(move || drop(value)));
    }
    pub fn busy(&self) -> bool {
        self.active.is_some()
    }
    pub fn request(&mut self, request: Request) {
        if let Some(active) = &self.active {
            active.flag.store(true, Ordering::Relaxed);
            if let Some(previous) = self.pending.replace(request) {
                self.retire(previous);
            }
        } else {
            self.start(request);
        }
    }
    fn start(&mut self, request: Request) {
        let flag = Arc::new(AtomicBool::new(false));
        let cancelled = Arc::clone(&flag);
        let input = request.clone();
        let task = tokio::task::spawn_blocking(move || build(input, &cancelled));
        self.active = Some(Job {
            request,
            flag,
            task,
        });
    }
    pub fn cancel(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.retire(pending);
        }
        if let Some(active) = &self.active {
            active.flag.store(true, Ordering::Relaxed);
        }
    }
    pub async fn next(&mut self) -> Completion {
        let Some(active) = &mut self.active else {
            return std::future::pending().await;
        };
        let result = (&mut active.task).await;
        let Some(job) = self.active.take() else {
            return std::future::pending().await;
        };
        let request = job.request.clone();
        if let Some(pending) = self.pending.take() {
            self.start(pending);
        }
        Completion { request, result }
    }
    pub async fn shutdown(&mut self) -> Result<(), JoinError> {
        self.cancel();
        let mut result = Ok(());
        if let Some(mut job) = self.active.take()
            && let Err(error) = (&mut job.task).await
        {
            result = Err(error);
        }
        for task in self.retiring.drain(..) {
            if let Err(error) = task.await {
                result = Err(error);
            }
        }
        result
    }
}

fn build(request: Request, cancelled: &AtomicBool) -> io::Result<Update> {
    let git = request.git.as_deref();
    let summary = |path: &std::path::Path, is_dir| {
        git.map(|git| git.summary_for(path, is_dir))
            .unwrap_or_default()
    };
    let mut entries = vec![TreeEntry {
        size_hint: Hint::Directory,
        origin: super::EntryOrigin::Filesystem,
        path: request.base.clone(),
        prefix: String::new(),
        icon: icon_for(
            &request.base,
            true,
            request.expanded.contains(&request.base),
            true,
            &request.theme,
        ),
        name: ".".into(),
        read_error: None,
        is_dir: true,
        git_summary: summary(&request.base, true),
    }];
    let mut warning = None;
    if request.expanded.contains(&request.base) {
        let source = TreeSource::new(&request.base, git, cancelled)?;
        let mut pending = Vec::new();
        let children = filtered(source.entries(&request.base, cancelled)?, &request);
        let count = children.len();
        for (index, child) in children.into_iter().enumerate().rev() {
            pending.push((child, String::new(), index + 1 == count));
        }
        while let Some((child, prefix, last)) = pending.pop() {
            if cancelled.load(Ordering::Relaxed) {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "Tree scan cancelled",
                ));
            }
            let expanded = request.expanded.contains(&child.path);
            let entry = TreeEntry {
                size_hint: child.size_hint,
                origin: child.origin,
                icon: icon_for(&child.path, child.is_dir, expanded, false, &request.theme),
                name: child.name.to_string_lossy().into_owned(),
                read_error: None,
                prefix: format!("{prefix}{}", if last { "└── " } else { "├── " }),
                git_summary: summary(&child.path, child.is_dir),
                path: child.path.clone(),
                is_dir: child.is_dir,
            };
            entries.push(entry);
            if child.is_dir && expanded {
                let children = match source.entries(&child.path, cancelled) {
                    Ok(children) => filtered(children, &request),
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
                    Err(error) => {
                        let message = format!("Cannot read '{}': {error}", child.path.display());
                        warning.get_or_insert_with(|| message.clone());
                        if let Some(entry) = entries.last_mut() {
                            entry.read_error = Some(message);
                        }
                        continue;
                    }
                };
                let count = children.len();
                let prefix = format!("{prefix}{}", if last { "    " } else { "│   " });
                for (index, child) in children.into_iter().enumerate().rev() {
                    pending.push((child, prefix.clone(), index + 1 == count));
                }
            }
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Tree scan cancelled",
        ));
    }
    if entries.as_slice() == request.previous.as_ref() {
        return Ok(Update {
            snapshot: None,
            warning,
        });
    }
    let index = entries
        .iter()
        .enumerate()
        .map(|(index, entry)| {
            (
                git.map(|git| git.path_key(&entry.path).into_owned())
                    .unwrap_or_else(|| entry.path.clone()),
                index,
            )
        })
        .collect();
    Ok(Update {
        snapshot: Some(Snapshot {
            entries: entries.into(),
            index,
        }),
        warning,
    })
}

fn filtered(
    mut entries: Vec<super::source::DirectoryEntry>,
    request: &Request,
) -> Vec<super::source::DirectoryEntry> {
    entries.retain(|entry| {
        let revealed = request.reveal.as_ref().is_some_and(|path| {
            if let Some(git) = &request.git {
                git.path_key(path)
                    .starts_with(git.path_key(&entry.path).as_ref())
            } else {
                path.starts_with(&entry.path)
            }
        });
        revealed
            || (request.filters.hidden || !entry.hidden)
                && (request.filters.ignored
                    || !request
                        .git
                        .as_ref()
                        .is_some_and(|git| git.summary_for(&entry.path, entry.is_dir).ignored))
    });
    entries
}
