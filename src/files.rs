use std::{
    fs::{self, OpenOptions},
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, bail};

use crate::parser::Node;

mod rename;
pub(crate) use rename::rename_entry;

pub(crate) fn create_file(directory: &Path, name: &str) -> Result<PathBuf> {
    let target = single_name_path(directory, name)?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&target)
        .with_context(|| format!("Failed to create file '{}'", target.display()))?;
    Ok(target)
}

pub(crate) fn create_directory(directory: &Path, name: &str) -> Result<PathBuf> {
    let target = single_name_path(directory, name)?;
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

pub(crate) fn validate_tree(base: &Path, nodes: &[Node]) -> Result<()> {
    for node in nodes {
        match node {
            Node::File(name) => {
                safe_join(base, name)?;
            }
            Node::Dir { name, children } => {
                let target = safe_join(base, name)?;
                validate_tree(&target, children)?;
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
    for node in nodes {
        create_node(base, node, dry_run, cancelled)?;
    }
    Ok(())
}

fn create_node(
    current_dir: &Path,
    node: &Node,
    dry_run: bool,
    cancelled: &AtomicBool,
) -> Result<()> {
    check_cancel(cancelled)?;
    match node {
        Node::File(name) => {
            let target = safe_join(current_dir, name)?;
            if dry_run {
                println!("  [FILE] {}", target.display());
                return Ok(());
            }
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create directory '{}'", parent.display())
                })?;
            }
            match fs::metadata(&target) {
                Ok(metadata) if !metadata.is_file() => {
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
                options.custom_flags(libc::O_NONBLOCK);
            }
            let file = options
                .open(&target)
                .with_context(|| format!("Failed to create file '{}'", target.display()))?;
            if !file
                .metadata()
                .with_context(|| format!("Cannot inspect opened file '{}'", target.display()))?
                .is_file()
            {
                bail!("Not a regular file: '{}'", target.display());
            }
        }
        Node::Dir { name, children } => {
            let target_dir = safe_join(current_dir, name)?;
            if dry_run {
                println!("  [DIR]  {}/", target_dir.display());
            } else {
                fs::create_dir_all(&target_dir).with_context(|| {
                    format!("Failed to create directory '{}'", target_dir.display())
                })?;
            }
            for child in children {
                create_node(&target_dir, child, dry_run, cancelled)?;
            }
        }
    }
    Ok(())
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
