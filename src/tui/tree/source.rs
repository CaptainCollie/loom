use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, hash_map::Entry},
    ffi::OsString,
    fs, io,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use crate::git::{GitSnapshot, diff::ComparisonMode};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum EntryOrigin {
    Filesystem,
    Git(ComparisonMode),
}

impl EntryOrigin {
    pub(in crate::tui) fn is_virtual(self) -> bool {
        matches!(self, Self::Git(_))
    }

    pub(in crate::tui) fn comparison_mode(self) -> ComparisonMode {
        match self {
            Self::Filesystem => ComparisonMode::WorkingTree,
            Self::Git(mode) => mode,
        }
    }
}

#[derive(Clone)]
pub(super) struct DirectoryEntry {
    pub size_hint: super::super::sizes::Hint,
    pub path: PathBuf,
    pub name: OsString,
    pub is_dir: bool,
    pub origin: EntryOrigin,
    pub hidden: bool,
}

pub(super) struct TreeSource<'a> {
    snapshot: Option<&'a GitSnapshot>,
    children: HashMap<PathBuf, Vec<DirectoryEntry>>,
    directories: HashSet<PathBuf>,
}

impl<'a> TreeSource<'a> {
    pub fn new(
        base: &Path,
        snapshot: Option<&'a GitSnapshot>,
        cancelled: &AtomicBool,
    ) -> io::Result<Self> {
        let mut source = Self {
            snapshot,
            children: HashMap::new(),
            directories: HashSet::new(),
        };
        let Some(snapshot) = snapshot else {
            return Ok(source);
        };
        let mut missing = HashMap::new();
        for (path, mode) in snapshot.deleted_entries() {
            check_cancel(cancelled)?;
            let Some(root) = path
                .ancestors()
                .find(|parent| snapshot.same_path(parent, base))
            else {
                continue;
            };
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            if !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            {
                continue;
            }
            let target = base.join(relative);
            let mut current = base.to_owned();
            for component in relative.components() {
                current.push(component);
                let is_dir = current != target;
                let key = source.key(&current).into_owned();
                let slot = match missing.entry(key) {
                    Entry::Occupied(_) => continue,
                    Entry::Vacant(slot) => slot,
                };
                match fs::symlink_metadata(&current) {
                    Ok(metadata) => {
                        if is_dir && !metadata.is_dir() {
                            break;
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {
                        slot.insert(DirectoryEntry {
                            size_hint: super::super::sizes::Hint::Virtual,
                            path: current.clone(),
                            name: component.as_os_str().to_owned(),
                            is_dir,
                            origin: EntryOrigin::Git(mode),
                            hidden: crate::file_metadata::hidden(&current, None),
                        });
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
                    // Report inaccessible branches when their directory is expanded.
                    Err(_) => break,
                }
            }
        }
        for entry in missing.into_values() {
            if entry.is_dir {
                source
                    .directories
                    .insert(source.key(&entry.path).into_owned());
            }
            if let Some(parent) = entry.path.parent() {
                source
                    .children
                    .entry(source.key(parent).into_owned())
                    .or_default()
                    .push(entry);
            }
        }
        Ok(source)
    }

    fn key<'p>(&self, path: &'p Path) -> Cow<'p, Path> {
        self.snapshot
            .map_or(Cow::Borrowed(path), |snapshot| snapshot.path_key(path))
    }

    pub fn entries(
        &self,
        directory: &Path,
        cancelled: &AtomicBool,
    ) -> io::Result<Vec<DirectoryEntry>> {
        let key = self.key(directory);
        let mut entries = Vec::new();
        let mut present = HashSet::new();
        match fs::read_dir(directory) {
            Ok(found) => {
                for entry in found {
                    check_cancel(cancelled)?;
                    let entry = entry?;
                    let path = entry.path();
                    let metadata = entry.metadata()?;
                    present.insert(self.key(&path).into_owned());
                    entries.push(DirectoryEntry {
                        hidden: crate::file_metadata::hidden(&path, Some(&metadata)),
                        size_hint: super::super::sizes::Hint::from_metadata(&metadata),
                        path,
                        name: entry.file_name(),
                        is_dir: metadata.is_dir(),
                        origin: EntryOrigin::Filesystem,
                    });
                }
            }
            Err(error)
                if error.kind() == io::ErrorKind::NotFound
                    && self.directories.contains(key.as_ref()) => {}
            Err(error) => return Err(error),
        }
        if let Some(children) = self.children.get(key.as_ref()) {
            entries.extend(
                children
                    .iter()
                    .filter(|entry| !present.contains(self.key(&entry.path).as_ref()))
                    .cloned(),
            );
        }
        entries.sort_by(|left, right| {
            right
                .is_dir
                .cmp(&left.is_dir)
                .then_with(|| left.name.cmp(&right.name))
        });
        Ok(entries)
    }
}

fn check_cancel(cancelled: &AtomicBool) -> io::Result<()> {
    if cancelled.load(Ordering::Relaxed) {
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "Tree scan cancelled",
        ));
    }
    Ok(())
}
