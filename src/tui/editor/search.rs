use std::{
    ops::Range,
    time::{Duration, Instant},
};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Position, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Paragraph},
};

use super::super::input::TextInput;
use crate::editor::{
    Document,
    search::{Client, Direction, Matches, Operation, Options, Output, Replacement, Request},
};

#[derive(Debug)]
pub(in crate::tui) struct Panel {
    open: bool,
    replace: bool,
    replacement_focus: bool,
    select_input: bool,
    query: TextInput,
    replacement: TextInput,
    options: Options,
    client: Option<Client>,
    pending: Option<(Instant, Operation)>,
    busy: bool,
    preparing: bool,
    matches: Option<Matches>,
    prepared: Option<(u64, Replacement)>,
    message: Option<String>,
    view: Vec<Range<usize>>,
    requested_view: Vec<Range<usize>>,
    revision: Option<u64>,
}

impl Default for Panel {
    fn default() -> Self {
        Self {
            open: false,
            replace: false,
            replacement_focus: false,
            select_input: false,
            query: TextInput::default(),
            replacement: TextInput::default(),
            options: Options {
                case_sensitive: true,
                ..Options::default()
            },
            client: None,
            pending: None,
            busy: false,
            preparing: false,
            matches: None,
            prepared: None,
            message: None,
            view: Vec::new(),
            requested_view: Vec::new(),
            revision: None,
        }
    }
}

impl Panel {
    pub fn is_open(&self) -> bool {
        self.open
    }
    pub fn height(&self) -> u16 {
        if !self.open {
            0
        } else if self.replace {
            5
        } else {
            4
        }
    }
    pub fn cancel(&mut self) {
        if let Some(client) = &mut self.client {
            client.cancel();
        }
        self.pending = None;
        self.busy = false;
        self.preparing = false;
        self.prepared = None;
    }
    pub fn reset(&mut self) {
        self.cancel();
        self.matches = None;
        self.revision = None;
        if self.open {
            self.schedule(Operation::Scan(Direction::Keep), false);
        }
    }
    fn schedule(&mut self, operation: Operation, delayed: bool) {
        self.cancel();
        if self.query.text().is_empty() {
            self.matches = None;
            self.message = None;
            return;
        }
        self.pending = Some((
            Instant::now()
                + if delayed {
                    Duration::from_millis(100)
                } else {
                    Duration::ZERO
                },
            operation,
        ));
        self.message = None;
    }
    pub fn document_changed(&mut self) {
        self.matches = None;
        if self.open {
            self.schedule(Operation::Scan(Direction::Keep), true);
        }
    }
    fn open(&mut self, replace: bool) {
        if self.client.is_none() {
            match Client::start() {
                Ok(client) => self.client = Some(client),
                Err(error) => {
                    self.message = Some(error.to_string());
                    return;
                }
            }
        }
        self.open = true;
        self.replace = replace;
        self.replacement_focus = false;
        self.select_input = false;
        self.schedule(Operation::Scan(Direction::Keep), false);
    }

    fn field(&mut self) -> &mut TextInput {
        if self.replacement_focus {
            &mut self.replacement
        } else {
            &mut self.query
        }
    }
    fn field_changed(&mut self, query: bool) {
        if query {
            self.matches = None;
        }
        self.schedule(Operation::Scan(Direction::Keep), true);
    }
    pub fn paste(&mut self, text: &str) {
        let query = !self.replacement_focus;
        let value: String = text.chars().filter(|ch| !ch.is_control()).collect();
        let current = if self.select_input {
            0
        } else {
            self.field().text().len()
        };
        if query && current.saturating_add(value.len()) > 64 * 1024 {
            self.message = Some("Query exceeds 64 KiB".into());
            return;
        }
        if self.select_input {
            *self.field() = TextInput::default();
            self.select_input = false;
        }
        self.field().insert_text(&value);
        self.field_changed(query);
    }

    pub fn handle(
        &mut self,
        key: KeyEvent,
        document: &mut Document,
        clipboard: &mut String,
    ) -> bool {
        let control = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);
        if key.code == KeyCode::F(3) || control && key.code == KeyCode::Char('f') {
            self.open(false);
            return true;
        }
        if key.code == KeyCode::F(4) || control && key.code == KeyCode::Char('h') {
            self.open(true);
            return true;
        }
        if !self.open {
            return false;
        }
        if control && matches!(key.code, KeyCode::Char('s' | 'q')) {
            return false;
        }
        if key.code == KeyCode::Esc {
            if self.prepared.is_some() || self.preparing {
                self.cancel();
                self.message = Some("Replacement cancelled".into());
            } else {
                self.cancel();
                self.open = false;
                self.matches = None;
            }
            return true;
        }
        if key.code == KeyCode::Enter {
            if let Some((revision, replacement)) = self.prepared.take() {
                if replacement.count > 0
                    && document.replace_text(revision, replacement.text, replacement.first)
                {
                    self.message = Some(format!("Replaced {} matches", replacement.count));
                    self.document_changed();
                } else {
                    self.message = Some("Document changed; prepare replacement again".into());
                }
            } else {
                let direction = if key.modifiers.contains(KeyModifiers::SHIFT) {
                    Direction::Previous
                } else {
                    Direction::Next
                };
                self.schedule(Operation::Scan(direction), false);
            }
            return true;
        }
        match key.code {
            KeyCode::F(5) if self.replace => {
                self.schedule(Operation::ReplaceOne(self.replacement.text().into()), false);
                return true;
            }
            KeyCode::F(6) if self.replace => {
                self.schedule(Operation::ReplaceAll(self.replacement.text().into()), false);
                return true;
            }
            KeyCode::F(7) => {
                self.options.regex = !self.options.regex;
                self.matches = None;
                self.schedule(Operation::Scan(Direction::Keep), false);
                return true;
            }
            KeyCode::F(8) => {
                self.options.case_sensitive = !self.options.case_sensitive;
                self.matches = None;
                self.schedule(Operation::Scan(Direction::Keep), false);
                return true;
            }
            KeyCode::Tab if self.replace => {
                self.replacement_focus = !self.replacement_focus;
                self.select_input = false;
                return true;
            }
            _ => {}
        }
        let query = !self.replacement_focus;
        let before = self.field().text().to_owned();
        if control {
            match key.code {
                KeyCode::Char('a') => self.select_input = true,
                KeyCode::Char('c') if self.select_input => *clipboard = self.field().text().into(),
                KeyCode::Char('x') if self.select_input => {
                    *clipboard = self.field().text().into();
                    *self.field() = TextInput::default();
                    self.select_input = false;
                }
                KeyCode::Char('v') => self.paste(clipboard),
                _ => {}
            }
        } else if !key.modifiers.contains(KeyModifiers::ALT)
            || key
                .modifiers
                .contains(KeyModifiers::CONTROL | KeyModifiers::ALT)
        {
            match key.code {
                KeyCode::Char(ch) if !ch.is_control() => {
                    if self.select_input {
                        *self.field() = TextInput::default();
                        self.select_input = false;
                    }
                    self.field().insert(ch);
                }
                KeyCode::Backspace | KeyCode::Delete if self.select_input => {
                    *self.field() = TextInput::default();
                    self.select_input = false;
                }
                KeyCode::Backspace => self.field().backspace(),
                KeyCode::Delete => self.field().delete(),
                KeyCode::Left => {
                    self.select_input = false;
                    self.field().move_left();
                }
                KeyCode::Right => {
                    self.select_input = false;
                    self.field().move_right();
                }
                KeyCode::Home => {
                    self.select_input = false;
                    self.field().home();
                }
                KeyCode::End => {
                    self.select_input = false;
                    self.field().end();
                }
                _ => {}
            }
        }
        if self.field().text() != before {
            self.field_changed(query);
        }
        true
    }

    pub fn observe(&mut self, view: Vec<Range<usize>>) {
        if self.view != view {
            self.view = view;
            if self.open && !self.busy && self.pending.is_none() && self.prepared.is_none() {
                self.schedule(Operation::Scan(Direction::Keep), false);
            }
        }
    }

    pub fn poll(&mut self, document: &mut Document) -> bool {
        if !self.open {
            return false;
        }
        if self
            .revision
            .is_some_and(|revision| revision != document.revision())
        {
            self.document_changed();
        }
        self.revision = Some(document.revision());
        let mut changed = false;
        if let Some(response) = self.client.as_mut().and_then(Client::poll) {
            self.busy = false;
            self.preparing = false;
            changed = true;
            if response.revision == document.revision() {
                match response.result {
                    Ok(Output::Matches(matches)) => {
                        if let Some(active) = &matches.active {
                            document.move_to(active.start, false);
                        }
                        self.matches = Some(matches);
                    }
                    Ok(Output::Replacement(replacement))
                        if replacement.all && replacement.count > 0 =>
                    {
                        self.prepared = Some((response.revision, replacement));
                    }
                    Ok(Output::Replacement(replacement)) if replacement.count > 0 => {
                        document.replace_text(
                            response.revision,
                            replacement.text,
                            replacement.first,
                        );
                        document.move_to(replacement.caret, false);
                        if document.cursor() < replacement.caret {
                            document.move_to(document.boundary(document.cursor(), true), false);
                        }
                        self.document_changed();
                    }
                    Ok(Output::Replacement(_)) => {
                        self.message = Some("No matches to replace".into())
                    }
                    Err(error) => {
                        self.matches = None;
                        self.message = Some(error);
                    }
                }
            }
        }
        if changed
            && self.requested_view != self.view
            && self.prepared.is_none()
            && self.pending.is_none()
        {
            self.schedule(Operation::Scan(Direction::Keep), false);
        }
        if self
            .pending
            .as_ref()
            .is_some_and(|(due, _)| Instant::now() >= *due)
            && let Some((_, operation)) = self.pending.take()
            && let Some(client) = &mut self.client
        {
            self.options.query = self.query.text().into();
            self.preparing = matches!(
                operation,
                Operation::ReplaceAll(_) | Operation::ReplaceOne(_)
            );
            self.requested_view = self.view.clone();
            client.request(Request {
                text: document.text().clone(),
                revision: document.revision(),
                options: self.options.clone(),
                operation,
                active: self
                    .matches
                    .as_ref()
                    .and_then(|matches| matches.active.clone()),
                caret: document.cursor(),
                visible: self
                    .view
                    .iter()
                    .map(|view| {
                        view.start.min(document.text().len_chars())
                            ..view.end.min(document.text().len_chars())
                    })
                    .collect(),
                newline: document.newline,
            });
            self.busy = true;
            changed = true;
        }
        changed
    }

    pub fn mark(&self, range: Range<usize>) -> Option<Style> {
        if !self.open {
            return None;
        }
        let matches = self.matches.as_ref()?;
        let intersects = |hit: &Range<usize>| {
            if hit.is_empty() {
                range.contains(&hit.start) || range.is_empty() && range.start == hit.start
            } else {
                hit.start < range.end && range.start < hit.end
            }
        };
        if matches.active.as_ref().is_some_and(intersects) {
            return Some(Style::default().bg(Color::Yellow).fg(Color::Black));
        }
        let index = matches.visible.partition_point(|hit| {
            hit.end < range.start || hit.end == range.start && !hit.is_empty()
        });
        matches
            .visible
            .get(index)
            .filter(|hit| intersects(hit))
            .map(|_| Style::default().bg(Color::DarkGray).fg(Color::White))
    }

    pub fn draw(&self, frame: &mut Frame, area: Rect) {
        if !self.open {
            return;
        }
        let title = format!(
            "Find | regex {} F7 | case {} F8",
            if self.options.regex { "on" } else { "off" },
            if self.options.case_sensitive {
                "on"
            } else {
                "off"
            }
        );
        let block = Block::bordered().title(title);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let status = if let Some((_, replacement)) = &self.prepared {
            format!(
                "Replace {} matches? Enter confirm | Esc cancel",
                replacement.count
            )
        } else if let Some(message) = &self.message {
            message.clone()
        } else if self.busy || self.pending.is_some() {
            "Searching… Esc cancels replacement".into()
        } else if let Some(matches) = &self.matches {
            format!(
                "{} / {} | Enter next, Shift+Enter previous | F5 replace, F6 all",
                matches.ordinal, matches.count
            )
        } else {
            "Enter a query | Esc back".into()
        };
        let fields = if self.replace { 2 } else { 1 };
        for index in 0..fields {
            if index >= inner.height {
                break;
            }
            let (label, input) = if index == 0 {
                ("Find: ", &self.query)
            } else {
                ("With: ", &self.replacement)
            };
            let width = usize::from(inner.width).saturating_sub(label.len());
            let (text, cursor) = input.visible(width);
            let focused = self.replacement_focus == (index == 1);
            let style = if focused && self.select_input {
                Style::default().add_modifier(Modifier::REVERSED)
            } else {
                Style::default()
            };
            frame.render_widget(
                Paragraph::new(Line::from(vec![
                    Span::raw(label),
                    Span::styled(text, style),
                ])),
                Rect::new(inner.x, inner.y + index, inner.width, 1),
            );
            if focused && width > 0 {
                frame.set_cursor_position(Position::new(
                    inner.x + label.len() as u16 + cursor.min(width - 1) as u16,
                    inner.y + index,
                ));
            }
        }
        if inner.height > fields {
            frame.render_widget(
                Paragraph::new(status),
                Rect::new(inner.x, inner.y + fields, inner.width, 1),
            );
        }
    }
}
