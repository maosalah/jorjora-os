//! `TextArea` — a reusable multi-line text editor (extracted from Notepad).
//!
//! A line buffer with a caret, mouse/Shift selection, undo/redo (coalesced
//! typing/deleting groups), the global clipboard (full `CLIP_MAX` paste),
//! UTF-8 input assembled across key messages, optional soft word wrap,
//! vertical (and, unwrapped, horizontal) scrolling, an optional line-number
//! gutter and a read-only mode. Keys are the VT bytes the window server
//! delivers (arrows/Home/End/PageUp/PageDown/Delete with xterm modifier
//! params: `ESC[1;2D` = Shift+Left, `ESC[1;5C` = Ctrl+Right, `ESC[1;3C` =
//! Alt+Right, `ESC[3;5~` = Ctrl+Delete); hosts that receive `KeyEvent`s
//! (keycode + modifiers + decoded char) use [`TextArea::key_event`] instead.
//! Word jumps / word deletes take Ctrl or Alt. The pointer:
//! [`TextArea::press_at`] (1 click = caret / Shift extends, 2 = select the
//! word, 3 = select the line); `on_event` presses go through it.
//!
//! Layout that needs glyph metrics (wrap points, caret x) is computed at
//! draw time and cached, so mouse hit-testing works without a canvas. Wrap
//! break points are cached per line content in a map, so an edit re-measures
//! only the lines it touched.
//!
//! Colors come from [`TextAreaStyle`] (`from_theme` or `dark_editor`, the
//! Notepad palette). Text size follows the system text scale.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec::Vec;

use super::*;

#[derive(Clone, Copy)]
pub struct TextAreaStyle {
    pub bg: u32,
    pub fg: u32,
    pub gutter_bg: u32,
    pub gutter_fg: u32,
    pub gutter_fg_cur: u32,
    pub cur_line: u32,
    pub sel_bg: u32,
    pub caret: u32,
    pub placeholder: u32,
    /// Glyph height (px) before the system text scale.
    pub font_px: u32,
    /// Line pitch (px) before the system text scale.
    pub line_h: u32,
}

impl TextAreaStyle {
    /// Matches a toolkit theme (a recessed field on the window card).
    pub fn from_theme(t: &Theme) -> TextAreaStyle {
        let dark = t.is_dark();
        TextAreaStyle {
            bg: if dark { 0x181A21 } else { 0xFFFFFF },
            fg: t.fg,
            gutter_bg: if dark { 0x14161C } else { 0xF2F4F8 },
            gutter_fg: t.muted,
            gutter_fg_cur: t.fg,
            cur_line: if dark { 0x1F222B } else { 0xF4F6FB },
            sel_bg: crate::design::mix(if dark { 0x181A21 } else { 0xFFFFFF }, t.accent, 70),
            caret: t.accent,
            placeholder: t.muted,
            font_px: 15,
            line_h: 22,
        }
    }
    /// Notepad's dark editor palette.
    pub fn dark_editor() -> TextAreaStyle {
        TextAreaStyle {
            bg: 0x16181F,
            fg: 0xD7DAE4,
            gutter_bg: 0x12141A,
            gutter_fg: 0x5A5E6E,
            gutter_fg_cur: 0x9498A8,
            cur_line: 0x1D2029,
            sel_bg: 0x3A3568,
            caret: 0x8B7BE8,
            placeholder: 0x5A5E6E,
            font_px: 15,
            line_h: 22,
        }
    }
}

/// One visual (wrapped) row: `line`, chars `[start, end)`.
#[derive(Clone, Copy, PartialEq, Eq)]
struct VRow {
    line: usize,
    start: usize,
    end: usize,
}

#[derive(Clone)]
struct Snap {
    lines: Vec<String>,
    crow: usize,
    ccol: usize,
}

const GUTTER_PAD: i32 = 10;
const TEXT_PAD: i32 = 10;
const UNDO_MAX: usize = 200;
const MULTI_CLICK_MS: i64 = 450;
const MULTI_CLICK_SLOP: i32 = 4;

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

pub struct TextArea {
    pub bounds: Rect,
    lines: Vec<String>,
    crow: usize,
    ccol: usize,
    sel_anchor: Option<(usize, usize)>,
    dragging: bool,
    /// Last press (time ms, x, y) and its click count, for double/triple click.
    last_click: (i64, i32, i32),
    clicks: u8,
    /// First visible visual row.
    scroll: usize,
    /// Horizontal scroll (px) when not wrapping.
    hscroll: i32,
    pub style: TextAreaStyle,
    pub wrap: bool,
    pub gutter: bool,
    pub read_only: bool,
    pub placeholder: String,
    focused: bool,
    /// Set by every edit; cleared by `set_text` / `mark_saved` (and by an
    /// undo/redo that returns to the saved text).
    pub modified: bool,
    /// Hash of the text at the last `set_text` / `mark_saved`.
    saved_hash: u64,
    /// Keep the caret in view at the next draw.
    reveal: bool,
    // Key parsing.
    esc: u8,
    csi_num: u32,
    csi_p1: u32,
    csi_semi: bool,
    u8buf: [u8; 4],
    u8len: u8,
    u8need: u8,
    // Undo / redo.
    undo: Vec<Snap>,
    redo: Vec<Snap>,
    last_edit: u8,
    suppress_record: bool,
    /// Status note from the last clipboard action (e.g. truncation).
    pub note: Option<&'static str>,
    // ── Draw-time layout cache ──
    vrows: Vec<VRow>,
    /// Per visible row: (vrow index, screen x of the row's text origin,
    /// caret x offsets from that origin).
    vis_carets: Vec<(usize, i32, Vec<i32>)>,
    wrap_cache: BTreeMap<u64, Vec<usize>>,
    wrap_width: i32,
    /// Left edge of the text column (after the leading pad).
    text_x: i32,
    /// Width of the text column (wrap width).
    text_w: i32,
    /// The text area including its pads: x and width (the gutter is on the
    /// leading side: left in LTR, right in an RTL locale).
    area_x: i32,
    area_w: i32,
    gutter_x: i32,
    gutter_w: i32,
    lh: i32,
    px: u32,
}

fn byte_of(s: &str, col: usize) -> usize {
    s.char_indices().nth(col).map(|(b, _)| b).unwrap_or(s.len())
}
fn char_len(s: &str) -> usize {
    s.chars().count()
}
fn fnv(s: &str) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h ^ (s.len() as u64) << 1
}

impl TextArea {
    pub fn new() -> Box<TextArea> {
        Box::new(TextArea {
            bounds: Rect::new(0, 0, 0, 0),
            lines: alloc::vec![String::new()],
            crow: 0,
            ccol: 0,
            sel_anchor: None,
            dragging: false,
            last_click: (i64::MIN / 2, 0, 0),
            clicks: 0,
            scroll: 0,
            hscroll: 0,
            style: TextAreaStyle::from_theme(&Theme::light()),
            wrap: false,
            gutter: false,
            read_only: false,
            placeholder: String::new(),
            focused: false,
            modified: false,
            saved_hash: fnv(""),
            reveal: false,
            esc: 0,
            csi_num: 0,
            csi_p1: 0,
            csi_semi: false,
            u8buf: [0; 4],
            u8len: 0,
            u8need: 0,
            undo: Vec::new(),
            redo: Vec::new(),
            last_edit: 0,
            suppress_record: false,
            note: None,
            vrows: Vec::new(),
            vis_carets: Vec::new(),
            wrap_cache: BTreeMap::new(),
            wrap_width: 0,
            text_x: 0,
            text_w: 0,
            area_x: 0,
            area_w: 0,
            gutter_x: 0,
            gutter_w: 0,
            lh: 22,
            px: 15,
        })
    }
    /// Builder: style.
    pub fn with_style(mut self: Box<Self>, style: TextAreaStyle) -> Box<Self> {
        self.style = style;
        self
    }
    /// Builder: line-number gutter.
    pub fn with_gutter(mut self: Box<Self>) -> Box<Self> {
        self.gutter = true;
        self
    }

    // ── Content ─────────────────────────────────────────────────────────────
    /// Replace the whole text (caret to the start, history cleared).
    pub fn set_text(&mut self, text: &str) {
        let mut lines: Vec<String> = text.split('\n').map(|l| String::from(l.strip_suffix('\r').unwrap_or(l))).collect();
        if lines.is_empty() {
            lines.push(String::new());
        }
        self.lines = lines;
        self.crow = 0;
        self.ccol = 0;
        self.sel_anchor = None;
        self.scroll = 0;
        self.hscroll = 0;
        self.undo.clear();
        self.redo.clear();
        self.last_edit = 0;
        self.modified = false;
        self.saved_hash = fnv(&self.text());
        self.vrows.clear();
    }
    /// The host saved the document: clear `modified` and remember this text
    /// as the clean state.
    pub fn mark_saved(&mut self) {
        self.modified = false;
        self.saved_hash = fnv(&self.text());
    }
    /// The text with `\n` line separators.
    pub fn text(&self) -> String {
        let mut s = String::new();
        for (i, l) in self.lines.iter().enumerate() {
            if i > 0 {
                s.push('\n');
            }
            s.push_str(l);
        }
        s
    }
    pub fn lines(&self) -> &[String] {
        &self.lines
    }
    pub fn line_count(&self) -> usize {
        self.lines.len()
    }
    /// Caret as (line, column), 0-based.
    pub fn caret(&self) -> (usize, usize) {
        (self.crow, self.ccol)
    }
    pub fn set_caret(&mut self, row: usize, col: usize) {
        self.crow = row.min(self.lines.len() - 1);
        self.ccol = col.min(char_len(&self.lines[self.crow]));
        self.sel_anchor = None;
        self.reveal = true;
    }
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }
    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
    pub fn has_selection(&self) -> bool {
        self.sel_norm().is_some()
    }
    pub fn set_focus(&mut self, f: bool) {
        self.focused = f;
        if !f {
            self.dragging = false;
        }
    }

    // ── Selection ───────────────────────────────────────────────────────────
    fn sel_update(&mut self, extend: bool) {
        self.last_edit = 0;
        if extend {
            if self.sel_anchor.is_none() {
                self.sel_anchor = Some((self.crow, self.ccol));
            }
        } else {
            self.sel_anchor = None;
        }
    }
    fn sel_norm(&self) -> Option<((usize, usize), (usize, usize))> {
        let a = self.sel_anchor?;
        let c = (self.crow, self.ccol);
        if a == c {
            return None;
        }
        Some(if a <= c { (a, c) } else { (c, a) })
    }
    pub fn select_all(&mut self) {
        let last = self.lines.len().saturating_sub(1);
        self.sel_anchor = Some((0, 0));
        self.crow = last;
        self.ccol = char_len(&self.lines[last]);
        self.reveal = true;
    }
    /// Select from `anchor` to `caret` (each (line, col), clamped); the
    /// caret ends at `caret`. Equal ends clear the selection.
    pub fn set_selection(&mut self, anchor: (usize, usize), caret: (usize, usize)) {
        let clamp = |s: &Self, (r, c): (usize, usize)| {
            let r = r.min(s.lines.len() - 1);
            (r, c.min(char_len(&s.lines[r])))
        };
        let a = clamp(self, anchor);
        let c = clamp(self, caret);
        self.crow = c.0;
        self.ccol = c.1;
        self.sel_anchor = if a == c { None } else { Some(a) };
        self.last_edit = 0;
        self.reveal = true;
    }
    /// The selection as (start, end) (line, col) positions, if any.
    pub fn selection(&self) -> Option<((usize, usize), (usize, usize))> {
        self.sel_norm()
    }
    pub fn selected_text(&self) -> String {
        let ((sr, sc), (er, ec)) = match self.sel_norm() {
            Some(r) => r,
            None => return String::new(),
        };
        if sr == er {
            return self.lines[sr].chars().skip(sc).take(ec - sc).collect();
        }
        let mut s: String = self.lines[sr].chars().skip(sc).collect();
        s.push('\n');
        for r in (sr + 1)..er {
            s.push_str(&self.lines[r]);
            s.push('\n');
        }
        s.extend(self.lines[er].chars().take(ec));
        s
    }
    fn delete_selection(&mut self) -> bool {
        let ((sr, sc), (er, ec)) = match self.sel_norm() {
            Some(r) => r,
            None => return false,
        };
        if sr == er {
            let bs = byte_of(&self.lines[sr], sc);
            let be = byte_of(&self.lines[sr], ec);
            self.lines[sr].replace_range(bs..be, "");
        } else {
            let bs = byte_of(&self.lines[sr], sc);
            let head: String = self.lines[sr][..bs].into();
            let be = byte_of(&self.lines[er], ec);
            let tail: String = self.lines[er][be..].into();
            self.lines.drain(sr..=er);
            self.lines.insert(sr, head + &tail);
        }
        self.crow = sr;
        self.ccol = sc;
        self.sel_anchor = None;
        self.reveal = true;
        true
    }

    // ── Editing ─────────────────────────────────────────────────────────────
    fn touched(&mut self) {
        self.modified = true;
        self.reveal = true;
    }
    /// Insert `text` at the caret (replacing any selection) as one undo step.
    pub fn insert_text(&mut self, text: &str) -> bool {
        if self.read_only {
            return false;
        }
        self.record(3);
        self.suppress_record = true;
        self.delete_selection();
        for (i, seg) in text.split('\n').enumerate() {
            if i > 0 {
                self.newline();
            }
            for c in seg.chars() {
                if c == '\r' || ((c as u32) < 0x20 && c != '\t') {
                    continue;
                }
                if c == '\t' {
                    for _ in 0..4 {
                        self.insert_char(' ');
                    }
                } else {
                    self.insert_char(c);
                }
            }
        }
        self.suppress_record = false;
        self.touched();
        true
    }
    fn insert_char(&mut self, c: char) {
        self.record(1);
        self.delete_selection();
        let off = byte_of(&self.lines[self.crow], self.ccol);
        self.lines[self.crow].insert(off, c);
        self.ccol += 1;
        self.touched();
    }
    fn newline(&mut self) {
        self.record(3);
        self.delete_selection();
        let off = byte_of(&self.lines[self.crow], self.ccol);
        let tail = self.lines[self.crow].split_off(off);
        self.lines.insert(self.crow + 1, tail);
        self.crow += 1;
        self.ccol = 0;
        self.touched();
    }
    fn backspace(&mut self) {
        self.record(2);
        if self.delete_selection() {
            self.touched();
            return;
        }
        if self.ccol > 0 {
            let off = byte_of(&self.lines[self.crow], self.ccol - 1);
            self.lines[self.crow].remove(off);
            self.ccol -= 1;
        } else if self.crow > 0 {
            let cur = self.lines.remove(self.crow);
            self.crow -= 1;
            self.ccol = char_len(&self.lines[self.crow]);
            self.lines[self.crow].push_str(&cur);
        } else {
            return;
        }
        self.touched();
    }
    fn delete(&mut self) {
        self.record(2);
        if self.delete_selection() {
            self.touched();
            return;
        }
        let len = char_len(&self.lines[self.crow]);
        if self.ccol < len {
            let off = byte_of(&self.lines[self.crow], self.ccol);
            self.lines[self.crow].remove(off);
        } else if self.crow + 1 < self.lines.len() {
            let next = self.lines.remove(self.crow + 1);
            self.lines[self.crow].push_str(&next);
        } else {
            return;
        }
        self.touched();
    }

    /// Delete the selection, or from the caret back to the previous word
    /// boundary (joining with the previous line at column 0). One undo step.
    fn delete_word_back(&mut self) -> bool {
        self.delete_word(false)
    }
    /// Delete the selection, or from the caret to the next word boundary
    /// (joining the next line at the end of a line). One undo step.
    fn delete_word_forward(&mut self) -> bool {
        self.delete_word(true)
    }
    fn delete_word(&mut self, forward: bool) -> bool {
        if self.read_only {
            return false;
        }
        if self.sel_norm().is_none() {
            let from = (self.crow, self.ccol);
            if forward { self.word_right() } else { self.word_left() }
            if (self.crow, self.ccol) == from {
                self.sel_anchor = None;
                return false;
            }
            let to = (self.crow, self.ccol);
            self.crow = from.0;
            self.ccol = from.1;
            self.record(3);
            self.crow = to.0;
            self.ccol = to.1;
            self.sel_anchor = Some(from);
        } else {
            self.record(3);
        }
        self.delete_selection();
        self.last_edit = 0;
        self.touched();
        true
    }

    // ── Clipboard ───────────────────────────────────────────────────────────
    /// Copy the selection (or the current line when nothing is selected).
    pub fn copy(&mut self) {
        let t = self.selected_text();
        let t = if t.is_empty() { self.lines[self.crow].clone() } else { t };
        if !t.is_empty() && clip_write_text(&t) {
            self.note = Some("clip.truncated");
        }
    }
    pub fn cut(&mut self) -> bool {
        if self.read_only || self.sel_norm().is_none() {
            return false;
        }
        let t = self.selected_text();
        if clip_write_text(&t) {
            self.note = Some("clip.truncated");
        }
        self.record(3);
        self.delete_selection();
        self.touched();
        true
    }
    /// Paste the whole clip (up to the kernel's `CLIP_MAX`) at the caret.
    pub fn paste(&mut self) -> bool {
        match clip_read_text() {
            Some(s) => self.insert_text(&s),
            None => false,
        }
    }

    // ── Undo / redo ─────────────────────────────────────────────────────────
    fn snap(&self) -> Snap {
        Snap { lines: self.lines.clone(), crow: self.crow, ccol: self.ccol }
    }
    fn restore(&mut self, s: Snap) {
        self.lines = s.lines;
        if self.lines.is_empty() {
            self.lines.push(String::new());
        }
        self.crow = s.crow.min(self.lines.len() - 1);
        self.ccol = s.ccol.min(char_len(&self.lines[self.crow]));
        self.sel_anchor = None;
        self.last_edit = 0;
        self.touched();
        self.modified = fnv(&self.text()) != self.saved_hash;
    }
    fn record(&mut self, kind: u8) {
        if self.suppress_record {
            return;
        }
        let coalesce = kind != 0 && kind == self.last_edit && (kind == 1 || kind == 2);
        self.last_edit = kind;
        if coalesce {
            return;
        }
        self.undo.push(self.snap());
        if self.undo.len() > UNDO_MAX {
            self.undo.remove(0);
        }
        self.redo.clear();
    }
    pub fn undo(&mut self) -> bool {
        if self.read_only {
            return false;
        }
        if let Some(s) = self.undo.pop() {
            let cur = self.snap();
            self.restore(s);
            self.redo.push(cur);
            return true;
        }
        false
    }
    pub fn redo(&mut self) -> bool {
        if self.read_only {
            return false;
        }
        if let Some(s) = self.redo.pop() {
            let cur = self.snap();
            self.restore(s);
            self.undo.push(cur);
            return true;
        }
        false
    }

    // ── Navigation ──────────────────────────────────────────────────────────
    /// Index into `vrows` of the caret's visual row (from the last layout).
    fn caret_vrow(&self) -> Option<usize> {
        if self.vrows.is_empty() {
            return None;
        }
        let i = self.vrows.partition_point(|v| (v.line, v.start) <= (self.crow, self.ccol));
        let mut k = i.saturating_sub(1);
        // A caret at a wrap point belongs to the row it starts (except at the
        // very end of the line).
        if let Some(v) = self.vrows.get(k) {
            if v.line != self.crow {
                k = self.vrows.iter().position(|v| v.line == self.crow)?;
            }
        }
        Some(k)
    }
    fn vertical(&mut self, delta: i32) {
        let rows_ok = !self.vrows.is_empty() && self.vrows.last().map_or(false, |v| v.line + 1 == self.lines.len());
        if rows_ok {
            if let Some(k) = self.caret_vrow() {
                let cur = self.vrows[k];
                let off = self.ccol.saturating_sub(cur.start);
                let t = (k as i32 + delta).clamp(0, self.vrows.len() as i32 - 1) as usize;
                if t == k {
                    if delta < 0 {
                        self.ccol = cur.start.min(self.ccol);
                        if k == 0 {
                            self.ccol = 0;
                        }
                    } else if k + 1 == self.vrows.len() {
                        self.ccol = char_len(&self.lines[self.crow]);
                    }
                    return;
                }
                let tv = self.vrows[t];
                if tv.line < self.lines.len() {
                    let llen = char_len(&self.lines[tv.line]);
                    let last_of_line = self.vrows.get(t + 1).map_or(true, |n| n.line != tv.line);
                    let max = if last_of_line { tv.end } else { tv.end.saturating_sub(1).max(tv.start) };
                    self.crow = tv.line;
                    self.ccol = (tv.start + off).min(max).min(llen);
                    return;
                }
            }
        }
        // Fallback: logical lines.
        let t = (self.crow as i32 + delta).clamp(0, self.lines.len() as i32 - 1) as usize;
        self.crow = t;
        self.ccol = self.ccol.min(char_len(&self.lines[t]));
    }
    fn left(&mut self) {
        if self.ccol > 0 {
            self.ccol -= 1;
        } else if self.crow > 0 {
            self.crow -= 1;
            self.ccol = char_len(&self.lines[self.crow]);
        }
    }
    fn right(&mut self) {
        if self.ccol < char_len(&self.lines[self.crow]) {
            self.ccol += 1;
        } else if self.crow + 1 < self.lines.len() {
            self.crow += 1;
            self.ccol = 0;
        }
    }
    fn word_left(&mut self) {
        let chars: Vec<char> = self.lines[self.crow].chars().collect();
        let mut i = self.ccol;
        if i == 0 {
            self.left();
            return;
        }
        while i > 0 && chars[i - 1].is_whitespace() {
            i -= 1;
        }
        while i > 0 && !chars[i - 1].is_whitespace() {
            i -= 1;
        }
        self.ccol = i;
    }
    fn word_right(&mut self) {
        let chars: Vec<char> = self.lines[self.crow].chars().collect();
        let n = chars.len();
        let mut i = self.ccol;
        if i >= n {
            self.right();
            return;
        }
        while i < n && !chars[i].is_whitespace() {
            i += 1;
        }
        while i < n && chars[i].is_whitespace() {
            i += 1;
        }
        self.ccol = i;
    }
    fn home(&mut self) {
        // Start of the visual row, then of the line.
        if let Some(k) = self.caret_vrow() {
            let v = self.vrows[k];
            if v.line == self.crow && self.ccol > v.start {
                self.ccol = v.start;
                return;
            }
        }
        self.ccol = 0;
    }
    fn end(&mut self) {
        if let Some(k) = self.caret_vrow() {
            let v = self.vrows[k];
            let last = self.vrows.get(k + 1).map_or(true, |n| n.line != v.line);
            if v.line == self.crow && !last && self.ccol < v.end.saturating_sub(1) {
                self.ccol = v.end.saturating_sub(1);
                return;
            }
        }
        self.ccol = char_len(&self.lines[self.crow]);
    }
    fn visible_rows(&self) -> usize {
        ((self.bounds.h as i32 - 8) / self.lh.max(1)).max(1) as usize
    }

    // ── Layout ──────────────────────────────────────────────────────────────
    fn relayout(&mut self, canvas: &mut Canvas) {
        let px = tpx(self.style.font_px);
        let lh = tpx(self.style.line_h) as i32;
        self.px = px;
        self.lh = lh;
        let b = self.bounds;
        self.gutter_w = if self.gutter {
            let digits = {
                let mut n = self.lines.len().max(1);
                let mut d = 0;
                while n > 0 {
                    d += 1;
                    n /= 10;
                }
                d.max(2)
            };
            digits * (px as i32 * 6 / 10) + 2 * GUTTER_PAD + 6
        } else {
            0
        };
        let rtl = crate::i18n::is_rtl();
        self.gutter_x = if rtl { b.x + b.w as i32 - self.gutter_w } else { b.x };
        self.area_x = if rtl { b.x } else { b.x + self.gutter_w };
        self.area_w = (b.w as i32 - self.gutter_w).max(0);
        self.text_x = self.area_x + TEXT_PAD;
        let width = (self.area_w - 2 * TEXT_PAD).max(20);
        self.text_w = width;
        if width != self.wrap_width {
            self.wrap_cache.clear();
            self.wrap_width = width;
        }
        self.vrows.clear();
        for (li, line) in self.lines.iter().enumerate() {
            let n = char_len(line);
            if !self.wrap || n == 0 {
                self.vrows.push(VRow { line: li, start: 0, end: n });
                continue;
            }
            let key = fnv(line) ^ (px as u64) << 48;
            if !self.wrap_cache.contains_key(&key) {
                let breaks = Self::wrap_breaks(canvas, line, px, width);
                if self.wrap_cache.len() > 4096 {
                    self.wrap_cache.clear();
                }
                self.wrap_cache.insert(key, breaks);
            }
            let breaks = &self.wrap_cache[&key];
            let mut s = 0;
            for &e in breaks.iter() {
                self.vrows.push(VRow { line: li, start: s, end: e });
                s = e;
            }
            self.vrows.push(VRow { line: li, start: s, end: n });
        }
    }
    /// Greedy word-wrap break columns for `line` at `width` px.
    fn wrap_breaks(canvas: &mut Canvas, line: &str, px: u32, width: i32) -> Vec<usize> {
        let carets = canvas.text_carets(line, px);
        let chars: Vec<char> = line.chars().collect();
        let n = chars.len();
        let mut out = Vec::new();
        let mut start = 0usize;
        let mut last_space: Option<usize> = None;
        let mut i = 0usize;
        while i < n {
            if chars[i] == ' ' {
                last_space = Some(i + 1);
            }
            let x0 = carets.x.get(start).copied().unwrap_or(0);
            let x1 = carets.x.get(i + 1).copied().unwrap_or(0);
            if x1 - x0 > width && i > start {
                let brk = match last_space {
                    Some(s) if s > start && s <= i => s,
                    _ => i,
                };
                out.push(brk);
                start = brk;
                last_space = None;
                i = brk;
                continue;
            }
            i += 1;
        }
        out
    }
    fn reveal_caret(&mut self) {
        let vis = self.visible_rows();
        if let Some(k) = self.caret_vrow() {
            if k < self.scroll {
                self.scroll = k;
            } else if k >= self.scroll + vis {
                self.scroll = k + 1 - vis;
            }
        }
    }
    fn clamp_scroll(&mut self) {
        let vis = self.visible_rows();
        let max = self.vrows.len().saturating_sub(vis.min(self.vrows.len()));
        let max = max.max(0);
        if self.scroll > max {
            self.scroll = max;
        }
    }

    /// Map a point to a (line, col) caret position using the last layout.
    fn pos_at(&self, mx: i32, my: i32) -> (usize, usize) {
        if self.vrows.is_empty() {
            return (self.crow, self.ccol);
        }
        let b = self.bounds;
        let rel = my - (b.y + 4);
        let k = if rel < 0 { self.scroll.saturating_sub(1) } else { self.scroll + (rel / self.lh.max(1)) as usize };
        let k = k.min(self.vrows.len() - 1);
        let v = self.vrows[k];
        if v.line >= self.lines.len() {
            return (self.lines.len() - 1, 0);
        }
        let col = match self.vis_carets.iter().find(|(i, _, _)| *i == k) {
            Some((_, origin, cx)) => {
                let x = mx - origin;
                // cx[j] = caret x before char (v.start + j), relative to the row start.
                let mut best = 0usize;
                let mut bd = i32::MAX;
                for (j, &c) in cx.iter().enumerate() {
                    let d = (c - x).abs();
                    if d < bd {
                        bd = d;
                        best = j;
                    }
                }
                v.start + best
            }
            None => {
                // Row not drawn yet: estimate with an average advance.
                let x = mx - self.text_x + self.hscroll;
                let adv = (self.px as i32 * 55 / 100).max(1);
                v.start + (x.max(0) / adv) as usize
            }
        };
        let last_of_line = self.vrows.get(k + 1).map_or(true, |n| n.line != v.line);
        let max = if last_of_line { v.end } else { v.end.saturating_sub(1).max(v.start) };
        (v.line, col.min(max))
    }

    /// Base direction of the caret's paragraph.
    fn caret_line_rtl(&self) -> bool {
        super::para_is_rtl(&self.lines[self.crow])
    }
    /// Screen x of a row's text origin: right-aligned for an RTL paragraph,
    /// shifted by the horizontal scroll when unwrapped.
    fn row_origin(&self, rtl: bool, row_w: i32) -> i32 {
        let base = if rtl { self.text_x + self.text_w - row_w } else { self.text_x };
        base - self.hscroll
    }

    // ── Pointer ─────────────────────────────────────────────────────────────
    /// The (line, col) range of the word (or whitespace run / punctuation
    /// char) around column `col` of line `row`.
    fn word_at(&self, row: usize, col: usize) -> (usize, usize) {
        let ch: Vec<char> = self.lines[row].chars().collect();
        let n = ch.len();
        if n == 0 {
            return (0, 0);
        }
        // Clicking just after the last char of a word selects that word.
        let i = col.min(n - 1);
        let class = |c: char| if is_word(c) { 0 } else if c.is_whitespace() { 1 } else { 2 };
        let i = if col >= n || (col > 0 && class(ch[i]) == 1 && class(ch[col - 1]) != 1) { col.min(n) - 1 } else { i };
        let k = class(ch[i]);
        if k == 2 {
            return (i, i + 1);
        }
        let (mut s, mut e) = (i, i + 1);
        while s > 0 && class(ch[s - 1]) == k {
            s -= 1;
        }
        while e < n && class(ch[e]) == k {
            e += 1;
        }
        (s, e)
    }

    /// A button press at (`x`, `y`) with an explicit Shift state (hosts
    /// that know the modifiers). Focuses the area when inside and returns
    /// whether it was. Presses within the double-click time / slop count up:
    /// 1 click places the caret (Shift extends the selection) and arms a
    /// drag, 2 select the word, 3 select the whole line (paragraph).
    pub fn press_at(&mut self, x: i32, y: i32, shift: bool) -> bool {
        let inside = self.bounds.contains(x, y);
        self.focused = inside;
        if !inside {
            self.dragging = false;
            return false;
        }
        let now = crate::sys::vdso_uptime_ms();
        let (t, lx, ly) = self.last_click;
        let near = (x - lx).abs() <= MULTI_CLICK_SLOP && (y - ly).abs() <= MULTI_CLICK_SLOP;
        self.clicks = if now >= 0 && now - t <= MULTI_CLICK_MS && near && !shift { (self.clicks % 3) + 1 } else { 1 };
        self.last_click = (now, x, y);
        self.press_n(x, y, shift, self.clicks);
        true
    }
    /// [`press_at`](Self::press_at) with an explicit click count (1, 2, 3);
    /// does not change focus.
    pub fn press_n(&mut self, x: i32, y: i32, shift: bool, clicks: u8) {
        let (r, c) = self.pos_at(x, y);
        self.last_edit = 0;
        match clicks {
            2 => {
                let (s, e) = self.word_at(r, c);
                self.sel_anchor = Some((r, s));
                self.crow = r;
                self.ccol = e;
                self.dragging = false;
            }
            3 => {
                self.sel_anchor = Some((r, 0));
                self.crow = r;
                self.ccol = char_len(&self.lines[r]);
                self.dragging = false;
            }
            _ => {
                if shift {
                    if self.sel_anchor.is_none() {
                        self.sel_anchor = Some((self.crow, self.ccol));
                    }
                } else {
                    self.sel_anchor = Some((r, c));
                }
                self.crow = r;
                self.ccol = c;
                self.dragging = true;
            }
        }
        self.reveal = true;
    }
    /// A mouse drag-selection is in progress.
    pub fn is_dragging(&self) -> bool {
        self.dragging
    }

    // ── Keyboard: KeyEvent ──────────────────────────────────────────────────
    /// Handle a key event (keycode + modifiers + decoded char). Key-ups and
    /// events while unfocused are ignored. Returns true when consumed
    /// (caret / selection / text may have changed). Arrows (Shift extends,
    /// Ctrl/Alt jump words; Left/Right are visual in an RTL paragraph),
    /// Home/End (Ctrl = document start/end), PgUp/PgDn, Backspace/Delete
    /// (Ctrl/Alt = word, Shift+Delete = cut), Enter, Tab (4 spaces; with a
    /// modifier it is left to the host), Ctrl+A/C/X/V/Z/Y, Shift+Ctrl+Z
    /// (redo) and typed text — the same behaviour as the byte path.
    pub fn key_event(&mut self, ev: &crate::sys::KeyEvent) -> bool {
        use crate::sys::{
            KEY_A, KEY_BACKSPACE, KEY_DELETE, KEY_DOWN, KEY_END, KEY_ENTER, KEY_ESC, KEY_HOME, KEY_LEFT, KEY_PGDN, KEY_PGUP, KEY_RIGHT,
            KEY_TAB, KEY_UP, KMOD_ALT, KMOD_ALTGR, KMOD_CTRL, KMOD_SHIFT, KMOD_SUPER,
        };
        if !self.focused || !ev.down() {
            return false;
        }
        // A key event ends any half-parsed byte sequence.
        self.esc = 0;
        self.u8need = 0;
        self.u8len = 0;
        let shift = ev.mods & KMOD_SHIFT != 0;
        let ctrl = ev.mods & KMOD_CTRL != 0;
        let alt = ev.mods & KMOD_ALT != 0;
        let sup = ev.mods & KMOD_SUPER != 0;
        let altgr = ev.mods & KMOD_ALTGR != 0;
        let word = ctrl || alt;
        let ro = self.read_only;
        // xterm modifier bits (Shift 1, Alt 2, Ctrl 4) for `handle_csi`.
        let modbits = (shift as u32) | (alt as u32) << 1 | (ctrl as u32) << 2;
        match ev.code {
            KEY_LEFT | KEY_RIGHT | KEY_UP | KEY_DOWN | KEY_HOME | KEY_END if !sup => {
                let fin = match ev.code {
                    KEY_LEFT => b'D',
                    KEY_RIGHT => b'C',
                    KEY_UP => b'A',
                    KEY_DOWN => b'B',
                    KEY_HOME => b'H',
                    _ => b'F',
                };
                return self.handle_csi(fin, 1, modbits);
            }
            KEY_PGUP | KEY_PGDN if !sup => {
                return self.handle_csi(b'~', if ev.code == KEY_PGUP { 5 } else { 6 }, modbits);
            }
            KEY_BACKSPACE if !sup => {
                if ro {
                    return false;
                }
                if word {
                    self.delete_word_back();
                } else {
                    self.backspace();
                }
                return true;
            }
            KEY_DELETE if !sup => {
                if ro {
                    return false;
                }
                if shift && !word {
                    self.cut();
                } else if word {
                    self.delete_word_forward();
                } else {
                    self.delete();
                }
                return true;
            }
            KEY_ENTER => {
                if ro || ctrl || alt || sup {
                    return false;
                }
                self.newline();
                return true;
            }
            KEY_TAB => {
                if ro || shift || ctrl || alt || sup {
                    return false;
                }
                self.record(1);
                for _ in 0..4 {
                    self.insert_char(' ');
                }
                return true;
            }
            KEY_ESC => return false,
            _ => {}
        }
        if ctrl && !alt && !altgr && !sup && ev.code >= KEY_A && ev.code < KEY_A + 26 {
            return match ev.code - KEY_A {
                0 => {
                    self.select_all();
                    true
                }
                2 => {
                    self.copy();
                    true
                }
                23 => !ro && self.cut(),
                21 => !ro && self.paste(),
                25 if shift => self.redo(),
                25 => self.undo(),
                24 => self.redo(),
                _ => false,
            };
        }
        if (ctrl || alt || sup) && !altgr {
            return false;
        }
        if ro {
            return false;
        }
        if let Some(c) = char::from_u32(ev.ch) {
            if ev.ch != 0 && !c.is_control() {
                self.insert_char(c);
                return true;
            }
        }
        if ev.ch == 0 {
            if let Ok(t) = core::str::from_utf8(ev.text()) {
                if !t.is_empty() && !t.chars().any(|c| c.is_control()) {
                    return self.insert_text(t);
                }
            }
        }
        false
    }

    fn handle_csi(&mut self, fin: u8, first: u32, modbits: u32) -> bool {
        let shift = modbits & 1 != 0;
        let alt = modbits & 2 != 0;
        let ctrl = modbits & 4 != 0;
        let word = ctrl || alt;
        // In an RTL paragraph Left/Right follow the visual direction.
        let fin = match (fin, self.caret_line_rtl()) {
            (b'C', true) => b'D',
            (b'D', true) => b'C',
            (f, _) => f,
        };
        match fin {
            b'A' => {
                self.sel_update(shift);
                self.vertical(-1);
            }
            b'B' => {
                self.sel_update(shift);
                self.vertical(1);
            }
            b'C' => {
                self.sel_update(shift);
                if word { self.word_right() } else { self.right() }
            }
            b'D' => {
                self.sel_update(shift);
                if word { self.word_left() } else { self.left() }
            }
            b'H' => {
                self.sel_update(shift);
                if ctrl { self.crow = 0; self.ccol = 0; } else { self.home() }
            }
            b'F' => {
                self.sel_update(shift);
                if ctrl {
                    self.crow = self.lines.len() - 1;
                    self.ccol = char_len(&self.lines[self.crow]);
                } else {
                    self.end()
                }
            }
            b'~' => match first {
                3 => {
                    if word {
                        self.delete_word_forward();
                    } else if !self.read_only {
                        self.delete();
                    }
                }
                1 | 7 => {
                    self.sel_update(shift);
                    self.home();
                }
                4 | 8 => {
                    self.sel_update(shift);
                    self.end();
                }
                5 => {
                    self.sel_update(shift);
                    let n = self.visible_rows() as i32;
                    self.vertical(-n);
                    self.scroll = self.scroll.saturating_sub(n as usize);
                }
                6 => {
                    self.sel_update(shift);
                    let n = self.visible_rows() as i32;
                    self.vertical(n);
                    self.scroll += n as usize;
                }
                _ => return false,
            },
            _ => return false,
        }
        self.reveal = true;
        true
    }
}

impl Widget for TextArea {
    fn bounds(&self) -> Rect {
        self.bounds
    }
    fn set_bounds(&mut self, r: Rect) {
        if r.w != self.bounds.w {
            self.wrap_cache.clear();
        }
        self.bounds = r;
        self.reveal = true;
    }
    fn min_size(&self) -> (u32, u32) {
        (80, (tpx(self.style.line_h) + 8) as u32)
    }
    fn draw(&mut self, ctx: &mut DrawCtx) {
        self.relayout(ctx.canvas);
        if self.reveal {
            self.reveal_caret();
            self.reveal = false;
        }
        self.clamp_scroll();
        let b = self.bounds;
        let st = self.style;
        let (px, lh) = (self.px, self.lh);
        ctx.canvas.fill_rect(b.x, b.y, b.w, b.h, st.bg);
        if self.gutter {
            ctx.canvas.fill_rect(self.gutter_x, b.y, self.gutter_w.max(0) as u32, b.h, st.gutter_bg);
        }
        let vis = self.visible_rows();
        let area_w = self.area_w.max(0) as u32;
        // Horizontal scroll (unwrapped): keep the caret column in view. The
        // scroll is >= 0 on an LTR caret line and <= 0 on an RTL one (whose
        // overflow hangs off the left edge).
        let caret_vrow = self.caret_vrow();
        if !self.wrap {
            let line_rtl = self.caret_line_rtl();
            let c = ctx.canvas.text_carets(&self.lines[self.crow], px);
            let cx = c.x.get(self.ccol).copied().unwrap_or(0);
            let rel = cx + if line_rtl { self.text_w - c.width } else { 0 };
            let avail = self.text_w - 4;
            if rel - self.hscroll > avail {
                self.hscroll = rel - avail;
            }
            if rel < self.hscroll {
                self.hscroll = rel - avail / 3;
            }
            self.hscroll = if line_rtl { self.hscroll.min(0) } else { self.hscroll.max(0) };
        } else {
            self.hscroll = 0;
        }
        let clip = ctx.canvas.push_clip(self.area_x, b.y, area_w, b.h);
        let sel = self.sel_norm();
        self.vis_carets.clear();
        let empty = self.lines.len() == 1 && self.lines[0].is_empty();
        let mut line_dir: Option<(usize, bool)> = None;
        for vi in 0..vis {
            let k = self.scroll + vi;
            let Some(v) = self.vrows.get(k).copied() else { break };
            let y = b.y + 4 + vi as i32 * lh;
            if Some(k) == caret_vrow && sel.is_none() && self.focused {
                ctx.canvas.fill_rect(self.area_x, y, area_w, lh as u32, st.cur_line);
            }
            let line = &self.lines[v.line];
            // Paragraph direction (once per logical line).
            let rtl = match line_dir {
                Some((l, r)) if l == v.line => r,
                _ => {
                    let r = super::para_is_rtl(line);
                    line_dir = Some((v.line, r));
                    r
                }
            };
            let seg_b0 = byte_of(line, v.start);
            let seg_b1 = byte_of(line, v.end);
            let seg = &line[seg_b0..seg_b1];
            let carets = ctx.canvas.text_carets(seg, px);
            let origin = self.row_origin(rtl, carets.width);
            if let Some(((sr, sc), (er, ec))) = sel {
                if v.line >= sr && v.line <= er {
                    let cs = if v.line == sr { sc.max(v.start) } else { v.start };
                    let ce = if v.line == er { ec.min(v.end) } else { v.end };
                    if cs <= ce && !(v.line == sr && sc > v.end) && !(v.line == er && ec < v.start) {
                        // Selected chars' extents (a logical range can be
                        // visually split in bidi text), merged into spans,
                        // plus a stub at the row's visual end for the newline.
                        let mut spans: Vec<(i32, i32)> =
                            carets.boxes.get(cs - v.start..ce - v.start).map(|s| s.to_vec()).unwrap_or_default();
                        let last_of_line = self.vrows.get(k + 1).map_or(true, |n| n.line != v.line);
                        if v.line != er && last_of_line {
                            spans.push(if rtl { (-6, 0) } else { (carets.width, carets.width + 6) });
                        }
                        spans.sort();
                        let mut merged: Vec<(i32, i32)> = Vec::new();
                        for (l, r) in spans {
                            match merged.last_mut() {
                                Some(m) if l <= m.1 + 1 => m.1 = m.1.max(r),
                                _ => merged.push((l, r)),
                            }
                        }
                        for (l, r) in merged {
                            let w = (r - l).max(2);
                            ctx.canvas.fill_rect(origin + l, y, w as u32, lh as u32, st.sel_bg);
                        }
                    }
                }
            }
            ctx.canvas.draw_text_px(origin, y + (lh - px as i32) / 2, seg, st.fg, px);
            if self.focused && Some(k) == caret_vrow {
                let cx = carets.x.get(self.ccol.saturating_sub(v.start)).copied().unwrap_or(0);
                ctx.canvas.fill_rect(origin + cx, y + 2, 2, (lh - 4).max(2) as u32, st.caret);
            }
            self.vis_carets.push((k, origin, carets.x));
        }
        if empty && !self.focused && !self.placeholder.is_empty() {
            let pw = ctx.canvas.measure_text_px(&self.placeholder, px);
            let x = crate::i18n::align_start(self.text_x, self.text_w, pw, 0);
            ctx.canvas.draw_text_px(x, b.y + 4 + (lh - px as i32) / 2, &self.placeholder, st.placeholder, px);
        }
        ctx.canvas.restore_clip(clip);
        // Line numbers on each line's first visual row.
        if self.gutter {
            let npx = (px * 85 / 100).max(8);
            for vi in 0..vis {
                let k = self.scroll + vi;
                let Some(v) = self.vrows.get(k).copied() else { break };
                if v.start != 0 {
                    continue;
                }
                let y = b.y + 4 + vi as i32 * lh;
                let s = alloc::format!("{}", v.line + 1);
                let w = ctx.canvas.measure_text_px(&s, npx);
                let col = if v.line == self.crow { st.gutter_fg_cur } else { st.gutter_fg };
                // Right-aligned toward the text (left-aligned in RTL).
                let nx = if crate::i18n::is_rtl() { self.gutter_x + GUTTER_PAD } else { self.gutter_x + self.gutter_w - GUTTER_PAD - w };
                ctx.canvas.draw_text_px(nx, y + (lh - npx as i32) / 2, &s, col, npx);
            }
        }
    }
    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        let inside = self.bounds.contains(ev.mx, ev.my);
        if ev.wheel != 0 && inside {
            let ns = self.scroll as i32 - ev.wheel * 3;
            self.scroll = ns.max(0) as usize;
            self.clamp_scroll();
            return WidgetEvent::Changed;
        }
        if ev.pressed {
            let was = self.focused;
            if self.press_at(ev.mx, ev.my, false) {
                return WidgetEvent::Changed;
            }
            return if was { WidgetEvent::Changed } else { WidgetEvent::None };
        }
        if self.dragging && ev.left_down {
            let (r, c) = self.pos_at(ev.mx, ev.my);
            // Auto-scroll while dragging past the edges.
            if ev.my < self.bounds.y && self.scroll > 0 {
                self.scroll -= 1;
            } else if ev.my >= self.bounds.y + self.bounds.h as i32 {
                self.scroll += 1;
                self.clamp_scroll();
            }
            if (r, c) != (self.crow, self.ccol) {
                self.crow = r;
                self.ccol = c;
                return WidgetEvent::Changed;
            }
            return WidgetEvent::None;
        }
        if ev.released && self.dragging {
            self.dragging = false;
            if self.sel_anchor == Some((self.crow, self.ccol)) {
                self.sel_anchor = None;
            }
            return WidgetEvent::Changed;
        }
        WidgetEvent::None
    }
    fn on_key(&mut self, b: u8) -> bool {
        if !self.focused {
            return false;
        }
        // UTF-8 assembly (bytes may arrive one per message).
        if self.esc == 0 && (b >= 0x80 || self.u8need != 0) {
            if b & 0xC0 == 0x80 && self.u8need != 0 {
                self.u8buf[self.u8len as usize] = b;
                self.u8len += 1;
                if self.u8len < self.u8need {
                    return false;
                }
                let n = self.u8need as usize;
                self.u8need = 0;
                self.u8len = 0;
                if self.read_only {
                    return false;
                }
                if let Some(c) = core::str::from_utf8(&self.u8buf[..n]).ok().and_then(|s| s.chars().next()) {
                    self.insert_char(c);
                    return true;
                }
                return false;
            }
            self.u8need = 0;
            self.u8len = 0;
            let need = match b {
                0xC2..=0xDF => 2,
                0xE0..=0xEF => 3,
                0xF0..=0xF4 => 4,
                _ => 0,
            };
            if need > 0 {
                self.u8buf[0] = b;
                self.u8len = 1;
                self.u8need = need;
                return false;
            }
            if b >= 0x80 {
                return false;
            }
        }
        match self.esc {
            1 => {
                if b == b'[' {
                    self.esc = 2;
                    self.csi_num = 0;
                    self.csi_p1 = 0;
                    self.csi_semi = false;
                    return false;
                }
                self.esc = 0;
                // ESC + Backspace = Alt+Backspace: delete the word back.
                if b == 0x7f || b == 0x08 {
                    return !self.read_only && self.delete_word_back();
                }
                // A lone ESC: drop it and handle this byte normally.
            }
            2 => {
                if b.is_ascii_digit() {
                    self.csi_num = self.csi_num * 10 + (b - b'0') as u32;
                    return false;
                }
                if b == b';' {
                    self.csi_p1 = self.csi_num;
                    self.csi_num = 0;
                    self.csi_semi = true;
                    return false;
                }
                let first = if self.csi_semi { self.csi_p1 } else { self.csi_num };
                let modbits = if self.csi_semi { self.csi_num.saturating_sub(1) } else { 0 };
                self.esc = 0;
                return self.handle_csi(b, first, modbits);
            }
            _ => {}
        }
        let ro = self.read_only;
        match b {
            0x1b => {
                self.esc = 1;
                false
            }
            0x01 => {
                self.select_all();
                true
            }
            0x03 => {
                self.copy();
                true
            }
            0x16 => !ro && self.paste(),
            0x18 => !ro && self.cut(),
            0x1a => self.undo(),
            0x19 => self.redo(),
            b'\n' | b'\r' if !ro => {
                self.newline();
                true
            }
            0x17 if !ro => self.delete_word_back(),
            8 | 127 if !ro => {
                self.backspace();
                true
            }
            b'\t' if !ro => {
                self.record(1);
                for _ in 0..4 {
                    self.insert_char(' ');
                }
                true
            }
            0x20..=0x7e if !ro => {
                self.insert_char(b as char);
                true
            }
            _ => false,
        }
    }
    fn has_focus(&self) -> bool {
        self.focused
    }
    fn focusable(&self) -> bool {
        true
    }
    fn set_focus_state(&mut self, f: bool) {
        self.set_focus(f);
        self.esc = 0;
        self.u8need = 0;
        self.u8len = 0;
    }
    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        let in_gutter = mx >= self.gutter_x && mx < self.gutter_x + self.gutter_w;
        if self.bounds.contains(mx, my) && !in_gutter {
            CursorKind::Text
        } else {
            CursorKind::Default
        }
    }
}
