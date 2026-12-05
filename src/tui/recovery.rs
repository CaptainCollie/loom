use std::{
    io,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use crossterm::event::{KeyCode, KeyEvent};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    text::Line,
    widgets::{Block, List, ListItem, ListState, Paragraph},
};
use tokio::task::{JoinHandle, JoinSet};

use super::{App, Mode};
use crate::{
    editor::{
        recovery::{self, Candidate, Draft},
        storage::Loaded,
    },
    git::diff::{ComparisonMode, ReaderTarget},
};

#[derive(Debug)]
enum Output {
    Scanned(Vec<Candidate>),
    Restored(Draft, Loaded, PathBuf),
    Exported(Draft, PathBuf),
    Discarded,
}
#[derive(Debug)]
struct Job {
    generation: u64,
    cancelled: Arc<AtomicBool>,
    task: JoinHandle<io::Result<Output>>,
}

#[derive(Debug, Default)]
pub(super) struct Catalog {
    root: PathBuf,
    generation: u64,
    candidates: Vec<Candidate>,
    state: ListState,
    job: Option<Job>,
    pending: bool,
    offered: bool,
    confirm: bool,
    message: Option<String>,
    removals: JoinSet<io::Result<()>>,
}

impl Catalog {
    pub fn count(&self) -> usize {
        self.candidates.len()
    }
    pub fn refresh(&mut self, root: PathBuf) {
        if self.root != root {
            self.candidates.clear();
            self.offered = false;
            self.state.select(Some(0));
        }
        self.root = root;
        self.generation += 1;
        if let Some(job) = &mut self.job {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        self.pending = true;
        self.confirm = false;
    }
    pub fn cancel(&mut self) {
        if let Some(job) = &mut self.job {
            job.cancelled.store(true, Ordering::Relaxed);
        }
        self.pending = false;
    }
    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.cancel();
        if let Some(job) = self.job.take() {
            let _ = job.task.await;
        }
        let mut failure = None;
        while let Some(result) = self.removals.join_next().await {
            if let Err(error) = result.map_err(io::Error::other).and_then(|result| result) {
                failure = Some(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }
    fn selected(&self) -> Option<Candidate> {
        self.candidates
            .get(self.state.selected().unwrap_or(0))
            .cloned()
    }
}

impl App {
    pub(super) fn open_recovery(&mut self) {
        if self.file_ops.busy() || self.navigation.busy() {
            self.error = Some("Wait for the current operation".into());
            return;
        }
        self.recovery.offered = true;
        self.recovery.message = None;
        self.recovery.refresh(self.base_dir.clone());
        self.mode = Mode::Recovery;
    }
    pub(super) fn handle_recovery_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            if self.recovery.confirm {
                self.recovery.confirm = false;
            } else {
                self.recovery.cancel();
                self.mode = Mode::Navigation;
            }
            return;
        }
        if self.recovery.job.is_some() || self.recovery.pending {
            return;
        }
        if !self.recovery.confirm {
            match key.code {
                KeyCode::Up => {
                    self.recovery.state.select_previous();
                    return;
                }
                KeyCode::Down => {
                    let index = self.recovery.state.selected().unwrap_or(0);
                    self.recovery.state.select(Some(
                        (index + 1).min(self.recovery.candidates.len().saturating_sub(1)),
                    ));
                    return;
                }
                KeyCode::Delete => {
                    if self.recovery.selected().is_some() {
                        self.recovery.confirm = true;
                    }
                    return;
                }
                _ => {}
            }
        }
        let Some(candidate) = self.recovery.selected() else {
            return;
        };
        let original = candidate.original.clone();
        let action = if self.recovery.confirm && key.code == KeyCode::Enter {
            0
        } else if !self.recovery.confirm && key.code == KeyCode::Enter {
            1
        } else if !self.recovery.confirm && key.code == KeyCode::Char('e') {
            2
        } else {
            return;
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation = cancelled.clone();
        let task = tokio::task::spawn_blocking(move || match action {
            0 => recovery::discard(&candidate).map(|_| Output::Discarded),
            1 => recovery::restore(&candidate, &cancellation)
                .map(|(draft, loaded)| Output::Restored(draft, loaded, original)),
            _ => recovery::export(&candidate, &cancellation)
                .map(|(draft, path)| Output::Exported(draft, path)),
        });
        self.recovery.message = None;
        self.recovery.job = Some(Job {
            generation: self.recovery.generation,
            cancelled,
            task,
        });
    }

    pub(super) async fn poll_recovery(&mut self) -> bool {
        let mut changed = false;
        while let Some(result) = self.recovery.removals.try_join_next() {
            if let Err(error) = result.map_err(io::Error::other).and_then(|result| result) {
                self.error = Some(format!("Recovery cleanup failed: {error}"));
            }
            changed = true;
        }
        if self
            .recovery
            .job
            .as_ref()
            .is_some_and(|job| job.task.is_finished())
            && let Some(job) = self.recovery.job.take()
        {
            let result = job
                .task
                .await
                .map_err(io::Error::other)
                .and_then(|result| result);
            if !job.cancelled.load(Ordering::Relaxed)
                && job.generation == self.recovery.generation
                && !self.exit
            {
                match result {
                    Ok(Output::Scanned(candidates)) => {
                        self.recovery.candidates = candidates;
                        let selected = self
                            .recovery
                            .state
                            .selected()
                            .unwrap_or(0)
                            .min(self.recovery.candidates.len().saturating_sub(1));
                        self.recovery.state.select(Some(selected));
                        self.recovery.message = None;
                    }
                    Ok(Output::Restored(draft, loaded, path)) => {
                        self.open_recovered(draft, loaded, path)
                    }
                    Ok(Output::Exported(draft, path)) => {
                        self.recovery
                            .removals
                            .spawn_blocking(move || draft.discard());
                        self.recovery.refresh(self.base_dir.clone());
                        self.mode = Mode::Navigation;
                        self.open_reader_path(
                            path,
                            ReaderTarget::File,
                            ComparisonMode::WorkingTree,
                        );
                    }
                    Ok(Output::Discarded) => self.recovery.refresh(self.base_dir.clone()),
                    Err(error) => {
                        self.recovery.confirm = false;
                        self.recovery.message = Some(error.to_string());
                    }
                }
            }
            changed = true;
        }
        if self.recovery.job.is_none() && self.recovery.pending {
            self.recovery.pending = false;
            let root = self.recovery.root.clone();
            let cancelled = Arc::new(AtomicBool::new(false));
            let cancellation = cancelled.clone();
            let task = tokio::task::spawn_blocking(move || {
                recovery::scan(&root, &cancellation).map(Output::Scanned)
            });
            self.recovery.job = Some(Job {
                generation: self.recovery.generation,
                cancelled,
                task,
            });
        }
        if !self.recovery.offered
            && self.recovery.job.is_none()
            && !self.recovery.pending
            && !self.recovery.candidates.is_empty()
            && matches!(self.mode, Mode::Navigation)
            && !self.file_ops.busy()
            && !self.navigation.busy()
        {
            self.recovery.offered = true;
            self.mode = Mode::Recovery;
            changed = true;
        }
        changed
    }

    pub(super) fn draw_recovery(&mut self, frame: &mut Frame, area: Rect) {
        let block = Block::bordered().title("Recover unsaved changes");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let status = if self.recovery.job.is_some() || self.recovery.pending {
            "Working… Esc back".to_owned()
        } else if self.recovery.confirm {
            "Discard this recovery permanently? Enter confirm | Esc cancel".into()
        } else if let Some(message) = &self.recovery.message {
            message.clone()
        } else if self.recovery.candidates.is_empty() {
            "No recoverable changes in this directory".into()
        } else {
            "Enter restore if original unchanged | e export UTF-8 copy | Delete discard".into()
        };
        let height = inner.height.saturating_sub(2);
        let items: Vec<_> = self
            .recovery
            .candidates
            .iter()
            .map(|candidate| ListItem::new(candidate.original.display().to_string()))
            .collect();
        frame.render_stateful_widget(
            List::new(items)
                .highlight_symbol("> ")
                .highlight_style(Style::default().bg(Color::Blue).fg(Color::White)),
            Rect::new(inner.x, inner.y, inner.width, height),
            &mut self.recovery.state,
        );
        frame.render_widget(
            Paragraph::new(Line::raw(status)),
            Rect::new(
                inner.x,
                inner.y + height,
                inner.width,
                inner.height - height,
            ),
        );
    }
}
