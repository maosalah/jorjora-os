//! `Terminal` VT/ANSI parser: control-char + CSI escape handling, SGR
//! colour/attribute state, and the alternate (cell-grid) screen.

use alloc::string::String;

use super::*;

impl Terminal {

    /// Append a chunk of a child's console output through the VT parser.
    pub(super) fn ingest(&mut self, data: &[u8]) {
        let text = String::from_utf8_lossy(data);
        for c in text.chars() {
            self.vt_char(c);
        }
    }

    pub(super) fn vt_char(&mut self, c: char) {
        match self.vt {
            Vt::Ground => {
                if c == '\u{1b}' {
                    self.vt = Vt::Esc;
                } else {
                    self.vt_print(c);
                }
            }
            Vt::Esc => {
                if c == '[' {
                    self.vt = Vt::Csi;
                    self.vt_params.clear();
                    self.vt_cur = 0;
                    self.vt_has = false;
                    self.vt_private = false;
                } else {
                    self.vt = Vt::Ground;
                }
            }
            Vt::Csi => {
                if c.is_ascii_digit() {
                    self.vt_cur = self.vt_cur.saturating_mul(10) + (c as usize - '0' as usize);
                    self.vt_has = true;
                } else if c == ';' {
                    self.vt_params.push(self.vt_cur);
                    self.vt_cur = 0;
                    self.vt_has = false;
                } else if ('@'..='~').contains(&c) {
                    if self.vt_has || !self.vt_params.is_empty() {
                        self.vt_params.push(self.vt_cur);
                    }
                    self.vt_csi(c);
                    self.vt = Vt::Ground;
                } else if c == '?' {
                    self.vt_private = true;
                }
                // else: another intermediate byte — ignore, stay in CSI.
            }
        }
    }

    pub(super) fn vt_print(&mut self, c: char) {
        let style = self.cur_style;
        // Output overwrites the TUI grid in place: drop a selection on it.
        if self.screen.is_some() && self.sel.map_or(false, |s| s.screen) {
            self.clear_selection();
        }
        if let Some(scr) = self.screen.as_mut() {
            match c {
                '\n' => scr.newline(),
                '\r' => scr.col = 0,
                '\t' => {
                    for _ in 0..4 {
                        scr.put(' ', style);
                    }
                }
                c if (c as u32) >= 0x20 => scr.put(fold_char(c), style),
                _ => {}
            }
        } else {
            match c {
                '\n' => {
                    let line = core::mem::take(&mut self.pending);
                    self.push_line_owned(line);
                }
                '\r' => {}
                // Backspace: erase one cell from the current line. The kernel
                // shell's password masking emits `\x08 \x08`, which lands here as
                // pop / overwrite-with-space / pop — netting one erased `*`.
                '\u{8}' => {
                    self.sel_live_changed();
                    self.pending.pop();
                }
                '\t' => {
                    for _ in 0..4 {
                        self.pending.push(Cell { ch: ' ', style });
                    }
                }
                c if (c as u32) >= 0x20 => self.pending.push(Cell { ch: fold_char(c), style }),
                _ => {}
            }
            self.scroll = 0;
        }
    }

    pub(super) fn vt_csi(&mut self, final_ch: char) {
        match final_ch {
            'H' | 'f' => {
                let r = self.vt_params.get(0).copied().unwrap_or(1).max(1) - 1;
                let c = self.vt_params.get(1).copied().unwrap_or(1).max(1) - 1;
                self.enter_screen();
                if let Some(scr) = self.screen.as_mut() {
                    scr.cup(r, c);
                }
            }
            'J' => {
                self.enter_screen();
                if let Some(scr) = self.screen.as_mut() {
                    scr.clear();
                }
            }
            'K' => {
                if let Some(scr) = self.screen.as_mut() {
                    scr.erase_to_eol();
                }
            }
            'm' if !self.vt_private => self.apply_sgr(),
            // DECSET / DECRST: track bracketed-paste mode (2004).
            'h' | 'l' if self.vt_private => {
                if self.vt_params.contains(&2004) {
                    self.bracketed_paste = final_ch == 'h';
                }
            }
            _ => {}
        }
    }

    /// Apply an SGR (`CSI … m`) sequence to `cur_style`: reset, bold, inverse, and
    /// 16-color foreground/background (30–37, 90–97, 40–47, 100–107). Extended
    /// `38;5;n`/`48;5;n` and `38;2;r;g;b` are consumed and mapped into the palette
    /// where possible so they don't corrupt the stream.
    pub(super) fn apply_sgr(&mut self) {
        if self.vt_params.is_empty() {
            self.cur_style = DEFAULT_STYLE;
            return;
        }
        let params = self.vt_params.clone();
        let mut i = 0;
        while i < params.len() {
            let p = params[i];
            match p {
                0 => self.cur_style = DEFAULT_STYLE,
                1 => self.cur_style.bold = true,
                22 => self.cur_style.bold = false,
                7 => self.cur_style.inverse = true,
                27 => self.cur_style.inverse = false,
                30..=37 => self.cur_style.fg = (p - 30) as i8,
                90..=97 => self.cur_style.fg = (p - 90 + 8) as i8,
                39 => self.cur_style.fg = -1,
                40..=47 => self.cur_style.bg = (p - 40) as i8,
                100..=107 => self.cur_style.bg = (p - 100 + 8) as i8,
                49 => self.cur_style.bg = -1,
                38 | 48 => {
                    // Extended color. Consume the sub-args and approximate into 16.
                    let is_fg = p == 38;
                    let mode = params.get(i + 1).copied().unwrap_or(0);
                    if mode == 5 {
                        let n = params.get(i + 2).copied().unwrap_or(0);
                        let idx = ansi256_to_16(n);
                        if is_fg {
                            self.cur_style.fg = idx;
                        } else {
                            self.cur_style.bg = idx;
                        }
                        i += 2;
                    } else if mode == 2 {
                        // truecolor r;g;b — fold to nearest basic color.
                        let r = params.get(i + 2).copied().unwrap_or(0);
                        let g = params.get(i + 3).copied().unwrap_or(0);
                        let b = params.get(i + 4).copied().unwrap_or(0);
                        let idx = rgb_to_16(r, g, b);
                        if is_fg {
                            self.cur_style.fg = idx;
                        } else {
                            self.cur_style.bg = idx;
                        }
                        i += 4;
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }

    pub(super) fn enter_screen(&mut self) {
        if self.screen.is_none() {
            self.flush_pending();
            self.clear_selection();
            self.screen = Some(Screen::new());
        }
    }

    pub(super) fn flush_pending(&mut self) {
        if !self.pending.is_empty() {
            let line = core::mem::take(&mut self.pending);
            self.push_line_owned(line);
        }
    }

    pub(super) fn csi_final(&mut self, b: u8) -> bool {
        let rows = self.visible_rows();
        // xterm modifier param: the value after the ';' (2=Shift, 3=Alt, 5=Ctrl, …).
        // The first param is the key code (1 for cursor keys, 3 for Delete, etc.).
        let mut parts = self.esc_param.split(';');
        let p0 = parts.next().unwrap_or("");
        let modifier = parts.next().and_then(|m| m.parse::<u8>().ok()).unwrap_or(1);
        let alt = modifier == 3 || modifier == 4 || modifier == 7 || modifier == 8;
        let ctrl = modifier == 5 || modifier == 6 || modifier == 7 || modifier == 8;
        let word = alt || ctrl; // Alt or Ctrl + arrow → jump by word
        match b {
            b'A' => self.history_prev(),
            b'B' => self.history_next(),
            b'C' => {
                if word {
                    self.word_right();
                } else if self.cursor < self.input.len() {
                    self.cursor += 1;
                }
            }
            b'D' => {
                if word {
                    self.word_left();
                } else {
                    self.cursor = self.cursor.saturating_sub(1);
                }
            }
            b'H' => self.cursor = 0,
            b'F' => self.cursor = self.input.len(),
            b'~' => match p0 {
                "2" if modifier == 5 => {
                    // Ctrl+Insert — copy the selection.
                    if self.copy_selection() {
                        self.clear_selection();
                    }
                }
                "2" if modifier == 2 => self.paste_clipboard(), // Shift+Insert
                "3" => {
                    self.sel_live_changed();
                    if self.cursor < self.input.len() {
                        self.input.remove(self.cursor);
                    }
                }
                "5" => {
                    self.scroll = (self.scroll + rows / 2).min(self.max_scroll());
                }
                "6" => {
                    self.scroll = self.scroll.saturating_sub(rows / 2);
                }
                _ => {}
            },
            _ => {}
        }
        true
    }
}
