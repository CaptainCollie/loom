use super::{
    EVENT_DELAY, Sizes, TTL,
    cache::{ImportProof, Record, Validity, WatchId},
    worker,
};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Copy)]
pub(super) enum Owner {
    Count(u64),
    Scope(WatchId),
}

#[derive(Debug)]
struct Subtree {
    root: PathBuf,
    scan: worker::Scan,
    cursor: Option<PathBuf>,
    removing: bool,
}

#[derive(Debug)]
pub(super) struct Import {
    pub root: PathBuf,
    pub proof: Arc<ImportProof>,
    owner: Owner,
    watch: Option<WatchId>,
    subtree: Option<Subtree>,
    changes: VecDeque<worker::Change>,
    delta: bool,
    valid: bool,
    evicted: bool,
}

impl Import {
    fn stamp(&self, record: &mut Record) {
        record.validity = self.watch.map_or_else(
            || {
                if matches!(record.kind, super::Kind::File(_)) {
                    Validity::Metadata
                } else {
                    Validity::Unobserved
                }
            },
            Validity::Watched,
        );
        record.proof = Some(Arc::clone(&self.proof));
    }
}

impl Sizes {
    pub(in crate::tui) fn import_pending(&self) -> bool {
        self.importing.is_some()
    }

    pub(super) fn cancel_import(&mut self) {
        if let Some(import) = self.importing.take() {
            import.proof.invalidate();
            self.cache.invalidate_parents(&import.root);
            self.cache.lose_index();
            self.retiring
                .push(tokio::task::spawn_blocking(move || drop(import)));
        }
    }
    pub(super) fn cancel_count_import(&mut self) {
        if self
            .importing
            .as_ref()
            .is_some_and(|import| matches!(import.owner, Owner::Count(_)))
        {
            self.cancel_import();
        }
    }
    pub(super) fn cancel_scope_import(&mut self, id: WatchId) {
        if self
            .importing
            .as_ref()
            .is_some_and(|import| matches!(import.owner, Owner::Scope(owner) if owner == id))
        {
            self.cancel_import();
        }
    }

    pub(super) fn begin_scan_import(
        &mut self,
        root: PathBuf,
        scan: worker::Scan,
        watch: Option<WatchId>,
        changed: bool,
        owner: Owner,
    ) {
        if !scan.root.unlimited
            && !scan.root.complete
            && self
                .cache
                .get(&root)
                .is_some_and(|old| (old.complete || old.unlimited) && old.kind == scan.root.kind)
        {
            if changed {
                self.invalidate(&root);
            }
            self.cache.touch(&root);
            self.due = Some(Instant::now() + TTL);
            self.retiring
                .push(tokio::task::spawn_blocking(move || drop(scan)));
            return;
        }
        self.cancel_import();
        if self.cache.get(&root).is_some_and(|old| {
            old.bytes != scan.root.bytes
                || old.kind != scan.root.kind
                || old.complete != scan.root.complete
        }) {
            self.cache.invalidate_parents(&root);
        }
        let proof = Arc::new(ImportProof::default());
        if changed {
            proof.invalidate();
        }
        let import = Import {
            root: root.clone(),
            proof,
            owner,
            watch,
            subtree: Some(Subtree {
                root,
                scan,
                cursor: None,
                removing: true,
            }),
            changes: VecDeque::new(),
            delta: false,
            valid: true,
            evicted: false,
        };
        self.importing = Some(import);
        self.error = None;
    }

    pub(super) fn begin_changes_import(
        &mut self,
        root: PathBuf,
        changes: Vec<worker::Change>,
        watch: Option<WatchId>,
        changed: bool,
        owner: Owner,
    ) {
        self.cancel_import();
        let proof = Arc::new(ImportProof::default());
        if changed {
            proof.invalidate();
        }
        self.importing = Some(Import {
            root,
            proof,
            owner,
            watch,
            subtree: None,
            changes: changes.into(),
            delta: true,
            valid: self.reconcile,
            evicted: false,
        });
        self.error = None;
    }

    // Both deletion and insertion consume the same UI budget, including LRU work.
    pub(in crate::tui) fn apply_import_chunk(&mut self) {
        self.poll_watcher(None);
        let Some(mut import) = self.importing.take() else {
            return;
        };
        let current = match import.owner {
            Owner::Count(generation) => generation == self.generation,
            Owner::Scope(id) => self
                .watcher
                .as_ref()
                .is_some_and(|watcher| watcher.id == id),
        };
        if !current || self.stopping {
            self.importing = Some(import);
            self.cancel_import();
            return;
        }
        let started = Instant::now();
        for _ in 0..4096 {
            if started.elapsed() >= Duration::from_millis(5) {
                break;
            }
            if let Some(mut subtree) = import.subtree.take() {
                if subtree.removing {
                    if let Some(path) = self
                        .cache
                        .next_path(&subtree.root, subtree.cursor.as_deref())
                    {
                        subtree.cursor = Some(path.clone());
                        if path != subtree.root
                            && self
                                .cache
                                .get(&path)
                                .is_none_or(|record| record.checked <= subtree.scan.started)
                        {
                            self.cache.remove(&path);
                        }
                    } else {
                        subtree.removing = false;
                    }
                    import.subtree = Some(subtree);
                    continue;
                }
                if let Some((path, mut record)) = subtree.scan.records.pop_front() {
                    import.stamp(&mut record);
                    import.evicted |= self.insert_import_record(path, record, &import);
                    self.cache.touch(&import.root);
                    import.subtree = Some(subtree);
                    continue;
                }
                let mut record = subtree.scan.root;
                record.indexed &= subtree.scan.indexed && !import.evicted;
                import.stamp(&mut record);
                import.evicted |= self.insert_import_record(subtree.root, record, &import);
                continue;
            }
            if let Some(change) = import.changes.pop_front() {
                let old = self.cache.get(&change.path).cloned();
                if old.as_ref().is_some_and(|record| !record.complete)
                    || change
                        .record
                        .as_ref()
                        .is_some_and(|record| !record.complete)
                    || old.is_none() && change.record.is_none()
                {
                    import.valid = false;
                    self.retiring
                        .push(tokio::task::spawn_blocking(move || drop(change)));
                    continue;
                }
                let before = old.as_ref().map_or(0, |record| record.bytes);
                let after = change.record.as_ref().map_or(0, |record| record.bytes);
                import.valid &= self.cache.adjust_parents(
                    &change.path,
                    &import.root,
                    before,
                    after,
                    &import.proof,
                    import.watch,
                );
                if let Some(scan) = change.subtree {
                    import.valid &= scan.indexed;
                    import.subtree = Some(Subtree {
                        root: change.path,
                        scan,
                        cursor: None,
                        removing: true,
                    });
                } else {
                    // A deleted directory can contain the entire cache; drain it by cursor.
                    let record = change.record;
                    if let Some(record) = record {
                        import.subtree = Some(Subtree {
                            root: change.path,
                            scan: worker::Scan {
                                started: record.checked,
                                root: record,
                                records: VecDeque::new(),
                                indexed: true,
                            },
                            cursor: None,
                            removing: true,
                        });
                    } else {
                        let mut placeholder = Record::new(0, super::Kind::Excluded, true);
                        placeholder.checked = change.observed;
                        import.subtree = Some(Subtree {
                            root: change.path,
                            scan: worker::Scan {
                                started: placeholder.checked,
                                root: placeholder,
                                records: VecDeque::new(),
                                indexed: true,
                            },
                            cursor: None,
                            removing: true,
                        });
                    }
                }
                continue;
            }
            self.finish_import(import);
            return;
        }
        self.importing = Some(import);
    }

    fn insert_import_record(&mut self, path: PathBuf, record: Record, import: &Import) -> bool {
        if let Some(old) = self.cache.get(&path)
            && old.checked > record.checked
            && old.published()
        {
            if old.kind != record.kind
                || old.bytes != record.bytes
                || old.complete != record.complete
                || self.cache.invalidated(&path, old)
            {
                import.proof.invalidate();
            }
            return false;
        }
        if record.kind == super::Kind::Excluded {
            self.cache.remove(&path);
            return false;
        }
        self.cache.insert(path, record)
    }

    fn finish_import(&mut self, import: Import) {
        if import.evicted {
            self.cache.lose_index();
        }
        let valid = import.valid && (!import.delta || !import.evicted);
        if !valid {
            import.proof.invalidate();
        }
        import.proof.commit();
        self.cache.touch(&import.root);
        self.error = None;
        if import.delta {
            self.reconcile = valid;
        }
        if import.proof.invalidated() {
            self.cache.invalidate_parents(&import.root);
            self.schedule(EVENT_DELAY);
        } else {
            self.due = None;
            self.pending.clear();
            self.uncertain = false;
        }
    }
}
