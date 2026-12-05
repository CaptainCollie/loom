use super::{App, file_ops::Operation};
use crate::files::transfer::{KindOfTransfer, top_level};
use std::{collections::HashSet, path::PathBuf};

#[derive(Debug, Clone)]
pub(super) struct Clipboard {
    pub root: PathBuf,
    pub paths: Vec<PathBuf>,
    pub kind: KindOfTransfer,
}
#[derive(Debug, Default)]
pub(super) struct Selection {
    pub marked: HashSet<PathBuf>,
    pub clipboard: Option<Clipboard>,
}
impl App {
    pub(super) fn toggle_mark(&mut self) {
        if self.file_ops.busy() {
            return;
        }
        if let Some(entry) = self.selected_entry() {
            if entry.path == self.base_dir || entry.origin.is_virtual() {
                return;
            }
            let path = entry.path.clone();
            if !self.selection.marked.remove(&path) {
                self.selection.marked.insert(path);
            }
        }
    }
    pub(super) fn mark_visible(&mut self) {
        if self.file_ops.busy() {
            return;
        }
        self.selection.marked.extend(
            self.tree
                .visible
                .iter()
                .filter(|entry| entry.path != self.base_dir && !entry.origin.is_virtual())
                .map(|entry| entry.path.clone()),
        );
    }
    pub(super) fn operation_targets(&self) -> Vec<PathBuf> {
        if self.selection.marked.is_empty() {
            self.selected_entry()
                .filter(|entry| entry.path != self.base_dir && !entry.origin.is_virtual())
                .map(|entry| vec![entry.path.clone()])
                .unwrap_or_default()
        } else {
            top_level(self.selection.marked.iter().cloned().collect())
        }
    }
    pub(super) fn capture_files(&mut self, kind: KindOfTransfer) {
        if self.file_ops.busy() {
            return;
        }
        let paths = self.operation_targets();
        if paths.is_empty() {
            self.error = Some("Select existing entries below the tree root".into());
            return;
        }
        self.selection.clipboard = Some(Clipboard {
            root: self.base_dir.clone(),
            paths,
            kind,
        });
        self.error = None;
    }
    pub(super) fn paste_files(&mut self) {
        if self.file_ops.busy() || self.navigation.busy() {
            return;
        }
        let Some(clipboard) = self.selection.clipboard.clone() else {
            self.error = Some("Use y to copy or x to cut first".into());
            return;
        };
        let Some(entry) = self.selected_entry() else {
            return;
        };
        if entry.origin.is_virtual() {
            self.error = Some("Select an existing destination".into());
            return;
        }
        let directory = if entry.is_dir {
            entry.path.clone()
        } else {
            let Some(parent) = entry.path.parent() else {
                return;
            };
            parent.to_owned()
        };
        let sizes = if clipboard.kind == KindOfTransfer::Move {
            clipboard
                .paths
                .iter()
                .map(|path| (path.clone(), self.sizes.prepare_rename(path)))
                .collect()
        } else {
            Vec::new()
        };
        self.start_file_operation(Operation::Transfer {
            clipboard,
            directory,
            expanded: self.tree.expanded.clone(),
            sizes,
        });
    }
    pub(super) fn forget_paths(&mut self, paths: &[PathBuf]) {
        self.selection
            .marked
            .retain(|entry| !paths.iter().any(|path| entry.starts_with(path)));
        if let Some(clipboard) = &mut self.selection.clipboard {
            clipboard
                .paths
                .retain(|entry| !paths.iter().any(|path| entry.starts_with(path)));
            if clipboard.paths.is_empty() {
                self.selection.clipboard = None;
            }
        }
    }
}
