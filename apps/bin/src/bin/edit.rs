//! `edit` — a small full-screen text editor for MikroOS, running in Ring 3.
//!
//! Rendering is done entirely with ANSI escape sequences over stdout, and key
//! input is read from stdin (printable characters plus arrow/navigation keys
//! encoded by the kernel as escape sequences).  Replaces the former in-kernel
//! `src/shell/editor.rs`.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;

const SCREEN_W: usize = 80;
const SCREEN_H: usize = 25;
const TEXT_TOP: usize = 2; // 1-based ANSI row of the first text line
const TEXT_ROWS: usize = SCREEN_H - 3; // title + status + help bars

// ── Input handling ─────────────────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq)]
enum Key {
    Char(u8),
    Enter,
    Backspace,
    Tab,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    Delete,
    PageUp,
    PageDown,
    Save,
    Quit,
    Unknown,
}

struct Input {
    buf: [u8; 32],
    len: usize,
    pos: usize,
}

impl Input {
    const fn new() -> Self {
        Input { buf: [0; 32], len: 0, pos: 0 }
    }

    /// Block until at least one byte is available, yielding the CPU otherwise.
    fn refill_block(&mut self) {
        loop {
            let n = sys::read(sys::STDIN, &mut self.buf);
            if n > 0 {
                self.len = core::cmp::min(n as usize, self.buf.len());
                self.pos = 0;
                return;
            }
            sys::r#yield();
        }
    }

    /// One non-blocking read attempt; returns false if nothing was available.
    fn refill_try(&mut self) -> bool {
        let n = sys::read(sys::STDIN, &mut self.buf);
        if n > 0 {
            self.len = core::cmp::min(n as usize, self.buf.len());
            self.pos = 0;
            true
        } else {
            false
        }
    }

    fn next_block(&mut self) -> u8 {
        if self.pos >= self.len {
            self.refill_block();
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        b
    }

    fn next_try(&mut self) -> Option<u8> {
        if self.pos >= self.len && !self.refill_try() {
            return None;
        }
        let b = self.buf[self.pos];
        self.pos += 1;
        Some(b)
    }

    fn key(&mut self) -> Key {
        let b = self.next_block();
        match b {
            0x13 => Key::Save,            // Ctrl-S
            0x11 | 0x18 => Key::Quit,     // Ctrl-Q / Ctrl-X
            0x08 | 0x7f => Key::Backspace,
            0x09 => Key::Tab,
            0x0a | 0x0d => Key::Enter,
            0x1b => self.escape(),
            0x20..=0x7e => Key::Char(b),
            _ => Key::Unknown,
        }
    }

    fn escape(&mut self) -> Key {
        // A lone ESC (no following bytes) is treated as a quit request.
        let Some(b'[') = self.next_try() else {
            return Key::Quit;
        };
        match self.next_try() {
            Some(b'A') => Key::Up,
            Some(b'B') => Key::Down,
            Some(b'C') => Key::Right,
            Some(b'D') => Key::Left,
            Some(b'H') => Key::Home,
            Some(b'F') => Key::End,
            Some(b'3') => {
                let _ = self.next_try(); // consume trailing '~'
                Key::Delete
            }
            Some(b'5') => {
                let _ = self.next_try();
                Key::PageUp
            }
            Some(b'6') => {
                let _ = self.next_try();
                Key::PageDown
            }
            _ => Key::Unknown,
        }
    }
}

// ── Editor state ───────────────────────────────────────────────────────────

struct Editor {
    path: Vec<u8>, // NUL-terminated path for open()
    name: String,
    lines: Vec<String>,
    cursor_row: usize,
    cursor_col: usize,
    scroll: usize,
    h_scroll: usize,
    modified: bool,
    message: String,
    out: String,
}

impl Editor {
    fn new(path: &[u8]) -> Self {
        let name = String::from_utf8_lossy(path).into_owned();
        let mut pathz = Vec::with_capacity(path.len() + 1);
        pathz.extend_from_slice(path);
        pathz.push(0);
        Editor {
            path: pathz,
            name,
            lines: Vec::new(),
            cursor_row: 0,
            cursor_col: 0,
            scroll: 0,
            h_scroll: 0,
            modified: false,
            message: String::new(),
            out: String::new(),
        }
    }

    fn load(&mut self) {
        let fd = sys::open(&self.path, 0 /* O_RDONLY */, 0);
        if fd < 0 {
            self.lines.push(String::new());
            self.message = format!("New file: {}", self.name);
            return;
        }
        let mut data: Vec<u8> = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let n = sys::read(fd, &mut chunk);
            if n <= 0 {
                break;
            }
            data.extend_from_slice(&chunk[..n as usize]);
        }
        sys::close(fd);

        let text = String::from_utf8_lossy(&data);
        for line in text.split('\n') {
            self.lines.push(String::from(line.trim_end_matches('\r')));
        }
        // split() yields a trailing empty element after a final '\n'; drop it so
        // round-tripping a file does not keep growing.
        if self.lines.len() > 1 && self.lines.last().map_or(false, |l| l.is_empty()) {
            self.lines.pop();
        }
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.message = format!("Opened {} ({} lines)", self.name, self.lines.len());
    }

    fn save(&mut self) {
        let mut content = String::new();
        for (i, line) in self.lines.iter().enumerate() {
            if i > 0 {
                content.push('\n');
            }
            content.push_str(line);
        }
        content.push('\n');

        let fd = sys::open(
            &self.path,
            sys::O_WRONLY | sys::O_CREAT | sys::O_TRUNC,
            0o644,
        );
        if fd < 0 {
            self.message = format!("Save failed (err {})", fd);
            return;
        }
        let n = sys::write(fd, content.as_bytes());
        sys::close(fd);
        if n < 0 {
            self.message = format!("Write failed (err {})", n);
        } else {
            self.modified = false;
            self.message = format!("Saved {} ({} bytes)", self.name, content.len());
        }
    }

    fn cur_line_len(&self) -> usize {
        // Column positions are tracked as character indices.
        self.lines[self.cursor_row].chars().count()
    }

    /// Map a character index on the current line to a byte offset, so String
    /// operations never split a multi-byte character.
    fn byte_offset(&self, char_idx: usize) -> usize {
        self.lines[self.cursor_row]
            .char_indices()
            .nth(char_idx)
            .map(|(b, _)| b)
            .unwrap_or_else(|| self.lines[self.cursor_row].len())
    }

    fn clamp_col(&mut self) {
        let len = self.cur_line_len();
        if self.cursor_col > len {
            self.cursor_col = len;
        }
    }

    fn insert_char(&mut self, b: u8) {
        let col = self.byte_offset(self.cursor_col);
        self.lines[self.cursor_row].insert(col, b as char);
        self.cursor_col += 1;
        self.modified = true;
    }

    fn insert_newline(&mut self) {
        let col = self.byte_offset(self.cursor_col);
        let rest = self.lines[self.cursor_row].split_off(col);
        self.lines.insert(self.cursor_row + 1, rest);
        self.cursor_row += 1;
        self.cursor_col = 0;
        self.modified = true;
    }

    fn backspace(&mut self) {
        if self.cursor_col > 0 {
            let byte = self.byte_offset(self.cursor_col - 1);
            self.lines[self.cursor_row].remove(byte);
            self.cursor_col -= 1;
            self.modified = true;
        } else if self.cursor_row > 0 {
            let line = self.lines.remove(self.cursor_row);
            self.cursor_row -= 1;
            self.cursor_col = self.cur_line_len();
            self.lines[self.cursor_row].push_str(&line);
            self.modified = true;
        }
    }

    fn delete(&mut self) {
        let len = self.cur_line_len();
        if self.cursor_col < len {
            let byte = self.byte_offset(self.cursor_col);
            self.lines[self.cursor_row].remove(byte);
            self.modified = true;
        } else if self.cursor_row + 1 < self.lines.len() {
            let next = self.lines.remove(self.cursor_row + 1);
            self.lines[self.cursor_row].push_str(&next);
            self.modified = true;
        }
    }

    fn move_up(&mut self) {
        if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.clamp_col();
        }
    }

    fn move_down(&mut self) {
        if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.clamp_col();
        }
    }

    fn move_left(&mut self) {
        if self.cursor_col > 0 {
            self.cursor_col -= 1;
        } else if self.cursor_row > 0 {
            self.cursor_row -= 1;
            self.cursor_col = self.cur_line_len();
        }
    }

    fn move_right(&mut self) {
        if self.cursor_col < self.cur_line_len() {
            self.cursor_col += 1;
        } else if self.cursor_row + 1 < self.lines.len() {
            self.cursor_row += 1;
            self.cursor_col = 0;
        }
    }

    fn page_up(&mut self) {
        for _ in 0..TEXT_ROWS {
            self.move_up();
        }
    }

    fn page_down(&mut self) {
        for _ in 0..TEXT_ROWS {
            self.move_down();
        }
    }

    fn adjust_scroll(&mut self) {
        if self.cursor_row < self.scroll {
            self.scroll = self.cursor_row;
        } else if self.cursor_row >= self.scroll + TEXT_ROWS {
            self.scroll = self.cursor_row - TEXT_ROWS + 1;
        }
        if self.cursor_col < self.h_scroll {
            self.h_scroll = self.cursor_col;
        } else if self.cursor_col >= self.h_scroll + SCREEN_W {
            self.h_scroll = self.cursor_col - SCREEN_W + 1;
        }
    }

    fn render(&mut self) {
        self.adjust_scroll();
        self.out.clear();
        self.out.push_str("\x1b[2J");

        // Title bar (inverse video).
        let title = format!(
            " MikroOS edit \u{2014} {}{} ",
            self.name,
            if self.modified { " *" } else { "" }
        );
        self.out.push_str("\x1b[1;1H\x1b[7m");
        push_padded(&mut self.out, &title, SCREEN_W);
        self.out.push_str("\x1b[0m");

        // Text area.
        for i in 0..TEXT_ROWS {
            let screen_row = TEXT_TOP + i;
            self.out.push_str(&format!("\x1b[{};1H\x1b[K", screen_row));
            let file_row = self.scroll + i;
            if file_row < self.lines.len() {
                // Iterate by characters (not byte slices) so non-UTF-8 content
                // turned into multi-byte replacement chars can never cause a
                // mid-character slice panic.
                for ch in self.lines[file_row]
                    .chars()
                    .skip(self.h_scroll)
                    .take(SCREEN_W)
                {
                    // Render control characters as spaces to avoid corrupting
                    // the ANSI stream.
                    if (ch as u32) < 0x20 {
                        self.out.push(' ');
                    } else {
                        self.out.push(ch);
                    }
                }
            } else {
                self.out.push('~');
            }
        }

        // Status bar.
        let status = format!(
            " Line {}/{}  Col {} ",
            self.cursor_row + 1,
            self.lines.len(),
            self.cursor_col + 1
        );
        let mut status_line = status;
        if !self.message.is_empty() {
            status_line.push_str("| ");
            status_line.push_str(&self.message);
        }
        self.out.push_str(&format!("\x1b[{};1H\x1b[7m", SCREEN_H - 1));
        push_padded(&mut self.out, &status_line, SCREEN_W);
        self.out.push_str("\x1b[0m");

        // Help bar.
        self.out.push_str(&format!("\x1b[{};1H\x1b[K", SCREEN_H));
        self.out
            .push_str("^S Save   ^Q/^X Quit   Arrows/Home/End/PgUp/PgDn Move");

        // Place the hardware cursor.
        let cy = TEXT_TOP + (self.cursor_row - self.scroll);
        let cx = 1 + (self.cursor_col - self.h_scroll);
        self.out.push_str(&format!("\x1b[{};{}H", cy, cx));

        sys::write(sys::STDOUT, self.out.as_bytes());
    }

    fn run(&mut self) {
        let mut input = Input::new();
        self.render();
        loop {
            self.message.clear();
            match input.key() {
                Key::Save => self.save(),
                Key::Quit => {
                    if self.modified {
                        self.message = String::from("Unsaved changes — ^S to save, ^Q again to discard");
                        self.render();
                        if input.key() == Key::Quit {
                            break;
                        }
                        continue;
                    }
                    break;
                }
                Key::Char(b) => self.insert_char(b),
                Key::Tab => {
                    for _ in 0..4 {
                        self.insert_char(b' ');
                    }
                }
                Key::Enter => self.insert_newline(),
                Key::Backspace => self.backspace(),
                Key::Delete => self.delete(),
                Key::Up => self.move_up(),
                Key::Down => self.move_down(),
                Key::Left => self.move_left(),
                Key::Right => self.move_right(),
                Key::Home => self.cursor_col = 0,
                Key::End => self.cursor_col = self.cur_line_len(),
                Key::PageUp => self.page_up(),
                Key::PageDown => self.page_down(),
                Key::Unknown => {}
            }
            self.render();
        }
        // Restore a clean screen for the shell.
        sys::write(sys::STDOUT, b"\x1b[2J\x1b[1;1H");
    }
}

fn push_padded(out: &mut String, text: &str, width: usize) {
    let mut count = 0;
    for ch in text.chars() {
        if count >= width {
            break;
        }
        out.push(ch);
        count += 1;
    }
    while count < width {
        out.push(' ');
        count += 1;
    }
}

fn arg(argv: *const *const u8, i: usize) -> Option<&'static [u8]> {
    unsafe {
        let p = *argv.add(i);
        if p.is_null() {
            return None;
        }
        let mut len = 0;
        while *p.add(len) != 0 {
            len += 1;
        }
        Some(core::slice::from_raw_parts(p, len))
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    let path = match if argc >= 2 { arg(argv, 1) } else { None } {
        Some(p) if !p.is_empty() => p,
        _ => {
            sys::write(sys::STDERR, b"usage: edit <file>\r\n");
            return 1;
        }
    };

    let mut editor = Editor::new(path);
    editor.load();
    editor.run();
    0
}
