use crate::git::GitSummary;
use crate::tui::icons::{Icon, icon_for};

use super::App;
use std::{
    io,
    path::{Path, PathBuf},
};
mod source;
use source::{EntryOrigin, TreeSource};
#[derive(Debug)]
pub(super) struct TreeEntry {
    pub(super) origin: EntryOrigin,
    pub(super) path: PathBuf,
    pub(super) prefix: String,
    pub(super) icon: Icon,
    pub(super) name: String,
    pub(super) is_dir: bool,
    pub(super) git_summary: GitSummary,
}

impl App {
    pub(super) fn rebuild_visible(&mut self) -> io::Result<()> {
        let selected_path = self.selected_entry().map(|entry| entry.path.clone());

        let icon = icon_for(
            &self.base_dir,
            true,
            self.expanded.contains(&self.base_dir),
            true,
            &self.icon_theme,
        );
        let mut visible = vec![TreeEntry {
            origin: EntryOrigin::Filesystem,
            path: self.base_dir.clone(),
            prefix: String::new(),
            icon,
            name: ".".to_owned(),
            is_dir: true,
            git_summary: self.git_summary_for(&self.base_dir, true),
        }];

        if self.expanded.contains(&self.base_dir) {
            let source = TreeSource::new(&self.base_dir, self.git_snapshot.as_ref())?;
            self.scan_dir(&self.base_dir, "", &mut visible, &source)?;
        }
        let mut selected = selected_path.as_deref();
        let index = loop {
            match selected {
                Some(path) => {
                    if let Some(index) = visible
                        .iter()
                        .position(|entry| self.same_tree_path(&entry.path, path))
                    {
                        break index;
                    }
                    selected = path.parent();
                }
                None => break 0,
            }
        };
        self.visible = visible;
        self.list_state.select(Some(index));
        Ok(())
    }

    fn scan_dir(
        &self,
        dir: &Path,
        prefix: &str,
        visible: &mut Vec<TreeEntry>,
        source: &TreeSource<'_>,
    ) -> io::Result<()> {
        let entries = source.entries(dir)?;

        let count = entries.len();
        for (idx, entry) in entries.into_iter().enumerate() {
            let path = entry.path;
            let is_dir = entry.is_dir;
            let is_last = idx == count - 1;
            let is_expanded = self.expanded.contains(&path);

            let icon = icon_for(&path, is_dir, is_expanded, false, &self.icon_theme);
            let branch = if is_last { "└── " } else { "├── " };
            visible.push(TreeEntry {
                origin: entry.origin,
                path: path.clone(),
                prefix: format!("{prefix}{branch}"),
                icon,
                name: entry.name.to_string_lossy().into_owned(),
                is_dir,
                git_summary: self.git_summary_for(&path, is_dir),
            });

            if is_dir && is_expanded {
                let next_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
                self.scan_dir(&path, &next_prefix, visible, source)?;
            }
        }
        Ok(())
    }

    pub(super) fn selected_entry(&self) -> Option<&TreeEntry> {
        self.list_state
            .selected()
            .and_then(|index| self.visible.get(index))
    }

    pub(super) fn refresh_tree(&mut self) {
        self.refresh_error = self.rebuild_visible().err().map(|error| error.to_string());
    }

    fn git_summary_for(&self, path: &Path, is_dir: bool) -> GitSummary {
        self.git_snapshot
            .as_ref()
            .map(|snapshot| snapshot.summary_for(path, is_dir))
            .unwrap_or_default()
    }

    fn same_tree_path(&self, left: &Path, right: &Path) -> bool {
        self.git_snapshot
            .as_ref()
            .map_or(left == right, |snapshot| snapshot.same_path(left, right))
    }
}
