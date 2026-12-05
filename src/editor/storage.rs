use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use ropey::{Rope, RopeBuilder};

use crate::{
    file_metadata::{self, FileVersion},
    text::{self, Format},
};

#[cfg(unix)]
mod access;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Version {
    metadata: FileVersion,
    #[cfg(windows)]
    identity: (u32, u32, u32),
}

impl Version {
    pub fn read(file: &File) -> io::Result<Self> {
        let metadata = file.metadata()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if metadata.nlink() != 1 {
                return Err(io::Error::other(
                    "Editing hard-linked files is not supported",
                ));
            }
        }
        #[cfg(windows)]
        let identity = {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
            };
            let mut info = std::mem::MaybeUninit::<BY_HANDLE_FILE_INFORMATION>::uninit();
            // SAFETY: the live file handle and writable output structure are valid for this call.
            if unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) } == 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: the successful call initialized the structure.
            let info = unsafe { info.assume_init() };
            if info.nNumberOfLinks != 1 {
                return Err(io::Error::other(
                    "Editing hard-linked files is not supported",
                ));
            }
            (
                info.dwVolumeSerialNumber,
                info.nFileIndexHigh,
                info.nFileIndexLow,
            )
        };
        Ok(Self {
            metadata: FileVersion::from_metadata(&metadata),
            #[cfg(windows)]
            identity,
        })
    }

    pub fn length(self) -> u64 {
        self.metadata.length
    }

    pub fn check(self, path: &Path) -> io::Result<File> {
        let file = file_metadata::open_regular(path)?;
        if Self::read(&file)? != self {
            return Err(io::Error::other(
                "File changed outside loom; reload before saving",
            ));
        }
        Ok(file)
    }
}

#[derive(Debug)]
pub(crate) struct Loaded {
    pub text: Rope,
    pub format: Format,
    pub version: Version,
    pub newline: &'static str,
}

pub(crate) fn load(
    path: &Path,
    cancelled: &AtomicBool,
    progress: &AtomicU64,
) -> io::Result<Loaded> {
    let file = file_metadata::open_regular(path)?;
    let version = Version::read(&file)?;
    let mut reader = text::Reader::new(file, None)?;
    let format = reader.format();
    if format.uncertain || reader.is_binary() {
        return Err(io::Error::other(
            "Binary or uncertain encoding; use the viewer or an external editor",
        ));
    }
    let mut builder = RopeBuilder::new();
    let mut chunk = String::with_capacity(64 * 1024);
    let mut counts = [0_u64; 3];
    let mut first = [u64::MAX; 3];
    let mut cr = false;
    while let Some(character) = reader.next()? {
        let ch = character.ch;
        if ch == '\0' || reader.has_replacements() {
            return Err(io::Error::other(
                "Binary content or invalid encoding; editing refused to avoid data loss",
            ));
        }
        let kind = if cr {
            Some(if ch == '\n' { 1 } else { 2 })
        } else if ch == '\n' {
            Some(0)
        } else {
            None
        };
        if let Some(kind) = kind {
            counts[kind] += 1;
            first[kind] = first[kind].min(reader.position());
        }
        cr = ch == '\r';
        chunk.push(ch);
        if chunk.len() >= 64 * 1024 {
            if cancelled.load(Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            builder.append(&chunk);
            chunk.clear();
            progress.store(reader.position(), Ordering::Relaxed);
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    if cr {
        counts[2] += 1;
        first[2] = first[2].min(reader.position());
    }
    builder.append(&chunk);
    if Version::read(reader.get_ref())? != version {
        return Err(io::Error::other("File changed during loading"));
    }
    version.check(path)?;
    progress.store(version.length(), Ordering::Relaxed);
    let max = counts.into_iter().max().unwrap_or(0);
    let preferred = (0..3)
        .filter(|&index| counts[index] == max)
        .min_by_key(|&index| first[index])
        .unwrap_or(0);
    Ok(Loaded {
        text: builder.finish(),
        format,
        version,
        newline: ["\n", "\r\n", "\r"][preferred],
    })
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(crate) fn save(
    path: &Path,
    text: &Rope,
    format: Format,
    expected: Version,
) -> io::Result<Version> {
    let original = expected.check(path)?;
    let permissions = original.metadata()?.permissions();
    if permissions.readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "File is read-only",
        ));
    }
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("File has no parent directory"))?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let (temporary, file) = loop {
        let candidate = parent.join(format!(
            ".loom-save-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => break (Temporary(candidate), file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    let mut output = BufWriter::with_capacity(64 * 1024, file);
    {
        let mut encoder = text::Writer::new(&mut output, format)?;
        for chunk in text.chunks() {
            encoder.write_text(chunk)?;
        }
    }
    output.flush()?;
    #[cfg(unix)]
    access::preserve(&original, output.get_ref())?;
    output.get_ref().sync_all()?;
    // Keep an identity marker from the replacement handle for the next save.
    let version = Version::read(output.get_ref())?;
    drop(output);
    expected.check(path)?;
    replace(&temporary.0, path)?;
    // ReplaceFileW preserves the original creation time, so refresh metadata after replacement.
    let replaced = file_metadata::open_regular(path)?;
    let current = Version::read(&replaced)?;
    #[cfg(windows)]
    if current.identity != version.identity {
        return Err(io::Error::other("File changed immediately after saving"));
    }
    #[cfg(unix)]
    if current != version {
        return Err(io::Error::other("File changed immediately after saving"));
    }
    Ok(current)
}

#[cfg(unix)]
pub(crate) fn replace(from: &Path, to: &Path) -> io::Result<()> {
    fs::rename(from, to)
}

#[cfg(windows)]
pub(crate) fn replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
    let from: Vec<u16> = from.as_os_str().encode_wide().chain(Some(0)).collect();
    let to: Vec<u16> = to.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: paths are NUL-terminated; optional backup and reserved parameters are null.
    if unsafe {
        ReplaceFileW(
            to.as_ptr(),
            from.as_ptr(),
            std::ptr::null(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    } == 0
    {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}
