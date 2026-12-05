use std::{
    fs::{self, OpenOptions},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, bail, ensure};

use crate::parser::Node;

mod rename;
pub(crate) mod transfer;
pub(crate) use rename::{rename_entry, rename_no_replace};

pub(crate) fn create_file(base: &Path, directory: &Path, name: &str) -> Result<PathBuf> {
    let target = single_name_path(directory, name)?;
    check_creation_path(base, &target)?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .with_context(|| format!("Failed to create file '{}'", target.display()))?;
    Ok(target)
}

pub(crate) fn create_directory(base: &Path, directory: &Path, name: &str) -> Result<PathBuf> {
    let target = single_name_path(directory, name)?;
    check_creation_path(base, &target)?;
    fs::create_dir(&target)
        .with_context(|| format!("Failed to create directory '{}'", target.display()))?;
    Ok(target)
}

pub(crate) fn delete_entry(base: &Path, target: &Path, cancelled: &AtomicBool) -> Result<()> {
    let relative = target
        .strip_prefix(base)
        .with_context(|| format!("Path is outside the tree: '{}'", target.display()))?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        bail!(
            "Cannot delete the tree root or an unsafe path: '{}'",
            target.display()
        );
    }

    let parent = target
        .parent()
        .context("Missing parent directory")?
        .canonicalize()?;
    let root = base.canonicalize()?;
    if !parent.starts_with(&root) {
        bail!(
            "Parent directory is outside the tree: '{}'",
            target.display()
        );
    }

    let check_parent = |path: &Path| -> Result<()> {
        check_cancel(cancelled)?;
        let parent = path
            .parent()
            .context("Missing parent directory")?
            .canonicalize()?;
        if !parent.starts_with(&root) {
            bail!("Parent directory is outside the tree: '{}'", path.display());
        }
        Ok(())
    };
    check_parent(target)?;
    let metadata = fs::symlink_metadata(target)?;
    if crate::file_metadata::kind(&metadata) != crate::file_metadata::Kind::Directory {
        return remove_entry(target, &metadata);
    }
    let mut stack = vec![(target.to_owned(), fs::read_dir(target)?)];
    while let Some((_, entries)) = stack.last_mut() {
        check_cancel(cancelled)?;
        match entries.next() {
            Some(entry) => {
                let path = entry?.path();
                check_parent(&path)?;
                let metadata = fs::symlink_metadata(&path)?;
                if crate::file_metadata::kind(&metadata) == crate::file_metadata::Kind::Directory {
                    let entries = fs::read_dir(&path)?;
                    stack.push((path, entries));
                } else {
                    remove_entry(&path, &metadata)?;
                }
            }
            None => {
                if let Some((path, entries)) = stack.pop() {
                    drop(entries);
                    check_parent(&path)?;
                    remove_entry(&path, &fs::symlink_metadata(&path)?)?;
                }
            }
        }
    }
    Ok(())
}

fn remove_entry(target: &Path, metadata: &fs::Metadata) -> Result<()> {
    #[cfg(windows)]
    let is_directory_link = {
        use std::os::windows::fs::MetadataExt;
        const REPARSE_POINT: u32 = 0x400;
        const DIRECTORY: u32 = 0x10;
        let attributes = metadata.file_attributes();
        attributes & REPARSE_POINT != 0 && attributes & DIRECTORY != 0
    };
    #[cfg(not(windows))]
    let is_directory_link = false;

    let result = if is_directory_link {
        fs::remove_dir(target)
    } else if metadata.file_type().is_symlink() || !metadata.is_dir() {
        fs::remove_file(target)
    } else {
        fs::remove_dir(target)
    };
    result.with_context(|| format!("Failed to delete '{}'", target.display()))
}

fn single_name_path(directory: &Path, name: &str) -> Result<PathBuf> {
    if name.trim().is_empty() || matches!(name, "." | "..") {
        bail!("Name must not be empty, '.' or '..'");
    }
    if name.contains(['/', '\\', '\0']) {
        bail!("Expected a single name, got {:?}", name);
    }
    safe_join(directory, name)
}

fn validate_tree(base: &Path, nodes: &[Node], cancelled: &AtomicBool) -> Result<()> {
    validate_creation_directory(base, base)?;
    validate_nodes(base, base, nodes, cancelled)
}

fn validate_nodes(root: &Path, base: &Path, nodes: &[Node], cancelled: &AtomicBool) -> Result<()> {
    use crate::file_metadata::Kind;
    for node in nodes {
        check_cancel(cancelled)?;
        match node {
            Node::File(name) => {
                let target = safe_join(base, name)?;
                ensure!(
                    check_creation_path(root, &target)?.is_none_or(|kind| kind == Kind::File),
                    "Not a regular file: '{}'",
                    target.display()
                );
            }
            Node::Dir { name, children } => {
                let target = safe_join(base, name)?;
                ensure!(
                    check_creation_path(root, &target)?.is_none_or(|kind| kind == Kind::Directory),
                    "Not a regular directory: '{}'",
                    target.display()
                );
                validate_nodes(root, &target, children, cancelled)?;
            }
        }
    }

    Ok(())
}

pub(crate) fn apply_tree(base: &Path, nodes: &[Node], dry_run: bool) -> Result<()> {
    apply_tree_cancellable(base, nodes, dry_run, &AtomicBool::new(false))
}

pub(crate) fn apply_tree_cancellable(
    base: &Path,
    nodes: &[Node],
    dry_run: bool,
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancel(cancelled)?;
    validate_tree(base, nodes, cancelled)?;
    for node in nodes {
        create_node(base, base, node, dry_run, cancelled)?;
    }
    Ok(())
}

fn create_node(
    root: &Path,
    current_dir: &Path,
    node: &Node,
    dry_run: bool,
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancel(cancelled)?;
    match node {
        Node::File(name) => {
            let target = safe_join(current_dir, name)?;
            check_creation_path(root, &target)?;
            if dry_run {
                println!("  [FILE] {}", target.display());
                return Ok(());
            }
            if let Some(parent) = target.parent() {
                check_creation_path(root, parent)?;
                fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create directory '{}'", parent.display())
                })?;
            }
            match fs::symlink_metadata(&target) {
                Ok(metadata) if !crate::file_metadata::regular(&metadata) => {
                    bail!("Not a regular file: '{}'", target.display());
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("Cannot inspect '{}'", target.display()));
                }
            }
            let mut options = OpenOptions::new();
            options.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                // A concurrent replacement with a FIFO must not block cancellation or shutdown.
                options.custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                options.custom_flags(
                    windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
                );
            }
            check_creation_path(root, &target)?;
            check_cancel(cancelled)?;
            let file = options
                .open(&target)
                .with_context(|| format!("Failed to create file '{}'", target.display()))?;
            let opened = file
                .metadata()
                .with_context(|| format!("Cannot inspect opened file '{}'", target.display()))?;
            if !crate::file_metadata::regular(&opened) {
                bail!("Not a regular file: '{}'", target.display());
            }
        }
        Node::Dir { name, children } => {
            let target_dir = safe_join(current_dir, name)?;
            check_creation_path(root, &target_dir)?;
            if dry_run {
                println!("  [DIR]  {}/", target_dir.display());
            } else {
                fs::create_dir_all(&target_dir).with_context(|| {
                    format!("Failed to create directory '{}'", target_dir.display())
                })?;
            }
            for child in children {
                create_node(root, &target_dir, child, dry_run, cancelled)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_creation_directory(root: &Path, directory: &Path) -> Result<()> {
    ensure!(
        check_creation_path(root, directory)? == Some(crate::file_metadata::Kind::Directory),
        "Not a regular directory: '{}'",
        directory.display()
    );
    Ok(())
}

// Reject existing links component by component, including dangling links and reparse points.
// Like the other path-based operations, this is not isolation from concurrent parent replacement.
fn check_creation_path(root: &Path, target: &Path) -> Result<Option<crate::file_metadata::Kind>> {
    use crate::file_metadata::{self, Kind};
    let relative = target
        .strip_prefix(root)
        .context("Creation path is outside the tree")?;
    ensure!(
        relative
            .components()
            .all(|part| matches!(part, Component::Normal(_) | Component::CurDir)),
        "Unsafe creation path: '{}'",
        target.display()
    );
    let metadata = fs::symlink_metadata(root)
        .with_context(|| format!("Cannot inspect creation root '{}'", root.display()))?;
    ensure!(
        file_metadata::kind(&metadata) == Kind::Directory,
        "Creation root must be a regular directory: '{}'",
        root.display()
    );
    let mut path = root.to_owned();
    let mut parts = relative
        .components()
        .filter(|part| *part != Component::CurDir)
        .peekable();
    let mut kind = Kind::Directory;
    while let Some(part) = parts.next() {
        path.push(part);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("Cannot inspect '{}'", path.display()));
            }
        };
        kind = file_metadata::kind(&metadata);
        ensure!(
            matches!(kind, Kind::File | Kind::Directory),
            "Creation through links, reparse points or special files is not allowed: '{}'",
            path.display()
        );
        ensure!(
            parts.peek().is_none() || kind == Kind::Directory,
            "Parent is not a regular directory: '{}'",
            path.display()
        );
    }
    Ok(Some(kind))
}

fn check_cancel(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Relaxed) {
        bail!("Operation cancelled; partial changes are preserved");
    }
    Ok(())
}

fn safe_join(base: &Path, segment: &str) -> Result<PathBuf> {
    if segment.contains('\\') {
        bail!(
            "Invalid character '\\' in '{}'. Use '/' as separator.",
            segment
        );
    }

    #[cfg(windows)]
    validate_windows_name(segment)?;

    let path = Path::new(segment);
    for component in path.components() {
        if matches!(
            component,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        ) {
            bail!("Unsafe path segment: '{}'", segment);
        }
    }
    Ok(base.join(path))
}

#[cfg(windows)]
fn validate_windows_name(name: &str) -> Result<()> {
    if name
        .chars()
        .any(|c| c <= '\u{001F}' || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        bail!("Invalid character in name: {:?}", name);
    }

    if name.ends_with('.') || name.ends_with(' ') {
        bail!("Name must not end with a dot or space: {:?}", name);
    }

    let stem = name.split('.').next().unwrap_or("");
    let stem = stem.trim_end_matches(' ').to_ascii_uppercase();

    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        });

    if reserved {
        bail!("Reserved Windows device name: {:?}", name);
    }

    Ok(())
}
