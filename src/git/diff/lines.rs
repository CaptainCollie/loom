use std::sync::atomic::AtomicBool;

use anyhow::Result;
use gix::diff::blob::{Algorithm, InternedInput, diff_with_slider_heuristics};

use super::{
    ChangedLines, DeletedLines, DiffHunk, DiffText, LineChangeKind, MAX_BYTES, MAX_LINES,
    check_cancel,
};

pub(super) struct Comparison {
    pub before: DiffText,
    pub after: DiffText,
    pub hunks: Vec<DiffHunk>,
    pub changes: Vec<ChangedLines>,
    pub deletions: Vec<DeletedLines>,
}

pub(super) fn compare_texts(
    before: &str,
    after: &str,
    interrupt: &AtomicBool,
) -> Result<Option<Comparison>> {
    let (Some(before), Some(after)) = (
        normalize_lines(before, interrupt)?,
        normalize_lines(after, interrupt)?,
    ) else {
        return Ok(None);
    };
    check_cancel(interrupt)?;
    let input = InternedInput::new(before.text.as_ref(), after.text.as_ref());
    check_cancel(interrupt)?;
    // Histogram itself is synchronous; cancellation is cooperative around this call.
    let diff = diff_with_slider_heuristics(Algorithm::Histogram, &input);
    check_cancel(interrupt)?;
    let mut changes = Vec::new();
    let mut deletions: Vec<DeletedLines> = Vec::new();
    let mut hunks = Vec::new();
    for hunk in diff.hunks() {
        check_cancel(interrupt)?;
        hunks.push(DiffHunk {
            before: hunk.before.start as usize..hunk.before.end as usize,
            after: hunk.after.start as usize..hunk.after.end as usize,
        });
        let removed = hunk.before.end - hunk.before.start;
        let added = hunk.after.end - hunk.after.start;
        let replaced = removed.min(added);
        let start = u64::from(hunk.after.start) + 1;
        push_change(
            &mut changes,
            start..start + u64::from(replaced),
            LineChangeKind::Modified,
        );
        push_change(
            &mut changes,
            start + u64::from(replaced)..u64::from(hunk.after.end) + 1,
            LineChangeKind::Added,
        );
        if removed > replaced {
            let after_line = u64::from(hunk.after.end);
            let count = u64::from(removed - replaced);
            if let Some(last) = deletions.last_mut()
                && last.after_line == after_line
            {
                last.count += count;
            } else {
                deletions.push(DeletedLines { after_line, count });
            }
        }
    }
    drop(diff);
    drop(input);
    check_cancel(interrupt)?;
    Ok(Some(Comparison {
        before,
        after,
        hunks,
        changes,
        deletions,
    }))
}

fn normalize_lines(text: &str, interrupt: &AtomicBool) -> Result<Option<DiffText>> {
    check_cancel(interrupt)?;
    if text.len() > MAX_BYTES {
        return Ok(None);
    }
    let mut normalized = String::with_capacity(text.len());
    let mut lines = Vec::new();
    for (index, line) in text.split_inclusive('\n').enumerate() {
        check_cancel(interrupt)?;
        if index >= MAX_LINES {
            return Ok(None);
        }
        let start = normalized.len();
        if let Some(line) = line.strip_suffix("\r\n") {
            normalized.push_str(line);
            normalized.push('\n');
        } else {
            normalized.push_str(line);
        }
        lines.push(start..normalized.len());
    }
    check_cancel(interrupt)?;
    Ok(Some(DiffText {
        text: normalized.into(),
        lines,
    }))
}

fn push_change(changes: &mut Vec<ChangedLines>, lines: std::ops::Range<u64>, kind: LineChangeKind) {
    if lines.is_empty() {
        return;
    }
    if let Some(last) = changes.last_mut()
        && last.kind == kind
        && last.lines.end == lines.start
    {
        last.lines.end = lines.end;
    } else {
        changes.push(ChangedLines { lines, kind });
    }
}
