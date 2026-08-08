// Copyright (c) [2026] Dylan Perks
// This Source Code Form is subject to the terms of the Mozilla Public License, v. 2.0. If a copy of the MPL was not
// distributed with this file, You can obtain one at http://mozilla.org/MPL/2.0/.

//! A small multi-line text input.
//!
//! The available library widgets attach to an old ratatui version, or they
//! use modal edit commands. Thus this application has its own widget.

use unicode_width::UnicodeWidthChar;

pub struct Composer {
    /// The logical lines. A line does not keep its newline character.
    lines: Vec<String>,
    /// The cursor line index.
    row: usize,
    /// The cursor character index in the line.
    col: usize,
}

impl Composer {
    pub fn with_text(text: &str) -> Self {
        let lines: Vec<String> = if text.is_empty() {
            vec![String::new()]
        } else {
            text.split('\n').map(String::from).collect()
        };
        let row = lines.len() - 1;
        let col = lines[row].chars().count();
        Self { lines, row, col }
    }

    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    fn byte_at(&self, row: usize, col: usize) -> usize {
        self.lines[row]
            .char_indices()
            .nth(col)
            .map_or(self.lines[row].len(), |(i, _)| i)
    }

    fn line_chars(&self, row: usize) -> usize {
        self.lines[row].chars().count()
    }

    pub fn insert_char(&mut self, c: char) {
        let at = self.byte_at(self.row, self.col);
        self.lines[self.row].insert(at, c);
        self.col += 1;
    }

    pub fn insert_newline(&mut self) {
        let at = self.byte_at(self.row, self.col);
        let rest = self.lines[self.row].split_off(at);
        self.lines.insert(self.row + 1, rest);
        self.row += 1;
        self.col = 0;
    }

    pub fn backspace(&mut self) {
        if self.col > 0 {
            let at = self.byte_at(self.row, self.col - 1);
            self.lines[self.row].remove(at);
            self.col -= 1;
        } else if self.row > 0 {
            let line = self.lines.remove(self.row);
            self.row -= 1;
            self.col = self.line_chars(self.row);
            self.lines[self.row].push_str(&line);
        }
    }

    pub fn delete(&mut self) {
        if self.col < self.line_chars(self.row) {
            let at = self.byte_at(self.row, self.col);
            self.lines[self.row].remove(at);
        } else if self.row + 1 < self.lines.len() {
            let line = self.lines.remove(self.row + 1);
            self.lines[self.row].push_str(&line);
        }
    }

    pub fn move_left(&mut self) {
        if self.col > 0 {
            self.col -= 1;
        } else if self.row > 0 {
            self.row -= 1;
            self.col = self.line_chars(self.row);
        }
    }

    pub fn move_right(&mut self) {
        if self.col < self.line_chars(self.row) {
            self.col += 1;
        } else if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = 0;
        }
    }

    pub fn move_up(&mut self) {
        if self.row > 0 {
            self.row -= 1;
            self.col = self.col.min(self.line_chars(self.row));
        } else {
            self.col = 0;
        }
    }

    pub fn move_down(&mut self) {
        if self.row + 1 < self.lines.len() {
            self.row += 1;
            self.col = self.col.min(self.line_chars(self.row));
        } else {
            self.col = self.line_chars(self.row);
        }
    }

    pub const fn move_home(&mut self) {
        self.col = 0;
    }

    pub fn move_end(&mut self) {
        self.col = self.line_chars(self.row);
    }

    /// Wrap the text for a display that is `width` columns wide. The result
    /// holds the wrapped rows and the cursor position as (row, column).
    pub fn wrapped(&self, width: usize) -> (Vec<String>, (usize, usize)) {
        let width = width.max(1);
        let mut rows = Vec::new();
        let mut cursor = (0, 0);
        for (li, line) in self.lines.iter().enumerate() {
            let start_row = rows.len();
            let mut current = String::new();
            let mut current_w = 0;
            // One (row, column) entry for each character.
            let mut positions = Vec::new();
            for c in line.chars() {
                let cw = UnicodeWidthChar::width(c).unwrap_or(0).max(1);
                if current_w + cw > width {
                    rows.push(std::mem::take(&mut current));
                    current_w = 0;
                }
                positions.push((rows.len(), current_w));
                current.push(c);
                current_w += cw;
            }
            rows.push(current);
            if li == self.row {
                cursor = if self.col < positions.len() {
                    positions[self.col]
                } else if let Some(&(r, w)) = positions.last() {
                    let cw = line
                        .chars()
                        .last()
                        .and_then(UnicodeWidthChar::width)
                        .unwrap_or(1)
                        .max(1);
                    if w + cw >= width {
                        (r + 1, 0)
                    } else {
                        (r, w + cw)
                    }
                } else {
                    (start_row, 0)
                };
                // The cursor can move below the last row. Then add an
                // empty row for it.
                if cursor.0 == rows.len() {
                    rows.push(String::new());
                }
            }
        }
        (rows, cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_and_text() {
        let mut c = Composer::with_text("");
        for ch in "hi".chars() {
            c.insert_char(ch);
        }
        c.insert_newline();
        c.insert_char('!');
        assert_eq!(c.text(), "hi\n!");
        assert!(!c.text().is_empty());
    }

    #[test]
    fn newline_mid_line_splits() {
        let mut c = Composer::with_text("abcd");
        c.move_left();
        c.move_left();
        c.insert_newline();
        assert_eq!(c.text(), "ab\ncd");
        c.insert_char('x');
        assert_eq!(c.text(), "ab\nxcd");
    }

    #[test]
    fn backspace_joins_lines() {
        let mut c = Composer::with_text("ab\ncd");
        // This vertical move clamps the column.
        c.move_up();
        c.move_down();
        c.move_home();
        c.backspace();
        assert_eq!(c.text(), "abcd");
    }

    #[test]
    fn delete_at_eol_joins() {
        let mut c = Composer::with_text("ab\ncd");
        c.move_up();
        c.move_end();
        c.delete();
        assert_eq!(c.text(), "abcd");
    }

    #[test]
    fn unicode_editing() {
        let mut c = Composer::with_text("héllo");
        c.backspace();
        c.backspace();
        assert_eq!(c.text(), "hél");
        c.insert_char('p');
        assert_eq!(c.text(), "hélp");
    }

    #[test]
    fn empty_roundtrip() {
        let c = Composer::with_text("");
        assert!(c.text().is_empty());
        assert_eq!(c.text(), "");
        let c = Composer::with_text("");
        assert!(c.text().is_empty());
    }

    #[test]
    fn wrapping_and_cursor() {
        let c = Composer::with_text("abcdef");
        let (rows, cursor) = c.wrapped(4);
        assert_eq!(rows, vec!["abcd".to_owned(), "ef".to_owned()]);
        assert_eq!(cursor, (1, 2));

        let mut c = Composer::with_text("abcd");
        let (rows, cursor) = c.wrapped(4);
        // The cursor is at the end of a full row. It wraps to a new row.
        assert_eq!(rows, vec!["abcd".to_owned(), String::new()]);
        assert_eq!(cursor, (1, 0));
        c.insert_newline();
        assert_eq!(c.text(), "abcd\n");
    }
}
