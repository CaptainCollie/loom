use std::{
    collections::{BTreeMap, BTreeSet},
    fs::Metadata,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use crate::file_metadata::FileVersion;

pub(super) const CAPACITY: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    File(FileVersion),
    Directory,
    Excluded,
}

pub(super) fn kind(metadata: &Metadata) -> Kind {
    match crate::file_metadata::kind(metadata) {
        crate::file_metadata::Kind::File => Kind::File(FileVersion::from_metadata(metadata)),
        crate::file_metadata::Kind::Directory => Kind::Directory,
        _ => Kind::Excluded,
    }
}

#[derive(Debug, Clone)]
pub(super) struct Record {
    pub bytes: u64,
    pub kind: Kind,
    pub complete: bool,
    pub indexed: bool,
    pub validity: Validity,
    pub bounded: bool,
    pub unlimited: bool,
    pub checked: Instant,
    used: u64,
    index_epoch: u64,
    observed_epoch: u64,
    pub proof: Option<Arc<ImportProof>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WatchId(NonZeroU64);
impl WatchId {
    pub fn new(value: u64) -> Option<Self> {
        NonZeroU64::new(value).map(Self)
    }
    pub fn get(self) -> u64 {
        self.0.get()
    }
}

#[derive(Debug, Default)]
pub(super) struct ImportProof {
    committed: AtomicBool,
    invalidated: AtomicBool,
}
impl ImportProof {
    pub fn invalidate(&self) {
        self.invalidated.store(true, Ordering::Relaxed);
    }
    pub fn commit(&self) {
        self.committed.store(true, Ordering::Relaxed);
    }
    pub fn invalidated(&self) -> bool {
        self.invalidated.load(Ordering::Relaxed)
    }
    pub fn verified(&self) -> bool {
        self.committed.load(Ordering::Relaxed) && !self.invalidated()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Validity {
    Metadata,
    Watched(WatchId),
    Unobserved,
    Invalidated,
}

impl Record {
    pub fn new(bytes: u64, kind: Kind, complete: bool) -> Self {
        Self {
            bytes,
            kind,
            complete,
            indexed: true,
            validity: Validity::Unobserved,
            bounded: false,
            unlimited: false,
            checked: Instant::now(),
            used: 0,
            index_epoch: 0,
            observed_epoch: 0,
            proof: None,
        }
    }
    pub fn invalidated(&self) -> bool {
        self.validity == Validity::Invalidated
            || self.proof.as_ref().is_some_and(|proof| proof.invalidated())
    }
    pub fn published(&self) -> bool {
        self.proof.as_ref().is_none_or(|proof| proof.verified())
    }
}

#[derive(Debug, Default)]
pub(super) struct Cache {
    entries: BTreeMap<PathBuf, Record>,
    lru: BTreeSet<(u64, PathBuf)>,
    clock: u64,
    index_epoch: u64,
    invalidations: BTreeMap<PathBuf, u64>,
    invalidation_epoch: u64,
    invalidated_before: u64,
}

impl Cache {
    pub fn get(&self, path: &Path) -> Option<&Record> {
        self.entries.get(path)
    }
    pub fn invalidated(&self, path: &Path, record: &Record) -> bool {
        record.invalidated()
            || record.observed_epoch < self.invalidated_before
            || path.ancestors().any(|parent| {
                self.invalidations
                    .get(parent)
                    .is_some_and(|epoch| record.observed_epoch < *epoch)
            })
    }
    pub fn has_index(&self, record: &Record) -> bool {
        record.indexed && record.index_epoch == self.index_epoch
    }
    pub fn next_path(&self, root: &Path, after: Option<&Path>) -> Option<PathBuf> {
        use std::ops::Bound::{Excluded, Included, Unbounded};
        let lower = after.map_or_else(
            || Included(root.to_owned()),
            |path| Excluded(path.to_owned()),
        );
        self.entries
            .range((lower, Unbounded))
            .next()
            .filter(|(path, _)| path.starts_with(root))
            .map(|(path, _)| path.clone())
    }
    pub fn remove(&mut self, path: &Path) {
        if let Some(record) = self.entries.remove(path) {
            self.lru.remove(&(record.used, path.to_owned()));
        }
    }
    pub fn invalidate_parents(&mut self, path: &Path) {
        for parent in path.ancestors().skip(1) {
            if let Some(record) = self.entries.get_mut(parent) {
                record.validity = Validity::Invalidated;
            }
        }
    }

    pub fn touch(&mut self, path: &Path) {
        if let Some(record) = self.entries.get_mut(path) {
            self.lru.remove(&(record.used, path.to_owned()));
            self.clock = self.clock.saturating_add(1);
            record.used = self.clock;
            self.lru.insert((record.used, path.to_owned()));
        }
    }

    // Returns whether inserting displaced information needed for exact deltas.
    pub fn insert(&mut self, path: PathBuf, mut record: Record) -> bool {
        record.index_epoch = self.index_epoch;
        record.observed_epoch = self.invalidation_epoch;
        if let Some(old) = self.entries.remove(&path) {
            self.lru.remove(&(old.used, path.clone()));
        }
        self.clock = self.clock.saturating_add(1);
        record.used = self.clock;
        self.lru.insert((record.used, path.clone()));
        self.entries.insert(path, record);
        if self.entries.len() <= CAPACITY {
            return false;
        }
        if let Some((_, path)) = self.lru.pop_first() {
            self.entries.remove(&path);
        }
        true
    }

    pub fn lose_index(&mut self) {
        self.index_epoch = self.index_epoch.wrapping_add(1);
    }

    pub fn invalidate(&mut self, root: &Path) -> Option<BTreeMap<PathBuf, u64>> {
        self.invalidation_epoch = self
            .invalidation_epoch
            .checked_add(1)
            .expect("cache epoch exhausted");
        // Bound event history without walking the cached subtree on the UI thread.
        let retired = if self.invalidations.len() >= CAPACITY {
            self.invalidated_before = self.invalidation_epoch;
            Some(std::mem::take(&mut self.invalidations))
        } else {
            None
        };
        self.invalidations
            .insert(root.to_owned(), self.invalidation_epoch);
        self.invalidate_parents(root);
        retired
    }

    pub fn adjust_parents(
        &mut self,
        path: &Path,
        root: &Path,
        old: u64,
        new: u64,
        proof: &Arc<ImportProof>,
        watch: Option<WatchId>,
    ) -> bool {
        let mut valid = true;
        for parent in path
            .ancestors()
            .skip(1)
            .take_while(|parent| parent.starts_with(root))
        {
            if let Some(record) = self.entries.get_mut(parent) {
                if record.kind != Kind::Directory || !record.complete {
                    valid = false;
                    continue;
                }
                if let Some(bytes) = record
                    .bytes
                    .checked_sub(old)
                    .and_then(|bytes| bytes.checked_add(new))
                {
                    record.bytes = bytes;
                    record.checked = Instant::now();
                    record.validity = watch.map_or(Validity::Unobserved, Validity::Watched);
                    record.proof = Some(Arc::clone(proof));
                } else {
                    record.validity = Validity::Invalidated;
                    valid = false;
                }
            }
        }
        valid
    }
}
