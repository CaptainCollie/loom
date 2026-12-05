use std::{
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::{SystemTime, UNIX_EPOCH},
};

use crc32fast::Hasher;
use ropey::{Rope, RopeSlice};
use serde::{Deserialize, Serialize};

use super::Snapshot;
use crate::{
    editor::storage::{self, Version},
    text::Format,
};

const MAGIC: &[u8; 8] = b"LOOMREC1";
const COMMIT: u32 = 0x4c4d5231;
const MAX_HEADER: usize = 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
enum NativePath {
    Unix(Vec<u8>),
    Windows(Vec<u16>),
}
impl NativePath {
    fn encode(path: &Path) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            Self::Unix(path.as_os_str().as_bytes().to_vec())
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            Self::Windows(path.as_os_str().encode_wide().collect())
        }
    }
    fn decode(&self) -> io::Result<PathBuf> {
        let path = match self {
            #[cfg(unix)]
            Self::Unix(bytes) => {
                use std::os::unix::ffi::OsStringExt;
                PathBuf::from(std::ffi::OsString::from_vec(bytes.clone()))
            }
            #[cfg(windows)]
            Self::Windows(units) => {
                use std::os::windows::ffi::OsStringExt;
                PathBuf::from(std::ffi::OsString::from_wide(units))
            }
            _ => return Err(io::Error::other("Recovery belongs to another platform")),
        };
        if !path.is_absolute() {
            return Err(io::Error::other("Recovery source must be absolute"));
        }
        Ok(path)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Metadata {
    path: NativePath,
    format: Format,
    source: Version,
    newline: String,
    revision: u64,
    dirty: bool,
    sequence: u64,
    before: usize,
    after: usize,
    start: usize,
    removed: usize,
}
impl Metadata {
    fn new(
        snapshot: &Snapshot,
        sequence: u64,
        before: usize,
        start: usize,
        removed: usize,
    ) -> Self {
        Self {
            path: NativePath::encode(&snapshot.path),
            format: snapshot.format,
            source: snapshot.version,
            newline: snapshot.newline.into(),
            revision: snapshot.revision,
            dirty: snapshot.dirty,
            sequence,
            before,
            after: snapshot.text.len_chars(),
            start,
            removed,
        }
    }
    fn newline(&self) -> io::Result<&'static str> {
        match self.newline.as_str() {
            "\n" => Ok("\n"),
            "\r\n" => Ok("\r\n"),
            "\r" => Ok("\r"),
            _ => Err(io::Error::other("Invalid recovery line ending")),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Candidate {
    pub journal: PathBuf,
    pub original: PathBuf,
}

#[derive(Debug)]
pub(crate) struct Draft {
    file: File,
    path: PathBuf,
    metadata: Metadata,
    pub text: Rope,
}
impl Draft {
    pub fn source(&self) -> Version {
        self.metadata.source
    }
    pub fn format(&self) -> Format {
        self.metadata.format
    }
    pub fn newline(&self) -> io::Result<&'static str> {
        self.metadata.newline()
    }
    pub fn discard(self) -> io::Result<()> {
        let parent = self.path.parent().map(Path::to_owned);
        fs::remove_file(&self.path)?;
        drop(self.file);
        if let Some(parent) = parent {
            sync_directory(&parent)?;
        }
        Ok(())
    }
}

pub(super) fn unique() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        "{}-{}-{}",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos(),
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

pub(super) fn sync_directory(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        File::open(path)?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

pub(super) fn create_directory(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

#[derive(Default)]
pub(super) struct Writer {
    directory: PathBuf,
    path: Option<PathBuf>,
    file: Option<File>,
    previous: Rope,
    valid_length: u64,
    sequence: u64,
}

impl Writer {
    pub fn new(directory: PathBuf) -> Self {
        Self {
            directory,
            ..Self::default()
        }
    }
    fn create(&mut self) -> io::Result<()> {
        create_directory(&self.directory)?;
        let path = self.directory.join(format!("{}.journal", unique()));
        let mut file = create_file(&path)?;
        file.write_all(MAGIC)?;
        self.path = Some(path);
        self.file = Some(file);
        self.valid_length = MAGIC.len() as u64;
        self.sequence = 0;
        self.previous = Rope::new();
        Ok(())
    }
    pub fn persist(&mut self, snapshot: &Snapshot) -> io::Result<()> {
        if !snapshot.dirty {
            if self.file.is_none() {
                return Ok(());
            }
            let mut metadata = Metadata::new(
                snapshot,
                self.sequence + 1,
                self.previous.len_chars(),
                self.previous.len_chars(),
                0,
            );
            metadata.after = self.previous.len_chars();
            self.append(&metadata, Rope::new().slice(..))?;
            self.file.take();
            if let Some(path) = self.path.take() {
                fs::remove_file(path)?;
                sync_directory(&self.directory)?;
            }
            self.previous = Rope::new();
            return Ok(());
        }
        if self.file.is_none() {
            self.create()?;
        }
        let prefix = self
            .previous
            .chars()
            .zip(snapshot.text.chars())
            .take_while(|(left, right)| left == right)
            .count();
        let suffix = self
            .previous
            .chars_at(self.previous.len_chars())
            .reversed()
            .take(self.previous.len_chars() - prefix)
            .zip(
                snapshot
                    .text
                    .chars_at(snapshot.text.len_chars())
                    .reversed()
                    .take(snapshot.text.len_chars() - prefix),
            )
            .take_while(|(left, right)| left == right)
            .count();
        let metadata = Metadata::new(
            snapshot,
            self.sequence + 1,
            self.previous.len_chars(),
            prefix,
            self.previous.len_chars() - prefix - suffix,
        );
        self.append(
            &metadata,
            snapshot
                .text
                .slice(prefix..snapshot.text.len_chars() - suffix),
        )?;
        self.previous = snapshot.text.clone();
        let threshold =
            (64 * 1024 * 1024_u64).max((snapshot.text.len_bytes() as u64).saturating_mul(2));
        if self.valid_length > threshold {
            self.compact(snapshot)?;
        }
        Ok(())
    }
    fn append(&mut self, metadata: &Metadata, inserted: RopeSlice<'_>) -> io::Result<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("Missing recovery file"))?;
        file.set_len(self.valid_length)?;
        file.seek(SeekFrom::Start(self.valid_length))?;
        let length = write_frame(file, metadata, inserted)?;
        sync_directory(&self.directory)?;
        self.valid_length = length;
        self.sequence = metadata.sequence;
        Ok(())
    }
    fn compact(&mut self, snapshot: &Snapshot) -> io::Result<()> {
        let path = self
            .path
            .as_ref()
            .ok_or_else(|| io::Error::other("Missing recovery path"))?;
        let temporary = self.directory.join(format!("{}.tmp", unique()));
        let result = (|| {
            let mut file = create_file(&temporary)?;
            file.write_all(MAGIC)?;
            let metadata = Metadata::new(snapshot, 1, 0, 0, 0);
            let length = write_frame(&mut file, &metadata, snapshot.text.slice(..))?;
            storage::replace(&temporary, path)?;
            self.file = Some(file);
            self.valid_length = length;
            self.sequence = 1;
            sync_directory(&self.directory)?;
            Ok(())
        })();
        let _ = fs::remove_file(&temporary);
        result
    }
}

fn create_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    file.try_lock().map_err(io::Error::other)?;
    Ok(file)
}

fn write_frame(file: &mut File, metadata: &Metadata, inserted: RopeSlice<'_>) -> io::Result<u64> {
    let metadata = serde_json::to_vec(metadata).map_err(io::Error::other)?;
    if metadata.len() > MAX_HEADER {
        return Err(io::Error::other("Recovery header too large"));
    }
    let header = (metadata.len() as u32).to_le_bytes();
    let payload = (inserted.len_bytes() as u64).to_le_bytes();
    let mut crc = Hasher::new();
    crc.update(&header);
    crc.update(&payload);
    crc.update(&metadata);
    let mut output = BufWriter::with_capacity(64 * 1024, &mut *file);
    output.write_all(&header)?;
    output.write_all(&payload)?;
    output.write_all(&metadata)?;
    for chunk in inserted.chunks() {
        crc.update(chunk.as_bytes());
        output.write_all(chunk.as_bytes())?;
    }
    output.write_all(&crc.finalize().to_le_bytes())?;
    output.write_all(&COMMIT.to_le_bytes())?;
    output.flush()?;
    drop(output);
    file.sync_all()?;
    file.stream_position()
}

fn start(file: &mut File) -> io::Result<()> {
    let mut magic = [0; 8];
    file.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(io::Error::other("Unknown recovery format"));
    }
    Ok(())
}

struct Header {
    metadata: Metadata,
    bytes: Vec<u8>,
    payload: u64,
    lengths: [u8; 12],
}
fn header(file: &mut File) -> io::Result<Option<Header>> {
    let mut lengths = [0; 12];
    match file.read_exact(&mut lengths) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let meta_len = u32::from_le_bytes(lengths[..4].try_into().map_err(io::Error::other)?) as usize;
    let payload = u64::from_le_bytes(lengths[4..].try_into().map_err(io::Error::other)?);
    let remaining = file
        .metadata()?
        .len()
        .saturating_sub(file.stream_position()?);
    if meta_len > MAX_HEADER
        || (meta_len as u64).saturating_add(payload).saturating_add(8) > remaining
    {
        return Ok(None);
    }
    let mut bytes = vec![0; meta_len];
    file.read_exact(&mut bytes)?;
    let metadata: Metadata = serde_json::from_slice(&bytes).map_err(io::Error::other)?;
    metadata.newline()?;
    use crate::text::Encoding;
    let bom = match metadata.format.encoding {
        Encoding::Utf8 => 3,
        Encoding::Utf16Le | Encoding::Utf16Be => 2,
        _ => 0,
    };
    if metadata.format.uncertain || (metadata.format.bom != 0 && metadata.format.bom != bom) {
        return Err(io::Error::other("Invalid recovery encoding"));
    }
    Ok(Some(Header {
        metadata,
        bytes,
        payload,
        lengths,
    }))
}

pub(super) fn inspect(path: &Path, cancelled: &AtomicBool) -> io::Result<Option<Candidate>> {
    let Some(mut file) = super::open_locked(path)? else {
        return Ok(None);
    };
    start(&mut file)?;
    let mut latest = None;
    let mut sequence = 0;
    let mut chars = 0;
    while let Ok(Some(Header {
        metadata,
        bytes,
        payload,
        lengths,
    })) = header(&mut file)
    {
        if cancelled.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if metadata.sequence != sequence + 1
            || metadata.before != chars
            || metadata.start > chars
            || metadata.removed > chars - metadata.start
        {
            break;
        }
        let mut crc = Hasher::new();
        crc.update(&lengths);
        crc.update(&bytes);
        let mut input = CheckedReader {
            cancelled,
            input: (&mut file).take(payload),
            crc,
        };
        io::copy(&mut input, &mut io::sink())?;
        let crc = input.crc.finalize();
        let mut footer = [0; 8];
        file.read_exact(&mut footer)?;
        if u32::from_le_bytes(footer[..4].try_into().map_err(io::Error::other)?) != crc
            || u32::from_le_bytes(footer[4..].try_into().map_err(io::Error::other)?) != COMMIT
        {
            break;
        }
        sequence = metadata.sequence;
        chars = metadata.after;
        latest = Some(metadata);
    }
    let Some(metadata) = latest.filter(|metadata| metadata.dirty) else {
        return Ok(None);
    };
    Ok(Some(Candidate {
        journal: path.to_owned(),
        original: metadata.path.decode()?,
    }))
}

struct CheckedReader<'a, R> {
    cancelled: &'a AtomicBool,
    input: R,
    crc: Hasher,
}
impl<R: Read> Read for CheckedReader<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = self.input.read(output)?;
        self.crc.update(&output[..n]);
        Ok(n)
    }
}

pub(super) fn read(candidate: &Candidate, cancelled: &AtomicBool) -> io::Result<Draft> {
    let mut file = super::open_locked(&candidate.journal)?
        .ok_or_else(|| io::Error::other("Recovery is open in another loom process"))?;
    start(&mut file)?;
    let mut text = Rope::new();
    let mut latest = None;
    let mut sequence = 0;
    while let Ok(Some(Header {
        metadata,
        bytes,
        payload,
        lengths,
    })) = header(&mut file)
    {
        if cancelled.load(Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        if metadata.sequence != sequence + 1
            || metadata.before != text.len_chars()
            || metadata.start > text.len_chars()
            || metadata.removed > text.len_chars() - metadata.start
        {
            break;
        }
        let mut crc = Hasher::new();
        crc.update(&lengths);
        crc.update(&bytes);
        let mut input = CheckedReader {
            cancelled,
            input: (&mut file).take(payload),
            crc,
        };
        let inserted = match Rope::from_reader(&mut input) {
            Ok(text) => text,
            Err(_) => break,
        };
        let crc = input.crc.finalize();
        let mut footer = [0; 8];
        file.read_exact(&mut footer)?;
        if u32::from_le_bytes(footer[..4].try_into().map_err(io::Error::other)?) != crc
            || u32::from_le_bytes(footer[4..].try_into().map_err(io::Error::other)?) != COMMIT
        {
            break;
        }
        if text.len_chars() - metadata.removed + inserted.len_chars() != metadata.after {
            break;
        }
        let tail = text.split_off(metadata.start + metadata.removed);
        text.remove(metadata.start..);
        text.append(inserted);
        text.append(tail);
        sequence = metadata.sequence;
        latest = Some(metadata);
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err(io::ErrorKind::Interrupted.into());
    }
    let metadata = latest
        .filter(|metadata| metadata.dirty)
        .ok_or_else(|| io::Error::other("No complete unsaved recovery frame"))?;
    if metadata.path.decode()? != candidate.original {
        return Err(io::Error::other("Recovery path changed"));
    }
    Ok(Draft {
        file,
        path: candidate.journal.clone(),
        metadata,
        text,
    })
}
