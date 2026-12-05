use super::App;
use crate::{
    git::{GitSnapshot, GitSummary},
    tui::{
        icons::{Icon, icon_for},
        sizes::Hint,
        theme::IconTheme,
    },
};
use ratatui::widgets::ListState;
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
mod source;
mod worker;
pub(super) use source::EntryOrigin;
pub(super) use worker::Completion;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TreeEntry {
    pub size_hint: Hint,
    pub origin: EntryOrigin,
    pub path: PathBuf,
    pub prefix: String,
    pub icon: Icon,
    pub name: String,
    pub read_error: Option<String>,
    pub is_dir: bool,
    pub git_summary: GitSummary,
}

#[derive(Debug)]
pub(super) struct TreeState {
    pub expanded: Arc<HashSet<PathBuf>>,
    committed: Arc<HashSet<PathBuf>>,
    pub visible: Arc<[TreeEntry]>,
    pub list_state: ListState,
    index: HashMap<PathBuf, usize>,
    git: Option<Arc<GitSnapshot>>,
    generation: u64,
    jobs: worker::Jobs,
}

impl TreeState {
    pub(super) fn renamed(&mut self, expanded: Arc<HashSet<PathBuf>>) {
        let previous = std::mem::replace(&mut self.expanded, Arc::clone(&expanded));
        let committed = std::mem::replace(&mut self.committed, expanded);
        self.retire((previous, committed));
    }
    pub(super) fn retire(&mut self, value: impl Send + 'static) {
        self.jobs.retire(value);
    }
    pub fn new(base: &Path, theme: &IconTheme) -> Self {
        let expanded = Arc::new(HashSet::from([base.to_owned()]));
        let visible = vec![TreeEntry {
            size_hint: Hint::Directory,
            origin: EntryOrigin::Filesystem,
            path: base.to_owned(),
            prefix: String::new(),
            icon: icon_for(base, true, true, true, theme),
            name: ".".into(),
            read_error: None,
            is_dir: true,
            git_summary: GitSummary::default(),
        }]
        .into();
        Self {
            expanded: Arc::clone(&expanded),
            committed: expanded,
            visible,
            list_state: ListState::default().with_selected(Some(0)),
            index: HashMap::from([(base.to_owned(), 0)]),
            git: None,
            generation: 0,
            jobs: worker::Jobs::default(),
        }
    }
    pub fn lookup(&self, path: &Path) -> Option<usize> {
        let key = self
            .git
            .as_ref()
            .map(|git| git.path_key(path))
            .unwrap_or(std::borrow::Cow::Borrowed(path));
        self.index.get(key.as_ref()).copied()
    }
    pub async fn next(&mut self) -> Completion {
        self.jobs.next().await
    }
    pub fn cancel(&mut self) {
        self.jobs.cancel();
    }
    pub async fn shutdown(&mut self) -> Result<(), tokio::task::JoinError> {
        self.jobs.shutdown().await
    }
}

impl App {
    pub(super) fn rebuild_visible(&mut self) {
        self.tree.generation = self.tree.generation.wrapping_add(1);
        self.request_tree();
    }
    fn request_tree(&mut self) {
        if self.exit || self.search.active() {
            return;
        }
        self.tree.jobs.request(worker::Request {
            base: self.base_dir.clone(),
            expanded: Arc::clone(&self.tree.expanded),
            git: self.git_snapshot.clone(),
            theme: Arc::clone(&self.icon_theme),
            previous: Arc::clone(&self.tree.visible),
            generation: self.tree.generation,
            filters: self.navigation.filters,
            reveal: self.navigation.reveal.clone(),
        });
    }
    pub(super) fn refresh_tree(&mut self) {
        if !self.tree.jobs.busy() {
            self.request_tree();
        }
    }
    pub(super) fn apply_tree_snapshot(&mut self, completion: Completion) -> bool {
        let previous_selection = self.tree.list_state.selected();
        let previous_error = self.refresh_error.clone();
        let mut changed = false;
        if self.exit || completion.request.generation != self.tree.generation {
            self.tree.retire(completion);
            return false;
        }
        let request = completion.request;
        let result = completion
            .result
            .map_err(|error| error.to_string())
            .and_then(|result| result.map_err(|error| error.to_string()));
        match result {
            Ok(update) => {
                let current = self.selected_entry().map(|entry| entry.path.clone());
                let committed =
                    std::mem::replace(&mut self.tree.committed, Arc::clone(&request.expanded));
                self.tree.retire(committed);
                self.refresh_error = update.warning;
                if let Some(snapshot) = update.snapshot {
                    changed = true;
                    let entries = std::mem::replace(&mut self.tree.visible, snapshot.entries);
                    let index = std::mem::replace(&mut self.tree.index, snapshot.index);
                    let git = std::mem::replace(&mut self.tree.git, request.git.clone());
                    self.tree.retire((entries, index, git));
                }
                let requested = self.selection_after_refresh.take().or(current);
                let mut selected = requested.as_deref();
                let index = loop {
                    match selected {
                        Some(path) => {
                            if let Some(index) = self.tree.lookup(path) {
                                break index;
                            }
                            selected = path.parent();
                        }
                        None => break 0,
                    }
                };
                self.tree.list_state.select(Some(index));
            }
            Err(error) => {
                let expanded =
                    std::mem::replace(&mut self.tree.expanded, Arc::clone(&self.tree.committed));
                self.tree.retire(expanded);
                self.refresh_error = Some(error);
            }
        }
        self.tree.retire(request);
        changed
            || previous_selection != self.tree.list_state.selected()
            || previous_error != self.refresh_error
    }
    pub(super) fn selected_entry(&self) -> Option<&TreeEntry> {
        self.tree
            .list_state
            .selected()
            .and_then(|index| self.tree.visible.get(index))
    }
}
