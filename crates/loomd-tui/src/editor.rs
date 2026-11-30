//! Pi-compatible multiline terminal editor with Emacs/readline bindings, kill-ring, undo, and history.

/// Multiline text editor matching Pi's `Editor` behavior.
#[derive(Debug, Default, Clone)]
pub struct PiEditor {
    pub text: String,
    /// UTF-8 byte offset into `self.text`.
    pub cursor: usize,
    pub history: Vec<String>,
    pub history_idx: Option<usize>,
    draft_before_history: String,
    kill_ring: Vec<String>,
    undo_stack: Vec<(String, usize)>,
}

impl PiEditor {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    /// True when the input starts with `!` (Pi bash mode).
    #[must_use]
    pub fn is_bash_mode(&self) -> bool {
        self.text.trim_start().starts_with('!')
    }

    /// True when the input starts with `!!` (Pi excluded-from-context bash mode).
    #[must_use]
    pub fn is_excluded_bash_mode(&self) -> bool {
        self.text.trim_start().starts_with("!!")
    }

    fn push_undo(&mut self) {
        if self.undo_stack.len() >= 100 {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push((self.text.clone(), self.cursor));
    }

    fn push_kill(&mut self, killed: String) {
        if killed.is_empty() {
            return;
        }
        if self.kill_ring.len() >= 32 {
            self.kill_ring.remove(0);
        }
        self.kill_ring.push(killed);
    }

    pub fn set_text(&mut self, value: String) {
        self.push_undo();
        self.text = value;
        self.cursor = self.text.len();
        self.history_idx = None;
    }

    pub fn insert_char(&mut self, c: char) {
        self.push_undo();
        self.cursor = self.cursor.min(self.text.len());
        self.text.insert(self.cursor, c);
        self.cursor += c.len_utf8();
        self.history_idx = None;
    }

    pub fn insert_str(&mut self, s: &str) {
        if s.is_empty() {
            return;
        }
        self.push_undo();
        self.cursor = self.cursor.min(self.text.len());
        let normalized = s.replace("\r\n", "\n").replace('\r', "\n");
        self.text.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
        self.history_idx = None;
    }

    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        let prev = prev_char_boundary(&self.text, self.cursor);
        self.text.drain(prev..self.cursor);
        self.cursor = prev;
        self.history_idx = None;
    }

    pub fn delete_forward(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        self.push_undo();
        let next = next_char_boundary(&self.text, self.cursor);
        self.text.drain(self.cursor..next);
        self.history_idx = None;
    }

    pub fn delete_word_back(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.push_undo();
        let target = prev_word_boundary(&self.text, self.cursor);
        let killed: String = self.text.drain(target..self.cursor).collect();
        self.push_kill(killed);
        self.cursor = target;
        self.history_idx = None;
    }

    pub fn delete_word_forward(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        self.push_undo();
        let target = next_word_boundary(&self.text, self.cursor);
        let killed: String = self.text.drain(self.cursor..target).collect();
        self.push_kill(killed);
        self.history_idx = None;
    }

    /// Delete from cursor back to the start of the current line (`Ctrl+U`).
    pub fn delete_to_line_start(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let line_start = current_line_start(&self.text, self.cursor);
        let start = if line_start == self.cursor {
            // At column 0 of a subsequent line: delete whole input (matches classic shell Ctrl+U when empty line).
            0
        } else {
            line_start
        };
        self.push_undo();
        let killed: String = self.text.drain(start..self.cursor).collect();
        self.push_kill(killed);
        self.cursor = start;
        self.history_idx = None;
    }

    /// Delete from cursor to the end of the current line (`Ctrl+K`).
    pub fn delete_to_line_end(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        let line_end = current_line_end(&self.text, self.cursor);
        let end = if line_end == self.cursor {
            next_char_boundary(&self.text, self.cursor)
        } else {
            line_end
        };
        self.push_undo();
        let killed: String = self.text.drain(self.cursor..end).collect();
        self.push_kill(killed);
        self.history_idx = None;
    }

    /// Paste most recently killed text (`Ctrl+Y`).
    pub fn yank(&mut self) {
        if let Some(last) = self.kill_ring.last().cloned() {
            self.insert_str(&last);
        }
    }

    /// Undo the previous edit (`Ctrl+-`).
    pub fn undo(&mut self) {
        if let Some((prev_text, prev_cursor)) = self.undo_stack.pop() {
            self.text = prev_text;
            self.cursor = prev_cursor.min(self.text.len());
        }
    }

    pub fn clear(&mut self) {
        if self.text.is_empty() {
            return;
        }
        self.push_undo();
        self.text.clear();
        self.cursor = 0;
        self.history_idx = None;
    }

    pub fn move_left(&mut self) {
        self.cursor = prev_char_boundary(&self.text, self.cursor);
    }

    pub fn move_right(&mut self) {
        self.cursor = next_char_boundary(&self.text, self.cursor);
    }

    pub fn move_word_left(&mut self) {
        self.cursor = prev_word_boundary(&self.text, self.cursor);
    }

    pub fn move_word_right(&mut self) {
        self.cursor = next_word_boundary(&self.text, self.cursor);
    }

    pub fn move_line_start(&mut self) {
        self.cursor = current_line_start(&self.text, self.cursor);
    }

    pub fn move_line_end(&mut self) {
        self.cursor = current_line_end(&self.text, self.cursor);
    }

    /// Move cursor up one logical line; when already on the first line, browse older history.
    pub fn move_up_or_history(&mut self) {
        let line_start = current_line_start(&self.text, self.cursor);
        if line_start == 0 {
            self.history_up();
            return;
        }
        let col_chars = self.text[line_start..self.cursor].chars().count();
        let prev_end = line_start - 1; // byte index of '\n'
        let prev_start = current_line_start(&self.text, prev_end);
        self.cursor = nth_char_byte_offset(&self.text[prev_start..prev_end], col_chars) + prev_start;
    }

    /// Move cursor down one logical line; when already on the last line, browse newer history.
    pub fn move_down_or_history(&mut self) {
        let line_end = current_line_end(&self.text, self.cursor);
        if line_end >= self.text.len() {
            self.history_down();
            return;
        }
        let line_start = current_line_start(&self.text, self.cursor);
        let col_chars = self.text[line_start..self.cursor].chars().count();
        let next_start = line_end + 1; // past '\n'
        let next_end = current_line_end(&self.text, next_start);
        self.cursor =
            nth_char_byte_offset(&self.text[next_start..next_end], col_chars) + next_start;
    }

    pub fn history_up(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let next = match self.history_idx {
            None => {
                self.draft_before_history = self.text.clone();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.history_idx = Some(next);
        self.text = self.history[next].clone();
        self.cursor = self.text.len();
    }

    pub fn history_down(&mut self) {
        let Some(idx) = self.history_idx else {
            return;
        };
        if idx + 1 >= self.history.len() {
            self.history_idx = None;
            self.text = std::mem::take(&mut self.draft_before_history);
            self.cursor = self.text.len();
        } else {
            let next = idx + 1;
            self.history_idx = Some(next);
            self.text = self.history[next].clone();
            self.cursor = self.text.len();
        }
    }

    pub fn take_input(&mut self) -> String {
        let text = std::mem::take(&mut self.text);
        self.cursor = 0;
        self.history_idx = None;
        self.draft_before_history.clear();
        self.undo_stack.clear();
        if !text.trim().is_empty() && self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        text
    }

    /// Wrap multiline text into visual rows of at most `content_width` columns,
    /// returning `(visual_rows, cursor_row, cursor_col)`.
    #[must_use]
    pub fn visual_lines(&self, content_width: usize) -> (Vec<String>, usize, usize) {
        let width = content_width.max(1);
        let cursor = self.cursor.min(self.text.len());
        let mut rows: Vec<String> = Vec::new();
        let mut cursor_row = 0usize;
        let mut cursor_col = 0usize;
        let mut cursor_placed = false;

        let mut line_start_byte = 0usize;
        for logical in self.text.split('\n') {
            let line_end_byte = line_start_byte + logical.len();
            if logical.is_empty() {
                if !cursor_placed && cursor >= line_start_byte && cursor <= line_end_byte {
                    cursor_row = rows.len();
                    cursor_col = 0;
                    cursor_placed = true;
                }
                rows.push(String::new());
            } else {
                let mut cur_row = String::new();
                let mut cur_chars = 0usize;
                for (rel_idx, ch) in logical.char_indices() {
                    let abs_idx = line_start_byte + rel_idx;
                    if cur_chars >= width {
                        rows.push(std::mem::take(&mut cur_row));
                        cur_chars = 0;
                    }
                    if !cursor_placed && abs_idx == cursor {
                        cursor_row = rows.len();
                        cursor_col = cur_chars;
                        cursor_placed = true;
                    }
                    cur_row.push(ch);
                    cur_chars += 1;
                }
                if !cursor_placed && cursor == line_end_byte {
                    if cur_chars >= width {
                        rows.push(std::mem::take(&mut cur_row));
                        cursor_row = rows.len();
                        cursor_col = 0;
                        rows.push(String::new());
                    } else {
                        cursor_row = rows.len();
                        cursor_col = cur_chars;
                        rows.push(cur_row);
                    }
                    cursor_placed = true;
                } else {
                    rows.push(cur_row);
                }
            }
            line_start_byte = line_end_byte + 1; // +1 for '\n'
        }

        if rows.is_empty() {
            rows.push(String::new());
        }
        (rows, cursor_row, cursor_col)
    }
}

fn prev_char_boundary(s: &str, byte_idx: usize) -> usize {
    if byte_idx == 0 {
        return 0;
    }
    s[..byte_idx.min(s.len())]
        .char_indices()
        .next_back()
        .map_or(0, |(idx, _)| idx)
}

fn next_char_boundary(s: &str, byte_idx: usize) -> usize {
    if byte_idx >= s.len() {
        return s.len();
    }
    s[byte_idx..]
        .chars()
        .next()
        .map_or(s.len(), |c| byte_idx + c.len_utf8())
}

fn current_line_start(s: &str, byte_idx: usize) -> usize {
    s[..byte_idx.min(s.len())]
        .rfind('\n')
        .map_or(0, |nl| nl + 1)
}

fn current_line_end(s: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(s.len());
    s[clamped..]
        .find('\n')
        .map_or(s.len(), |off| clamped + off)
}

fn nth_char_byte_offset(s: &str, target_chars: usize) -> usize {
    s.char_indices()
        .nth(target_chars)
        .map_or(s.len(), |(idx, _)| idx)
}

fn prev_word_boundary(s: &str, byte_idx: usize) -> usize {
    let before = &s[..byte_idx.min(s.len())];
    let trimmed_len = before
        .trim_end_matches(|c: char| c.is_whitespace())
        .len();
    before[..trimmed_len]
        .rfind(|c: char| c.is_whitespace() || matches!(c, '/' | '.' | '-' | '_'))
        .map_or(0, |idx| {
            let ch = before[idx..].chars().next().unwrap_or(' ');
            if idx + ch.len_utf8() == trimmed_len {
                idx
            } else {
                idx + ch.len_utf8()
            }
        })
}

fn next_word_boundary(s: &str, byte_idx: usize) -> usize {
    let clamped = byte_idx.min(s.len());
    let after = &s[clamped..];
    let mut chars = after.char_indices().peekable();
    while let Some(&(_, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
        } else {
            break;
        }
    }
    while let Some(&(i, c)) = chars.peek() {
        if c.is_whitespace() {
            return clamped + i;
        }
        chars.next();
    }
    s.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multiline_navigation_and_editing() {
        let mut ed = PiEditor::default();
        ed.insert_str("first line");
        ed.insert_newline();
        ed.insert_str("second");
        assert_eq!(ed.text, "first line\nsecond");

        ed.move_up_or_history();
        assert_eq!(&ed.text[..ed.cursor], "first ");
        ed.move_line_start();
        assert_eq!(ed.cursor, 0);
        ed.move_line_end();
        assert_eq!(ed.cursor, 10);
        ed.move_down_or_history();
        assert_eq!(ed.cursor, ed.text.len());
    }

    #[test]
    fn kill_ring_yank_and_undo() {
        let mut ed = PiEditor::default();
        ed.insert_str("alpha beta gamma");
        ed.delete_word_back();
        assert_eq!(ed.text, "alpha beta ");
        ed.yank();
        assert_eq!(ed.text, "alpha beta gamma");
        ed.undo();
        assert_eq!(ed.text, "alpha beta ");
    }

    #[test]
    fn visual_wrapping_tracks_cursor() {
        let mut ed = PiEditor::default();
        ed.insert_str("abcdefghij");
        let (rows, crow, ccol) = ed.visual_lines(4);
        assert_eq!(rows, vec!["abcd", "efgh", "ij"]);
        assert_eq!((crow, ccol), (2, 2));
    }
}
