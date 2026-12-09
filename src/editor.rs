//! Single-line text editor with history, used for the input field.

use unicode_width::UnicodeWidthChar;

#[derive(Default)]
pub struct LineEditor {
    buf: Vec<char>,
    cursor: usize,
    /// First display column shown (horizontal scrolling).
    scroll: usize,
    history: Vec<String>,
    /// Index into `history` while browsing it.
    hist_pos: Option<usize>,
    /// What was typed before browsing history started.
    draft: String,
}

const HISTORY_MAX: usize = 1000;

impl LineEditor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_text(text: &str) -> Self {
        let mut e = Self::new();
        e.set(text);
        e
    }

    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    pub fn set(&mut self, text: &str) {
        self.buf = text.chars().collect();
        self.cursor = self.buf.len();
    }

    pub fn clear(&mut self) {
        self.buf.clear();
        self.cursor = 0;
        self.scroll = 0;
        self.hist_pos = None;
    }

    /// Return the text, clear the editor and remember it in the history.
    pub fn take(&mut self) -> String {
        let text = self.text();
        if !text.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
            if self.history.len() > HISTORY_MAX {
                self.history.remove(0);
            }
        }
        self.clear();
        text
    }

    pub fn text_before_cursor(&self) -> String {
        self.buf[..self.cursor].iter().collect()
    }

    /// The character right after the cursor.
    pub fn char_at_cursor(&self) -> Option<char> {
        self.buf.get(self.cursor).copied()
    }

    /// Replace the characters from `start` up to the cursor with `text`,
    /// leaving the cursor after it.
    pub fn replace_before_cursor(&mut self, start: usize, text: &str) {
        let start = start.min(self.cursor);
        let new: Vec<char> = text.chars().collect();
        let n = new.len();
        self.buf.splice(start..self.cursor, new);
        self.cursor = start + n;
    }

    /// Display width of the text between the horizontal scroll position and
    /// character `index` (for placing a popup under a word).
    pub fn column_of(&self, index: usize) -> usize {
        let w = |c: &char| {
            if *c == '\t' {
                1
            } else {
                c.width().unwrap_or(0)
            }
        };
        let col: usize = self.buf[..index.min(self.buf.len())].iter().map(w).sum();
        col.saturating_sub(self.scroll)
    }

    pub fn insert(&mut self, c: char) {
        self.buf.insert(self.cursor, c);
        self.cursor += 1;
    }

    pub fn insert_str(&mut self, s: &str) {
        for c in s.chars().filter(|c| !c.is_control() || *c == '\t') {
            self.insert(c);
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.buf.remove(self.cursor);
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.buf.len() {
            self.buf.remove(self.cursor);
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.buf.len());
    }

    pub fn home(&mut self) {
        self.cursor = 0;
    }

    pub fn end(&mut self) {
        self.cursor = self.buf.len();
    }

    fn word_start_before(&self, mut i: usize) -> usize {
        while i > 0 && self.buf[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !self.buf[i - 1].is_whitespace() {
            i -= 1;
        }
        i
    }

    pub fn word_left(&mut self) {
        self.cursor = self.word_start_before(self.cursor);
    }

    pub fn word_right(&mut self) {
        let n = self.buf.len();
        let mut i = self.cursor;
        while i < n && self.buf[i].is_whitespace() {
            i += 1;
        }
        while i < n && !self.buf[i].is_whitespace() {
            i += 1;
        }
        self.cursor = i;
    }

    pub fn delete_word_back(&mut self) {
        let start = self.word_start_before(self.cursor);
        self.buf.drain(start..self.cursor);
        self.cursor = start;
    }

    pub fn kill_to_start(&mut self) {
        self.buf.drain(..self.cursor);
        self.cursor = 0;
    }

    pub fn kill_to_end(&mut self) {
        self.buf.truncate(self.cursor);
    }

    pub fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let pos = match self.hist_pos {
            None => {
                self.draft = self.text();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(p) => p - 1,
        };
        self.hist_pos = Some(pos);
        let entry = self.history[pos].clone();
        self.set(&entry);
    }

    pub fn history_next(&mut self) {
        match self.hist_pos {
            None => {}
            Some(p) if p + 1 < self.history.len() => {
                self.hist_pos = Some(p + 1);
                let entry = self.history[p + 1].clone();
                self.set(&entry);
            }
            Some(_) => {
                self.hist_pos = None;
                let draft = std::mem::take(&mut self.draft);
                self.set(&draft);
            }
        }
    }

    /// The part of the text that fits in `width` columns, and the cursor's
    /// column within it. Scrolls horizontally to keep the cursor visible.
    pub fn view(&mut self, width: usize) -> (String, usize) {
        let width = width.max(1);
        let w = |c: &char| {
            if *c == '\t' {
                1
            } else {
                c.width().unwrap_or(0)
            }
        };
        let cursor_col: usize = self.buf[..self.cursor].iter().map(w).sum();
        if cursor_col < self.scroll {
            self.scroll = cursor_col;
        } else if cursor_col >= self.scroll + width {
            self.scroll = cursor_col + 1 - width;
        }
        let mut out = String::new();
        let mut col = 0;
        for c in &self.buf {
            let cw = w(c);
            if col >= self.scroll && col + cw <= self.scroll + width {
                out.push(if *c == '\t' { '→' } else { *c });
            }
            col += cw;
        }
        (out, cursor_col - self.scroll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_and_history() {
        let mut e = LineEditor::new();
        e.insert_str("hello world");
        e.word_left();
        e.insert_str("big ");
        assert_eq!(e.text(), "hello big world");
        e.delete_word_back();
        assert_eq!(e.text(), "hello world");
        assert_eq!(e.take(), "hello world");
        e.insert_str("second");
        e.take();
        e.insert_str("draft");
        e.history_prev();
        assert_eq!(e.text(), "second");
        e.history_prev();
        assert_eq!(e.text(), "hello world");
        e.history_next();
        e.history_next();
        assert_eq!(e.text(), "draft");
    }

    #[test]
    fn horizontal_scroll_keeps_cursor_visible() {
        let mut e = LineEditor::with_text("0123456789");
        let (text, cur) = e.view(5);
        assert_eq!((text.as_str(), cur), ("6789", 4));
        e.home();
        let (text, cur) = e.view(5);
        assert_eq!((text.as_str(), cur), ("01234", 0));
    }
}
