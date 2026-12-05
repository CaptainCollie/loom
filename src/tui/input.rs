use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Default)]
pub(super) struct TextInput {
    text: String,
    cursor: usize,
}

impl TextInput {
    pub(super) fn from_text(text: String) -> Self {
        let cursor = text.chars().count();
        Self { text, cursor }
    }
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn byte_index(&self) -> usize {
        self.text
            .char_indices()
            .nth(self.cursor)
            .map_or(self.text.len(), |(index, _)| index)
    }

    pub(super) fn visible(&self, width: usize) -> (&str, usize) {
        let cursor = self.byte_index();
        let mut start = cursor;
        let mut cells = 0;
        for (index, grapheme) in self.text[..cursor].grapheme_indices(true).rev() {
            let next = cells + grapheme.width();
            if next >= width {
                break;
            }
            start = index;
            cells = next;
        }
        (&self.text[start..], cells)
    }

    pub(super) fn insert(&mut self, ch: char) {
        self.text.insert(self.byte_index(), ch);
        self.cursor += 1;
    }

    pub(super) fn insert_text(&mut self, value: &str) {
        self.text.insert_str(self.byte_index(), value);
        self.cursor += value.chars().count();
    }

    pub(super) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let end = self.byte_index();
        self.move_left();
        let start = self.byte_index();
        self.text.replace_range(start..end, "");
    }

    pub(super) fn move_left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub(super) fn delete(&mut self) {
        let at = self.byte_index();
        if at < self.text.len() {
            self.text.remove(at);
        }
    }

    pub(super) fn home(&mut self) {
        self.cursor = 0;
    }
    pub(super) fn end(&mut self) {
        self.cursor = self.text.chars().count();
    }

    pub(super) fn move_right(&mut self) {
        self.cursor = self.cursor.saturating_add(1).min(self.text.chars().count());
    }
}
