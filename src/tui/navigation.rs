use std::{
    fs, io,
    path::{Path, PathBuf},
};

use crossterm::event::{KeyCode, KeyEvent};
use tokio::task::{JoinHandle, JoinSet};

use super::{App, Mode, input::TextInput, tree::TreeState};

#[derive(Debug, Clone, Copy)]
pub(super) struct Filters {
    pub hidden: bool,
    pub ignored: bool,
}
impl Default for Filters {
    fn default() -> Self {
        Self {
            hidden: true,
            ignored: true,
        }
    }
}

#[derive(Debug)]
struct Opening {
    task: JoinHandle<io::Result<PathBuf>>,
    cancelled: bool,
    selection: Option<PathBuf>,
}

#[derive(Debug, Default)]
pub(super) struct Navigation {
    pub filters: Filters,
    pub reveal: Option<PathBuf>,
    opening: Option<Opening>,
    retiring: JoinSet<Result<(), String>>,
}

pub(crate) fn resolve_directory(path: &Path) -> io::Result<PathBuf> {
    let resolved = path.canonicalize()?;
    #[cfg(windows)]
    let resolved = dunce::simplified(&resolved).to_owned();
    if !resolved.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotADirectory,
            "Select a directory",
        ));
    }
    // Validate enumeration, not only the directory attribute.
    if let Some(entry) = fs::read_dir(&resolved)?.next() {
        entry?;
    }
    Ok(resolved)
}

impl Navigation {
    pub fn busy(&self) -> bool {
        self.opening.is_some() || self.retiring.len() >= 4
    }
    pub fn cancel(&mut self) {
        if let Some(job) = &mut self.opening {
            job.cancelled = true;
        }
    }
    pub async fn shutdown(&mut self) -> io::Result<()> {
        self.cancel();
        if let Some(job) = self.opening.take() {
            let _ = job.task.await;
        }
        let mut error = None;
        while let Some(result) = self.retiring.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(message)) => error = Some(io::Error::other(message)),
                Err(join) => error = Some(io::Error::other(join)),
            }
        }
        error.map_or(Ok(()), Err)
    }
}

impl App {
    pub(super) fn begin_root_prompt(&mut self) {
        if self.file_ops.busy() || self.navigation.busy() {
            self.error = Some("Wait for the current operation; Esc cancels it".into());
            return;
        }
        self.error = None;
        self.mode = Mode::ChangeRoot {
            input: TextInput::default(),
        };
    }

    pub(super) fn open_root(&mut self, path: PathBuf, selection: Option<PathBuf>) {
        if self.file_ops.busy() || self.navigation.busy() {
            self.error = Some("Wait for the current operation; Esc cancels it".into());
            return;
        }
        let path = if path.is_absolute() {
            path
        } else {
            self.base_dir.join(path)
        };
        self.navigation.opening = Some(Opening {
            task: tokio::task::spawn_blocking(move || resolve_directory(&path)),
            cancelled: false,
            selection,
        });
        self.mode = Mode::ChangeRoot {
            input: TextInput::default(),
        };
        self.error = None;
    }

    pub(super) fn handle_root_key(&mut self, key: KeyEvent) {
        if key.code == KeyCode::Esc {
            self.navigation.cancel();
            self.mode = Mode::Navigation;
            self.error = None;
            return;
        }
        if self.navigation.busy() {
            return;
        }
        let Mode::ChangeRoot { input } = &mut self.mode else {
            return;
        };
        match key.code {
            KeyCode::Enter => {
                let path = PathBuf::from(input.text());
                self.open_root(path, None);
            }
            KeyCode::Char(ch) if !ch.is_control() => input.insert(ch),
            KeyCode::Backspace => input.backspace(),
            KeyCode::Delete => input.delete(),
            KeyCode::Left => input.move_left(),
            KeyCode::Right => input.move_right(),
            KeyCode::Home => input.home(),
            KeyCode::End => input.end(),
            _ => {}
        }
    }

    pub(super) async fn poll_navigation(&mut self) -> bool {
        let mut changed = false;
        while let Some(result) = self.navigation.retiring.try_join_next() {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => self.error = Some(error),
                Err(error) => self.error = Some(format!("Old directory task failed: {error}")),
            }
            changed = true;
        }
        if self
            .navigation
            .opening
            .as_ref()
            .is_some_and(|job| job.task.is_finished())
            && let Some(job) = self.navigation.opening.take()
        {
            let result = job.task.await;
            if !job.cancelled && !self.exit {
                match result {
                    Ok(Ok(path)) => self.change_root(path, job.selection),
                    Ok(Err(error)) => {
                        self.error = Some(format!("Cannot open directory: {error}"));
                        self.mode = Mode::Navigation;
                    }
                    Err(error) => {
                        self.error = Some(format!("Directory check failed: {error}"));
                        self.mode = Mode::Navigation;
                    }
                }
            }
            changed = true;
        }
        changed
    }

    fn change_root(&mut self, path: PathBuf, selection: Option<PathBuf>) {
        if path == self.base_dir {
            self.mode = Mode::Navigation;
            return;
        }
        let mut tree = std::mem::replace(&mut self.tree, TreeState::new(&path, &self.icon_theme));
        tree.cancel();
        let mut sizes = std::mem::take(&mut self.sizes);
        sizes.cancel();
        let mut search = std::mem::take(&mut self.search);
        search.cancel();
        let mut diffs = std::mem::take(&mut self.diff_jobs);
        diffs.cancel();
        let mut probes = std::mem::take(&mut self.diff_probes);
        probes.cancel();
        let mut refresh = std::mem::take(&mut self.file_refresh);
        refresh.cancel();
        let mut git = self.git_scan.take();
        if let Some(scan) = &mut git {
            scan.cancel();
        }
        let snapshot = self.git_snapshot.take();
        self.navigation.retiring.spawn(async move {
            let git_result = match git {
                Some(mut scan) => (&mut scan.task)
                    .await
                    .map(|_| ())
                    .map_err(|error| error.to_string()),
                None => Ok(()),
            };
            let tree_result = tree.shutdown().await.map_err(|error| error.to_string());
            let size_result = sizes.shutdown().await.map_err(|error| error.to_string());
            let search_result = search.shutdown().await.map_err(|error| error.to_string());
            let diff_result = diffs.shutdown().await.map_err(|error| error.to_string());
            let probe_result = probes.shutdown().await.map_err(|error| error.to_string());
            let refresh_result = refresh.shutdown().await.map_err(|error| error.to_string());
            drop(snapshot);
            git_result
                .and(tree_result)
                .and(size_result)
                .and(search_result)
                .and(diff_result)
                .and(probe_result)
                .and(refresh_result)
        });
        self.base_dir = path;
        self.selection.marked.clear();
        self.recovery.refresh(self.base_dir.clone());
        self.mode = Mode::Navigation;
        self.navigation.reveal = selection.clone();
        self.selection_after_refresh = selection;
        self.refresh_error = None;
        self.git_error = None;
        self.git_refresh_pending = false;
        self.error = None;
        self.rebuild_visible();
        self.request_git_refresh();
        self.sync_sizes();
    }
}
