use std::{
    collections::VecDeque,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use super::cache::{self, CAPACITY, Kind, Record};

#[derive(Debug, Default)]
pub(super) struct Progress {
    pub bytes: AtomicU64,
    pub entries: AtomicU64,
}

#[derive(Debug)]
pub(super) struct Scan {
    pub started: Instant,
    pub root: Record,
    pub records: VecDeque<(PathBuf, Record)>,
    pub indexed: bool,
}

struct Frame {
    path: PathBuf,
    entries: fs::ReadDir,
    bytes: u64,
    complete: bool,
}

fn add(total: &mut u64, value: u64) -> io::Result<()> {
    *total = total
        .checked_add(value)
        .ok_or_else(|| io::Error::other("Directory size overflow"))?;
    Ok(())
}

pub(super) fn scan(
    root: &Path,
    full: bool,
    cancelled: &AtomicBool,
    progress: &Progress,
) -> io::Result<Scan> {
    let started = Instant::now();
    let metadata = fs::symlink_metadata(root)?;
    match cache::kind(&metadata) {
        Kind::File(version) => {
            return Ok(Scan {
                started,
                root: Record::new(version.length, Kind::File(version), true),
                records: VecDeque::new(),
                indexed: true,
            });
        }
        Kind::Excluded => return Err(io::Error::other("Links and special files are not counted")),
        Kind::Directory => {}
    }
    let mut published = started;
    let mut count = 0_u64;
    let mut total = 0_u64;
    let mut records = VecDeque::new();
    let mut indexed = true;
    let mut stack = vec![Frame {
        path: root.to_owned(),
        entries: fs::read_dir(root)?,
        bytes: 0,
        complete: true,
    }];
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Size calculation cancelled",
            ));
        }
        if published.elapsed() >= Duration::from_millis(200) {
            progress.bytes.store(total, Ordering::Relaxed);
            progress.entries.store(count, Ordering::Relaxed);
            published = Instant::now();
        }
        if !full && (count >= 10_000 || started.elapsed() >= Duration::from_millis(500)) {
            progress.bytes.store(total, Ordering::Relaxed);
            progress.entries.store(count, Ordering::Relaxed);
            return Ok(Scan {
                started,
                root: Record::new(total, Kind::Directory, false),
                records: VecDeque::new(),
                indexed: false,
            });
        }
        let frame = stack
            .last_mut()
            .ok_or_else(|| io::Error::other("Missing size traversal frame"))?;
        let Some(entry) = frame.entries.next() else {
            let frame = stack
                .pop()
                .ok_or_else(|| io::Error::other("Missing size traversal frame"))?;
            let mut record = Record::new(frame.bytes, Kind::Directory, frame.complete);
            record.bounded = !full && frame.complete;
            record.unlimited = full;
            if let Some(parent) = stack.last_mut() {
                add(&mut parent.bytes, frame.bytes)?;
                parent.complete &= frame.complete;
                remember(&mut records, &mut indexed, frame.path, record);
                continue;
            }
            progress.bytes.store(total, Ordering::Relaxed);
            progress.entries.store(count, Ordering::Relaxed);
            return Ok(Scan {
                started,
                root: record,
                records,
                indexed,
            });
        };
        count = count.saturating_add(1);
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                frame.complete = false;
                continue;
            }
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                frame.complete = false;
                continue;
            }
        };
        match cache::kind(&metadata) {
            Kind::Directory => match fs::read_dir(&path) {
                Ok(entries) => stack.push(Frame {
                    path,
                    entries,
                    bytes: 0,
                    complete: true,
                }),
                Err(_) => frame.complete = false,
            },
            kind => {
                let bytes = if let Kind::File(version) = kind {
                    version.length
                } else {
                    0
                };
                add(&mut total, bytes)?;
                add(&mut frame.bytes, bytes)?;
                remember(
                    &mut records,
                    &mut indexed,
                    path,
                    Record::new(bytes, kind, true),
                );
            }
        }
    }
}

fn remember(
    records: &mut VecDeque<(PathBuf, Record)>,
    indexed: &mut bool,
    path: PathBuf,
    record: Record,
) {
    if records.len() >= CAPACITY - 1 {
        records.pop_front();
        *indexed = false;
    }
    records.push_back((path, record));
}

#[derive(Debug)]
pub(super) struct Change {
    pub path: PathBuf,
    pub observed: Instant,
    pub record: Option<Record>,
    pub subtree: Option<Scan>,
}

pub(super) fn inspect(
    paths: Vec<(PathBuf, Option<Kind>)>,
    cancelled: &AtomicBool,
    progress: &Progress,
) -> io::Result<Vec<Change>> {
    let mut changes = Vec::new();
    let started = Instant::now();
    let mut examined = 0;
    for (path, previous) in paths {
        if examined >= 10_000 || started.elapsed() >= Duration::from_millis(500) {
            return Err(io::Error::other("Change batch needs a bounded rescan"));
        }
        examined += 1;
        if cancelled.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        let observed = Instant::now();
        let record = match fs::symlink_metadata(&path) {
            Ok(metadata) => match cache::kind(&metadata) {
                Kind::Directory => {
                    if previous == Some(Kind::Directory) {
                        return Err(io::Error::other("Directory contents need verification"));
                    }
                    let subtree = scan(&path, false, cancelled, progress)?;
                    examined += progress.entries.load(Ordering::Relaxed);
                    changes.push(Change {
                        path,
                        observed,
                        record: Some(subtree.root.clone()),
                        subtree: Some(subtree),
                    });
                    continue;
                }
                kind => {
                    let bytes = if let Kind::File(version) = kind {
                        version.length
                    } else {
                        0
                    };
                    Some(Record::new(bytes, kind, true))
                }
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        changes.push(Change {
            path,
            observed,
            record,
            subtree: None,
        });
    }
    Ok(changes)
}

pub(super) fn progress() -> Arc<Progress> {
    Arc::new(Progress::default())
}
