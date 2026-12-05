use std::{
    fs, io,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

use anyhow::{Context, Result, ensure};

pub(crate) fn rename_entry(
    base: &Path,
    source: &Path,
    name: &str,
    cancelled: &AtomicBool,
) -> Result<PathBuf> {
    ensure!(!cancelled.load(Ordering::Relaxed), "Rename cancelled");
    let relative = source
        .strip_prefix(base)
        .context("Path is outside the tree")?;
    ensure!(
        !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|part| matches!(part, Component::Normal(_))),
        "Cannot rename the tree root or an unsafe path"
    );
    let parent = source.parent().context("Missing parent directory")?;
    let destination = super::single_name_path(parent, name)?;
    let resolved = parent
        .canonicalize()
        .context("Cannot resolve parent directory")?;
    ensure!(
        resolved.starts_with(base.canonicalize()?),
        "Parent directory is outside the tree"
    );
    let source_name = source.file_name().context("Missing source name")?;
    let from = resolved.join(source_name);
    let to = super::single_name_path(&resolved, name)?;
    fs::symlink_metadata(&from).context("Cannot read the entry to rename")?;
    if source_name == name {
        return Ok(destination);
    }
    match fs::symlink_metadata(&to) {
        Ok(_) => anyhow::bail!(
            "An entry with this name already exists: '{}'",
            destination.display()
        ),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("Cannot inspect the destination"),
    }
    ensure!(!cancelled.load(Ordering::Relaxed), "Rename cancelled");
    rename_no_replace(&from, &to).with_context(|| {
        format!(
            "Failed to rename '{}' to '{}'",
            source.display(),
            destination.display()
        )
    })?;
    Ok(destination)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE).map_err(io::Error::from)
}

#[cfg(windows)]
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // Both buffers are NUL-terminated and live for the duration of the call.
    let renamed = unsafe {
        windows_sys::Win32::Storage::FileSystem::MoveFileExW(from.as_ptr(), to.as_ptr(), 0)
    };
    if renamed == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(target_os = "freebsd")]
pub(crate) fn rename_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    let from = CString::new(from.as_os_str().as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let to = CString::new(to.as_os_str().as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    // Both paths are NUL-terminated and live for the duration of the call.
    let result = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::AT_RENAME_NOREPLACE as libc::c_uint,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if matches!(error.raw_os_error(), Some(libc::ENOSYS | libc::EOPNOTSUPP)) {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Safe renaming requires FreeBSD 15.1+ and filesystem support: {error}"),
        ));
    }
    Err(error)
}

#[cfg(not(any(
    windows,
    target_os = "linux",
    target_os = "macos",
    target_os = "freebsd"
)))]
pub(crate) fn rename_no_replace(_from: &Path, _to: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Safe renaming is not supported on this platform",
    ))
}
