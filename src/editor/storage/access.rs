//! Preserve access controls or refuse replacement rather than silently dropping them.
use std::{fs::File, io, os::fd::AsRawFd, os::unix::fs::MetadataExt};

pub(super) fn preserve(source: &File, target: &File) -> io::Result<()> {
    let before = source.metadata()?;
    let after = target.metadata()?;
    if (before.uid(), before.gid()) != (after.uid(), after.gid()) {
        // SAFETY: target owns the live descriptor; ownership values come from metadata.
        if unsafe { libc::fchown(target.as_raw_fd(), before.uid(), before.gid()) } != 0 {
            return Err(io::Error::other(format!(
                "Cannot preserve file ownership: {}",
                io::Error::last_os_error()
            )));
        }
    }
    target.set_permissions(before.permissions())?;
    platform(source, target)
}

#[cfg(target_os = "linux")]
fn platform(source: &File, target: &File) -> io::Result<()> {
    // Refuse files with differing xattrs (including POSIX ACLs and security labels).
    // The usual case has none, or the same filesystem-inherited security label.
    if attributes(source)? != attributes(target)? {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Cannot preserve extended attributes or ACLs; use an external editor",
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn attributes(file: &File) -> io::Result<std::collections::BTreeMap<Vec<u8>, Vec<u8>>> {
    use std::{collections::BTreeMap, ffi::CString};
    let fd = file.as_raw_fd();
    // SAFETY: a null buffer with zero length queries the required allocation size.
    let size = unsafe { libc::flistxattr(fd, std::ptr::null_mut(), 0) };
    if size < 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOTSUP) {
            return Ok(BTreeMap::new());
        }
        return Err(error);
    }
    let mut names = vec![0_u8; size as usize];
    // SAFETY: names provides exactly the specified writable capacity.
    let count = unsafe { libc::flistxattr(fd, names.as_mut_ptr().cast(), names.len()) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    names.truncate(count as usize);
    let mut attributes = BTreeMap::new();
    for name in names
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
    {
        let key = CString::new(name).map_err(io::Error::other)?;
        // SAFETY: key is NUL-terminated; null/zero queries the value length.
        let size = unsafe { libc::fgetxattr(fd, key.as_ptr(), std::ptr::null_mut(), 0) };
        if size < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut value = vec![0_u8; size as usize];
        // SAFETY: key is valid and value has the supplied writable capacity.
        let count =
            unsafe { libc::fgetxattr(fd, key.as_ptr(), value.as_mut_ptr().cast(), value.len()) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        value.truncate(count as usize);
        attributes.insert(name.to_vec(), value);
    }
    Ok(attributes)
}

#[cfg(target_os = "macos")]
fn platform(source: &File, target: &File) -> io::Result<()> {
    // SAFETY: descriptors are live, state is optional, and no content-copy flag is set.
    if unsafe {
        libc::fcopyfile(
            source.as_raw_fd(),
            target.as_raw_fd(),
            std::ptr::null_mut(),
            libc::COPYFILE_ACL | libc::COPYFILE_XATTR,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "freebsd")]
fn platform(source: &File, target: &File) -> io::Result<()> {
    use std::ffi::c_void;
    // FreeBSD's ACL functions are supplied by libc; no libacl dependency is needed.
    unsafe extern "C" {
        fn acl_get_fd_np(fd: libc::c_int, kind: libc::c_int) -> *mut c_void;
        fn acl_set_fd_np(fd: libc::c_int, acl: *mut c_void, kind: libc::c_int) -> libc::c_int;
        fn acl_free(acl: *mut c_void) -> libc::c_int;
    }
    // SAFETY: source is a live descriptor and _PC_ACL_NFS4 is a valid query.
    let nfs4 = unsafe { libc::fpathconf(source.as_raw_fd(), libc::_PC_ACL_NFS4) };
    // ACL_TYPE_NFS4 = 4, ACL_TYPE_ACCESS = 2, from FreeBSD sys/acl.h.
    let kind = if nfs4 > 0 { 4 } else { 2 };
    // SAFETY: valid descriptor and ACL type; successful result is owned and freed below.
    let acl = unsafe { acl_get_fd_np(source.as_raw_fd(), kind) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::EOPNOTSUPP) {
            return Err(error);
        }
    } else {
        // SAFETY: target descriptor and the ACL returned above remain valid.
        let result = unsafe { acl_set_fd_np(target.as_raw_fd(), acl, kind) };
        let error = if result != 0 {
            Some(io::Error::last_os_error())
        } else {
            None
        };
        // SAFETY: release exactly once the ACL allocated by acl_get_fd_np.
        unsafe {
            acl_free(acl);
        }
        if let Some(error) = error {
            return Err(error);
        }
    }
    // Refuse additional attributes rather than losing custom security metadata.
    for namespace in [libc::EXTATTR_NAMESPACE_USER, libc::EXTATTR_NAMESPACE_SYSTEM] {
        // SAFETY: valid descriptor, namespace and zero-sized length query.
        let size = unsafe {
            libc::extattr_list_fd(source.as_raw_fd(), namespace, std::ptr::null_mut(), 0)
        };
        if size < 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::EOPNOTSUPP) {
                continue;
            }
            return Err(error);
        }
        if size > 0 {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Extended attributes require an external editor to preserve file metadata",
            ));
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd")))]
fn platform(_source: &File, _target: &File) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Safe preservation of access controls is not implemented for this platform",
    ))
}
