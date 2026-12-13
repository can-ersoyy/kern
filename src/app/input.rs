//! Multiline prompt editor: text plus a cursor, with the same wrapping used for drawing.

use ratatui::text::Span;

#[derive(Debug, Clone, Default)]
pub struct InputBuffer {
    text: String,
    /// Byte offset into `text`, always on a char boundary.
    cursor: usize,
    /// Wrap width of the last draw, so Up/Down follow what is on screen.
    width: usize,
    /// The other end of a selection, when there is one.
    anchor: Option<usize>,
    /// Column that consecutive Up/Down presses try to return to.
    goal_col: Option<usize>,
}

fn display_width(s: &str) -> usize {
    Span::raw(s).width()
}

impl InputBuffer {
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn replace_range(&mut self, start: usize, end: usize, replacement: &str) {
        let s = start.min(self.text.len());
        let e = end.min(self.text.len()).max(s);
        self.text.replace_range(s..e, replacement);
        self.cursor = s + replacement.len();
        self.anchor = None;
        self.goal_col = None;
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn clear(&mut self) {
        self.text.clear();
        self.cursor = 0;
        self.anchor = None;
        self.goal_col = None;
    }

    /// The selected byte range, if it is not empty.
    pub fn selection(&self) -> Option<(usize, usize)> {
        self.anchor
            .filter(|&a| a != self.cursor)
            .map(|a| (a.min(self.cursor), a.max(self.cursor)))
    }

    /// Moves the cursor, growing the selection when `extend` is set.
    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn set_cursor(&mut self, pos: usize, extend: bool) {
        let mut pos = pos.min(self.text.len());
        while !self.text.is_char_boundary(pos) {
            pos -= 1;
        }
        self.anchor = extend.then(|| self.anchor.unwrap_or(self.cursor));
        self.cursor = pos;
        self.goal_col = None;
    }

    #[cfg_attr(not(feature = "gui"), allow(dead_code))]
    pub fn select_all(&mut self) {
        self.anchor = Some(0);
        self.cursor = self.text.len();
    }

    /// Removes the selected text. Returns false when nothing was selected.
    pub fn delete_selection(&mut self) -> bool {
        let Some((start, end)) = self.selection() else {
            self.anchor = None;
            return false;
        };
        self.delete_range(start, end);
        true
    }

    pub fn set_width(&mut self, width: usize) {
        self.width = width;
    }

    pub fn insert(&mut self, s: &str) {
        self.delete_selection();
        let clean: String = s
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .replace('\t', "    ")
            .chars()
            .filter(|c| *c == '\n' || !c.is_control())
            .collect();
        self.text.insert_str(self.cursor, &clean);
        self.cursor += clean.len();
        self.goal_col = None;
    }

    pub fn insert_char(&mut self, c: char) {
        self.insert(c.encode_utf8(&mut [0u8; 4]));
    }

    fn prev_boundary(&self) -> usize {
        self.text[..self.cursor]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_boundary(&self) -> usize {
        self.text[self.cursor..]
            .chars()
            .next()
            .map_or(self.cursor, |c| self.cursor + c.len_utf8())
    }

    fn word_start(&self) -> usize {
        let head = self.text[..self.cursor].trim_end_matches(char::is_whitespace);
        head.char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(0, |(i, c)| i + c.len_utf8())
    }

    fn word_end(&self) -> usize {
        let tail = &self.text[self.cursor..];
        let skipped = tail.len() - tail.trim_start_matches(char::is_whitespace).len();
        let rest = &tail[skipped..];
        self.cursor + skipped + rest.find(char::is_whitespace).unwrap_or(rest.len())
    }

    fn line_start(&self) -> usize {
        self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1)
    }

    fn line_end(&self) -> usize {
        self.text[self.cursor..]
            .find('\n')
            .map_or(self.text.len(), |i| self.cursor + i)
    }

    fn move_to(&mut self, pos: usize) {
        self.cursor = pos;
        self.anchor = None;
        self.goal_col = None;
    }

    pub fn left(&mut self) {
        self.move_to(self.prev_boundary());
    }

    pub fn right(&mut self) {
        self.move_to(self.next_boundary());
    }

    pub fn word_left(&mut self) {
        self.move_to(self.word_start());
    }

    pub fn word_right(&mut self) {
        self.move_to(self.word_end());
    }

    pub fn home(&mut self) {
        self.move_to(self.line_start());
    }

    pub fn end(&mut self) {
        self.move_to(self.line_end());
    }

    fn delete_range(&mut self, start: usize, end: usize) {
        self.text.replace_range(start..end, "");
        self.move_to(start);
    }

    pub fn backspace(&mut self) {
        if self.delete_selection() {
            return;
        }
        self.delete_range(self.prev_boundary(), self.cursor);
    }

    pub fn delete(&mut self) {
        if self.delete_selection() {
            return;
        }
        self.delete_range(self.cursor, self.next_boundary());
    }

    pub fn delete_word(&mut self) {
        if self.delete_selection() {
            return;
        }
        self.delete_range(self.word_start(), self.cursor);
    }

    pub fn delete_to_line_start(&mut self) {
        if self.delete_selection() {
            return;
        }
        self.delete_range(self.line_start(), self.cursor);
    }

    pub fn delete_to_line_end(&mut self) {
        if self.delete_selection() {
            return;
        }
        self.delete_range(self.cursor, self.line_end());
    }

    /// A trailing `\` before the cursor turns Enter into a newline; works in every terminal.
    pub fn continue_line(&mut self) -> bool {
        if !self.text[..self.cursor].ends_with('\\') {
            return false;
        }
        self.backspace();
        self.insert_char('\n');
        true
    }

    /// Byte ranges of the visual rows when hard-wrapped at `width` columns.
    pub fn rows(&self, width: usize) -> Vec<(usize, usize)> {
        let width = width.max(2);
        let mut rows = Vec::new();
        let (mut start, mut col) = (0, 0);
        for (i, c) in self.text.char_indices() {
            if c == '\n' {
                rows.push((start, i));
                start = i + 1;
                col = 0;
                continue;
            }
            let w = display_width(c.encode_utf8(&mut [0u8; 4]));
            // The last column is kept free for the cursor.
            if col + w > width - 1 && i > start {
                rows.push((start, i));
                start = i;
                col = 0;
            }
            col += w;
        }
        rows.push((start, self.text.len()));
        rows
    }

    /// Cursor position as (row index, display column).
    pub fn cursor_position(&self, width: usize) -> (usize, usize) {
        let rows = self.rows(width);
        let row = rows
            .iter()
            .rposition(|&(start, _)| start <= self.cursor)
            .unwrap_or(0);
        (row, display_width(&self.text[rows[row].0..self.cursor]))
    }

    pub fn up(&mut self) {
        self.vertical(false);
    }

    pub fn down(&mut self) {
        self.vertical(true);
    }

    pub fn move_to_start(&mut self) {
        self.move_to(0);
    }

    pub fn page_up(&mut self, lines: usize) {
        for _ in 0..lines {
            self.vertical(false);
        }
    }

    pub fn page_down(&mut self, lines: usize) {
        for _ in 0..lines {
            self.vertical(true);
        }
    }

    fn vertical(&mut self, down: bool) {
        let rows = self.rows(self.width);
        let (row, col) = self.cursor_position(self.width);
        let target = if down {
            if row + 1 >= rows.len() {
                self.move_to(self.text.len());
                return;
            }
            row + 1
        } else {
            if row == 0 {
                self.move_to(0);
                return;
            }
            row - 1
        };

        let goal = self.goal_col.unwrap_or(col);
        let (start, end) = rows[target];
        // On a soft-wrapped row, `end` already belongs to the next row.
        let soft_wrapped = rows.get(target + 1).is_some_and(|next| next.0 == end);
        let mut pos = start;
        let mut used = 0;
        for c in self.text[start..end].chars() {
            let w = display_width(c.encode_utf8(&mut [0u8; 4]));
            let next = pos + c.len_utf8();
            if used + w > goal || (soft_wrapped && next == end) {
                break;
            }
            used += w;
            pos = next;
        }
        self.cursor = pos;
        self.anchor = None;
        self.goal_col = Some(goal);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn buf(s: &str) -> InputBuffer {
        let mut b = InputBuffer::default();
        b.set_width(80);
        b.insert(s);
        b
    }

    #[test]
    fn edits_in_the_middle_of_multibyte_text() {
        let mut b = buf("héllo");
        b.left();
        b.left();
        b.backspace();
        b.insert_char('L');
        assert_eq!(b.text(), "héLlo");
        b.home();
        b.delete();
        assert_eq!(b.text(), "éLlo");
    }

    #[test]
    fn typing_replaces_the_selection() {
        let mut b = buf("héllo world");
        b.home();
        b.set_cursor(6, true);
        assert_eq!(b.selection(), Some((0, 6)));
        b.insert("bye");
        assert_eq!(b.text(), "bye world");
        b.select_all();
        b.backspace();
        assert!(b.is_empty());
        // Offsets inside a character snap back to its start.
        b.insert("é");
        b.set_cursor(1, false);
        assert_eq!(b.cursor(), 0);
    }

    #[test]
    fn up_and_down_keep_the_column() {
        let mut b = buf("abcdef\nxy\nabcdef");
        b.up();
        assert_eq!(b.cursor_position(80), (1, 2));
        b.up();
        assert_eq!(b.cursor_position(80), (0, 6));
    }

    #[test]
    fn wraps_and_moves_between_visual_rows() {
        let mut b = buf("abcdefgh");
        b.set_width(5);
        assert_eq!(b.rows(5), vec![(0, 4), (4, 8)]);
        b.up();
        assert_eq!(b.cursor_position(5), (0, 3));
    }

    #[test]
    fn word_motion_and_backslash_newline() {
        let mut b = buf("one two");
        b.word_left();
        b.delete_word();
        assert_eq!(b.text(), "two");
        b.end();
        b.insert_char('\\');
        assert!(b.continue_line());
        assert_eq!(b.text(), "two\n");
    }
}
