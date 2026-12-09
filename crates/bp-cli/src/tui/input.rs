//! The input box: a multi-line buffer with a cursor and prompt history.

use unicode_width::UnicodeWidthChar;

#[derive(Default)]
pub struct Input {
    /// Characters, so the cursor moves by character, not byte.
    buf: Vec<char>,
    cursor: usize,
    history: Vec<String>,
    /// Position while browsing history; `None` when editing fresh text.
    hist_pos: Option<usize>,
    draft: String,
}

impl Input {
    pub fn text(&self) -> String {
        self.buf.iter().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.buf.iter().all(|c| c.is_whitespace())
    }

    pub fn set(&mut self, s: &str) {
        self.buf = s.chars().collect();
        self.cursor = self.buf.len();
        self.hist_pos = None;
    }

    pub fn clear(&mut self) {
        self.set("");
    }

    /// Take the text, remembering it in history.
    pub fn take(&mut self) -> String {
        let t = self.text();
        if !t.trim().is_empty() && self.history.last() != Some(&t) {
            self.history.push(t.clone());
        }
        self.clear();
        t
    }

    pub fn set_history(&mut self, h: Vec<String>) {
        self.history = h;
    }

    pub fn insert(&mut self, c: char) {
        self.buf.insert(self.cursor, c);
        self.cursor += 1;
        self.hist_pos = None;
    }

    pub fn insert_str(&mut self, s: &str) {
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\r' {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                self.insert('\n');
            } else {
                self.insert(c);
            }
        }
    }

    pub fn backspace(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.buf.remove(self.cursor);
            self.hist_pos = None;
        }
    }

    pub fn delete(&mut self) {
        if self.cursor < self.buf.len() {
            self.buf.remove(self.cursor);
            self.hist_pos = None;
        }
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.buf.len());
    }

    pub fn home(&mut self) {
        while self.cursor > 0 && self.buf[self.cursor - 1] != '\n' {
            self.cursor -= 1;
        }
    }

    pub fn end(&mut self) {
        while self.cursor < self.buf.len() && self.buf[self.cursor] != '\n' {
            self.cursor += 1;
        }
    }

    pub fn word_left(&mut self) {
        while self.cursor > 0 && self.buf[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
        while self.cursor > 0 && !self.buf[self.cursor - 1].is_whitespace() {
            self.cursor -= 1;
        }
    }

    pub fn word_right(&mut self) {
        while self.cursor < self.buf.len() && !self.buf[self.cursor].is_whitespace() {
            self.cursor += 1;
        }
        while self.cursor < self.buf.len() && self.buf[self.cursor].is_whitespace() {
            self.cursor += 1;
        }
    }

    pub fn delete_word(&mut self) {
        let end = self.cursor;
        self.word_left();
        if self.cursor < end {
            self.buf.drain(self.cursor..end);
            self.hist_pos = None;
        }
    }

    pub fn kill_line(&mut self) {
        let start = self.cursor;
        self.home();
        if self.cursor < start {
            self.buf.drain(self.cursor..start);
            self.hist_pos = None;
        }
    }

    /// Cursor on the first line (Up moves through history then).
    pub fn on_first_line(&self) -> bool {
        !self.buf[..self.cursor].contains(&'\n')
    }

    pub fn on_last_line(&self) -> bool {
        !self.buf[self.cursor..].contains(&'\n')
    }

    pub fn up(&mut self) {
        if self.on_first_line() {
            self.history_prev();
            return;
        }
        let col = self.col();
        self.home();
        self.left();
        self.home();
        self.advance(col);
    }

    pub fn down(&mut self) {
        if self.on_last_line() {
            self.history_next();
            return;
        }
        let col = self.col();
        self.end();
        self.right();
        self.advance(col);
    }

    fn col(&self) -> usize {
        let mut c = 0;
        let mut i = self.cursor;
        while i > 0 && self.buf[i - 1] != '\n' {
            i -= 1;
            c += 1;
        }
        c
    }

    fn advance(&mut self, n: usize) {
        for _ in 0..n {
            if self.cursor < self.buf.len() && self.buf[self.cursor] != '\n' {
                self.cursor += 1;
            }
        }
    }

    fn history_prev(&mut self) {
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
        self.buf = self.history[pos].chars().collect();
        self.cursor = self.buf.len();
    }

    fn history_next(&mut self) {
        let Some(p) = self.hist_pos else { return };
        if p + 1 < self.history.len() {
            self.hist_pos = Some(p + 1);
            self.buf = self.history[p + 1].chars().collect();
        } else {
            self.hist_pos = None;
            self.buf = self.draft.chars().collect();
        }
        self.cursor = self.buf.len();
    }

    /// Wrapped display lines and the cursor's (row, col), for a box of
    /// `width` columns.
    pub fn layout(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let width = width.max(4);
        let mut lines = vec![String::new()];
        let mut w = 0;
        let mut cur = (0, 0);
        for (i, &c) in self.buf.iter().enumerate() {
            if i == self.cursor {
                cur = (lines.len() - 1, w);
            }
            if c == '\n' {
                lines.push(String::new());
                w = 0;
                continue;
            }
            let cw = c.width().unwrap_or(0);
            if w + cw > width {
                lines.push(String::new());
                w = 0;
                if i == self.cursor {
                    cur = (lines.len() - 1, 0);
                }
            }
            lines.last_mut().unwrap().push(c);
            w += cw;
        }
        if self.cursor == self.buf.len() {
            if w >= width {
                lines.push(String::new());
                w = 0;
            }
            cur = (lines.len() - 1, w);
        }
        (lines, cur)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editing_and_history() {
        let mut i = Input::default();
        i.insert_str("hello world");
        i.word_left();
        i.delete_word();
        assert_eq!(i.text(), "world");
        i.set("first");
        assert_eq!(i.take(), "first");
        i.insert_str("draft");
        i.up();
        assert_eq!(i.text(), "first");
        i.down();
        assert_eq!(i.text(), "draft");
    }

    #[test]
    fn layout_wraps_wide_characters() {
        let mut i = Input::default();
        i.insert_str("中文中文中");
        let (lines, cur) = i.layout(6);
        assert_eq!(lines, ["中文中", "文中"]);
        assert_eq!(cur, (1, 4));
    }

    #[test]
    fn multiline_cursor_moves() {
        let mut i = Input::default();
        i.insert_str("ab\ncdef");
        i.up();
        i.end();
        i.insert('X');
        assert_eq!(i.text(), "abX\ncdef");
    }
}
