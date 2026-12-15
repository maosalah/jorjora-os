//! VGA Driver - VGA Text Mode
//! 
//! VGA text mode display control

use spin::Mutex;
use lazy_static::lazy_static;
use core::fmt::{self, Write};
use alloc::string::String;

/// Optional capture sink: when `Some`, all console text is also appended here
/// (used by `sys_shell_exec` so the GUI terminal can show real command output).
static CAPTURE: Mutex<Option<String>> = Mutex::new(None);

/// Begin capturing console output into a fresh buffer.
pub fn capture_begin() {
    x86_64::instructions::interrupts::without_interrupts(|| {
        *CAPTURE.lock() = Some(String::new());
    });
}
/// Stop capturing and return whatever was collected.
pub fn capture_take() -> Option<String> {
    x86_64::instructions::interrupts::without_interrupts(|| CAPTURE.lock().take())
}

/// Screen width
pub const SCREEN_WIDTH: usize = 80;
/// Screen height
pub const SCREEN_HEIGHT: usize = 25;
/// VGA buffer address
pub const VGA_BUFFER_ADDR: usize = 0xb8000;

/// VGA Colors
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum VgaColor {
    Black = 0,
    Blue = 1,
    Green = 2,
    Cyan = 3,
    Red = 4,
    Magenta = 5,
    Brown = 6,
    LightGray = 7,
    DarkGray = 8,
    LightBlue = 9,
    LightGreen = 10,
    LightCyan = 11,
    LightRed = 12,
    Pink = 13,
    Yellow = 14,
    White = 15,
}

/// Color alias for convenience
pub type Color = VgaColor;

/// Color code
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(transparent)]
pub struct ColorCode(u8);

impl ColorCode {
    pub const fn new(foreground: VgaColor, background: VgaColor) -> ColorCode {
        ColorCode((background as u8) << 4 | (foreground as u8))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnsiState {
    Ground,
    Escape,
    Csi,
}

/// VGA character
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct VgaChar {
    pub ascii: u8,
    pub color: ColorCode,
}

impl VgaChar {
    pub const fn new(ascii: u8, color: ColorCode) -> Self {
        VgaChar { ascii, color }
    }

    pub const fn blank() -> Self {
        VgaChar {
            ascii: b' ',
            color: ColorCode::new(VgaColor::White, VgaColor::Black),
        }
    }
}

/// VGA buffer
#[repr(transparent)]
pub struct VgaBuffer {
    chars: [[VgaChar; SCREEN_WIDTH]; SCREEN_HEIGHT],
}

/// aarch64 has no VGA text mode: the text console renders into this RAM
/// shadow instead (the GUI and the serial console are the visible outputs).
#[cfg(target_arch = "aarch64")]
static mut SHADOW: VgaBuffer = VgaBuffer { chars: [[VgaChar::blank(); SCREEN_WIDTH]; SCREEN_HEIGHT] };

impl VgaBuffer {
    #[cfg(target_arch = "x86_64")]
    pub fn get() -> &'static mut VgaBuffer {
        unsafe { &mut *(VGA_BUFFER_ADDR as *mut VgaBuffer) }
    }

    #[cfg(target_arch = "aarch64")]
    pub fn get() -> &'static mut VgaBuffer {
        unsafe { &mut *core::ptr::addr_of_mut!(SHADOW) }
    }

    pub fn write_char(&mut self, row: usize, col: usize, ch: VgaChar) {
        if row < SCREEN_HEIGHT && col < SCREEN_WIDTH {
            unsafe { core::ptr::write_volatile(&mut self.chars[row][col], ch); }
        }
    }

    pub fn read_char(&self, row: usize, col: usize) -> VgaChar {
        if row < SCREEN_HEIGHT && col < SCREEN_WIDTH {
            unsafe { core::ptr::read_volatile(&self.chars[row][col]) }
        } else {
            VgaChar::blank()
        }
    }

    pub fn clear(&mut self) {
        let blank = VgaChar::blank();
        for row in 0..SCREEN_HEIGHT {
            for col in 0..SCREEN_WIDTH {
                unsafe { core::ptr::write_volatile(&mut self.chars[row][col], blank); }
            }
        }
    }

    pub fn clear_row(&mut self, row: usize) {
        let blank = VgaChar::blank();
        for col in 0..SCREEN_WIDTH {
            unsafe { core::ptr::write_volatile(&mut self.chars[row][col], blank); }
        }
    }

    pub fn scroll_up(&mut self) {
        for row in 1..SCREEN_HEIGHT {
            for col in 0..SCREEN_WIDTH {
                let ch = unsafe { core::ptr::read_volatile(&self.chars[row][col]) };
                unsafe { core::ptr::write_volatile(&mut self.chars[row - 1][col], ch); }
            }
        }
        self.clear_row(SCREEN_HEIGHT - 1);
    }

    pub fn write_string(&mut self, row: usize, col: usize, s: &str, color: ColorCode) {
        let mut current_col = col;
        for byte in s.bytes() {
            if current_col >= SCREEN_WIDTH { break; }
            match byte {
                b'\n' => break,
                byte => {
                    self.write_char(row, current_col, VgaChar::new(byte, color));
                    current_col += 1;
                }
            }
        }
    }
}

pub fn set_cursor(row: usize, col: usize) {
    let pos = row * SCREEN_WIDTH + col;
    unsafe {
        use x86_64::instructions::port::Port;
        let mut port_cmd: Port<u8> = Port::new(0x3D4);
        let mut port_data: Port<u8> = Port::new(0x3D5);
        port_cmd.write(0x0F);
        port_data.write((pos & 0xFF) as u8);
        port_cmd.write(0x0E);
        port_data.write(((pos >> 8) & 0xFF) as u8);
    }
}

pub fn hide_cursor() {
    unsafe {
        use x86_64::instructions::port::Port;
        let mut port_cmd: Port<u8> = Port::new(0x3D4);
        let mut port_data: Port<u8> = Port::new(0x3D5);
        port_cmd.write(0x0A);
        port_data.write(0x20);
    }
}

pub fn show_cursor() {
    unsafe {
        use x86_64::instructions::port::Port;
        let mut port_cmd: Port<u8> = Port::new(0x3D4);
        let mut port_data: Port<u8> = Port::new(0x3D5);
        port_cmd.write(0x0A);
        port_data.write(0x00);
        port_cmd.write(0x0B);
        port_data.write(0x0F);
    }
}

/// VGA Writer for text output
pub struct Writer {
    col: usize,
    row: usize,
    color: ColorCode,
    fg: VgaColor,
    bg: VgaColor,
    bold: bool,
    inverse: bool,
    ansi_state: AnsiState,
    ansi_params: [u16; 8],
    ansi_param_count: usize,
    ansi_current: u16,
    ansi_has_current: bool,
    /// True when the cursor is at the start of a fresh line (set after a
    /// newline / clear). Used to prefix console log lines with a timestamp.
    at_line_start: bool,
    /// Reentrancy guard so the timestamp's own characters aren't re-stamped.
    stamping: bool,
}

impl Writer {
    pub const fn new() -> Self {
        Writer {
            col: 0,
            row: 0,
            color: ColorCode::new(VgaColor::White, VgaColor::Black),
            fg: VgaColor::White,
            bg: VgaColor::Black,
            bold: false,
            inverse: false,
            ansi_state: AnsiState::Ground,
            ansi_params: [0; 8],
            ansi_param_count: 0,
            ansi_current: 0,
            ansi_has_current: false,
            at_line_start: true,
            stamping: false,
        }
    }

    pub fn set_color(&mut self, fg: VgaColor, bg: VgaColor) {
        self.fg = fg;
        self.bg = bg;
        self.bold = false;
        self.inverse = false;
        self.update_color();
    }

    fn update_color(&mut self) {
        let (fg, bg) = if self.inverse {
            (self.bg, self.fg)
        } else {
            (self.fg, self.bg)
        };
        self.color = ColorCode::new(fg, bg);
    }

    fn reset_color(&mut self) {
        self.fg = VgaColor::White;
        self.bg = VgaColor::Black;
        self.bold = false;
        self.inverse = false;
        self.update_color();
    }

    fn ansi_color(code: u16, bright: bool) -> Option<VgaColor> {
        match code {
            30 => Some(if bright { VgaColor::DarkGray } else { VgaColor::Black }),
            31 => Some(if bright { VgaColor::LightRed } else { VgaColor::Red }),
            32 => Some(if bright { VgaColor::LightGreen } else { VgaColor::Green }),
            33 => Some(if bright { VgaColor::Yellow } else { VgaColor::Brown }),
            34 => Some(if bright { VgaColor::LightBlue } else { VgaColor::Blue }),
            35 => Some(if bright { VgaColor::Pink } else { VgaColor::Magenta }),
            36 => Some(if bright { VgaColor::LightCyan } else { VgaColor::Cyan }),
            37 => Some(if bright { VgaColor::White } else { VgaColor::LightGray }),
            90 => Some(VgaColor::DarkGray),
            91 => Some(VgaColor::LightRed),
            92 => Some(VgaColor::LightGreen),
            93 => Some(VgaColor::Yellow),
            94 => Some(VgaColor::LightBlue),
            95 => Some(VgaColor::Pink),
            96 => Some(VgaColor::LightCyan),
            97 => Some(VgaColor::White),
            _ => None,
        }
    }

    fn ansi_bg_color(code: u16) -> Option<VgaColor> {
        match code {
            40..=47 => Self::ansi_color(code - 10, false),
            100..=107 => Self::ansi_color(code - 10, false),
            _ => None,
        }
    }

    fn start_csi(&mut self) {
        self.ansi_params = [0; 8];
        self.ansi_param_count = 0;
        self.ansi_current = 0;
        self.ansi_has_current = false;
        self.ansi_state = AnsiState::Csi;
    }

    fn push_ansi_param(&mut self) {
        if self.ansi_param_count < self.ansi_params.len() {
            self.ansi_params[self.ansi_param_count] = self.ansi_current;
            self.ansi_param_count += 1;
        }
        self.ansi_current = 0;
        self.ansi_has_current = false;
    }

    fn finish_ansi_params(&mut self) {
        if self.ansi_has_current || self.ansi_param_count == 0 {
            self.push_ansi_param();
        }
    }

    fn apply_sgr(&mut self) {
        self.finish_ansi_params();
        for i in 0..self.ansi_param_count {
            let code = self.ansi_params[i];
            match code {
                0 => self.reset_color(),
                1 => {
                    self.bold = true;
                    self.update_color();
                }
                22 => {
                    self.bold = false;
                    self.update_color();
                }
                7 => {
                    self.inverse = true;
                    self.update_color();
                }
                27 => {
                    self.inverse = false;
                    self.update_color();
                }
                30..=37 | 90..=97 => {
                    if let Some(color) = Self::ansi_color(code, self.bold) {
                        self.fg = color;
                        self.update_color();
                    }
                }
                39 => {
                    self.fg = VgaColor::White;
                    self.update_color();
                }
                40..=47 | 100..=107 => {
                    if let Some(color) = Self::ansi_bg_color(code) {
                        self.bg = color;
                        self.update_color();
                    }
                }
                49 => {
                    self.bg = VgaColor::Black;
                    self.update_color();
                }
                _ => {}
            }
        }
    }

    fn clear_to_end_of_line(&mut self) {
        let buffer = VgaBuffer::get();
        let blank = VgaChar::new(b' ', self.color);
        for col in self.col..SCREEN_WIDTH {
            buffer.write_char(self.row, col, blank);
        }
    }

    /// ANSI erase-in-display: 0 = cursor to end, 1 = start to cursor, 2 = all.
    fn erase_display(&mut self, mode: u16) {
        let buffer = VgaBuffer::get();
        let blank = VgaChar::new(b' ', self.color);
        let (first_row, last_row) = match mode {
            1 => (0, self.row),
            2 => (0, SCREEN_HEIGHT - 1),
            _ => (self.row, SCREEN_HEIGHT - 1),
        };
        for row in first_row..=last_row {
            for col in 0..SCREEN_WIDTH {
                buffer.write_char(row, col, blank);
            }
        }
    }

    fn unicode_to_vga_byte(c: char) -> u8 {
        match c {
            // Box drawing
            '│' => 179,
            '─' => 196,
            '└' => 192,
            '├' => 195,
            '┐' => 191,
            '┌' => 218,
            '┘' => 217,
            '┤' => 180,
            '┬' => 194,
            '┴' => 193,
            '┼' => 197,
            '╔' => 201,
            '╗' => 187,
            '╚' => 200,
            '╝' => 188,
            '║' => 186,
            '═' => 205,
            '╠' => 204,
            '╣' => 185,
            '╦' => 203,
            '╩' => 202,
            '╬' => 206,

            // Blocks and shaded cells
            '░' => 176,
            '▒' => 177,
            '▓' => 178,
            '█' => 219,
            '▄' => 220,
            '▌' => 221,
            '▐' => 222,
            '▀' => 223,

            // Symbols CP437 can represent well enough for terminal UI.
            '•' => 7,
            '◘' => 8,
            '○' => 9,
            '◙' => 10,
            '♂' => 11,
            '♀' => 12,
            '♪' => 13,
            '♫' => 14,
            '►' => 16,
            '◄' => 17,
            '↕' => 18,
            '‼' => 19,
            '¶' => 20,
            '§' => 21,
            '▬' => 22,
            '↨' => 23,
            '↑' => 24,
            '↓' => 25,
            '→' => 26,
            '←' => 27,
            '∟' => 28,
            '↔' => 29,
            '▲' => 30,
            '▼' => 31,
            '⌂' => 127,
            'Ç' => 128,
            'ü' => 129,
            'é' => 130,
            'â' => 131,
            'ä' => 132,
            'à' => 133,
            'å' => 134,
            'ç' => 135,
            'ê' => 136,
            'ë' => 137,
            'è' => 138,
            'ï' => 139,
            'î' => 140,
            'ì' => 141,
            'Ä' => 142,
            'Å' => 143,
            'É' => 144,
            'æ' => 145,
            'Æ' => 146,
            'ô' => 147,
            'ö' => 148,
            'ò' => 149,
            'û' => 150,
            'ù' => 151,
            'ÿ' => 152,
            'Ö' => 153,
            'Ü' => 154,
            '¢' => 155,
            '£' => 156,
            '¥' => 157,
            '₧' => 158,
            'ƒ' => 159,
            'á' => 160,
            'í' => 161,
            'ó' => 162,
            'ú' => 163,
            'ñ' => 164,
            'Ñ' => 165,
            'ª' => 166,
            'º' => 167,
            '¿' => 168,
            '⌐' => 169,
            '¬' => 170,
            '½' => 171,
            '¼' => 172,
            '¡' => 173,
            '«' => 174,
            '»' => 175,
            'α' => 224,
            'ß' => 225,
            'Γ' => 226,
            'π' => 227,
            'Σ' => 228,
            'σ' => 229,
            'µ' => 230,
            'τ' => 231,
            'Φ' => 232,
            'Θ' => 233,
            'Ω' => 234,
            'δ' => 235,
            '∞' => 236,
            'φ' => 237,
            'ε' => 238,
            '∩' => 239,
            '≡' => 240,
            '±' => 241,
            '≥' => 242,
            '≤' => 243,
            '⌠' => 244,
            '⌡' => 245,
            '÷' => 246,
            '≈' => 247,
            '°' => 248,
            '∙' => 249,
            '·' => 250,
            '√' | '✓' => 251,
            'ⁿ' => 252,
            '²' => 253,
            '■' => 254,

            c if c.is_ascii() => c as u8,
            _ => b'?',
        }
    }

    fn handle_ansi_char(&mut self, c: char) -> bool {
        match self.ansi_state {
            AnsiState::Ground => {
                if c == '\x1b' {
                    self.ansi_state = AnsiState::Escape;
                    true
                } else {
                    false
                }
            }
            AnsiState::Escape => {
                if c == '[' {
                    self.start_csi();
                } else {
                    self.ansi_state = AnsiState::Ground;
                }
                true
            }
            AnsiState::Csi => {
                match c {
                    '0'..='9' => {
                        self.ansi_has_current = true;
                        self.ansi_current = self
                            .ansi_current
                            .saturating_mul(10)
                            .saturating_add((c as u8 - b'0') as u16);
                    }
                    ';' => self.push_ansi_param(),
                    'm' => {
                        self.apply_sgr();
                        self.ansi_state = AnsiState::Ground;
                    }
                    'K' => {
                        self.finish_ansi_params();
                        self.clear_to_end_of_line();
                        self.ansi_state = AnsiState::Ground;
                    }
                    'H' | 'f' => {
                        // CUP: move cursor to row;col (1-based params).
                        self.finish_ansi_params();
                        let row = self.ansi_params.first().copied().unwrap_or(1).max(1) as usize - 1;
                        let col = self.ansi_params.get(1).copied().unwrap_or(1).max(1) as usize - 1;
                        self.row = row.min(SCREEN_HEIGHT - 1);
                        self.col = col.min(SCREEN_WIDTH - 1);
                        self.ansi_state = AnsiState::Ground;
                    }
                    'A' => {
                        self.finish_ansi_params();
                        let n = self.ansi_params.first().copied().unwrap_or(1).max(1) as usize;
                        self.row = self.row.saturating_sub(n);
                        self.ansi_state = AnsiState::Ground;
                    }
                    'B' => {
                        self.finish_ansi_params();
                        let n = self.ansi_params.first().copied().unwrap_or(1).max(1) as usize;
                        self.row = (self.row + n).min(SCREEN_HEIGHT - 1);
                        self.ansi_state = AnsiState::Ground;
                    }
                    'C' => {
                        self.finish_ansi_params();
                        let n = self.ansi_params.first().copied().unwrap_or(1).max(1) as usize;
                        self.col = (self.col + n).min(SCREEN_WIDTH - 1);
                        self.ansi_state = AnsiState::Ground;
                    }
                    'D' => {
                        self.finish_ansi_params();
                        let n = self.ansi_params.first().copied().unwrap_or(1).max(1) as usize;
                        self.col = self.col.saturating_sub(n);
                        self.ansi_state = AnsiState::Ground;
                    }
                    'J' => {
                        // ED: 0=cursor..end, 1=start..cursor, 2=whole screen.
                        self.finish_ansi_params();
                        let mode = self.ansi_params.first().copied().unwrap_or(0);
                        self.erase_display(mode);
                        self.ansi_state = AnsiState::Ground;
                    }
                    _ => {
                        self.ansi_state = AnsiState::Ground;
                    }
                }
                true
            }
        }
    }

    pub fn clear_screen(&mut self) {
        let buffer = VgaBuffer::get();
        buffer.clear();
        self.col = 0;
        self.row = 0;
        self.at_line_start = true;
        self.reset_color();
    }

    pub fn write_char(&mut self, c: char) {
        if self.handle_ansi_char(c) {
            set_cursor(self.row, self.col);
            return;
        }

        match c {
            '\n' => self.newline(),
            '\r' => self.col = 0,
            '\x08' => { // backspace
                if self.col > 0 {
                    self.col -= 1;
                    let buffer = VgaBuffer::get();
                    buffer.write_char(self.row, self.col, VgaChar::blank());
                }
            }
            c => {
                // Prefix the first visible glyph of a fresh ground-state line
                // with a boot-ms timestamp, matching `serial_println!`. Skipped
                // while mid-ANSI-sequence so cursor-addressed redraws (shell
                // prompt, status lines) aren't corrupted.
                if self.at_line_start && !self.stamping
                    && matches!(self.ansi_state, AnsiState::Ground)
                {
                    self.emit_timestamp();
                }
                self.at_line_start = false;

                if self.col >= SCREEN_WIDTH {
                    self.newline();
                }

                let buffer = VgaBuffer::get();
                let byte = Self::unicode_to_vga_byte(c);
                buffer.write_char(self.row, self.col, VgaChar::new(byte, self.color));
                self.col += 1;
            }
        }
        set_cursor(self.row, self.col);
    }

    fn newline(&mut self) {
        self.col = 0;
        self.at_line_start = true;
        if self.row < SCREEN_HEIGHT - 1 {
            self.row += 1;
        } else {
            let buffer = VgaBuffer::get();
            buffer.scroll_up();
        }
    }

    /// Write a `[<ms since boot>] ` prefix (right-aligned to width 8) at the
    /// start of a console line, matching the `serial_println!` timestamp format.
    fn emit_timestamp(&mut self) {
        self.stamping = true;
        self.at_line_start = false;

        let ms = crate::kernel::interrupts::get_ms();
        // Decimal-format `ms` into a fixed buffer (no alloc, no fmt machinery).
        let mut digits = [0u8; 20];
        let mut idx = digits.len();
        let mut n = ms;
        if n == 0 {
            idx -= 1;
            digits[idx] = b'0';
        }
        while n > 0 {
            idx -= 1;
            digits[idx] = b'0' + (n % 10) as u8;
            n /= 10;
        }
        let num = &digits[idx..];

        self.write_char('[');
        for _ in 0..8usize.saturating_sub(num.len()) {
            self.write_char(' ');
        }
        for &b in num {
            self.write_char(b as char);
        }
        self.write_char(']');
        self.write_char(' ');

        self.stamping = false;
    }

    pub fn write_str(&mut self, s: &str) -> fmt::Result {
        // Mirror into the capture sink (if active) with interrupts off, so a
        // timer/keyboard IRQ that prints can't re-enter and deadlock on CAPTURE.
        x86_64::instructions::interrupts::without_interrupts(|| {
            if let Some(buf) = CAPTURE.lock().as_mut() {
                buf.push_str(s);
            }
        });
        for c in s.chars() {
            self.write_char(c);
        }
        Ok(())
    }

    /// Current row of the writer.
    pub fn row(&self) -> usize { self.row }
    /// Current col of the writer.
    pub fn col(&self) -> usize { self.col }
    /// Forcibly set the column (used by shell redraw to reposition cursor).
    pub fn set_col(&mut self, col: usize) {
        self.col = col.min(SCREEN_WIDTH - 1);
    }
}

impl Write for Writer {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.write_str(s)
    }
}

lazy_static! {
    /// Global VGA writer
    pub static ref WRITER: Mutex<Writer> = Mutex::new(Writer::new());
}

/// Print macro
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => ($crate::drivers::vga::_print(format_args!($($arg)*)));
}

/// Println macro
#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}

/// Internal print function
#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use core::fmt::Write;
    use x86_64::instructions::interrupts;
    
    interrupts::without_interrupts(|| {
        WRITER.lock().write_fmt(args).unwrap();
    });
}
