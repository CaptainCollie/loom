use std::{fs, path::PathBuf};

use tokio::task::{JoinError, JoinHandle};

use super::{App, Mode};
use crate::{
    git::diff::{ComparisonMode, ReaderTarget},
    viewer::{ContentVersion, FileVersion},
};

#[derive(Debug)]
struct Job {
    path: PathBuf,
    session: u64,
    task: JoinHandle<std::io::Result<FileVersion>>,
    cancelled: bool,
}

#[derive(Debug, Default)]
pub(super) struct FileRefresh {
    active: Option<Job>,
}

pub(super) struct Completion {
    path: PathBuf,
    session: u64,
    result: Result<std::io::Result<FileVersion>, JoinError>,
    cancelled: bool,
}

impl FileRefresh {
    pub(super) fn cancel(&mut self) {
        if let Some(job) = &mut self.active {
            job.cancelled = true;
        }
    }

    pub(super) async fn next(&mut self) -> Completion {
        let Some(job) = &mut self.active else {
            return std::future::pending().await;
        };
        let result = (&mut job.task).await;
        let completion = Completion {
            path: job.path.clone(),
            session: job.session,
            result,
            cancelled: job.cancelled,
        };
        self.active = None;
        completion
    }

    pub(super) async fn shutdown(&mut self) -> Result<(), JoinError> {
        self.cancel();
        if let Some(job) = self.active.take() {
            let _ = job.task.await?;
        }
        Ok(())
    }
}

impl App {
    pub(super) fn request_file_refresh(&mut self) {
        if self.exit || self.file_refresh.active.is_some() {
            return;
        }
        let Mode::Read(reader) = &self.mode else {
            return;
        };
        if reader.comparison_mode == ComparisonMode::Staged && reader.target == ReaderTarget::File {
            return;
        }
        let path = reader.viewer.path.clone();
        let input = path.clone();
        let task = tokio::task::spawn_blocking(move || {
            let metadata = fs::symlink_metadata(input)?;
            if !metadata.is_file() {
                return Err(std::io::Error::other("Only regular files can be viewed"));
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if metadata.file_attributes() & 0x400 != 0 {
                    return Err(std::io::Error::other(
                        "Links and reparse points cannot be viewed",
                    ));
                }
            }
            Ok(FileVersion::from_metadata(&metadata))
        });
        self.file_refresh.active = Some(Job {
            path,
            session: reader.session,
            task,
            cancelled: false,
        });
    }

    pub(super) fn apply_file_refresh(&mut self, completion: Completion) {
        let Mode::Read(reader) = &mut self.mode else {
            return;
        };
        if self.exit
            || completion.cancelled
            || reader.session != completion.session
            || reader.viewer.path != completion.path
            || (reader.comparison_mode == ComparisonMode::Staged
                && reader.target == ReaderTarget::File)
        {
            return;
        }
        if reader.target == ReaderTarget::Deleted
            && matches!(&completion.result, Ok(Err(error)) if error.kind() == std::io::ErrorKind::NotFound)
        {
            if reader.viewer.invalidated {
                let Some(session) = self.reader_session.checked_add(1) else {
                    reader
                        .viewer
                        .invalidate("Reader session counter exhausted".into());
                    return;
                };
                reader.clear_snapshot_content();
                if !reader.viewer.invalidated {
                    reader.session = session;
                    self.reader_session = session;
                    reader.comparison = None;
                    reader.open_deletion = false;
                    reader.diff_watch = super::file_diff::DiffWatch::default();
                    reader.diff = super::file_diff::DiffState::Waiting;
                    self.diff_jobs.cancel();
                    self.diff_probes.cancel();
                }
            }
            return;
        }
        let result = completion
            .result
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
        let changed = match result {
            Ok(version) => {
                reader.viewer.invalidated
                    || reader.target == ReaderTarget::Deleted
                    || reader.viewer.needs_reload()
                    || reader
                        .viewer
                        .page
                        .as_ref()
                        .is_some_and(|page| page.version != ContentVersion::File(version))
            }
            Err(error) => {
                reader
                    .viewer
                    .invalidate(format!("{error}. Waiting for file to become available."));
                reader.comparison = None;
                self.diff_jobs.cancel();
                self.diff_probes.cancel();
                return;
            }
        };
        if !changed {
            return;
        }
        reader.comparison = None;
        self.diff_jobs.cancel();
        self.diff_probes.cancel();
        let Some(session) = self.reader_session.checked_add(1) else {
            reader
                .viewer
                .invalidate("Reader session counter exhausted".into());
            return;
        };
        match reader.viewer.reopen() {
            Ok(()) => {
                reader.target = ReaderTarget::File;
                reader.comparison_mode = ComparisonMode::WorkingTree;
                reader.pending_staged = None;
                reader.open_deletion = false;
                self.reader_session = session;
                reader.session = session;
                reader.diff_watch = super::file_diff::DiffWatch::default();
                reader.diff = super::file_diff::DiffState::Waiting;
            }
            Err(error) => reader
                .viewer
                .invalidate(format!("{error}. Waiting for file to become available.")),
        }
    }
}
