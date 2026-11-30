use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::atomic::AtomicBool,
};

use anyhow::{Context, Result, ensure};
use gix::{
    bstr::BStr,
    index::entry::{Flags, Mode, Stage},
};

use super::{ComparisonMode, ReaderTarget, check_cancel};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct IndexEntry {
    pub id: gix::ObjectId,
    pub mode: Mode,
    pub intent_to_add: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RepositoryIdentity {
    git_dir: PathBuf,
    work_dir: PathBuf,
    ignore_case: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffBasis {
    repository: Option<RepositoryIdentity>,
    pub(super) entries: [Option<IndexEntry>; 4],
    pub(super) ignored: bool,
    head_tree: Option<gix::ObjectId>,
    pub(super) head_entry: Option<IndexEntry>,
}

pub(crate) fn read_diff_basis(
    path: &Path,
    mode: ComparisonMode,
    target: ReaderTarget,
    interrupt: &AtomicBool,
) -> Result<DiffBasis> {
    open_basis(path, mode, target, interrupt).map(|(_, basis)| basis)
}

pub(super) fn open_basis(
    path: &Path,
    mode: ComparisonMode,
    target: ReaderTarget,
    interrupt: &AtomicBool,
) -> Result<(Option<gix::Repository>, DiffBasis)> {
    check_cancel(interrupt)?;
    ensure!(path.is_absolute(), "File diff requires an absolute path");
    let mut parent = path.parent().context("File has no parent directory")?;
    loop {
        match fs::symlink_metadata(parent) {
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                parent = parent.parent().context("No existing parent directory")?;
            }
            Err(error) => return Err(error.into()),
        }
    }
    let Some(repo) = crate::git::find_repo(parent)? else {
        check_cancel(interrupt)?;
        return Ok((
            None,
            DiffBasis {
                repository: None,
                entries: [None; 4],
                ignored: false,
                head_tree: None,
                head_entry: None,
            },
        ));
    };
    let work_dir = repo
        .workdir()
        .context("Repository has no working directory")?;
    let relative = path.strip_prefix(work_dir)?;
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_))),
        "Invalid repository-relative file path"
    );
    let relative = gix::path::into_bstr(relative)?;
    let relative = gix::path::to_unix_separators_on_windows(relative);
    check_cancel(interrupt)?;
    let index = read_index(&repo)?;
    let ignore_case = repo
        .config_snapshot()
        .boolean("core.ignoreCase")
        .unwrap_or(false);
    let entries = index_entries(&index, relative.as_ref(), ignore_case);
    let (head_tree, head_entry) =
        if mode == ComparisonMode::Staged || target == ReaderTarget::Deleted {
            let tree = if repo.head()?.is_unborn() {
                repo.empty_tree()
            } else {
                repo.head_tree()?
            };
            let entry = lookup_head_entry(
                &repo,
                &tree,
                path.strip_prefix(work_dir)?,
                ignore_case,
                interrupt,
            )?
            .map(|entry| {
                let mode = match entry.mode().kind() {
                    gix::objs::tree::EntryKind::Blob => Mode::FILE,
                    gix::objs::tree::EntryKind::BlobExecutable => Mode::FILE_EXECUTABLE,
                    _ => Mode::SYMLINK,
                };
                IndexEntry {
                    id: entry.object_id(),
                    mode,
                    intent_to_add: false,
                }
            });
            (Some(tree.id), entry)
        } else {
            (None, None)
        };
    let ignored = if entries.iter().all(Option::is_none) {
        let mut excludes = repo.excludes(
            &index,
            None,
            gix::worktree::stack::state::ignore::Source::WorktreeThenIdMappingIfNotSkipped,
        )?;
        excludes
            .at_entry(relative.as_ref(), Some(Mode::FILE))?
            .is_excluded()
    } else {
        false
    };
    check_cancel(interrupt)?;
    let basis = DiffBasis {
        repository: Some(RepositoryIdentity {
            git_dir: repo.git_dir().to_path_buf(),
            work_dir: work_dir.to_path_buf(),
            ignore_case,
        }),
        entries,
        ignored,
        head_tree,
        head_entry,
    };
    Ok((Some(repo), basis))
}

fn lookup_head_entry<'repo>(
    repo: &'repo gix::Repository,
    tree: &gix::Tree<'repo>,
    path: &Path,
    ignore_case: bool,
    interrupt: &AtomicBool,
) -> Result<Option<gix::object::tree::Entry<'repo>>> {
    let exact = tree.lookup_entry_by_path(path)?;
    if exact.is_some() || !ignore_case {
        return Ok(exact);
    }
    let mut tree = tree.clone();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        check_cancel(interrupt)?;
        let name = component.as_os_str().as_encoded_bytes();
        let mut found = None;
        for entry in tree.iter() {
            let entry = entry?;
            if entry.filename().eq_ignore_ascii_case(name) {
                found = Some(entry.to_owned());
                break;
            }
        }
        let Some(entry) = found else {
            return Ok(None);
        };
        if components.peek().is_none() {
            return Ok(Some(entry));
        }
        if entry.mode().kind() != gix::objs::tree::EntryKind::Tree {
            return Ok(None);
        }
        tree = repo.find_tree(entry.object_id())?;
    }
    Ok(None)
}

fn read_index(repo: &gix::Repository) -> Result<gix::index::File> {
    match repo.open_index() {
        Ok(index) => Ok(index),
        Err(error)
            if error
                .downcast_any_ref::<gix::index::file::init::OpenError>()
                .is_some_and(|cause| {
                    cause.path == repo.index_path()
                        && cause.source.kind() == io::ErrorKind::NotFound
                }) =>
        {
            Ok(gix::index::File::from_state(
                gix::index::State::new(repo.object_hash()),
                repo.index_path(),
            ))
        }
        Err(error) => Err(error.into()),
    }
}

fn index_entries(
    index: &gix::index::State,
    path: &BStr,
    ignore_case: bool,
) -> [Option<IndexEntry>; 4] {
    let stored_path = if ignore_case && index.entry_index_by_path(path).is_err() {
        let lookup = index.prepare_icase_backing();
        index
            .entry_by_path_icase(path, true, &lookup)
            .map(|entry| entry.path(index).to_owned())
    } else {
        None
    };
    let path = stored_path.as_ref().map_or(path, |stored| stored.as_ref());
    [Stage::Unconflicted, Stage::Base, Stage::Ours, Stage::Theirs].map(|stage| {
        index
            .entry_by_path_and_stage(path, stage)
            .map(|entry| IndexEntry {
                id: entry.id,
                mode: entry.mode,
                intent_to_add: entry.flags.contains(Flags::INTENT_TO_ADD),
            })
    })
}
