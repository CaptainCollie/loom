//! Line changes between the index and a specific version of the working file.
//! HEAD-to-index changes require a separate view of the index contents.

mod basis;
mod lines;

pub(crate) use basis::{DiffBasis, read_diff_basis};

use std::{
    fs::{self, File, Metadata},
    io::{self, Read},
    ops::Range,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use gix::index::entry::Mode;

use crate::viewer::{ContentVersion, FileVersion};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ComparisonMode {
    #[default]
    WorkingTree,
    Staged,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum ReaderTarget {
    #[default]
    File,
    Deleted,
}

impl ComparisonMode {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::WorkingTree => "Working tree: index → worktree",
            Self::Staged => "Staged: HEAD → index",
        }
    }
}

const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_LINES: usize = 100_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LineChangeKind {
    Added,
    Modified,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChangedLines {
    /// A nonempty, half-open range of working-file line numbers, starting at one.
    pub lines: Range<u64>,
    pub kind: LineChangeKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DeletedLines {
    /// Zero means before the first line; N means after working-file line N.
    pub after_line: u64,
    /// The positive number of removed lines.
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffText {
    text: Arc<str>,
    lines: Vec<Range<usize>>,
}

impl DiffText {
    pub(crate) fn shared_text(&self) -> Arc<str> {
        Arc::clone(&self.text)
    }
    /// Returns a zero-based line, including its newline when present.
    pub(crate) fn line(&self, index: usize) -> Option<&str> {
        self.lines
            .get(index)
            .and_then(|range| self.text.get(range.clone()))
    }

    pub(crate) fn line_count(&self) -> usize {
        self.lines.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiffHunk {
    /// Zero-based, half-open line ranges into the corresponding text snapshots.
    pub before: Range<usize>,
    pub after: Range<usize>,
}

impl DiffHunk {
    fn target_line(&self, total: u64) -> u64 {
        let line = if self.after.is_empty() {
            self.after.start as u64
        } else {
            self.after.start as u64 + 1
        };
        line.clamp(1, total)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileDiff {
    pub path: PathBuf,
    pub version: ContentVersion,
    pub request_id: u64,
    pub before: DiffText,
    pub after: DiffText,
    pub hunks: Vec<DiffHunk>,
    pub changes: Vec<ChangedLines>,
    pub deletions: Vec<DeletedLines>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct LineMarks {
    pub change: Option<LineChangeKind>,
    pub deleted_before: bool,
    pub deleted_after: bool,
}

impl FileDiff {
    pub(crate) fn hunk_at(&self, line: u64) -> Option<usize> {
        let total = self.after.line_count().max(1) as u64;
        self.hunks
            .iter()
            .position(|hunk| line > hunk.after.start as u64 && line <= hunk.after.end as u64)
            .or_else(|| {
                self.hunks
                    .iter()
                    .position(|hunk| hunk.after.is_empty() && hunk.target_line(total) == line)
            })
    }

    pub(crate) fn next_change(&self, line: u64, backwards: bool) -> Option<u64> {
        let total = self.after.line_count().max(1) as u64;
        let target = |hunk: &DiffHunk| hunk.target_line(total);
        if backwards {
            self.hunks
                .iter()
                .rev()
                .map(target)
                .find(|&at| at < line)
                .or_else(|| self.hunks.last().map(target))
        } else {
            self.hunks
                .iter()
                .map(target)
                .find(|&at| at > line)
                .or_else(|| self.hunks.first().map(target))
        }
    }

    pub(crate) fn line_marks(&self, line: u64) -> LineMarks {
        if line == 0 {
            return LineMarks::default();
        }
        let index = self
            .changes
            .partition_point(|change| change.lines.end <= line);
        let change = self
            .changes
            .get(index)
            .filter(|change| change.lines.contains(&line))
            .map(|change| change.kind);
        LineMarks {
            change,
            deleted_before: line == 1
                && self
                    .deletions
                    .first()
                    .is_some_and(|deletion| deletion.after_line == 0),
            deleted_after: self
                .deletions
                .binary_search_by_key(&line, |deletion| deletion.after_line)
                .is_ok(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffSkipReason {
    NoRepository,
    Ignored,
    Conflict,
    UnsupportedFile,
    Binary,
    UnsupportedEncoding,
    TooLarge,
}

#[derive(Debug)]
pub(crate) enum DiffOutcome {
    Ready(Box<FileDiff>),
    Skipped(DiffSkipReason),
}

#[derive(Debug)]
pub(crate) enum DiffCalculation {
    Complete {
        basis: Box<DiffBasis>,
        outcome: DiffOutcome,
    },
    BasisChanged,
    NoDeletion,
}

pub(crate) fn collect_file_diff(
    path: &Path,
    version: ContentVersion,
    request_id: u64,
    expected_basis: &DiffBasis,
    mode: ComparisonMode,
    target: ReaderTarget,
    interrupt: &AtomicBool,
) -> Result<DiffCalculation> {
    let (repo, basis) = basis::open_basis(path, mode, target, interrupt)?;
    if &basis != expected_basis {
        return Ok(DiffCalculation::BasisChanged);
    }
    if target == ReaderTarget::Deleted {
        if !missing_file(path)? {
            return Ok(DiffCalculation::BasisChanged);
        }
        if basis.entries.iter().all(Option::is_none) && basis.head_entry.is_none() {
            return Ok(DiffCalculation::NoDeletion);
        }
    }
    let outcome = match mode {
        ComparisonMode::WorkingTree => {
            if target == ReaderTarget::Deleted {
                collect_snapshot_diff(path, request_id, repo.as_ref(), &basis, mode, interrupt)
            } else {
                let ContentVersion::File(version) = version else {
                    anyhow::bail!("Working tree requires a file version");
                };
                collect_from_basis(path, version, request_id, repo.as_ref(), &basis, interrupt)
            }
        }
        ComparisonMode::Staged => {
            collect_snapshot_diff(path, request_id, repo.as_ref(), &basis, mode, interrupt)
        }
    };
    check_cancel(interrupt)?;
    if read_diff_basis(path, mode, target, interrupt)? != basis {
        return Ok(DiffCalculation::BasisChanged);
    }
    if target == ReaderTarget::Deleted && !missing_file(path)? {
        return Ok(DiffCalculation::BasisChanged);
    }
    if target == ReaderTarget::File
        && mode == ComparisonMode::WorkingTree
        && matches!(&outcome, Ok(DiffOutcome::Ready(_)))
    {
        let metadata = fs::symlink_metadata(path)?;
        ensure!(
            regular_file(&metadata)
                && ContentVersion::File(FileVersion::from_metadata(&metadata)) == version,
            "Working file changed during diff"
        );
    }
    check_cancel(interrupt)?;
    outcome.map(|outcome| DiffCalculation::Complete {
        basis: Box::new(basis),
        outcome,
    })
}

fn collect_from_basis(
    path: &Path,
    version: FileVersion,
    request_id: u64,
    repo: Option<&gix::Repository>,
    basis: &DiffBasis,
    interrupt: &AtomicBool,
) -> Result<DiffOutcome> {
    check_cancel(interrupt)?;
    let Some(repo) = repo else {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::NoRepository));
    };
    let original = &basis.entries;
    if original[1..].iter().any(Option::is_some) {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::Conflict));
    }
    if basis.ignored {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::Ignored));
    }

    let metadata = fs::symlink_metadata(path)?;
    if !regular_file(&metadata) {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::UnsupportedFile));
    }
    ensure!(
        FileVersion::from_metadata(&metadata) == version,
        "Working file changed before diff"
    );
    if version.length > MAX_BYTES as u64 {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::TooLarge));
    }
    let mut file =
        File::open(path).with_context(|| format!("Cannot read '{}' for diff", path.display()))?;
    verify_file(&file, path, version)?;

    let before = match original[0] {
        Some(entry) => {
            if entry.mode != Mode::FILE && entry.mode != Mode::FILE_EXECUTABLE {
                return Ok(DiffOutcome::Skipped(DiffSkipReason::UnsupportedFile));
            }
            if entry.intent_to_add {
                Vec::new()
            } else {
                check_cancel(interrupt)?;
                let header = repo.find_header(entry.id)?;
                ensure!(
                    header.kind() == gix::objs::Kind::Blob,
                    "Index entry does not refer to a blob"
                );
                if header.size() > MAX_BYTES as u64 {
                    return Ok(DiffOutcome::Skipped(DiffSkipReason::TooLarge));
                }
                repo.find_object(entry.id)?.detach().data
            }
        }
        None => Vec::new(),
    };
    let Some(after) = read_working_file(&mut file, interrupt)? else {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::TooLarge));
    };
    verify_file(&file, path, version)?;
    if before.contains(&0) || after.contains(&0) {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::Binary));
    }
    let (Ok(before_text), Ok(after_text)) =
        (std::str::from_utf8(&before), std::str::from_utf8(&after))
    else {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::UnsupportedEncoding));
    };
    let Some(comparison) = lines::compare_texts(before_text, after_text, interrupt)? else {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::TooLarge));
    };
    drop(before);
    drop(after);
    check_cancel(interrupt)?;
    verify_file(&file, path, version)?;
    check_cancel(interrupt)?;
    Ok(DiffOutcome::Ready(Box::new(FileDiff {
        path: path.to_path_buf(),
        version: ContentVersion::File(version),
        request_id,
        before: comparison.before,
        after: comparison.after,
        hunks: comparison.hunks,
        changes: comparison.changes,
        deletions: comparison.deletions,
    })))
}

fn collect_snapshot_diff(
    path: &Path,
    generation: u64,
    repo: Option<&gix::Repository>,
    basis: &DiffBasis,
    mode: ComparisonMode,
    interrupt: &AtomicBool,
) -> Result<DiffOutcome> {
    let Some(repo) = repo else {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::NoRepository));
    };
    if basis.entries[1..].iter().any(Option::is_some) {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::Conflict));
    }
    let read_blob = |entry: Option<basis::IndexEntry>| -> Result<Option<Vec<u8>>> {
        check_cancel(interrupt)?;
        let Some(entry) = entry else {
            return Ok(Some(Vec::new()));
        };
        if entry.intent_to_add {
            return Ok(Some(Vec::new()));
        }
        if !matches!(entry.mode, Mode::FILE | Mode::FILE_EXECUTABLE) {
            return Ok(None);
        }
        let header = repo.find_header(entry.id)?;
        ensure!(
            header.kind() == gix::objs::Kind::Blob,
            "Expected blob in staged comparison"
        );
        if header.size() > MAX_BYTES as u64 {
            return Ok(None);
        }
        Ok(Some(repo.find_object(entry.id)?.detach().data))
    };
    let (before_entry, after_entry) = if mode == ComparisonMode::Staged {
        (basis.head_entry, basis.entries[0])
    } else {
        (basis.entries[0], None)
    };
    for entry in [before_entry, after_entry].into_iter().flatten() {
        if !entry.intent_to_add && !matches!(entry.mode, Mode::FILE | Mode::FILE_EXECUTABLE) {
            return Ok(DiffOutcome::Skipped(DiffSkipReason::UnsupportedFile));
        }
    }
    let (Some(before), Some(after)) = (read_blob(before_entry)?, read_blob(after_entry)?) else {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::TooLarge));
    };
    if before.contains(&0) || after.contains(&0) {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::Binary));
    }
    let (Ok(before), Ok(after)) = (std::str::from_utf8(&before), std::str::from_utf8(&after))
    else {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::UnsupportedEncoding));
    };
    let Some(comparison) = lines::compare_texts(before, after, interrupt)? else {
        return Ok(DiffOutcome::Skipped(DiffSkipReason::TooLarge));
    };
    Ok(DiffOutcome::Ready(Box::new(FileDiff {
        path: path.to_owned(),
        version: ContentVersion::Snapshot(generation),
        request_id: generation,
        before: comparison.before,
        after: comparison.after,
        hunks: comparison.hunks,
        changes: comparison.changes,
        deletions: comparison.deletions,
    })))
}

fn missing_file(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(error),
    }
}

fn regular_file(metadata: &Metadata) -> bool {
    if !metadata.is_file() {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if metadata.file_attributes() & 0x400 != 0 {
            return false;
        }
    }
    true
}

fn verify_file(file: &File, path: &Path, version: FileVersion) -> Result<()> {
    for metadata in [file.metadata()?, fs::symlink_metadata(path)?] {
        ensure!(
            regular_file(&metadata) && FileVersion::from_metadata(&metadata) == version,
            "Working file changed during diff"
        );
    }
    Ok(())
}

fn read_working_file(file: &mut File, interrupt: &AtomicBool) -> Result<Option<Vec<u8>>> {
    let mut data = Vec::new();
    let mut buffer = [0; 64 * 1024];
    loop {
        check_cancel(interrupt)?;
        let capacity = (MAX_BYTES + 1 - data.len()).min(buffer.len());
        let count = file.read(&mut buffer[..capacity])?;
        if count == 0 {
            return Ok(Some(data));
        }
        data.extend_from_slice(&buffer[..count]);
        if data.len() > MAX_BYTES {
            return Ok(None);
        }
    }
}

fn check_cancel(interrupt: &AtomicBool) -> Result<()> {
    ensure!(!interrupt.load(Ordering::Relaxed), "File diff cancelled");
    Ok(())
}
