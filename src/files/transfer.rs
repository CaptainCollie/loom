use std::{
    collections::HashSet,
    fs::{self, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use crate::file_metadata::{self, FileVersion, Kind};
use anyhow::{Context, Result, ensure};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KindOfTransfer {
    Copy,
    Move,
}

#[derive(Debug, Default)]
pub(crate) struct Progress {
    pub items: AtomicU64,
    pub bytes: AtomicU64,
}

#[derive(Debug)]
pub(crate) struct Report {
    pub completed: Vec<(PathBuf, PathBuf)>,
    pub error: Option<String>,
}

/// One top-level selection covers its descendants, including collapsed marks.
pub(crate) fn top_level(mut paths: Vec<PathBuf>) -> Vec<PathBuf> {
    paths.sort();
    paths.dedup();
    let mut result: Vec<PathBuf> = Vec::new();
    for path in paths {
        if result.last().is_none_or(|parent| !path.starts_with(parent)) {
            result.push(path);
        }
    }
    result
}

pub(crate) fn transfer(
    source_root: &Path,
    destination_root: &Path,
    sources: Vec<PathBuf>,
    directory: &Path,
    kind: KindOfTransfer,
    cancelled: &AtomicBool,
    progress: &Progress,
) -> Result<Report> {
    super::validate_creation_directory(destination_root, directory)?;
    let destination = directory.canonicalize()?;
    let mut targets = HashSet::new();
    let mut pairs = Vec::new();
    // Validate every top-level conflict before changing anything in the batch.
    for source in top_level(sources) {
        super::check_cancel(cancelled)?;
        let relative = source
            .strip_prefix(source_root)
            .context("Source is outside its tree")?;
        ensure!(
            !relative.as_os_str().is_empty(),
            "Cannot transfer the tree root"
        );
        let entry_kind = super::check_creation_path(source_root, &source)?;
        ensure!(
            matches!(entry_kind, Some(Kind::File | Kind::Directory)),
            "Source is missing or unsupported: {}",
            source.display()
        );
        let name = source.file_name().context("Missing source name")?;
        let resolved = source.canonicalize()?;
        ensure!(
            !destination.starts_with(&resolved),
            "Cannot transfer a directory into itself: {}",
            source.display()
        );
        let target = directory.join(name);
        ensure!(
            targets.insert(target.clone()),
            "Multiple sources have the same destination name: {}",
            target.display()
        );
        ensure!(
            super::check_creation_path(destination_root, &target)?.is_none(),
            "Destination already exists: {}",
            target.display()
        );
        pairs.push((source, target));
    }
    ensure!(!pairs.is_empty(), "No files selected");
    let mut report = Report {
        completed: Vec::new(),
        error: None,
    };
    for (source, target) in pairs {
        let result = (|| {
            super::check_cancel(cancelled)?;
            super::validate_creation_directory(destination_root, directory)?;
            ensure!(
                super::check_creation_path(source_root, &source)?.is_some(),
                "Source disappeared"
            );
            match kind {
                KindOfTransfer::Copy => copy(
                    source_root,
                    directory,
                    &source,
                    &target,
                    cancelled,
                    progress,
                ),
                KindOfTransfer::Move => {
                    super::rename_no_replace(&source, &target).with_context(|| {
                        format!(
                            "Cannot move {} (cross-filesystem moves are unsupported)",
                            source.display()
                        )
                    })
                }
            }
        })();
        match result {
            Ok(()) => {
                report.completed.push((source, target));
                progress.items.fetch_add(1, Ordering::Relaxed);
            }
            Err(error) => {
                report.error = Some(format!(
                    "{error:#}; {} item(s) completed",
                    report.completed.len()
                ));
                break;
            }
        }
    }
    Ok(report)
}

struct Staging {
    path: PathBuf,
}
impl Staging {
    fn new(directory: &Path) -> Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        for _ in 0..100 {
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = directory.join(format!(".loom-copy-{}-{id}", std::process::id()));
            let builder = fs::DirBuilder::new();
            #[cfg(unix)]
            let mut builder = builder;
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&path) {
                Ok(()) => return Ok(Self { path }),
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        anyhow::bail!("Cannot allocate a staging directory")
    }
    fn cleanup(&self) -> Result<()> {
        // Only this freshly created container is traversed; never follow links.
        let mut stack = vec![(self.path.clone(), false)];
        while let Some((path, visited)) = stack.pop() {
            let metadata = fs::symlink_metadata(&path)?;
            if file_metadata::kind(&metadata) == Kind::Directory {
                if visited {
                    fs::remove_dir(&path)?;
                } else {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&path, fs::Permissions::from_mode(0o700))?;
                    }
                    stack.push((path.clone(), true));
                    for entry in fs::read_dir(&path)? {
                        stack.push((entry?.path(), false));
                    }
                }
            } else {
                #[cfg(windows)]
                if file_metadata::regular(&metadata) && metadata.permissions().readonly() {
                    let mut permissions = metadata.permissions();
                    // Windows-only: this clears FILE_ATTRIBUTE_READONLY, not Unix mode bits.
                    #[allow(clippy::permissions_set_readonly_false)]
                    permissions.set_readonly(false);
                    fs::set_permissions(&path, permissions)?;
                }
                super::remove_entry(&path, &metadata)?;
            }
        }
        Ok(())
    }
}

fn copy(
    root: &Path,
    directory: &Path,
    source: &Path,
    target: &Path,
    cancelled: &AtomicBool,
    progress: &Progress,
) -> Result<()> {
    let staging = Staging::new(directory)?;
    let payload = staging.path.join("entry");
    let result: Result<()> = (|| {
        copy_tree(root, source, &payload, cancelled, progress)?;
        super::check_cancel(cancelled)?;
        super::rename_no_replace(&payload, target)
            .context("Cannot publish copied entry without overwriting")?;
        Ok(())
    })();
    let cleanup = staging
        .cleanup()
        .with_context(|| format!("Cannot clean temporary copy {}", staging.path.display()));
    match (result, cleanup) {
        (Err(error), Err(cleanup)) => Err(error.context(format!("{cleanup:#}"))),
        (Err(error), _) => Err(error),
        (Ok(()), Err(_)) => Ok(()), // Published data is complete; an empty container may remain.
        (Ok(()), Ok(())) => Ok(()),
    }
}

fn copy_tree(
    root: &Path,
    source: &Path,
    target: &Path,
    cancelled: &AtomicBool,
    progress: &Progress,
) -> Result<()> {
    let mut stack = vec![(source.to_owned(), target.to_owned(), false)];
    while let Some((source, target, visited)) = stack.pop() {
        super::check_cancel(cancelled)?;
        let kind = super::check_creation_path(root, &source)?;
        let metadata = fs::symlink_metadata(&source)?;
        ensure!(
            matches!(kind, Some(Kind::File | Kind::Directory)),
            "Copying links or special files is unsupported: {}",
            source.display()
        );
        if kind == Some(Kind::Directory) {
            if visited {
                copy_permissions(&target, &metadata)?;
            } else {
                fs::create_dir(&target)?;
                stack.push((source.clone(), target.clone(), true));
                for entry in fs::read_dir(&source)? {
                    let entry = entry?;
                    stack.push((entry.path(), target.join(entry.file_name()), false));
                }
            }
        } else {
            let mut input = file_metadata::open_regular(&source)?;
            let version = FileVersion::from_metadata(&input.metadata()?);
            let mut output = OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&target)?;
            let mut buffer = [0; 64 * 1024];
            loop {
                super::check_cancel(cancelled)?;
                let size = input.read(&mut buffer)?;
                if size == 0 {
                    break;
                }
                output.write_all(&buffer[..size])?;
                progress.bytes.fetch_add(size as u64, Ordering::Relaxed);
            }
            ensure!(
                FileVersion::from_metadata(&input.metadata()?) == version
                    && FileVersion::from_metadata(&fs::symlink_metadata(&source)?) == version,
                "Source changed while copying: {}",
                source.display()
            );
            output.sync_all()?;
            copy_permissions(&target, &metadata)?;
        }
    }
    Ok(())
}

fn copy_permissions(target: &Path, metadata: &fs::Metadata) -> std::io::Result<()> {
    #[cfg(unix)]
    let permissions = {
        use std::os::unix::fs::PermissionsExt;
        // The copy has a new owner; do not carry setuid/setgid/sticky bits across.
        fs::Permissions::from_mode(metadata.permissions().mode() & 0o777)
    };
    #[cfg(not(unix))]
    let permissions = metadata.permissions();
    fs::set_permissions(target, permissions)
}
