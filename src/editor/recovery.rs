mod journal;

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, SyncSender},
};

use ropey::Rope;

use super::storage::{self, Version};
use crate::{file_metadata, text::Format};
pub(crate) use journal::{Candidate, Draft};

#[derive(Debug, Clone)]
pub(crate) struct Snapshot {
    pub path: PathBuf,
    pub text: Rope,
    pub format: Format,
    pub version: Version,
    pub newline: &'static str,
    pub revision: u64,
    pub dirty: bool,
}

pub(crate) fn directory() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os("LOOM_RECOVERY_DIR") {
        return std::path::absolute(PathBuf::from(path));
    }
    dirs::data_local_dir()
        .map(|path| path.join("loom").join("recovery"))
        .ok_or_else(|| io::Error::other("Cannot locate recovery data directory"))
}

#[derive(Debug)]
pub(crate) struct Client {
    requests: SyncSender<(u64, Snapshot)>,
    results: Receiver<(u64, io::Result<()>)>,
    pending: Option<(u64, Snapshot)>,
    generation: u64,
    acknowledged: u64,
    thread: Option<std::thread::JoinHandle<()>>,
    pub notice: Option<String>,
}

impl Client {
    pub fn start() -> io::Result<Self> {
        let directory = directory()?;
        let (requests, incoming) = mpsc::sync_channel::<(u64, Snapshot)>(1);
        let (outgoing, results) = mpsc::sync_channel(1);
        let thread = std::thread::Builder::new()
            .name("loom-recovery".into())
            .spawn(move || {
                let mut writer = journal::Writer::new(directory);
                while let Ok((id, snapshot)) = incoming.recv() {
                    let result = writer.persist(&snapshot);
                    if outgoing.send((id, result)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            requests,
            results,
            pending: None,
            generation: 0,
            acknowledged: 0,
            thread: Some(thread),
            notice: None,
        })
    }
    pub fn submit(&mut self, snapshot: Snapshot) -> u64 {
        self.generation += 1;
        self.pending = Some((self.generation, snapshot));
        self.flush();
        self.generation
    }
    fn worker_failed(&mut self) {
        self.pending = None;
        self.acknowledged = self.generation;
        self.notice = Some("Recovery unavailable: worker stopped".into());
    }
    fn flush(&mut self) {
        if let Some(request) = self.pending.take() {
            match self.requests.try_send(request) {
                Ok(()) => {}
                Err(mpsc::TrySendError::Full(request)) => self.pending = Some(request),
                Err(mpsc::TrySendError::Disconnected(_)) => self.worker_failed(),
            }
        }
    }
    pub fn poll(&mut self) -> bool {
        self.flush();
        let mut changed = false;
        loop {
            match self.results.try_recv() {
                Ok((id, result)) => {
                    self.acknowledged = self.acknowledged.max(id);
                    if id == self.generation {
                        self.notice = result
                            .err()
                            .map(|error| format!("Recovery unavailable: {error}"));
                        changed = true;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    changed |= self.acknowledged < self.generation;
                    self.worker_failed();
                    break;
                }
            }
        }
        changed
    }
    pub fn finished(&self, id: u64) -> bool {
        self.acknowledged >= id
    }
    pub fn finish(mut self, snapshot: Snapshot) -> io::Result<()> {
        let id = self.submit(snapshot);
        let mut result = self
            .notice
            .as_ref()
            .map_or(Ok(()), |notice| Err(io::Error::other(notice.clone())));
        while self.acknowledged < id {
            self.flush();
            let (done, completion) = self.results.recv().map_err(io::Error::other)?;
            self.acknowledged = self.acknowledged.max(done);
            if done == id {
                result = completion;
            }
        }
        drop(self.requests);
        if let Some(thread) = self.thread.take() {
            thread
                .join()
                .map_err(|_| io::Error::other("Recovery worker panicked"))?;
        }
        result
    }
}

pub(crate) fn scan(
    root: &Path,
    cancelled: &std::sync::atomic::AtomicBool,
) -> io::Result<Vec<Candidate>> {
    let directory = directory()?;
    let entries = match fs::read_dir(&directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut candidates = Vec::new();
    for entry in entries {
        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let path = entry?.path();
        if path
            .extension()
            .is_none_or(|extension| extension != "journal")
        {
            continue;
        }
        if let Ok(Some(candidate)) = journal::inspect(&path, cancelled)
            && candidate.original.starts_with(root)
        {
            candidates.push(candidate);
        }
    }
    candidates.sort_by(|left, right| {
        left.original
            .cmp(&right.original)
            .then(left.journal.cmp(&right.journal))
    });
    Ok(candidates)
}

pub(crate) fn restore(
    candidate: &Candidate,
    cancelled: &std::sync::atomic::AtomicBool,
) -> io::Result<(Draft, storage::Loaded)> {
    let draft = journal::read(candidate, cancelled)?;
    draft.source().check(&candidate.original).map_err(|error| {
        io::Error::other(format!(
            "Original changed or is unavailable; export a UTF-8 copy instead: {error}"
        ))
    })?;
    let loaded = storage::Loaded {
        text: draft.text.clone(),
        format: draft.format(),
        version: draft.source(),
        newline: draft.newline()?,
    };
    Ok((draft, loaded))
}

pub(crate) fn discard(candidate: &Candidate) -> io::Result<()> {
    let file = open_locked(&candidate.journal)?
        .ok_or_else(|| io::Error::other("Recovery is open in another process"))?;
    fs::remove_file(&candidate.journal)?;
    drop(file);
    if let Some(parent) = candidate.journal.parent() {
        journal::sync_directory(parent)?;
    }
    Ok(())
}

pub(crate) fn export(
    candidate: &Candidate,
    cancelled: &std::sync::atomic::AtomicBool,
) -> io::Result<(Draft, PathBuf)> {
    let draft = journal::read(candidate, cancelled)?;
    let directory = directory()?;
    let parent = candidate.original.parent().unwrap_or(&directory);
    let mut last_error = None;
    for parent in [parent, &directory] {
        if parent == directory {
            journal::create_directory(parent)?;
        }
        let id = journal::unique();
        let temporary = parent.join(format!(".loom-export-{id}.tmp"));
        let target = parent.join(format!("recovered-{id}.txt"));
        let result = (|| {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&temporary)?;
            {
                let mut output = io::BufWriter::new(&mut file);
                {
                    let mut writer = crate::text::Writer::new(&mut output, Format::default())?;
                    for chunk in draft.text.chunks() {
                        if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                            return Err(io::ErrorKind::Interrupted.into());
                        }
                        writer.write_text(chunk)?;
                    }
                }
                use io::Write;
                output.flush()?;
            }
            file.sync_all()?;
            drop(file);
            if cancelled.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            crate::files::rename_no_replace(&temporary, &target)?;
            journal::sync_directory(parent)?;
            Ok::<_, io::Error>(target.clone())
        })();
        let _ = fs::remove_file(&temporary);
        match result {
            Ok(path) => return Ok((draft, path)),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => return Err(error),
            Err(error) => last_error = Some(error),
        }
    }
    Err(last_error.unwrap_or_else(|| io::Error::other("Cannot export recovery")))
}

pub(crate) fn open_locked(path: &Path) -> io::Result<Option<fs::File>> {
    let file = file_metadata::open_regular(path)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}
