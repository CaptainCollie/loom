use super::{App, CreateKind, Mode, tree::TreeEntry};
use crate::git::GitSummary;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Position, Rect},
    style::{Color, Modifier, Style, Stylize},
    text::{Line, Span},
    widgets::{Block, Clear, HighlightSpacing, List, ListItem, Paragraph, Wrap},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const READ_HINTS: &[(&str, &str)] = &[
    ("Up/Down", "line"),
    ("Left/Right", "scroll"),
    ("PgUp/PgDn", "page"),
    ("Home/End", "first/last"),
    ("i", "edit"),
    ("g", "go to line"),
    ("/", "search"),
    ("n/N", "next/previous change"),
    ("Tab", "working/staged"),
    ("v", "view change"),
    ("t", "syntax theme"),
    ("Esc", "back"),
    ("Ctrl+C", "quit"),
];
const SEARCH_HINTS: &[(&str, &str)] = &[
    ("Up/Down", "line"),
    ("Left/Right", "scroll"),
    ("PgUp/PgDn", "page"),
    ("Home/End", "first/last"),
    ("i", "edit"),
    ("g", "go to line"),
    ("/", "search"),
    ("n/N", "next/previous match"),
    ("Tab", "working/staged"),
    ("v", "view change"),
    ("t", "syntax theme"),
    ("Esc", "clear search"),
    ("Ctrl+C", "quit"),
];
const PROMPT_HINTS: &[(&str, &str)] = &[
    ("Enter", "submit"),
    ("Esc", "cancel"),
    ("Left/Right", "cursor"),
    ("Backspace", "erase"),
    ("Ctrl+C", "quit"),
];
const BUSY_HINTS: &[(&str, &str)] = &[("Esc", "cancel operation"), ("Ctrl+C", "quit")];
const DIFF_HINTS: &[(&str, &str)] = &[
    ("Up/Down", "scroll"),
    ("Left/Right", "horizontal"),
    ("PgUp/PgDn", "page"),
    ("Home/End", "first/last"),
    ("Esc", "close diff"),
    ("Ctrl+C", "quit"),
];

impl App {
    pub(super) fn screen_layout(&self, screen: Rect) -> [Rect; 3] {
        // Loading must not resize the viewport and trigger another page request.
        let hint_rows = if matches!(self.mode, Mode::Read(_)) {
            [
                READ_HINTS,
                SEARCH_HINTS,
                PROMPT_HINTS,
                BUSY_HINTS,
                DIFF_HINTS,
            ]
            .into_iter()
            .map(|actions| hint_lines(actions, screen.width).len())
            .max()
            .unwrap_or(0)
        } else {
            self.key_hints(screen.width).len()
        };
        let footer_height = u16::try_from(hint_rows).unwrap_or(u16::MAX);
        Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(footer_height),
        ])
        .areas(screen)
    }

    pub(super) fn delete_dialog(&self, screen: Rect) -> Option<(Rect, Vec<Line<'static>>)> {
        let Mode::ConfirmDelete { paths, .. } = &self.mode else {
            return None;
        };
        let content = self.screen_layout(screen)[1];
        let width = content.width.min(90);
        // Both buttons must fit in full, in addition to the complete warning and path.
        if width < 21 {
            return None;
        }
        let warning = "Entries and ALL directory contents will be permanently deleted. No undo.";
        let mut lines = Vec::new();
        let mut messages = vec![(
            format!("{} selected entry/entries", paths.len()),
            Style::default(),
        )];
        messages.extend(
            paths
                .iter()
                .take(3)
                .map(|path| (path.display().to_string(), Style::default())),
        );
        if paths.len() > 3 {
            messages.push((
                format!("… and {} more selected entries", paths.len() - 3),
                Style::default(),
            ));
        }
        messages.push((String::new(), Style::default()));
        messages.push((warning.to_owned(), Style::default().fg(Color::Red)));
        for (text, style) in messages {
            let mut line = String::new();
            let mut used = 0;
            for ch in text.chars() {
                let cells = ch.width().unwrap_or(0);
                if used + cells > usize::from(width - 2) {
                    lines.push(Line::styled(std::mem::take(&mut line), style));
                    used = 0;
                }
                line.push(ch);
                used += cells;
            }
            lines.push(Line::styled(line, style));
        }
        let height = u16::try_from(lines.len().checked_add(3)?).ok()?;
        if height > content.height {
            return None;
        }
        Some((
            Rect::new(
                content.x + (content.width - width) / 2,
                content.y + (content.height - height) / 2,
                width,
                height,
            ),
            lines,
        ))
    }

    pub(super) fn draw(&mut self, frame: &mut Frame) {
        let hints = self.key_hints(frame.area().width);
        let [header_area, content_area, footer_area] = self.screen_layout(frame.area());
        let header = match &self.error {
            Some(error) => Line::from(error.as_str()).red(),
            None => {
                let mut status = String::from("loom");
                if !self.selection.marked.is_empty() {
                    status.push_str(&format!(" | {} marked", self.selection.marked.len()));
                }
                if let Some(clipboard) = &self.selection.clipboard {
                    status.push_str(&format!(
                        " | {} {}",
                        if clipboard.kind == crate::files::transfer::KindOfTransfer::Copy {
                            "copy"
                        } else {
                            "cut"
                        },
                        clipboard.paths.len()
                    ));
                }
                if self.recovery.count() > 0 {
                    status.push_str(&format!(" | {} recovery drafts (R)", self.recovery.count()));
                }
                Line::raw(status).cyan().centered()
            }
        };
        frame.render_widget(header, header_area);
        frame.render_widget(Paragraph::new(hints), footer_area);

        if matches!(self.mode, Mode::Recovery) {
            self.draw_recovery(frame, content_area);
        } else if matches!(&self.mode, Mode::Edit(_)) {
            self.draw_editor(frame, content_area);
        } else if matches!(&self.mode, Mode::Read(_)) {
            self.draw_reader(frame, content_area);
            self.draw_syntax_picker(frame, content_area);
        } else if matches!(self.mode, Mode::Search) {
            self.draw_search(frame, content_area);
        } else {
            let input_height = match &self.mode {
                Mode::Create { .. } | Mode::Rename { .. } | Mode::ChangeRoot { .. } => 4,
                _ => 0,
            };

            let [tree_area, input_area] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(input_height)])
                    .areas(content_area);

            self.draw_tree(frame, tree_area);
            self.draw_create_input(frame, input_area);
            self.draw_delete_dialog(frame, content_area);
            self.draw_theme_picker(frame, content_area);
        }
    }

    pub(super) fn draw_tree(&mut self, frame: &mut Frame, tree_area: Rect) {
        let mut block = Block::bordered()
            .title(self.base_dir.display().to_string())
            .title_top(
                Line::raw(format!(
                    " hidden:{} ignored:{}{} ",
                    if self.navigation.filters.hidden {
                        "on"
                    } else {
                        "off"
                    },
                    if self.navigation.filters.ignored {
                        "on"
                    } else {
                        "off"
                    },
                    if self.navigation.reveal.is_some() {
                        " [revealed]"
                    } else {
                        ""
                    }
                ))
                .right_aligned(),
            );
        let highlight_symbol = "> ";
        let width =
            usize::from(block.inner(tree_area).width).saturating_sub(highlight_symbol.width());
        let height = usize::from(block.inner(tree_area).height);
        let selected = self
            .tree
            .list_state
            .selected()
            .unwrap_or(0)
            .min(self.tree.visible.len().saturating_sub(1));
        let mut top = self.tree.list_state.offset();
        if selected < top {
            top = selected;
        } else if selected >= top.saturating_add(height.max(1)) {
            top = selected.saturating_sub(height.saturating_sub(1));
        }
        top = top.min(self.tree.visible.len().saturating_sub(height));
        *self.tree.list_state.offset_mut() = top;
        let items: Vec<ListItem> = self
            .tree
            .visible
            .iter()
            .skip(top)
            .take(height)
            .map(|entry| {
                let mut line = tree_line(entry, width.saturating_sub(2));
                line.spans.insert(
                    0,
                    Span::styled(
                        if self.selection.marked.contains(&entry.path) {
                            "● "
                        } else {
                            "  "
                        },
                        Style::default().fg(Color::Cyan),
                    ),
                );
                ListItem::new(line)
            })
            .collect();

        if let Some(error) = self
            .error
            .as_ref()
            .or_else(|| {
                self.selected_entry()
                    .and_then(|entry| entry.read_error.as_ref())
            })
            .or(self.refresh_error.as_ref())
            .or(self.git_error.as_ref())
        {
            block = block.title_bottom(Line::from(error.as_str()).red());
        } else if self.file_ops.busy() {
            let (items, bytes) = self.file_ops.progress().unwrap_or_default();
            block = block.title_bottom(
                Line::raw(format!(
                    "Working… {items} completed | {bytes} bytes | Esc cancels"
                ))
                .right_aligned(),
            );
        } else if matches!(self.mode, Mode::Navigation)
            && let Some(size) = self.sizes.display()
            && size.width().saturating_add(4) <= usize::from(tree_area.width)
        {
            block = block.title_bottom(Line::from(size).right_aligned());
        }
        let list = List::new(items)
            .block(block)
            .highlight_symbol(highlight_symbol)
            .highlight_spacing(HighlightSpacing::Always)
            .highlight_style(Style::default().bg(Color::White));

        let mut local = ratatui::widgets::ListState::default()
            .with_selected(Some(selected.saturating_sub(top)));
        frame.render_stateful_widget(list, tree_area, &mut local);
    }

    fn draw_create_input(&self, frame: &mut Frame, input_area: Rect) {
        let (title, input, directory) = match &self.mode {
            Mode::Create {
                kind,
                input,
                directory,
            } => {
                let title = match kind {
                    CreateKind::File => " Create new file ",
                    CreateKind::Directory => " Create new dir ",
                    CreateKind::Structure => " Create structure ",
                };
                (title, input, directory.as_path())
            }
            Mode::ChangeRoot { input } => (" Open directory ", input, self.base_dir.as_path()),
            Mode::Rename { path, input } => {
                (" Rename ", input, path.parent().unwrap_or(&self.base_dir))
            }
            _ => return,
        };
        let block = Block::bordered().title(title);
        let inner = block.inner(input_area);
        frame.render_widget(block.style(Style::default().fg(Color::Yellow)), input_area);
        let [directory_area, name_area] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(inner);
        frame.render_widget(
            Paragraph::new(format!("Current dir: {}", directory.display())).blue(),
            directory_area,
        );
        if name_area.width > 0 && name_area.height > 0 {
            let (visible, cursor_x) = input.visible(usize::from(name_area.width));
            frame.render_widget(Paragraph::new(visible).blue(), name_area);
            if !self.file_ops.busy() {
                frame
                    .set_cursor_position(Position::new(name_area.x + cursor_x as u16, name_area.y));
            }
        }
    }

    fn draw_delete_dialog(&mut self, frame: &mut Frame, content_area: Rect) {
        if matches!(self.mode, Mode::ConfirmDelete { .. }) {
            let Some((area, lines)) = self.delete_dialog(frame.area()) else {
                if let Mode::ConfirmDelete { confirm, .. } = &mut self.mode {
                    *confirm = false;
                }
                frame.render_widget(Clear, content_area);
                frame.render_widget(
                    Paragraph::new("Enlarge the window to review deletion. Esc - cancel")
                        .wrap(Wrap { trim: false })
                        .yellow(),
                    content_area,
                );
                return;
            };
            let confirm = matches!(self.mode, Mode::ConfirmDelete { confirm: true, .. });
            let block = Block::bordered().title(" Delete permanently? ");
            let inner = block.inner(area);
            frame.render_widget(Clear, area);
            frame.render_widget(block, area);
            let [message_area, buttons_area] =
                Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).areas(inner);
            frame.render_widget(Paragraph::new(lines), message_area);
            let selected = Style::default().add_modifier(Modifier::REVERSED);
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::styled(
                        " Cancel ",
                        if confirm { Style::default() } else { selected },
                    ),
                    Span::raw("   "),
                    Span::styled(
                        " Delete ",
                        if confirm { selected } else { Style::default() },
                    ),
                ])),
                buttons_area,
            );
        }
    }

    fn key_hints(&self, width: u16) -> Vec<Line<'static>> {
        let actions: &[(&str, &str)] = match &self.mode {
            Mode::Edit(editing) if editing.search.is_open() => &[
                ("F3/Ctrl+F", "find"),
                ("F4/Ctrl+H", "replace"),
                ("F5", "replace one"),
                ("F6", "replace all"),
                ("F7", "regex"),
                ("F8", "case"),
                ("Tab", "field"),
                ("Esc", "back"),
            ],
            Mode::Edit(_) => &[
                ("F3/Ctrl+F", "find"),
                ("F4/Ctrl+H", "replace"),
                ("Ctrl+S", "save"),
                ("Esc", "save/back"),
                ("Ctrl+Z/Y", "undo/redo"),
                ("Shift+arrows", "select"),
                ("Ctrl+A", "select all"),
                ("Ctrl+C/X/V", "copy/cut/paste"),
                ("Ctrl+R", "reload"),
                ("Ctrl+Q", "save/quit"),
            ],
            Mode::ChangeRoot { .. } if self.navigation.busy() => BUSY_HINTS,
            Mode::ChangeRoot { .. } => &[
                ("Enter", "open"),
                ("Esc", "cancel"),
                ("Left/Right", "cursor"),
                ("Ctrl+C", "quit"),
            ],
            Mode::Recovery => &[
                ("Up/Down", "select"),
                ("Enter", "restore"),
                ("e", "export"),
                ("Delete", "discard"),
                ("Esc", "back"),
                ("Ctrl+C", "quit"),
            ],
            Mode::Navigation if self.file_ops.busy() => BUSY_HINTS,
            Mode::Navigation => &[
                ("Space/A", "mark/all visible"),
                ("y/x/p", "copy/cut/paste"),
                ("R", "recover"),
                ("g", "directory"),
                ("o", "open root"),
                ("u", "parent"),
                ("h", "hidden"),
                ("I", "ignored"),
                ("i", "edit"),
                ("r", "full size"),
                ("Esc", "clear/cancel"),
                ("Up/Down", "move"),
                ("Left/Right", "collapse/expand"),
                ("f", "file"),
                ("d", "directory"),
                ("s", "structure"),
                ("t", "theme"),
                ("Enter", "read"),
                ("Backspace", "delete"),
                ("F2", "rename"),
                ("/", "find file"),
                ("Ctrl+f", "find text"),
                ("q", "quit"),
                ("Ctrl+C", "quit"),
            ],
            Mode::Rename { .. } if self.file_ops.busy() => BUSY_HINTS,
            Mode::Rename { .. } => &[
                ("Enter", "rename"),
                ("Esc", "cancel"),
                ("Left/Right", "cursor"),
                ("Backspace", "erase"),
                ("Ctrl+C", "quit"),
            ],
            Mode::Create { .. } => &[
                ("Enter", "create"),
                ("Esc", "cancel"),
                ("Left/Right", "cursor"),
                ("Backspace", "erase"),
                ("Ctrl+C", "quit"),
            ],
            Mode::ConfirmDelete { .. } => &[
                ("Left/Right", "choose"),
                ("Enter", "confirm"),
                ("Esc", "cancel"),
                ("Ctrl+C", "quit"),
            ],
            Mode::Read(reader) if reader.comparison.is_some() => DIFF_HINTS,
            Mode::Read(reader) if reader.syntax_picker.is_some() => &[
                ("Up/Down", "choose"),
                ("Enter", "apply"),
                ("Esc", "cancel"),
                ("Ctrl+C", "quit"),
            ],
            Mode::Read(reader) if reader.prompt.is_some() => PROMPT_HINTS,
            Mode::Read(reader) if reader.viewer.busy => BUSY_HINTS,
            Mode::Read(reader) if !reader.viewer.query.is_empty() => SEARCH_HINTS,
            Mode::Read(_) => READ_HINTS,
            Mode::ThemePicker(_) => &[
                ("Up/Down", "choose"),
                ("Enter", "apply"),
                ("Esc", "cancel"),
                ("Ctrl+C", "quit"),
            ],
            Mode::Search => self.search_hints(),
        };
        hint_lines(actions, width)
    }
}

pub(super) fn tree_line(entry: &TreeEntry, width: usize) -> Line<'static> {
    let prefix = text_prefix(&entry.prefix, width);
    let mut used = prefix.width();
    let mut spans = vec![Span::raw(prefix.to_owned())];
    if used < entry.prefix.width() {
        return Line::from(spans);
    }

    let (glyph, color) = if entry.read_error.is_some() {
        ('!', Color::Red)
    } else {
        (entry.icon.glyph, entry.icon.color)
    };
    let icon_width = glyph.width().unwrap_or(0);
    if icon_width > width.saturating_sub(used) {
        return Line::from(spans);
    }
    spans.push(Span::styled(glyph.to_string(), Style::default().fg(color)));
    used += icon_width;
    if used == width {
        return Line::from(spans);
    }
    spans.push(Span::raw(" "));
    used += 1;

    const STATUS_WIDTH: usize = 7;
    let first_name_width = entry
        .name
        .graphemes(true)
        .next()
        .map_or(0, UnicodeWidthStr::width);
    let show_status = width.saturating_sub(used) >= STATUS_WIDTH + 1 + first_name_width.max(1);
    let name_width = width.saturating_sub(used + if show_status { STATUS_WIDTH + 1 } else { 0 });
    let name = if entry.name.width() <= name_width {
        entry.name.clone()
    } else if name_width == 0 {
        String::new()
    } else {
        format!("{}…", text_prefix(&entry.name, name_width - 1))
    };
    used += name.width();
    spans.push(Span::styled(
        name,
        if entry.origin.is_virtual() {
            Style::default().fg(Color::Red)
        } else {
            git_name_style(entry.git_summary, entry.is_dir)
        },
    ));

    if show_status {
        let marks = git_marks(entry.git_summary);
        let marks_width: usize = marks.iter().map(Span::width).sum();
        spans.push(Span::raw(
            " ".repeat(width.saturating_sub(used + marks_width)),
        ));
        spans.extend(marks);
    }
    Line::from(spans)
}

pub(super) fn text_prefix(text: &str, width: usize) -> &str {
    let mut used = 0;
    let mut end = 0;
    for (index, grapheme) in text.grapheme_indices(true) {
        let grapheme_width = grapheme.width();
        if used + grapheme_width > width {
            break;
        }
        used += grapheme_width;
        end = index + grapheme.len();
    }
    &text[..end]
}

fn git_name_style(summary: GitSummary, is_dir: bool) -> Style {
    let color = if summary.conflicted {
        Color::Red
    } else if summary.ignored {
        if is_dir {
            return Style::default();
        }
        Color::DarkGray
    } else if summary.has_modified {
        Color::Yellow
    } else if summary.has_new {
        Color::Green
    } else {
        return Style::default();
    };
    Style::default().fg(color)
}

fn git_marks(summary: GitSummary) -> Vec<Span<'static>> {
    if summary.conflicted {
        return vec![Span::styled("!", Style::default().fg(Color::Red))];
    }
    if summary.ignored {
        return Vec::new();
    }
    let mut spans = Vec::new();
    for (present, symbol, color) in [
        (summary.staged, "✓", Color::Cyan),
        (summary.unstaged, "M", Color::Yellow),
        (summary.deleted, "D", Color::Red),
        (summary.untracked, "?", Color::Green),
    ] {
        if present {
            if !spans.is_empty() {
                spans.push(Span::raw(" "));
            }
            spans.push(Span::styled(symbol, Style::default().fg(color)));
        }
    }
    spans
}

fn hint_lines(actions: &'static [(&str, &str)], width: u16) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut spans = Vec::new();
    let mut used = 0;
    for &(key, description) in actions {
        let action_width = key.width() + 1 + description.width();
        if !spans.is_empty() && used + 3 + action_width > usize::from(width) {
            lines.push(Line::from(std::mem::take(&mut spans)));
            used = 0;
        }
        if !spans.is_empty() {
            spans.push(Span::raw("   "));
            used += 3;
        }
        spans.push(Span::styled(key, Style::default().fg(Color::Yellow).bold()));
        spans.push(Span::styled(
            format!(" {description}"),
            Style::default().fg(Color::Gray),
        ));
        used += action_width;
    }
    if !spans.is_empty() {
        lines.push(Line::from(spans));
    }
    lines
}
