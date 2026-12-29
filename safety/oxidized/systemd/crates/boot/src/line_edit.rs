//! `src/boot/line-edit.c`: the editor for the command line in the menu.

use alloc::vec::Vec;

use crate::config::COLOR_EDIT;
use crate::console::*;
use crate::efi::*;
use crate::efi_string::CString16;
use crate::proto::simple_text_io::*;
use crate::util::print_at;

const SPACE: u16 = b' ' as u16;

/// The line, and what is visible of it.
struct Editor {
    line: Vec<u16>,
    /// The unit in the first column
    first: usize,
    /// The column of the cursor
    cursor: usize,
    /// How many columns behind the line have something from before
    clear: usize,
    x_max: usize,
    max_len: usize,
}

/// What a key does to the editor as a whole.
enum Outcome {
    Continue,
    Accept,
    Abort,
}

impl Editor {
    fn at(&self, i: usize) -> Option<u16> {
        self.line.get(i).copied()
    }

    /// Where the cursor is in the line.
    fn pos(&self) -> usize {
        self.first + self.cursor
    }

    fn is_space_before(&self) -> bool {
        self.pos() > 0 && self.at(self.pos() - 1) == Some(SPACE)
    }

    fn cursor_left(&mut self) {
        if self.cursor > 0 {
            self.cursor -= 1;
        } else if self.first > 0 {
            self.first -= 1;
        }
    }

    fn cursor_right(&mut self) {
        if self.cursor + 1 < self.x_max {
            self.cursor += 1;
        } else if self.pos() < self.line.len() {
            self.first += 1;
        }
    }

    fn end_of_line(&mut self) {
        self.cursor = self.line.len() - self.first;
        if self.cursor + 1 >= self.x_max {
            self.cursor = self.x_max - 1;
            self.first = self.line.len() - (self.x_max - 1);
        }
    }

    fn forward_word(&mut self) {
        while self.at(self.pos()) == Some(SPACE) {
            self.cursor_right();
        }
        while self.at(self.pos()).is_some_and(|c| c != SPACE) {
            self.cursor_right();
        }
    }

    /// How many steps that was
    fn backward_word(&mut self) -> usize {
        let start = self.pos();
        if self.is_space_before() {
            self.cursor_left();
            while self.pos() > 0 && self.at(self.pos()) == Some(SPACE) {
                self.cursor_left();
            }
        }
        while self.pos() > 0 && !self.is_space_before() {
            self.cursor_left();
        }
        start - self.pos()
    }

    /// Removes `n` units behind the cursor.
    fn kill(&mut self, n: usize) {
        self.line.drain(self.pos()..self.pos() + n);
        self.clear = n;
    }

    fn kill_word(&mut self) {
        let rest = &self.line[self.pos()..];
        let spaces = rest.iter().take_while(|c| **c == SPACE).count();
        let word = rest[spaces..].iter().take_while(|c| **c != SPACE).count();
        self.kill(spaces + word);
    }

    fn backspace(&mut self) {
        if self.pos() == 0 {
            return;
        }
        self.line.remove(self.pos() - 1);
        self.clear = 1;
        if self.cursor > 0 {
            self.cursor -= 1;
        }
        if self.cursor > 0 || self.first == 0 {
            return;
        }
        // Show the beginning if the line fits, otherwise jump to the left, to see what is deleted.
        if self.line.len() < self.x_max || self.first <= 10 {
            self.cursor = self.first;
            self.first = 0;
        } else {
            self.first -= 10;
            self.cursor = 10;
        }
        // If the cursor was in the first column already, upstream has it one too far to the right now. Not beyond the end, though.
        self.cursor = self.cursor.min(self.line.len() - self.first);
    }

    fn insert(&mut self, c: u16) {
        if self.line.len() == self.max_len {
            return;
        }
        self.line.insert(self.pos(), c);
        if self.cursor + 1 < self.x_max {
            self.cursor += 1;
        } else if self.pos() < self.line.len() {
            self.first += 1;
        }
    }

    fn handle(&mut self, key: Key) -> Outcome {
        const CTRL: u32 = EFI_CONTROL_PRESSED;
        const ALT: u32 = EFI_ALT_PRESSED;
        match key.parts() {
            (0, SCAN_ESC, '\0') | (CTRL, 0, 'c' | 'g' | '\x03' | '\x07') => return Outcome::Abort,
            (0, SCAN_HOME, '\0') | (CTRL, 0, 'a' | '\x01') => (self.cursor, self.first) = (0, 0),
            (0, SCAN_END, '\0') | (CTRL, 0, 'e' | '\x05') => self.end_of_line(),
            (0, SCAN_DOWN, '\0') | (ALT, 0, 'f') | (CTRL, SCAN_RIGHT, '\0') => self.forward_word(),
            (0, SCAN_UP, '\0') | (ALT, 0, 'b') | (CTRL, SCAN_LEFT, '\0') => {
                self.backward_word();
            }
            (0, SCAN_RIGHT, '\0') | (CTRL, 0, 'f' | '\x06') => {
                if self.pos() != self.line.len() {
                    self.cursor_right();
                }
            }
            (0, SCAN_LEFT, '\0') | (CTRL, 0, 'b' | '\x02') => self.cursor_left(),
            (CTRL, SCAN_DELETE, '\0') | (ALT, 0, 'd') => self.kill_word(),
            (CTRL, 0, 'w' | '\x17') | (ALT, 0, '\x08') => {
                let n = self.backward_word();
                self.kill(n);
            }
            (0, SCAN_DELETE, '\0') | (CTRL, 0, 'd' | '\x04') => {
                if self.pos() < self.line.len() {
                    self.kill(1);
                }
            }
            (CTRL, 0, 'k' | '\x0b') => self.kill(self.line.len() - self.pos()),
            // The other two are malformed events, of EZpad Mini 4s and Teclast X98+ II.
            (0, 0, '\n' | '\r') | (0, SCAN_F3, '\0' | '\r') => return Outcome::Accept,
            (0, 0, '\x08') => self.backspace(),
            (0, 0, ' '..='~' | '\u{80}'..) => self.insert(key.unicode),
            _ => {}
        }
        Outcome::Continue
    }

    /// Draws the line. The result is what the cursor stands on.
    fn draw(&mut self, y_pos: usize) -> CString16 {
        let mut print: Vec<u16> = self.line[self.first..]
            .iter()
            .copied()
            .take(self.x_max)
            .collect();
        while self.clear > 0 && print.len() < self.x_max {
            self.clear -= 1;
            print.push(SPACE);
        }
        // Column 0 stays free, see menu_run().
        print_at(1, y_pos, COLOR_EDIT, &CString16::from_units(&print));
        CString16::from_units(&[print.get(self.cursor).copied().unwrap_or(SPACE)])
    }
}

/// Lets the user edit a line, and says whether to execute it.
pub fn line_edit(line_in: &mut Option<CString16>, x_max: usize, y_pos: usize) -> bool {
    // backspace() jumps by 10 columns.
    if x_max <= 10 {
        return false;
    }
    let line = line_in.as_ref().map_or(Vec::new(), |l| l.to_vec());
    let mut e = Editor {
        max_len: line.len() + 1023,
        line,
        first: 0,
        cursor: 0,
        clear: 0,
        x_max,
    };
    loop {
        let under_cursor = e.draw(y_pos);
        let mut cursor_color = EFI_TEXT_ATTR_SWAP(COLOR_EDIT);
        let key = loop {
            print_at(e.cursor + 1, y_pos, cursor_color, &under_cursor);
            cursor_color = EFI_TEXT_ATTR_SWAP(cursor_color);
            let r = console_key_read(750 * 1000);
            if !matches!(r, Ok(_) | Err(EFI_TIMEOUT | EFI_NOT_READY)) {
                return false;
            }
            print_at(e.cursor + 1, y_pos, COLOR_EDIT, &under_cursor);
            if let Ok(key) = r {
                break key;
            }
        };
        match e.handle(key) {
            Outcome::Continue => {}
            Outcome::Abort => return false,
            Outcome::Accept => {
                *line_in = Some(CString16::from_units(&e.line));
                return true;
            }
        }
    }
}

#[cfg(test)]
#[path = "tests/line_edit.rs"]
mod tests;
