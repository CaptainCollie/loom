pub(crate) mod diff;

use std::{
    borrow::Cow,
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, bail, ensure};
use gix::{
    Repository,
    bstr::ByteSlice,
    discover::upwards::Error,
    status::{Item, UntrackedFiles, index_worktree, tree_index},
};

#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
enum IndexStatus {
    #[default]
    Unchanged,
    Added,
    Modified,
    Deleted,
    TypeChanged,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
enum WorktreeStatus {
    #[default]
    Unchanged,
    Modified,
    Deleted,
    TypeChanged,
    Untracked,
    Ignored,
    IntentToAdd,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
struct GitEntryStatus {
    index: IndexStatus,
    worktree: WorktreeStatus,
    conflicted: bool,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy, Default)]
pub(crate) struct GitSummary {
    pub(crate) deleted: bool,
    pub(crate) has_new: bool,
    pub(crate) has_modified: bool,
    pub(crate) staged: bool,
    pub(crate) unstaged: bool,
    pub(crate) untracked: bool,
    pub(crate) conflicted: bool,
    pub(crate) ignored: bool,
}

impl From<GitEntryStatus> for GitSummary {
    fn from(status: GitEntryStatus) -> Self {
        let unstaged = matches!(
            status.worktree,
            WorktreeStatus::Modified
                | WorktreeStatus::Deleted
                | WorktreeStatus::TypeChanged
                | WorktreeStatus::IntentToAdd
        );
        let untracked = status.worktree == WorktreeStatus::Untracked;
        Self {
            deleted: status.index == IndexStatus::Deleted
                || status.worktree == WorktreeStatus::Deleted,
            has_new: status.index == IndexStatus::Added
                || status.worktree == WorktreeStatus::IntentToAdd
                || (untracked && status.index == IndexStatus::Unchanged),
            has_modified: matches!(
                status.index,
                IndexStatus::Modified | IndexStatus::Deleted | IndexStatus::TypeChanged
            ) || (matches!(
                status.worktree,
                WorktreeStatus::Modified | WorktreeStatus::Deleted | WorktreeStatus::TypeChanged
            ) && status.index != IndexStatus::Added),
            staged: !status.conflicted && status.index != IndexStatus::Unchanged,
            unstaged: !status.conflicted && unstaged,
            untracked,
            conflicted: status.conflicted,
            ignored: status.worktree == WorktreeStatus::Ignored
                && status.index == IndexStatus::Unchanged
                && !status.conflicted,
        }
    }
}

impl GitSummary {
    fn merge(&mut self, other: Self) {
        self.deleted |= other.deleted;
        self.has_new |= other.has_new;
        self.has_modified |= other.has_modified;
        self.staged |= other.staged;
        self.unstaged |= other.unstaged;
        self.untracked |= other.untracked;
        self.conflicted |= other.conflicted;
        self.ignored |= other.ignored;
    }
}

#[derive(Debug)]
pub(crate) struct GitSnapshot {
    workdir: PathBuf,
    ignore_case: bool,
    entries: HashMap<PathBuf, GitEntryStatus>,
    directories: HashMap<PathBuf, GitSummary>,
    deleted_paths: HashMap<PathBuf, PathBuf>,
}

#[derive(Debug)]
pub(crate) struct GitScan {
    pub(crate) task: tokio::task::JoinHandle<Result<Option<GitSnapshot>>>,
    interrupt: Arc<AtomicBool>,
}

impl GitScan {
    pub(crate) fn start(directory: PathBuf) -> Self {
        let interrupt = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&interrupt);
        let task = tokio::task::spawn_blocking(move || collect_snapshot(&directory, flag));
        Self { task, interrupt }
    }

    pub(crate) fn cancel(&self) {
        self.interrupt.store(true, Ordering::Relaxed);
    }
}

impl Drop for GitScan {
    fn drop(&mut self) {
        self.cancel();
    }
}

impl GitSnapshot {
    fn new(workdir: PathBuf, ignore_case: bool) -> Self {
        Self {
            workdir,
            ignore_case,
            entries: HashMap::new(),
            directories: HashMap::new(),
            deleted_paths: HashMap::new(),
        }
    }

    pub(crate) fn path_key<'a>(&self, path: &'a Path) -> Cow<'a, Path> {
        if self.ignore_case {
            Cow::Owned(PathBuf::from(path.as_os_str().to_ascii_lowercase()))
        } else {
            Cow::Borrowed(path)
        }
    }

    pub(crate) fn same_path(&self, left: &Path, right: &Path) -> bool {
        self.path_key(left) == self.path_key(right)
    }

    pub(crate) fn deleted_entries(
        &self,
    ) -> impl Iterator<Item = (PathBuf, diff::ComparisonMode)> + '_ {
        self.deleted_paths.iter().filter_map(|(key, original)| {
            let status = self.entries.get(key)?;
            let mode = if status.index == IndexStatus::Deleted {
                diff::ComparisonMode::Staged
            } else if status.worktree == WorktreeStatus::Deleted {
                diff::ComparisonMode::WorkingTree
            } else {
                return None;
            };
            Some((self.workdir.join(original), mode))
        })
    }

    fn summarize_directories(&mut self, interrupt: &AtomicBool) -> Result<()> {
        self.directories.clear();
        for (path, status) in &self.entries {
            ensure!(!interrupt.load(Ordering::Relaxed), "Git scan cancelled");
            let summary = GitSummary::from(*status);
            if summary.ignored {
                continue;
            }
            for parent in path.ancestors().skip(1) {
                self.directories
                    .entry(parent.to_path_buf())
                    .or_default()
                    .merge(summary);
            }
        }
        Ok(())
    }

    pub(crate) fn summary_for(&self, path: &Path, is_dir: bool) -> GitSummary {
        let path = self.path_key(path);
        let workdir = self.path_key(&self.workdir);
        let Ok(relative) = path.strip_prefix(workdir.as_ref()) else {
            return GitSummary::default();
        };
        if relative
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            return GitSummary::default();
        }
        let mut summary = self.entries.get(relative).copied().map(GitSummary::from);
        if is_dir && let Some(directory) = self.directories.get(relative) {
            summary.get_or_insert_default().merge(*directory);
        }
        if let Some(summary) = summary {
            return summary;
        }
        if relative.ancestors().skip(1).any(|parent| {
            self.entries
                .get(parent)
                .is_some_and(|status| status.worktree == WorktreeStatus::Ignored)
        }) {
            return GitSummary {
                ignored: true,
                ..GitSummary::default()
            };
        }
        GitSummary::default()
    }
}

pub(crate) fn find_repo(directory: &Path) -> Result<Option<Repository>> {
    let repo = match gix::discover(directory) {
        Ok(repo) => repo,
        Err(error)
            if error.iter_errors().any(|cause| {
                matches!(
                    cause.downcast_ref::<Error>(),
                    Some(
                        Error::NoGitRepository { .. }
                            | Error::NoGitRepositoryWithinCeiling { .. }
                            | Error::NoGitRepositoryWithinFs { .. }
                    )
                )
            }) =>
        {
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };

    Ok(repo.workdir().is_some().then_some(repo))
}

pub(crate) fn collect_snapshot(
    directory: &Path,
    interrupt: Arc<AtomicBool>,
) -> Result<Option<GitSnapshot>> {
    ensure!(!interrupt.load(Ordering::Relaxed), "Git scan cancelled");
    let Some(repo) = find_repo(directory)? else {
        return Ok(None);
    };
    let workdir = repo
        .workdir()
        .context("Repository has no working directory")?;
    let ignore_case = repo
        .config_snapshot()
        .boolean("core.ignoreCase")
        .unwrap_or(false);
    let mut snapshot = GitSnapshot::new(workdir.to_path_buf(), ignore_case);
    let status = repo
        .status(gix::progress::Discard)?
        .should_interrupt_owned(Arc::clone(&interrupt))
        .untracked_files(UntrackedFiles::Files)
        .dirwalk_options(|options| {
            options
                .emit_ignored(Some(gix::dir::walk::EmissionMode::CollapseDirectory))
                .recurse_repositories(false)
        })
        .tree_index_track_renames(tree_index::TrackRenames::Disabled)
        .index_worktree_rewrites(None)
        .index_worktree_submodules(None)
        .into_iter(Vec::new())?;

    for item in status {
        ensure!(!interrupt.load(Ordering::Relaxed), "Git scan cancelled");
        let item = item?;
        let original = item.location().to_path()?.to_owned();
        let path = snapshot.path_key(&original).into_owned();
        match item {
            Item::TreeIndex(change) => {
                use gix::diff::index::Change;

                let index = match change {
                    Change::Addition { .. } => IndexStatus::Added,
                    Change::Deletion { .. } => IndexStatus::Deleted,
                    Change::Modification {
                        previous_entry_mode,
                        entry_mode,
                        ..
                    } => {
                        // Git modes use Unix file-type bits; executable-bit changes are modifications.
                        const FILE_TYPE_MASK: u32 = 0o170000;
                        if previous_entry_mode.bits() & FILE_TYPE_MASK
                            != entry_mode.bits() & FILE_TYPE_MASK
                        {
                            IndexStatus::TypeChanged
                        } else {
                            IndexStatus::Modified
                        }
                    }
                    Change::Rewrite { .. } => {
                        bail!("Unexpected index rename with tracking disabled")
                    }
                };
                if index == IndexStatus::Deleted {
                    snapshot.deleted_paths.insert(path.clone(), original);
                }
                snapshot.entries.entry(path).or_default().index = index;
            }
            Item::IndexWorktree(item) => {
                if let Some((worktree, conflicted)) = worktree_status(item)? {
                    if worktree == WorktreeStatus::Deleted {
                        snapshot
                            .deleted_paths
                            .entry(path.clone())
                            .or_insert(original);
                    }
                    let entry = snapshot.entries.entry(path).or_default();
                    entry.worktree = worktree;
                    entry.conflicted |= conflicted;
                }
            }
        }
    }

    snapshot.summarize_directories(&interrupt)?;
    ensure!(!interrupt.load(Ordering::Relaxed), "Git scan cancelled");
    Ok(Some(snapshot))
}

fn worktree_status(item: index_worktree::Item) -> Result<Option<(WorktreeStatus, bool)>> {
    use gix::status::plumbing::index_as_worktree::{Change, EntryStatus};

    let state = match item {
        index_worktree::Item::Modification { status, .. } => match status {
            EntryStatus::Conflict { .. } => return Ok(Some((WorktreeStatus::Unchanged, true))),
            EntryStatus::NeedsUpdate(_) => return Ok(None),
            EntryStatus::IntentToAdd => WorktreeStatus::IntentToAdd,
            EntryStatus::Change(change) => match change {
                Change::Removed => WorktreeStatus::Deleted,
                Change::Type { .. } => WorktreeStatus::TypeChanged,
                Change::Modification { .. } | Change::SubmoduleModification(_) => {
                    WorktreeStatus::Modified
                }
            },
        },
        index_worktree::Item::DirectoryContents { entry, .. } => match entry.status {
            gix::dir::entry::Status::Untracked => WorktreeStatus::Untracked,
            gix::dir::entry::Status::Ignored(_) => WorktreeStatus::Ignored,
            _ => return Ok(None),
        },
        index_worktree::Item::Rewrite { .. } => {
            bail!("Unexpected worktree rename with tracking disabled")
        }
    };
    Ok(Some((state, false)))
}
