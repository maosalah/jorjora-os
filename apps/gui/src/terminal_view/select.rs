//! `Terminal` mouse selection + clipboard (copy / paste).
//!
//! Selection is a stream selection (xterm-style): from an anchor point to a
//! head point, covering whole lines in between. Points are stored in ABSOLUTE
//! buffer coordinates — `line_base + index into lines` for the scrollback (the
//! live prompt/output row is `line_base + lines.len()`), or a grid row for a
//! full-screen TUI — so the selection stays on its text while scrolling.
//!
//! Line mode renders text proportionally, so turning a pixel into a column
//! needs the canvas (real glyph advances). Mouse events therefore only record
//! the pointer position; the next `draw` resolves it into a cell position
//! (`resolve_hits`). The host always redraws right after a mouse event, so the
//! resolved selection is in place before any following key (Ctrl+C) arrives.

use alloc::string::String;
use alloc::vec::Vec;

use crate::widget::DrawCtx;

use super::*;

/// A cell position: (absolute line / grid row, column). A column is a caret
/// position BETWEEN cells: col `c` sits before cell `c`.
pub(super) type Pos = (u64, usize);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Sel {
    pub(super) anchor: Pos,
    pub(super) head: Pos,
    /// True when the positions address the full-screen TUI grid, not scrollback.
    pub(super) screen: bool,
}

impl Sel {
    /// (start, end) in stream order; `end` is exclusive.
    pub(super) fn ordered(&self) -> (Pos, Pos) {
        if self.anchor <= self.head { (self.anchor, self.head) } else { (self.head, self.anchor) }
    }
    pub(super) fn is_empty(&self) -> bool {
        self.anchor == self.head
    }
}

/// A pointer event waiting for the next draw to be turned into a cell position.
#[derive(Clone, Copy)]
pub(super) enum Hit {
    /// Button press: start a new (empty) selection at the point.
    Press(i32, i32),
    /// Double-click: select the word under the point.
    Word(i32, i32),
}

/// Max delay between the two clicks of a double-click.
const DOUBLE_CLICK_MS: i64 = 400;
/// Max pointer travel between the two clicks of a double-click.
const DOUBLE_CLICK_SLOP: i32 = 4;

/// Characters that belong to a "word" for double-click selection (paths, URLs,
/// identifiers and options select as one unit).
fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '/' | '~' | ':' | '@' | '%' | '+' | '=' | '?' | '&' | '#')
}

/// Linear mix of two 0xRRGGBB colors, `t` in 0..=256 (0 = `a`, 256 = `b`).
fn mix(a: u32, b: u32, t: u32) -> u32 {
    let ch = |s: u32| {
        let x = (a >> s) & 0xFF;
        let y = (b >> s) & 0xFF;
        ((x * (256 - t) + y * t) / 256) & 0xFF
    };
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}

impl Terminal {
    /// Milliseconds clock for double-click detection (vDSO uptime; falls back to
    /// the tick counter at ~10 ms per host loop iteration).
    fn now_ms(&self) -> i64 {
        let ms = sys::vdso_uptime_ms();
        if ms >= 0 { ms } else { self.tick_count as i64 * 10 }
    }

    /// The selection-highlight background: the theme accent tinted into the
    /// background, so the (unchanged) text color stays readable on top.
    pub(super) fn sel_color(&self) -> u32 {
        let th = self.theme();
        mix(th.bg, th.accent, 110)
    }

    /// The current non-empty selection, if any.
    pub(super) fn active_sel(&self) -> Option<Sel> {
        self.sel.filter(|s| !s.is_empty())
    }

    pub(super) fn clear_selection(&mut self) {
        self.sel = None;
        self.sel_drag = false;
        self.hit = None;
        self.hit_move = None;
    }

    /// Absolute line number of the live (prompt / in-progress output) row.
    pub(super) fn live_abs(&self) -> u64 {
        self.line_base + self.lines.len() as u64
    }

    /// Drop a scrollback selection that touches the live row (its text is
    /// about to change in place — an edited input line, a backspaced pending).
    pub(super) fn sel_live_changed(&mut self) {
        if let Some(s) = self.sel {
            if !s.screen && s.ordered().1 .0 >= self.live_abs() {
                self.clear_selection();
            }
        }
    }

    /// `n` lines were evicted from the top of the scrollback (or cleared).
    pub(super) fn sel_lines_dropped(&mut self, n: usize) {
        self.line_base += n as u64;
        if let Some(s) = self.sel {
            if !s.screen && s.ordered().0 .0 < self.line_base {
                self.clear_selection();
            }
        }
    }

    /// The cells of the live row as drawn by `draw_live_line`.
    fn live_cells(&self) -> Line {
        if self.running.is_some() || self.shell_await {
            return self.pending.clone();
        }
        let mut l = styled("$ ", DEFAULT_STYLE);
        l.extend(styled(&self.input, DEFAULT_STYLE));
        l
    }

    /// Run `f` over the cells of absolute scrollback line `abs` (empty if gone).
    fn with_row<R>(&self, abs: u64, f: impl FnOnce(&[Cell]) -> R) -> R {
        if abs < self.line_base {
            return f(&[]);
        }
        let idx = (abs - self.line_base) as usize;
        if idx < self.lines.len() {
            f(&self.lines[idx])
        } else if idx == self.lines.len() {
            let l = self.live_cells();
            f(&l)
        } else {
            f(&[])
        }
    }

    /// Pixel offset of column `col` within `cells`, mirroring `draw_cells`'
    /// per-style-run rounding so highlights line up with the drawn glyphs.
    pub(super) fn col_x(&self, ctx: &mut DrawCtx, cells: &[Cell], col: usize) -> i32 {
        let px = self.text_px;
        let col = col.min(cells.len());
        let mut pen = 0;
        let mut i = 0;
        let mut run = String::new();
        while i < col {
            let st = cells[i].style;
            run.clear();
            while i < cells.len() && cells[i].style == st {
                if i == col {
                    return pen + ctx.canvas.measure_text_px(&run, px);
                }
                run.push(cells[i].ch);
                i += 1;
            }
            pen += ctx.canvas.measure_text_px(&run, px);
        }
        pen
    }

    /// Column (caret position) nearest to pixel offset `x` within `cells`.
    fn x_to_col(&self, ctx: &mut DrawCtx, cells: &[Cell], x: i32) -> usize {
        if x <= 0 {
            return 0;
        }
        let px = self.text_px;
        let mut pen = 0;
        let mut i = 0;
        let mut run = String::new();
        while i < cells.len() {
            let st = cells[i].style;
            let start = i;
            run.clear();
            while i < cells.len() && cells[i].style == st {
                run.push(cells[i].ch);
                i += 1;
            }
            let w = ctx.canvas.measure_text_px(&run, px);
            if x < pen + w {
                // Inside this run: find the glyph whose midpoint is past `x`.
                let mut pre = String::new();
                let mut prev = 0;
                for (k, c) in run.chars().enumerate() {
                    pre.push(c);
                    let cur = ctx.canvas.measure_text_px(&pre, px);
                    if x < pen + (prev + cur) / 2 {
                        return start + k;
                    }
                    prev = cur;
                }
                return i;
            }
            pen += w;
        }
        cells.len()
    }

    /// Screen-mode grid geometry `(gx, gy, cw, ch)` as laid out by `draw_screen`.
    pub(super) fn screen_geom(&self, mono_w: u32) -> (i32, i32, i32, i32) {
        let b = self.bounds;
        let avail_w = (b.w as i32 - 2 * PAD).max(1);
        let avail_h = (b.h as i32 - MENU_H - 2 * PAD).max(1);
        let cw = (avail_w / GRID_COLS as i32).clamp(3, mono_w as i32);
        let ch = (avail_h / GRID_ROWS as i32).clamp(6, self.line_h as i32);
        let gx = b.x + PAD + (avail_w - cw * GRID_COLS as i32).max(0) / 2;
        let gy = self.content_top() + PAD + (avail_h - ch * GRID_ROWS as i32).max(0) / 2;
        (gx, gy, cw, ch)
    }

    /// First visible scrollback index (into `lines`, the live row = `lines.len()`).
    pub(super) fn first_visible(&self) -> usize {
        let total = self.lines.len() + 1;
        let bottom = total.saturating_sub(self.scroll);
        bottom.saturating_sub(self.visible_rows())
    }

    /// Map a window pixel to a selection position (scrollback or screen grid).
    fn hit_pos(&self, ctx: &mut DrawCtx, x: i32, y: i32) -> (Pos, bool) {
        if self.screen.is_some() {
            let (gx, gy, cw, ch) = self.scr_geom;
            let row = ((y - gy).max(0) / ch.max(1)).min(GRID_ROWS as i32 - 1);
            // Round to the nearest cell boundary (caret between cells).
            let col = (((x - gx) + cw / 2).max(0) / cw.max(1)).min(GRID_COLS as i32);
            return ((row as u64, col as usize), true);
        }
        let lh = self.line_h as i32;
        let top = self.content_top() + PAD;
        let rows = self.visible_rows() as i32;
        let start = self.first_visible();
        let last = self.lines.len(); // live row index
        let row = ((y - top).max(0) / lh.max(1)).min(rows - 1);
        let idx = (start + row as usize).min(last);
        let abs = self.line_base + idx as u64;
        let rel = x - (self.bounds.x + PAD);
        let col = self.with_row(abs, |cells| self.x_to_col(ctx, cells, rel));
        ((abs, col), false)
    }

    /// Word boundaries `[a, b)` around column `col` on `cells`.
    fn word_at(cells: &[Cell], col: usize) -> (usize, usize) {
        if cells.is_empty() {
            return (0, 0);
        }
        let col = col.min(cells.len() - 1);
        if !is_word_char(cells[col].ch) {
            return (col, col + 1);
        }
        let mut a = col;
        while a > 0 && is_word_char(cells[a - 1].ch) {
            a -= 1;
        }
        let mut b = col + 1;
        while b < cells.len() && is_word_char(cells[b].ch) {
            b += 1;
        }
        (a, b)
    }

    /// Resolve queued pointer events into selection positions (needs the canvas
    /// to measure proportional text). Called at the start of every draw.
    pub(super) fn resolve_hits(&mut self, ctx: &mut DrawCtx) {
        if let Some(hit) = self.hit.take() {
            match hit {
                Hit::Press(x, y) => {
                    let (p, screen) = self.hit_pos(ctx, x, y);
                    self.sel = Some(Sel { anchor: p, head: p, screen });
                }
                Hit::Word(x, y) => {
                    // Word under the pointer: hit the cell itself (not the nearest
                    // caret), so a click on a glyph's right half stays on it.
                    let (p, screen) = self.hit_pos(ctx, x, y);
                    let (line, col) = p;
                    let (a, b) = if screen {
                        match self.screen.as_ref() {
                            Some(scr) => {
                                let r = line as usize * GRID_COLS;
                                let (gx, _, cw, _) = self.scr_geom;
                                let c = ((x - gx).max(0) / cw.max(1)) as usize;
                                Self::word_at(&scr.cells[r..r + GRID_COLS], c.min(GRID_COLS - 1))
                            }
                            None => (col, col),
                        }
                    } else {
                        // `col` is the NEAREST caret: the pointer is on cell
                        // `col - 1` when it lies left of that caret's x.
                        let rel = x - (self.bounds.x + PAD);
                        self.with_row(line, |cells| {
                            let c = if col > 0 && rel < self.col_x(ctx, cells, col) { col - 1 } else { col };
                            Self::word_at(cells, c)
                        })
                    };
                    self.sel = Some(Sel { anchor: (line, a), head: (line, b), screen });
                }
            }
        }
        if let Some((x, y)) = self.hit_move.take() {
            if let Some(s) = self.sel {
                let (p, screen) = self.hit_pos(ctx, x, y);
                if screen == s.screen {
                    self.sel = Some(Sel { head: p, ..s });
                }
            }
        }
    }

    /// Mouse press inside the content area: clear any selection and start a new
    /// one (or select a word on a double-click). Returns true (redraw).
    pub(super) fn sel_press(&mut self, x: i32, y: i32) -> bool {
        let now = self.now_ms();
        let (t, lx, ly) = self.last_click;
        let dbl = now - t <= DOUBLE_CLICK_MS && (x - lx).abs() <= DOUBLE_CLICK_SLOP && (y - ly).abs() <= DOUBLE_CLICK_SLOP;
        self.clear_selection();
        if dbl {
            self.hit = Some(Hit::Word(x, y));
            self.last_click = (i64::MIN / 2, 0, 0); // a third click starts fresh
        } else {
            self.hit = Some(Hit::Press(x, y));
            self.sel_drag = true;
            self.last_click = (now, x, y);
        }
        true
    }

    /// Pointer moved with the button held: extend the selection, auto-scrolling
    /// the scrollback when dragged past the top/bottom edge.
    pub(super) fn sel_motion(&mut self, x: i32, y: i32) -> bool {
        if !self.sel_drag {
            return false;
        }
        if self.screen.is_none() {
            let top = self.content_top() + PAD;
            let bottom = top + self.visible_rows() as i32 * self.line_h as i32;
            if y < top && self.scroll < self.max_scroll() {
                self.scroll += 1;
            } else if y >= bottom && self.scroll > 0 {
                self.scroll -= 1;
            }
        }
        self.hit_move = Some((x, y));
        true
    }

    /// The selected text: each line's slice with trailing spaces trimmed, lines
    /// joined with `\n`. (Scrollback lines are never soft-wrapped — long lines
    /// overflow — so every line break in the buffer is a real one.)
    pub(super) fn selection_text(&self) -> Option<String> {
        let s = self.active_sel()?;
        let ((l0, c0), (l1, c1)) = s.ordered();
        let mut out = String::new();
        let mut piece = String::new();
        for line in l0..=l1 {
            piece.clear();
            let take = |cells: &[Cell], piece: &mut String| {
                let a = if line == l0 { c0.min(cells.len()) } else { 0 };
                let b = if line == l1 { c1.min(cells.len()) } else { cells.len() };
                for c in cells.get(a..b.max(a)).unwrap_or(&[]) {
                    piece.push(c.ch);
                }
            };
            if s.screen {
                if let Some(scr) = self.screen.as_ref() {
                    let r = (line as usize).min(GRID_ROWS - 1) * GRID_COLS;
                    take(&scr.cells[r..r + GRID_COLS], &mut piece);
                }
            } else {
                self.with_row(line, |cells| take(cells, &mut piece));
            }
            out.push_str(piece.trim_end_matches(' '));
            if line != l1 {
                out.push('\n');
            }
            if out.len() > crate::widget::CLIP_MAX {
                break; // the clipboard can't hold more anyway
            }
        }
        if out.is_empty() { None } else { Some(out) }
    }

    /// Copy the selection to the clipboard. Returns false when nothing is selected.
    pub(super) fn copy_selection(&mut self) -> bool {
        match self.selection_text() {
            Some(t) => {
                crate::widget::clip_write_text(&t);
                true
            }
            None => false,
        }
    }

    /// Highlight the selected part of visible scrollback row `idx` drawn at `y`
    /// (called before the row's text so the glyphs stay on top).
    pub(super) fn draw_row_selection(&self, ctx: &mut DrawCtx, idx: usize, x: i32, y: i32) {
        let Some(s) = self.active_sel() else { return };
        if s.screen {
            return;
        }
        let abs = self.line_base + idx as u64;
        let ((l0, c0), (l1, c1)) = s.ordered();
        if abs < l0 || abs > l1 {
            return;
        }
        let color = self.sel_color();
        let lh = self.line_h;
        let nl_w = (self.text_px / 3).max(3) as i32; // the selected line break
        self.with_row(abs, |cells| {
            let a = if abs == l0 { c0.min(cells.len()) } else { 0 };
            let b = if abs == l1 { c1.min(cells.len()) } else { cells.len() };
            let x0 = self.col_x(ctx, cells, a);
            let mut x1 = self.col_x(ctx, cells, b.max(a));
            if abs < l1 {
                x1 += nl_w;
            }
            if x1 > x0 {
                ctx.canvas.fill_rect(x + x0, y, (x1 - x0) as u32, lh, color);
            }
        });
    }

    /// True if screen-grid cell (`row`, `col`) is inside the selection.
    pub(super) fn screen_cell_selected(&self, s: &Sel, row: usize, col: usize) -> bool {
        let (a, b) = s.ordered();
        let p = (row as u64, col);
        p >= a && p < b
    }

    // ── paste ────────────────────────────────────────────────────────────────

    /// Paste the whole clipboard (up to `CLIP_MAX`) into whatever owns input:
    /// the running child (bracketed if it enabled DECSET 2004), the kernel
    /// shell's password prompt, or the line editor.
    pub(super) fn paste_clipboard(&mut self) {
        let Some(text) = crate::widget::clip_read_text() else { return };
        if let Some(child) = self.running.as_ref() {
            if child.input == 0 {
                return;
            }
            let to = child.input;
            let bytes = self.paste_bytes(&text);
            sys::term_input(to, &bytes);
            self.scroll = 0;
            return;
        }
        if self.shell_await {
            // A password prompt: feed one line of printable text.
            for c in text.chars() {
                if c == '\r' || c == '\n' {
                    break;
                }
                if (' '..='~').contains(&c) {
                    self.shell_feed(c as u8);
                }
            }
            return;
        }
        if self.ping_active {
            return;
        }
        self.sel_live_changed();
        let norm = normalize_newlines(&text);
        let mut rest = norm.as_str();
        while let Some(c) = rest.chars().next() {
            rest = &rest[c.len_utf8()..];
            if c == '\n' {
                // A line break runs the line so far; the remainder goes to
                // whatever the command started (a child reading stdin), or
                // continues as the next command line.
                self.submit();
                if let Some(child) = self.running.as_ref() {
                    if child.input != 0 && !rest.is_empty() {
                        let to = child.input;
                        let bytes = self.paste_bytes(rest);
                        sys::term_input(to, &bytes);
                    }
                    break;
                }
                if self.shell_await || self.ping_active {
                    break;
                }
                continue;
            }
            // The line editor is ASCII-only (caret = byte index).
            let c = if c == '\t' { ' ' } else { c };
            if (' '..='~').contains(&c) {
                self.input.insert(self.cursor, c);
                self.cursor += 1;
            }
        }
        self.reset_history_browse();
        self.scroll = 0;
    }

    /// Bytes to send a child for a paste of `text`: bracketed (`ESC[200~ …
    /// ESC[201~`) when the child enabled it, else with line endings normalized
    /// to `\n` (what Enter types on MikroOS). Other control characters (notably
    /// ESC, which could end a bracketed paste early) are dropped.
    fn paste_bytes(&self, text: &str) -> Vec<u8> {
        let norm = normalize_newlines(text);
        let mut out = Vec::with_capacity(norm.len() + 12);
        if self.bracketed_paste {
            out.extend_from_slice(b"\x1b[200~");
        }
        for c in norm.chars() {
            if c == '\n' || c == '\t' || (c as u32) >= 0x20 && c != '\u{7f}' {
                let mut b = [0u8; 4];
                out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
            }
        }
        if self.bracketed_paste {
            out.extend_from_slice(b"\x1b[201~");
        }
        out
    }

    /// Forward one key byte to the kernel shell's interactive (password) prompt
    /// and render what it echoes.
    pub(super) fn shell_feed(&mut self, b: u8) {
        let n = sys::shell_key(b, &mut self.out_buf);
        let buf = core::mem::take(&mut self.out_buf);
        self.ingest(&buf[..n]);
        self.out_buf = buf;
        self.shell_await = sys::shell_interactive();
        if !self.shell_await {
            // The flow finished: the kernel reprinted its own shell prompt into
            // `pending`. Discard it — the terminal draws its own `$ ` prompt and
            // line editor below the committed result lines.
            self.pending.clear();
        }
        self.scroll = 0;
    }

    // ── copy/paste key chords while a child owns the keyboard ────────────────

    /// Feed a key byte destined for the running child through the Ctrl+Insert /
    /// Shift+Insert matcher. Returns `Some(b)` when `b` should be processed as a
    /// normal key (after any held-back prefix bytes were forwarded), `None` when
    /// it was consumed (part of a pending or completed chord).
    pub(super) fn child_chord(&mut self, b: u8) -> Option<u8> {
        if self.kseq.is_empty() && b != 0x1b {
            return Some(b);
        }
        self.kseq.push(b);
        if self.kseq == SEQ_COPY {
            self.kseq.clear();
            if self.copy_selection() {
                self.clear_selection();
            }
            return None;
        }
        if self.kseq == SEQ_PASTE {
            self.kseq.clear();
            self.paste_clipboard();
            return None;
        }
        if SEQ_COPY.starts_with(&self.kseq) || SEQ_PASTE.starts_with(&self.kseq) {
            return None; // keep collecting
        }
        // Not a chord: release the held-back bytes; re-examine the last one.
        let mut held = core::mem::take(&mut self.kseq);
        let last = held.pop().unwrap_or(b);
        self.flush_to_child(&held);
        if last == 0x1b {
            self.kseq.push(last);
            return None;
        }
        Some(last)
    }

    /// Forward bytes held back by the chord matcher (called from `tick`, so a
    /// lone Esc is never delayed past the end of its KEY batch).
    pub(super) fn flush_kseq(&mut self) {
        if !self.kseq.is_empty() {
            let held = core::mem::take(&mut self.kseq);
            self.flush_to_child(&held);
        }
    }

    fn flush_to_child(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        if let Some(child) = self.running.as_ref() {
            if child.input != 0 {
                sys::term_input(child.input, bytes);
            }
        }
    }
}

/// Ctrl+Insert (xterm modifier 5) — copy.
const SEQ_COPY: &[u8] = b"\x1b[2;5~";
/// Shift+Insert (xterm modifier 2) — paste.
const SEQ_PASTE: &[u8] = b"\x1b[2;2~";

/// `\r\n` and lone `\r` → `\n`.
fn normalize_newlines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\r' {
            if it.peek() == Some(&'\n') {
                it.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}
