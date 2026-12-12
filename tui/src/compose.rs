//! The compose line's text, kept per chat.

/// Maximum number of undo states retained per chat draft.
const MAX_UNDO: usize = 100;

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Whitespace,
    Word,
    Punct,
}

fn char_class(c: char) -> CharClass {
    if c.is_whitespace() {
        CharClass::Whitespace
    } else if c.is_alphanumeric() || c == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

/// What the user has typed into a chat's compose line and not sent yet.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Draft {
    text: String,
    /// A byte index into `text`, on a char boundary.
    cursor: usize,
    /// Previous `(text, cursor)` snapshots for Vim `u` undo, oldest first.
    undo: Vec<(String, usize)>,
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

    /// Records the current text and cursor on the undo stack.
    pub fn save_undo(&mut self) {
        if self.undo.len() >= MAX_UNDO {
            self.undo.remove(0);
        }
        self.undo.push((self.text.clone(), self.cursor));
    }

    /// Restores the last saved undo state, clamping the cursor for Vim Normal mode.
    pub fn undo(&mut self) -> bool {
        let Some((text, cursor)) = self.undo.pop() else {
            return false;
        };
        self.text = text;
        self.cursor = cursor.min(self.text.len());
        self.clamp_normal();
        true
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
        self.cursor = self.line_start(self.cursor);
    }

    /// Moves the cursor to the end of its line.
    pub fn end(&mut self) {
        self.cursor = self.line_end(self.cursor);
    }

    /// Clamps the cursor back onto the last char of its line when sitting at EOL/EOF, as Vim
    /// Normal mode requires. On an empty line the cursor stays at the line's start.
    pub fn clamp_normal(&mut self) {
        let start = self.line_start(self.cursor);
        let end = self.line_end(self.cursor);
        if self.cursor >= end {
            self.cursor = self.last_char_on_line(start, end);
        }
    }

    /// Current character column within the cursor's line.
    #[must_use]
    pub fn line_char_col(&self) -> usize {
        let start = self.line_start(self.cursor);
        self.text[start..self.cursor].chars().count()
    }

    /// Vim `h`: moves left one char within the current line.
    pub fn vim_left(&mut self) {
        let start = self.line_start(self.cursor);
        if self.cursor > start
            && let Some(c) = self.text[start..self.cursor].chars().next_back()
        {
            self.cursor -= c.len_utf8();
        }
    }

    /// Vim `l`: moves right one char within the current line, staying on a char.
    pub fn vim_right(&mut self) {
        let start = self.line_start(self.cursor);
        let end = self.line_end(self.cursor);
        let last = self.last_char_on_line(start, end);
        if self.cursor < last
            && let Some(c) = self.text[self.cursor..end].chars().next()
        {
            self.cursor += c.len_utf8();
        }
    }

    /// Vim `k`: moves up one line, aiming for character column `target_col` (or the current
    /// column when `None`).
    pub fn vim_up(&mut self, target_col: Option<usize>) {
        let start = self.line_start(self.cursor);
        if start == 0 {
            return;
        }
        let col = target_col.unwrap_or_else(|| self.text[start..self.cursor].chars().count());
        let prev_end = start - 1;
        let prev_start = self.line_start(prev_end);
        self.cursor = self.byte_at_normal_col(prev_start, prev_end, col);
    }

    /// Vim `j`: moves down one line, aiming for character column `target_col` (or the current
    /// column when `None`).
    pub fn vim_down(&mut self, target_col: Option<usize>) {
        let end = self.line_end(self.cursor);
        if end >= self.text.len() {
            return;
        }
        let start = self.line_start(self.cursor);
        let col = target_col.unwrap_or_else(|| self.text[start..self.cursor].chars().count());
        let next_start = end + 1;
        let next_end = self.line_end(next_start);
        self.cursor = self.byte_at_normal_col(next_start, next_end, col);
    }

    /// Vim `^`: moves to the first non-whitespace char on the current line.
    pub fn vim_first_non_blank(&mut self) {
        let start = self.line_start(self.cursor);
        let end = self.line_end(self.cursor);
        self.cursor = self.text[start..end]
            .char_indices()
            .find(|&(_, c)| !c.is_whitespace())
            .map_or_else(|| self.last_char_on_line(start, end), |(i, _)| start + i);
    }

    /// Vim `$`: moves to the last char on the current line.
    pub fn vim_line_end(&mut self) {
        let start = self.line_start(self.cursor);
        let end = self.line_end(self.cursor);
        self.cursor = self.last_char_on_line(start, end);
    }

    /// Vim `gg`: moves to the first line's first non-blank char.
    pub fn vim_top(&mut self) {
        self.cursor = 0;
        self.vim_first_non_blank();
    }

    /// Vim `G`: moves to the last line's first non-blank char.
    pub fn vim_last_line(&mut self) {
        self.cursor = self.text.len();
        self.vim_first_non_blank();
    }

    /// Vim `w`: moves forward to the start of the next word.
    pub fn vim_word_forward(&mut self) {
        let mut iter = self.text[self.cursor..].char_indices().peekable();
        let Some((_, first)) = iter.next() else {
            return;
        };
        let first_class = char_class(first);
        if first_class != CharClass::Whitespace {
            while iter
                .peek()
                .is_some_and(|&(_, c)| char_class(c) == first_class)
            {
                iter.next();
            }
        }
        while iter
            .peek()
            .is_some_and(|&(_, c)| char_class(c) == CharClass::Whitespace)
        {
            iter.next();
        }
        if let Some(&(rel, _)) = iter.peek() {
            self.cursor += rel;
        } else {
            self.cursor = self.text.len();
            self.clamp_normal();
        }
    }

    /// Vim `b`: moves backward to the start of the previous (or current) word.
    pub fn vim_word_backward(&mut self) {
        let mut iter = self.text[..self.cursor].char_indices().rev().peekable();
        while iter
            .peek()
            .is_some_and(|&(_, c)| char_class(c) == CharClass::Whitespace)
        {
            iter.next();
        }
        let Some((mut first_idx, last)) = iter.next() else {
            self.cursor = 0;
            return;
        };
        let target_class = char_class(last);
        while let Some(&(idx, c)) = iter.peek() {
            if char_class(c) != target_class {
                break;
            }
            first_idx = idx;
            iter.next();
        }
        self.cursor = first_idx;
    }

    /// Vim `e`: moves forward to the end of the current (or next) word.
    pub fn vim_word_end(&mut self) {
        let mut iter = self.text[self.cursor..].char_indices().peekable();
        if iter.next().is_none() {
            return;
        }
        while iter
            .peek()
            .is_some_and(|&(_, c)| char_class(c) == CharClass::Whitespace)
        {
            iter.next();
        }
        let Some((mut last_rel, first)) = iter.next() else {
            return;
        };
        let target_class = char_class(first);
        while let Some(&(rel, c)) = iter.peek() {
            if char_class(c) != target_class {
                break;
            }
            last_rel = rel;
            iter.next();
        }
        self.cursor += last_rel;
    }

    /// Vim `a`: moves right one char on the current line (if not empty) to append after cursor.
    pub fn vim_append(&mut self) {
        let end = self.line_end(self.cursor);
        if self.cursor < end
            && let Some(c) = self.text[self.cursor..end].chars().next()
        {
            self.cursor += c.len_utf8();
        }
    }

    /// Vim `I`: moves to the first non-blank char on the current line (or line start if blank).
    pub fn vim_insert_line_start(&mut self) {
        let start = self.line_start(self.cursor);
        let end = self.line_end(self.cursor);
        self.cursor = self.text[start..end]
            .char_indices()
            .find(|&(_, c)| !c.is_whitespace())
            .map_or(start, |(i, _)| start + i);
    }

    /// Vim `o`: inserts a new line below the current line and puts the cursor on it.
    pub fn vim_open_below(&mut self) {
        self.save_undo();
        let end = self.line_end(self.cursor);
        self.text.insert(end, '\n');
        self.cursor = end + 1;
    }

    /// Vim `O`: inserts a new line above the current line and puts the cursor on it.
    pub fn vim_open_above(&mut self) {
        self.save_undo();
        let start = self.line_start(self.cursor);
        self.text.insert(start, '\n');
        self.cursor = start;
    }

    /// Vim `x`: deletes the char under the cursor within the current line.
    pub fn vim_delete_char(&mut self) {
        let end = self.line_end(self.cursor);
        if self.cursor < end {
            self.save_undo();
            self.text.remove(self.cursor);
            self.clamp_normal();
        }
    }

    /// Vim `dd`: deletes the current line (and its adjacent line break when multi-line).
    pub fn vim_delete_line(&mut self) {
        if self.text.is_empty() {
            return;
        }
        self.save_undo();
        let start = self.line_start(self.cursor);
        let end = self.line_end(self.cursor);
        if end < self.text.len() {
            self.text.drain(start..=end);
            self.cursor = start;
        } else if start > 0 {
            self.text.drain((start - 1)..end);
            self.cursor = start - 1;
        } else {
            self.text.clear();
            self.cursor = 0;
        }
        self.vim_first_non_blank();
    }

    /// Vim `D`: deletes from the cursor through the end of the current line.
    pub fn vim_delete_to_end(&mut self) {
        let end = self.line_end(self.cursor);
        if self.cursor < end {
            self.save_undo();
            self.text.drain(self.cursor..end);
            self.clamp_normal();
        }
    }

    /// Vim `C`: deletes from the cursor through the end of the current line for Insert mode.
    /// Returns `true` when an undo snapshot was recorded.
    pub fn vim_change_to_end(&mut self) -> bool {
        let end = self.line_end(self.cursor);
        if self.cursor < end {
            self.save_undo();
            self.text.drain(self.cursor..end);
            true
        } else {
            false
        }
    }

    /// Vim `dw`: deletes from the cursor to the start of the next word on the current line.
    pub fn vim_delete_word(&mut self) {
        let target = self.dw_end();
        if target > self.cursor {
            self.save_undo();
            self.text.drain(self.cursor..target);
            self.clamp_normal();
        }
    }

    /// Vim `cw`: deletes the word under the cursor (stopping before trailing spaces, like Vim)
    /// for Insert mode. Returns `true` when an undo snapshot was recorded.
    pub fn vim_change_word(&mut self) -> bool {
        let target = self.cw_end();
        if target > self.cursor {
            self.save_undo();
            self.text.drain(self.cursor..target);
            true
        } else {
            false
        }
    }

    /// Vim `cc`: clears the current line's contents and places the cursor at its start for Insert
    /// mode. Returns `true` when an undo snapshot was recorded.
    pub fn vim_change_line(&mut self) -> bool {
        let start = self.line_start(self.cursor);
        let end = self.line_end(self.cursor);
        if start < end {
            self.save_undo();
            self.text.drain(start..end);
            self.cursor = start;
            true
        } else {
            self.cursor = start;
            false
        }
    }

    /// Vim `r<char>`: replaces the char under the cursor within the current line.
    pub fn vim_replace_char(&mut self, c: char) {
        let end = self.line_end(self.cursor);
        if self.cursor < end
            && let Some(old) = self.text[self.cursor..end].chars().next()
        {
            self.save_undo();
            let next = self.cursor + old.len_utf8();
            let mut buf = [0; 4];
            self.text
                .replace_range(self.cursor..next, c.encode_utf8(&mut buf));
        }
    }

    /// Replaces the text and puts the cursor at the end without discarding the undo stack.
    pub fn replace(&mut self, s: &str) {
        self.text.clear();
        self.text.push_str(s);
        self.cursor = self.text.len();
    }

    /// The text, leaving the draft empty.
    pub fn take(&mut self) -> String {
        std::mem::take(self).text
    }

    fn line_start(&self, pos: usize) -> usize {
        self.text[..pos].rfind('\n').map_or(0, |at| at + 1)
    }

    fn line_end(&self, pos: usize) -> usize {
        self.text[pos..]
            .find('\n')
            .map_or(self.text.len(), |at| pos + at)
    }

    fn last_char_on_line(&self, start: usize, end: usize) -> usize {
        self.text[start..end]
            .chars()
            .next_back()
            .map_or(start, |c| end - c.len_utf8())
    }

    fn byte_at_normal_col(&self, start: usize, end: usize, col: usize) -> usize {
        if start == end {
            return start;
        }
        self.text[start..end]
            .char_indices()
            .nth(col)
            .map_or_else(|| self.last_char_on_line(start, end), |(i, _)| start + i)
    }

    fn dw_end(&self) -> usize {
        let end = self.line_end(self.cursor);
        if self.cursor >= end {
            return self.cursor;
        }
        let mut iter = self.text[self.cursor..end].char_indices().peekable();
        let Some((_, first)) = iter.next() else {
            return self.cursor;
        };
        let first_class = char_class(first);
        if first_class != CharClass::Whitespace {
            while iter
                .peek()
                .is_some_and(|&(_, c)| char_class(c) == first_class)
            {
                iter.next();
            }
        }
        while iter
            .peek()
            .is_some_and(|&(_, c)| char_class(c) == CharClass::Whitespace)
        {
            iter.next();
        }
        iter.peek().map_or(end, |&(rel, _)| self.cursor + rel)
    }

    fn cw_end(&self) -> usize {
        let end = self.line_end(self.cursor);
        if self.cursor >= end {
            return self.cursor;
        }
        let mut iter = self.text[self.cursor..end].char_indices().peekable();
        let Some((_, first)) = iter.next() else {
            return self.cursor;
        };
        let first_class = char_class(first);
        while iter
            .peek()
            .is_some_and(|&(_, c)| char_class(c) == first_class)
        {
            iter.next();
        }
        iter.peek().map_or(end, |&(rel, _)| self.cursor + rel)
    }

    /// A draft of `text` with the cursor at byte `cursor`.
    #[cfg(test)]
    pub(crate) fn with_text(text: &str, cursor: usize) -> Self {
        assert!(text.is_char_boundary(cursor), "the cursor splits a char");
        Self {
            text: text.to_owned(),
            cursor,
            undo: Vec::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Draft, MAX_UNDO};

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

    #[test]
    fn vim_hjkl_and_line_motions_handle_multiline_and_unicode() {
        let mut draft = Draft::with_text("  aé👍b\n\n  xyz", 0);
        draft.vim_first_non_blank();
        assert_eq!(draft.cursor(), 2); // 'a'
        draft.vim_right();
        assert_eq!(draft.cursor(), 3); // 'é'
        draft.vim_right();
        assert_eq!(draft.cursor(), 5); // '👍'
        draft.vim_right();
        assert_eq!(draft.cursor(), 9); // 'b'
        draft.vim_right();
        assert_eq!(draft.cursor(), 9); // clamped on last char
        draft.vim_left();
        assert_eq!(draft.cursor(), 5); // '👍'
        draft.home();
        assert_eq!(draft.cursor(), 0);
        draft.vim_left();
        assert_eq!(draft.cursor(), 0);
        draft.vim_line_end();
        assert_eq!(draft.cursor(), 9); // 'b'

        // Down across an empty line preserves target column when passed.
        let col = draft.line_char_col();
        assert_eq!(col, 5);
        draft.vim_down(Some(col));
        assert_eq!(draft.cursor(), 11); // empty middle line
        draft.vim_down(Some(col));
        assert_eq!(draft.cursor(), 16); // 'z' (last char of "  xyz", col 4 < 5)
        draft.vim_down(None);
        assert_eq!(draft.cursor(), 16); // already on last line

        draft.vim_up(Some(3));
        assert_eq!(draft.cursor(), 11); // empty middle line
        draft.vim_up(Some(3));
        assert_eq!(draft.cursor(), 3); // 'é' (col 3 on "  aé👍b")
        draft.vim_up(None);
        assert_eq!(draft.cursor(), 3); // already on first line

        draft.vim_last_line();
        assert_eq!(draft.cursor(), 14); // 'x'
        draft.vim_top();
        assert_eq!(draft.cursor(), 2); // 'a'
    }

    #[test]
    fn vim_word_motions_cross_words_punctuation_and_emoji() {
        let mut draft = Draft::with_text("aé, 👍bar baz", 0);
        // 'a' (0), 'é' (1..3), ',' (3), ' ' (4), '👍' (5..9), 'b' (9..12), ' ' (12), 'b' (13..16)
        draft.vim_word_forward();
        assert_eq!(draft.cursor(), 3); // ','
        draft.vim_word_forward();
        assert_eq!(draft.cursor(), 5); // '👍'
        draft.vim_word_forward();
        assert_eq!(draft.cursor(), 9); // 'b' of bar
        draft.vim_word_forward();
        assert_eq!(draft.cursor(), 13); // 'b' of baz
        draft.vim_word_forward();
        assert_eq!(draft.cursor(), 15); // 'z' (clamped last char)

        draft.vim_word_backward();
        assert_eq!(draft.cursor(), 13); // 'b' of baz
        draft.vim_word_backward();
        assert_eq!(draft.cursor(), 9); // 'b' of bar
        draft.vim_word_backward();
        assert_eq!(draft.cursor(), 5); // '👍'
        draft.vim_word_backward();
        assert_eq!(draft.cursor(), 3); // ','
        draft.vim_word_backward();
        assert_eq!(draft.cursor(), 0); // 'a'
        draft.vim_word_backward();
        assert_eq!(draft.cursor(), 0);

        draft.vim_word_end();
        assert_eq!(draft.cursor(), 1); // 'é'
        draft.vim_word_end();
        assert_eq!(draft.cursor(), 3); // ','
        draft.vim_word_end();
        assert_eq!(draft.cursor(), 5); // '👍'
        draft.vim_word_end();
        assert_eq!(draft.cursor(), 11); // 'r'
        draft.vim_word_end();
        assert_eq!(draft.cursor(), 15); // 'z'
        draft.vim_word_end();
        assert_eq!(draft.cursor(), 15);

        // Leading whitespace cases.
        let mut ws = Draft::with_text("   hi", 0);
        ws.vim_word_forward();
        assert_eq!(ws.cursor(), 3);
        ws.vim_word_backward();
        assert_eq!(ws.cursor(), 0);

        let mut empty = Draft::default();
        empty.vim_word_forward();
        empty.vim_word_backward();
        empty.vim_word_end();
        assert_eq!(empty.cursor(), 0);
    }

    #[test]
    fn vim_edits_and_undo_handle_unicode_and_multiline() {
        let mut draft = Draft::with_text("aé 👍b\nsecond line\nthird", 0);
        // x deletes 'a'
        draft.vim_delete_char();
        assert_eq!(state(&draft), ("é 👍b\nsecond line\nthird", 0));
        // r replaces 'é' with 'Z'
        draft.vim_replace_char('Z');
        assert_eq!(state(&draft), ("Z 👍b\nsecond line\nthird", 0));
        // dw deletes "Z "
        draft.vim_delete_word();
        assert_eq!(state(&draft), ("👍b\nsecond line\nthird", 0));
        // dw on emoji deletes "👍"
        draft.vim_delete_word();
        assert_eq!(state(&draft), ("b\nsecond line\nthird", 0));
        // D deletes to end of line
        draft.vim_delete_to_end();
        assert_eq!(state(&draft), ("\nsecond line\nthird", 0));
        // x on empty line does nothing and adds no undo entry
        draft.vim_delete_char();
        assert_eq!(state(&draft), ("\nsecond line\nthird", 0));

        // Undo step-by-step restores each state cleanly.
        assert!(draft.undo());
        assert_eq!(draft.text(), "b\nsecond line\nthird");
        assert!(draft.undo());
        assert_eq!(draft.text(), "👍b\nsecond line\nthird");
        assert!(draft.undo());
        assert_eq!(draft.text(), "Z 👍b\nsecond line\nthird");
        assert!(draft.undo());
        assert_eq!(draft.text(), "é 👍b\nsecond line\nthird");
        assert!(draft.undo());
        assert_eq!(draft.text(), "aé 👍b\nsecond line\nthird");
        assert!(!draft.undo());
    }

    #[test]
    fn vim_line_and_change_edits_with_open_lines() {
        let mut draft = Draft::with_text("one\ntwo\nthree", 4); // 't' of two
        draft.vim_delete_line();
        assert_eq!(state(&draft), ("one\nthree", 4));
        draft.vim_delete_line();
        assert_eq!(state(&draft), ("one", 0));
        draft.vim_delete_line();
        assert_eq!(state(&draft), ("", 0));
        draft.vim_delete_line(); // empty draft no-op
        assert_eq!(state(&draft), ("", 0));

        assert!(draft.undo());
        assert_eq!(draft.text(), "one");

        // o and O open lines below and above.
        draft.vim_open_below();
        draft.insert("two");
        assert_eq!(state(&draft), ("one\ntwo", 7));
        draft.vim_open_above();
        draft.insert("mid");
        assert_eq!(state(&draft), ("one\nmid\ntwo", 7));

        // cc clears only the current line and undo restores the pre-cc cursor column.
        let mut cc_draft = Draft::with_text("one\nmid\ntwo", 6); // 'd' in "mid"
        assert!(cc_draft.vim_change_line());
        assert_eq!(state(&cc_draft), ("one\n\ntwo", 4));
        assert!(!cc_draft.vim_change_line()); // already empty line
        assert!(cc_draft.undo());
        assert_eq!(state(&cc_draft), ("one\nmid\ntwo", 6));

        // cc clears only the current line.
        assert!(draft.vim_change_line());
        assert_eq!(state(&draft), ("one\n\ntwo", 4));
        assert!(!draft.vim_change_line()); // already empty line

        // cw stops before trailing space, C clears to EOL.
        let mut line = Draft::with_text("hello world!", 0);
        assert!(line.vim_change_word());
        assert_eq!(state(&line), (" world!", 0));
        line.insert("hi");
        line.clamp_normal();
        line.vim_word_forward(); // 'w'
        assert!(line.vim_change_to_end());
        assert_eq!(state(&line), ("hi ", 3));
        assert!(!line.vim_change_to_end()); // already at EOL

        // a and I positioning.
        let mut indented = Draft::with_text("  ab", 2);
        indented.vim_append();
        assert_eq!(indented.cursor(), 3);
        indented.vim_insert_line_start();
        assert_eq!(indented.cursor(), 2);
    }

    #[test]
    fn undo_stack_is_bounded() {
        let mut draft = Draft::default();
        for i in 0..(MAX_UNDO + 10) {
            draft.save_undo();
            draft.insert(&format!("{i} "));
        }
        let mut undone = 0;
        while draft.undo() {
            undone += 1;
        }
        assert_eq!(undone, MAX_UNDO);
    }
}
