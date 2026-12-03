use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use tokio::task::{JoinError, JoinHandle};

mod probe;
pub(super) use probe::ProbeJobs;

use super::{App, Mode};
use crate::{
    git::diff::{
        ComparisonMode, DiffBasis, DiffCalculation, DiffOutcome, DiffSkipReason, FileDiff,
        ReaderTarget, collect_file_diff,
    },
    viewer::{ContentVersion, Snapshot},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DiffRequest {
    key: ReaderKey,
    generation: u64,
    basis: Box<DiffBasis>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReaderKey {
    path: PathBuf,
    version: ContentVersion,
    session: u64,
    mode: ComparisonMode,
    target: ReaderTarget,
}

impl ReaderKey {
    fn matches(&self, reader: &super::reader::Reader) -> bool {
        reader.session == self.session
            && reader.comparison_mode == self.mode
            && reader.target == self.target
            && reader.viewer.path == self.path
            && !reader.viewer.invalidated
            && reader.viewer.page.as_ref().is_some_and(|page| {
                page.version == self.version && page.format.byte_compatible() && !page.replacements
            })
    }
}

#[derive(Debug, Default)]
pub(super) struct DiffWatch {
    pub(super) generation: u64,
    pub(super) message: Option<String>,
    pub(super) version: Option<ContentVersion>,
    basis: Option<Box<DiffBasis>>,
}

#[derive(Debug)]
pub(super) enum DiffState {
    Waiting,
    Loading(DiffRequest),
    Ready(Box<FileDiff>),
    Skipped(DiffSkipReason),
    Failed(String),
}

impl DiffState {
    pub(super) fn message(&self) -> Option<&str> {
        match self {
            Self::Waiting => None,
            Self::Loading(_) => Some("Git diff: loading"),
            Self::Ready(_) => None,
            Self::Failed(message) => Some(message),
            Self::Skipped(reason) => match reason {
                DiffSkipReason::NoRepository | DiffSkipReason::Ignored => None,
                DiffSkipReason::Conflict => Some("Git diff: unresolved conflict"),
                DiffSkipReason::UnsupportedFile => Some("Git diff: unsupported file type"),
                DiffSkipReason::Binary => Some("Git diff: binary file"),
                DiffSkipReason::UnsupportedEncoding => Some("Git diff: unsupported encoding"),
                DiffSkipReason::TooLarge => Some("Git diff: file too large"),
            },
        }
    }
}

#[derive(Debug)]
struct Job {
    request: DiffRequest,
    task: JoinHandle<anyhow::Result<DiffCalculation>>,
    interrupt: Arc<AtomicBool>,
}

impl Job {
    fn start(request: DiffRequest) -> Self {
        let interrupt = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&interrupt);
        let input = request.clone();
        let task = tokio::task::spawn_blocking(move || {
            collect_file_diff(
                &input.key.path,
                input.key.version,
                input.generation,
                &input.basis,
                input.key.mode,
                input.key.target,
                &flag,
            )
        });
        Self {
            request,
            task,
            interrupt,
        }
    }

    fn cancel(&self) {
        self.interrupt.store(true, Ordering::Relaxed);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub(super) struct Completion {
    request: DiffRequest,
    result: Result<anyhow::Result<DiffCalculation>, JoinError>,
}

#[derive(Debug, Default)]
pub(super) struct DiffJobs {
    active: Option<Job>,
    pending: Option<DiffRequest>,
}

impl DiffJobs {
    fn request(&mut self, request: DiffRequest) {
        if let Some(active) = &self.active {
            if active.request == request && !active.interrupt.load(Ordering::Relaxed) {
                return;
            }
            active.cancel();
            self.pending = Some(request);
        } else {
            self.active = Some(Job::start(request));
        }
    }

    pub(super) fn cancel(&mut self) {
        self.pending = None;
        if let Some(active) = &self.active {
            active.cancel();
        }
    }

    pub(super) async fn next(&mut self) -> Completion {
        let Some(active) = &mut self.active else {
            return std::future::pending().await;
        };
        let request = active.request.clone();
        let result = (&mut active.task).await;
        self.active = self.pending.take().map(Job::start);
        Completion { request, result }
    }

    pub(super) async fn shutdown(&mut self) -> Result<(), JoinError> {
        self.cancel();
        if let Some(mut active) = self.active.take() {
            // The cancelled calculation may return an error; task panics are still reported.
            let _ = (&mut active.task).await?;
        }
        Ok(())
    }
}

impl App {
    pub(super) fn sync_reader_diff(&mut self) {
        if self.exit {
            self.diff_jobs.cancel();
            self.diff_probes.cancel();
            return;
        }
        let Mode::Read(reader) = &mut self.mode else {
            self.file_refresh.cancel();
            self.diff_jobs.cancel();
            self.diff_probes.cancel();
            return;
        };
        if reader.viewer.invalidated {
            reader.diff_watch.message = None;
            reader.comparison = None;
            reader.diff = DiffState::Waiting;
            self.diff_jobs.cancel();
            self.diff_probes.cancel();
            return;
        }
        let Some(page) = &reader.viewer.page else {
            return;
        };
        if !page.format.byte_compatible() || page.replacements {
            reader.diff = DiffState::Skipped(DiffSkipReason::UnsupportedEncoding);
            reader.diff_watch.basis = None;
            self.diff_jobs.cancel();
            self.diff_probes.cancel();
            return;
        }
        if reader.diff_watch.version != Some(page.version) {
            reader.diff_watch.message = None;
            reader.comparison = None;
            reader.diff = DiffState::Waiting;
            reader.diff_watch.version = Some(page.version);
            reader.diff_watch.basis = None;
            self.diff_jobs.cancel();
            self.diff_probes.cancel();
            self.request_reader_probe();
        }
    }

    pub(super) fn request_reader_probe(&mut self) {
        if self.exit {
            return;
        }
        let Mode::Read(reader) = &mut self.mode else {
            return;
        };
        if (reader.comparison_mode == ComparisonMode::Staged
            || reader.target == ReaderTarget::Deleted)
            && reader.viewer.needs_reload()
        {
            reader.viewer.load(reader.viewer.view());
            return;
        }
        if reader.viewer.invalidated {
            return;
        }
        let Some(page) = &reader.viewer.page else {
            return;
        };
        if !page.format.byte_compatible() || page.replacements {
            return;
        }
        self.diff_probes.start(
            ReaderKey {
                path: reader.viewer.path.clone(),
                version: page.version,
                session: reader.session,
                mode: reader.comparison_mode,
                target: reader.target,
            },
            reader.diff_watch.generation,
        );
    }

    pub(super) fn apply_reader_probe(&mut self, completion: probe::Completion) {
        let Mode::Read(reader) = &mut self.mode else {
            return;
        };
        if self.exit
            || completion.cancelled
            || !completion.key.matches(reader)
            || completion.generation != reader.diff_watch.generation
        {
            return;
        }
        let result = completion
            .result
            .map_err(|error| format!("Git index check task failed: {error}"))
            .and_then(|result| {
                result.map_err(|error| format!("Git index check failed: {error:#}"))
            });
        let basis = match result {
            Ok(basis) => basis,
            Err(message) => {
                if reader.comparison_mode == ComparisonMode::Staged
                    && reader.pending_staged.is_none()
                {
                    reader.clear_snapshot_content();
                }
                reader.diff_watch.message = None;
                reader.comparison = None;
                reader.diff_watch.basis = None;
                reader.diff = DiffState::Failed(message);
                self.diff_jobs.cancel();
                return;
            }
        };
        if reader.diff_watch.basis.as_deref() == Some(&basis)
            && matches!(
                reader.diff,
                DiffState::Ready(_) | DiffState::Skipped(_) | DiffState::Loading(_)
            )
        {
            return;
        }
        reader.comparison = None;
        reader.diff_watch.message = None;
        self.diff_jobs.cancel();
        let Some(generation) = reader.diff_watch.generation.checked_add(1) else {
            reader.diff = DiffState::Failed("Diff generation counter exhausted".into());
            return;
        };
        reader.diff_watch.generation = generation;
        reader.diff_watch.basis = Some(Box::new(basis.clone()));
        let request = DiffRequest {
            key: completion.key,
            generation,
            basis: Box::new(basis),
        };
        reader.diff = DiffState::Loading(request.clone());
        self.diff_jobs.request(request);
    }

    pub(super) fn apply_reader_diff(&mut self, completion: Completion) {
        let Mode::Read(reader) = &mut self.mode else {
            return;
        };
        let request = completion.request;
        if self.exit
            || !request.key.matches(reader)
            || reader.diff_watch.generation != request.generation
            || reader.diff_watch.basis.as_deref() != Some(request.basis.as_ref())
            || !matches!(&reader.diff, DiffState::Loading(current) if *current == request)
        {
            return;
        }
        reader.diff = match completion.result {
            Ok(Ok(DiffCalculation::NoDeletion)) => {
                self.mode = Mode::Navigation;
                self.require_git_refresh();
                self.refresh_tree();
                return;
            }
            Ok(Ok(DiffCalculation::BasisChanged)) => {
                reader.diff_watch.message = None;
                reader.comparison = None;
                reader.diff_watch.basis = None;
                DiffState::Waiting
            }
            Ok(Ok(DiffCalculation::Complete { basis, outcome })) => {
                if basis != request.basis {
                    return;
                }
                match outcome {
                    DiffOutcome::Ready(diff) => {
                        let expected_version = if request.key.mode == ComparisonMode::Staged
                            || request.key.target == ReaderTarget::Deleted
                        {
                            ContentVersion::Snapshot(request.generation)
                        } else {
                            request.key.version
                        };
                        if diff.path != request.key.path
                            || diff.version != expected_version
                            || diff.request_id != request.generation
                        {
                            return;
                        }
                        if request.key.mode == ComparisonMode::Staged
                            || request.key.target == ReaderTarget::Deleted
                        {
                            let position = reader.pending_staged.take().unwrap_or_else(|| {
                                super::reader::ReaderPosition::capture(&reader.viewer)
                            });
                            match crate::viewer::Viewer::open_snapshot(
                                diff.path.clone(),
                                Snapshot {
                                    text: diff.after.shared_text(),
                                    identity: request.generation,
                                },
                            ) {
                                Ok(mut viewer) => {
                                    viewer.syntax_theme = reader.viewer.syntax_theme.clone();
                                    viewer.restore(position.view, position.query);
                                    reader.replace_viewer(viewer);
                                    reader.diff_watch.version = Some(expected_version);
                                }
                                Err(error) => {
                                    reader.diff = DiffState::Failed(error.to_string());
                                    return;
                                }
                            }
                        }
                        DiffState::Ready(diff)
                    }
                    DiffOutcome::Skipped(reason) => {
                        reader.open_deletion = false;
                        if request.key.mode == ComparisonMode::Staged {
                            if reason == DiffSkipReason::NoRepository {
                                self.toggle_reader_comparison();
                                if let Mode::Read(reader) = &mut self.mode {
                                    reader.diff_watch.message =
                                        Some("File is outside a Git repository".into());
                                }
                                return;
                            }
                            reader.clear_snapshot_content();
                        }
                        DiffState::Skipped(reason)
                    }
                }
            }
            Ok(Err(error)) => {
                reader.open_deletion = false;
                if reader.comparison_mode == ComparisonMode::Staged {
                    reader.clear_snapshot_content();
                }
                DiffState::Failed(format!("File diff failed: {error:#}"))
            }
            Err(error) => {
                reader.open_deletion = false;
                if reader.comparison_mode == ComparisonMode::Staged {
                    reader.clear_snapshot_content();
                }
                DiffState::Failed(format!("File diff task failed: {error}"))
            }
        };
    }
}
