//! The compose line's text, kept per chat.

/// What the user has typed into a chat's compose line and not sent yet.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Draft {
    text: String,
    /// A byte index into `text`, on a char boundary.
    cursor: usize,
}

impl Draft {
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    /// Where the cursor is: a byte index into the text, on a char boundary.
    #[must_use]
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Puts `s` in at the cursor, and the cursor after it.
    pub fn insert(&mut self, s: &str) {
        self.text.insert_str(self.cursor, s);
        self.cursor += s.len();
    }

    /// Removes the char before the cursor.
    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.left();
            self.delete();
        }
    }

    /// Removes the char at the cursor.
    pub fn delete(&mut self) {
        if self.cursor < self.text.len() {
            self.text.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        if let Some(c) = self.text[..self.cursor].chars().next_back() {
            self.cursor -= c.len_utf8();
        }
    }

    pub fn right(&mut self) {
        if let Some(c) = self.text[self.cursor..].chars().next() {
            self.cursor += c.len_utf8();
        }
    }

    /// Moves the cursor to the start of its line.
    pub fn home(&mut self) {
        self.cursor = self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1);
    }

    /// Moves the cursor to the end of its line.
    pub fn end(&mut self) {
        self.cursor = self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |at| self.cursor + at);
    }

    /// The text, leaving the draft empty.
    pub fn take(&mut self) -> String {
        std::mem::take(self).text
    }

    /// A draft of `text` with the cursor at byte `cursor`.
    #[cfg(test)]
    pub(crate) fn with_text(text: &str, cursor: usize) -> Self {
        assert!(text.is_char_boundary(cursor), "the cursor splits a char");
        Self {
            text: text.to_owned(),
            cursor,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Draft;

    fn state(draft: &Draft) -> (&str, usize) {
        (draft.text(), draft.cursor())
    }

    #[test]
    fn draft_edits_respect_char_boundaries() {
        let mut draft = Draft::default();
        draft.insert("aé👍b");
        assert_eq!(state(&draft), ("aé👍b", 8));
        draft.left();
        draft.backspace();
        assert_eq!(state(&draft), ("aéb", 3));
        draft.backspace();
        assert_eq!(state(&draft), ("ab", 1));
        draft.insert("👍");
        draft.left();
        draft.left();
        assert_eq!(state(&draft), ("a👍b", 0));
        draft.right();
        draft.delete();
        assert_eq!(state(&draft), ("ab", 1));
        draft.right();
        draft.right();
        assert_eq!(state(&draft), ("ab", 2));
        // At either end there is nothing to step over or remove.
        draft.delete();
        draft.home();
        draft.backspace();
        draft.left();
        assert_eq!(state(&draft), ("ab", 0));
    }

    #[test]
    fn home_and_end_keep_to_the_cursors_line() {
        let mut draft = Draft::with_text("one\ntwo\nthree", 5);
        draft.home();
        assert_eq!(draft.cursor(), 4);
        draft.end();
        assert_eq!(draft.cursor(), 7);
        draft.right();
        draft.right();
        draft.end();
        assert_eq!(draft.cursor(), 13);
        draft.home();
        assert_eq!(draft.cursor(), 8);
        let mut empty_last_line = Draft::with_text("one\n", 4);
        empty_last_line.home();
        assert_eq!(empty_last_line.cursor(), 4);
        empty_last_line.end();
        assert_eq!(empty_last_line.cursor(), 4);
    }

    #[test]
    fn insert_goes_in_at_the_cursor_and_take_empties() {
        let mut draft = Draft::with_text("ac", 1);
        draft.insert("b\n");
        assert_eq!(state(&draft), ("ab\nc", 3));
        assert_eq!(draft.take(), "ab\nc");
        assert_eq!(draft, Draft::default());
    }
}
