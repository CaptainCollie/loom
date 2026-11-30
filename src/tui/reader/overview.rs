use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Style},
    widgets::Paragraph,
};

use crate::{
    git::diff::{FileDiff, LineChangeKind},
    viewer::View,
};

pub(super) fn draw(
    frame: &mut Frame,
    area: Rect,
    view: &View,
    total: Option<u64>,
    diff: Option<&FileDiff>,
    style: Style,
) {
    if area.width < 2 || area.height == 0 {
        return;
    }
    let height = usize::from(area.height);
    let mut marks = vec![0_u8; height];
    let project = |line: u64, total: u64| -> usize {
        ((u128::from(line.saturating_sub(1).min(total - 1)) * height as u128) / u128::from(total))
            as usize
    };
    if let (Some(diff), Some(total)) = (diff, total) {
        for change in &diff.changes {
            let priority = match change.kind {
                LineChangeKind::Added => 1,
                LineChangeKind::Modified => 2,
            };
            let start = project(change.lines.start, total);
            let end = project(change.lines.end - 1, total);
            for mark in &mut marks[start..=end] {
                *mark = (*mark).max(priority);
            }
        }
        for deletion in &diff.deletions {
            marks[project(deletion.after_line.max(1), total)] = 3;
        }
    }
    let thumb = total.map(|total| {
        let total = total.max(1);
        let size = ((view.height as u128 * height as u128).div_ceil(u128::from(total)))
            .clamp(1, height as u128) as usize;
        let max_top = total.saturating_sub(view.height as u64);
        let top = if max_top == 0 {
            0
        } else {
            (u128::from(view.top.saturating_sub(1).min(max_top)) * (height - size) as u128
                / u128::from(max_top)) as usize
        };
        top..top + size
    });
    for (row, priority) in marks.into_iter().enumerate() {
        let y = area.y + row as u16;
        let selected = thumb.as_ref().is_some_and(|thumb| thumb.contains(&row));
        frame.render_widget(
            Paragraph::new(if selected { "█" } else { "│" }).style(style.fg(if selected {
                Color::Gray
            } else {
                Color::DarkGray
            })),
            Rect::new(area.x, y, 1, 1),
        );
        let color = match priority {
            1 => Color::Green,
            2 => Color::Yellow,
            3 => Color::Red,
            _ => {
                frame.render_widget(
                    Paragraph::new(" ").style(style),
                    Rect::new(area.x + 1, y, 1, 1),
                );
                continue;
            }
        };
        frame.render_widget(
            Paragraph::new("▐").style(style.fg(color)),
            Rect::new(area.x + 1, y, 1, 1),
        );
    }
}
