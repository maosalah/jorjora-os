//! `LineEdit` — a reusable text-editing model + painter for code that can't
//! host a toolkit [`TextInput`](super::TextInput) / [`TextArea`](super::TextArea)
//! widget directly: the compositor shell (desktop icon rename, desktop widgets)
//! and apps that draw their own field chrome (Disk Utility sheets, Paint's
//! text boxes, Task Manager's filter, the Terminal tab rename…).
//!
//! * **Model** (pure, no canvas): `text`, `caret` (char index), `anchor`
//!   (the fixed end of a selection) and `scroll` (px), plus every editing
//!   operation — caret movement by char / word / line / document, selection
//!   (Shift+movement, select word, select all), insertion replacing the
//!   selection, Backspace / Delete / word deletes, undo / redo and the system
//!   clipboard (Ctrl+C / X / V).
//! * **Input**: [`LineEdit::key_event`] takes a `KeyEvent` (keycode + mods +
//!   decoded char — the shell and KEYEV apps); [`LineEdit::key_byte`] takes
//!   the legacy byte stream (ANSI CSI sequences with xterm modifiers, control
//!   bytes, UTF-8 one byte at a time). The pointer: [`LineEdit::press`]
//!   (1 click = place the caret / Shift extends, 2 = select the word,
//!   3 = select the line), [`LineEdit::drag`], [`LineEdit::release`].
//! * **Painting**: [`LineEdit::draw`] lays the text out in a rect (single
//!   line, or word-wrapped when `multiline`), clipped to it and scrolled so
//!   the caret stays visible, with the selection band and the caret. The
//!   geometry is cached so the pointer can be hit-tested between draws.
//!   Caret positions are bidi-aware (`Canvas::text_carets`): Arabic / mixed
//!   text gets correct carets, right-aligned paragraphs and visual arrows.
//!
//! All coordinates are whatever space the caller draws in (logical or
//! physical) — `draw` and the pointer calls just have to agree.

use alloc::string::String;
use alloc::vec::Vec;

use crate::canvas::Canvas;
use crate::sys::{
    KeyEvent, KEY_A, KEY_BACKSPACE, KEY_DELETE, KEY_DOWN, KEY_END, KEY_ENTER, KEY_ESC, KEY_HOME, KEY_LEFT, KEY_PGDN, KEY_PGUP, KEY_RIGHT,
    KEY_UP, KMOD_ALT, KMOD_ALTGR, KMOD_CTRL, KMOD_SHIFT, KMOD_SUPER,
};
use crate::text_layout::TextCarets;

use super::Rect;

/// What an input did to the field.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EditResult {
    /// Not an editing key: the caller may use it (Tab, Up/Down in one line…).
    Ignored,
    /// Consumed; the caret / selection may have moved (repaint).
    Handled,
    /// The text changed.
    Changed,
    /// Enter (Ctrl+Enter in a multi-line field).
    Submit,
    /// Esc.
    Cancel,
}

impl EditResult {
    /// The key was consumed (anything but `Ignored`).
    pub fn handled(self) -> bool {
        self != EditResult::Ignored
    }
    pub fn changed(self) -> bool {
        self == EditResult::Changed
    }
}

/// Horizontal placement of a single line that fits its rect.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Align {
    /// The paragraph's leading edge (left, or right for RTL text).
    Start,
    Center,
    /// Always the left edge, whatever the text direction (text drawn by
    /// someone else that starts every line at the left).
    Left,
}

/// Colours for [`LineEdit::draw`].
#[derive(Clone, Copy, Debug)]
pub struct EditColors {
    pub text: u32,
    pub placeholder: u32,
    /// Selection band, ARGB (blended).
    pub selection: u32,
    pub caret: u32,
}

impl EditColors {
    /// Text / placeholder colours with an accent caret and a translucent
    /// accent selection band.
    pub fn new(text: u32, placeholder: u32, accent: u32) -> EditColors {
        EditColors { text, placeholder, selection: 0x55_00_00_00 | (accent & 0xFF_FFFF), caret: accent }
    }
    /// From a toolkit theme (fg / muted / accent).
    pub fn from_theme(t: &super::Theme) -> EditColors {
        EditColors::new(t.fg, t.muted, t.accent)
    }
}

/// One laid-out (visual) line: chars `[start, end)` of the text.
#[derive(Clone, Debug, Default)]
struct VLine {
    start: usize,
    end: usize,
    /// Ends at a hard break ('\n') or the end of the text (not a soft wrap).
    hard: bool,
    /// Screen x of the line's text origin and y of its top.
    x: i32,
    y: i32,
    carets: TextCarets,
}

/// Geometry of the last layout (for hit-testing without a canvas).
#[derive(Clone, Debug, Default)]
struct Geo {
    rect: Rect0,
    px: u32,
    lh: i32,
    /// Total content height (multi-line).
    content_h: i32,
    lines: Vec<VLine>,
    /// Text revision the layout was made for.
    rev: u64,
    valid: bool,
}

/// `Rect` without the toolkit's `Copy`-less baggage (Default for `Geo`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Rect0 {
    x: i32,
    y: i32,
    w: i32,
    h: i32,
}

/// Double-click window (ms) and slop (px).
const MULTI_CLICK_MS: i64 = 450;
const MULTI_CLICK_SLOP: i32 = 4;
const UNDO_MAX: usize = 100;

pub struct LineEdit {
    pub text: String,
    /// Caret, as a char index `0..=chars`.
    pub caret: usize,
    /// The fixed end of a selection (`[anchor, caret]`); `None` = no selection.
    pub anchor: Option<usize>,
    /// Scroll offset in px: horizontal for one line, vertical when multi-line.
    pub scroll: i32,
    /// Shown (in the placeholder colour) while the text is empty.
    pub placeholder: String,
    /// Longest text accepted, in bytes (0 = unlimited).
    pub max_bytes: usize,
    /// Word-wrapped multi-line text: Enter inserts a newline (Ctrl+Enter
    /// submits), Up/Down/PgUp/PgDn move between lines.
    pub multiline: bool,
    /// Multi-line: soft-wrap at the rect width (else lines only break at
    /// '\n' and may run past the rect).
    pub wrap: bool,
    /// Line height in px (0 = derived from the glyph height).
    pub line_px: i32,
    pub align: Align,
    /// Draw `•` for every char (password); copy / cut are refused.
    pub mask: bool,
    /// Always left-to-right (hex colours, paths): arrows never swap.
    pub force_ltr: bool,
    /// Accept / transform a typed or pasted char (`None` rejects it).
    pub filter: Option<fn(char) -> Option<char>>,
    // Pointer.
    dragging: bool,
    last_click: (i64, i32, i32),
    clicks: u8,
    /// Remembered x for consecutive Up/Down.
    goal_x: Option<i32>,
    /// Keep the caret in view on the next layout (off after a wheel scroll).
    follow: bool,
    // Undo / redo: (text, caret), coalesced by edit kind.
    undo: Vec<(String, usize)>,
    redo: Vec<(String, usize)>,
    last_kind: u8,
    rev: u64,
    // Legacy byte stream decoding.
    csi: u8,
    csi_num: u32,
    csi_p1: u32,
    csi_semi: bool,
    utf8_buf: [u8; 4],
    utf8_len: u8,
    utf8_need: u8,
    geo: Geo,
}

impl Default for LineEdit {
    fn default() -> Self {
        LineEdit::new()
    }
}

// Undo-group kinds.
const K_NONE: u8 = 0;
const K_TYPE: u8 = 1;
const K_DELETE: u8 = 2;
const K_OTHER: u8 = 3;

impl LineEdit {
    pub fn new() -> LineEdit {
        LineEdit {
            text: String::new(),
            caret: 0,
            anchor: None,
            scroll: 0,
            placeholder: String::new(),
            max_bytes: 0,
            multiline: false,
            wrap: true,
            line_px: 0,
            align: Align::Start,
            mask: false,
            force_ltr: false,
            filter: None,
            dragging: false,
            last_click: (i64::MIN / 2, 0, 0),
            clicks: 0,
            goal_x: None,
            follow: true,
            undo: Vec::new(),
            redo: Vec::new(),
            last_kind: K_NONE,
            rev: 1,
            csi: 0,
            csi_num: 0,
            csi_p1: 0,
            csi_semi: false,
            utf8_buf: [0; 4],
            utf8_len: 0,
            utf8_need: 0,
            geo: Geo::default(),
        }
    }

    /// A field holding `text`, caret at the end.
    pub fn with_text(text: &str) -> LineEdit {
        let mut e = LineEdit::new();
        e.set_text(text);
        e
    }

    /// A multi-line (word-wrapped) editor holding `text`.
    pub fn multiline(text: &str) -> LineEdit {
        let mut e = LineEdit::with_text(text);
        e.multiline = true;
        e
    }

    pub fn placeholder(mut self, p: &str) -> LineEdit {
        self.placeholder = String::from(p);
        self
    }
    pub fn max_bytes(mut self, n: usize) -> LineEdit {
        self.max_bytes = n;
        self
    }
    pub fn filter(mut self, f: fn(char) -> Option<char>) -> LineEdit {
        self.filter = Some(f);
        self
    }
    pub fn align(mut self, a: Align) -> LineEdit {
        self.align = a;
        self
    }

    // ── Accessors ─────────────────────────────────────────────────────────────
    pub fn value(&self) -> &str {
        &self.text
    }
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }
    pub fn char_count(&self) -> usize {
        self.text.chars().count()
    }
    /// Replace the text: caret to the end, selection and undo cleared.
    pub fn set_text(&mut self, s: &str) {
        self.text = String::from(s);
        self.caret = self.char_count();
        self.anchor = None;
        self.undo.clear();
        self.redo.clear();
        self.last_kind = K_NONE;
        self.scroll = 0;
        self.follow = true;
        self.touch();
    }
    pub fn clear(&mut self) {
        self.set_text("");
    }
    /// The selection as an ordered char range, if non-empty.
    pub fn selection(&self) -> Option<(usize, usize)> {
        match self.anchor {
            Some(a) if a != self.caret => Some((a.min(self.caret), a.max(self.caret))),
            _ => None,
        }
    }
    pub fn has_selection(&self) -> bool {
        self.selection().is_some()
    }
    pub fn selected_text(&self) -> String {
        match self.selection() {
            Some((s, e)) => self.substr(s, e),
            None => String::new(),
        }
    }
    /// Select everything (caret at the end).
    pub fn select_all(&mut self) {
        let n = self.char_count();
        self.anchor = Some(0);
        self.caret = n;
        self.goal_x = None;
        self.follow = true;
    }
    /// Select chars `[s, e)` (caret at `e`).
    pub fn select_range(&mut self, s: usize, e: usize) {
        let n = self.char_count();
        self.anchor = Some(s.min(n));
        self.caret = e.min(n);
        self.follow = true;
    }
    /// Caret to char index `i`, extending the selection when `extend`.
    pub fn set_caret(&mut self, i: usize, extend: bool) {
        self.move_to(i, extend);
    }
    /// Reset transient input state (a half-received escape sequence / UTF-8
    /// char, a drag) — call when the field gains or loses focus.
    pub fn reset_input(&mut self) {
        self.csi = 0;
        self.utf8_need = 0;
        self.utf8_len = 0;
        self.dragging = false;
    }
    /// A legacy-byte escape sequence or multi-byte UTF-8 char is half
    /// received (the last [`key_byte`](Self::key_byte) completed nothing).
    pub fn pending_input(&self) -> bool {
        self.csi != 0 || self.utf8_need != 0
    }
    /// Forget the cached layout (the font changed): the next `layout` /
    /// `draw` measures again.
    pub fn invalidate(&mut self) {
        self.geo.valid = false;
    }
    /// A pointer drag-selection is in progress.
    pub fn is_dragging(&self) -> bool {
        self.dragging
    }
    /// The rect of the last layout contains (`x`, `y`).
    pub fn contains(&self, x: i32, y: i32) -> bool {
        let r = self.geo.rect;
        self.geo.valid && x >= r.x && y >= r.y && x < r.x + r.w && y < r.y + r.h
    }

    // ── Internals ────────────────────────────────────────────────────────────
    fn touch(&mut self) {
        self.rev = self.rev.wrapping_add(1);
        self.follow = true;
    }
    fn byte_of(&self, ci: usize) -> usize {
        self.text.char_indices().nth(ci).map(|(b, _)| b).unwrap_or(self.text.len())
    }
    fn substr(&self, s: usize, e: usize) -> String {
        self.text.chars().skip(s).take(e.saturating_sub(s)).collect()
    }
    fn chars(&self) -> Vec<char> {
        self.text.chars().collect()
    }
    fn move_to(&mut self, i: usize, extend: bool) {
        let i = i.min(self.char_count());
        if extend {
            if self.anchor.is_none() {
                self.anchor = Some(self.caret);
            }
        } else {
            self.anchor = None;
        }
        self.caret = i;
        self.last_kind = K_NONE;
        self.follow = true;
    }
    fn record(&mut self, kind: u8) {
        let coalesce = kind == self.last_kind && (kind == K_TYPE || kind == K_DELETE);
        self.last_kind = kind;
        if coalesce {
            return;
        }
        self.undo.push((self.text.clone(), self.caret));
        if self.undo.len() > UNDO_MAX {
            self.undo.remove(0);
        }
        self.redo.clear();
    }
    fn delete_range(&mut self, s: usize, e: usize) {
        if e > s {
            let (bs, be) = (self.byte_of(s), self.byte_of(e));
            self.text.replace_range(bs..be, "");
            self.touch();
        }
        self.caret = s;
        self.anchor = None;
    }
    fn delete_selection(&mut self) -> bool {
        if let Some((s, e)) = self.selection() {
            self.delete_range(s, e);
            true
        } else {
            self.anchor = None;
            false
        }
    }
    /// Apply the filter / line rules to one incoming char.
    fn accept(&self, c: char) -> Option<char> {
        let c = if c == '\r' { '\n' } else { c };
        if c == '\n' {
            return if self.multiline { Some('\n') } else { None };
        }
        if c == '\t' {
            return self.filter.map_or(Some(' '), |f| f(' '));
        }
        if c.is_control() || c == '\u{7f}' {
            return None;
        }
        match self.filter {
            Some(f) => f(c),
            None => Some(c),
        }
    }
    /// Insert `s` at the caret, replacing the selection. Returns true if the
    /// text changed.
    fn insert_raw(&mut self, s: &str) -> bool {
        let had = self.delete_selection();
        let mut off = self.byte_of(self.caret);
        let mut added = false;
        for c in s.chars() {
            let Some(c) = self.accept(c) else { continue };
            if self.max_bytes > 0 && self.text.len() + c.len_utf8() > self.max_bytes {
                break;
            }
            self.text.insert(off, c);
            off += c.len_utf8();
            self.caret += 1;
            added = true;
        }
        if added {
            self.touch();
        }
        had || added
    }

    // ── Editing operations (public: callers may bind their own keys) ──────────
    /// Type one char (replacing the selection).
    pub fn insert_char(&mut self, c: char) -> bool {
        if self.accept(c).is_none() {
            return false;
        }
        self.record(K_TYPE);
        let mut b = [0u8; 4];
        self.insert_raw(c.encode_utf8(&mut b))
    }
    /// Insert a string (paste-like: one undo step).
    pub fn insert_str(&mut self, s: &str) -> bool {
        self.record(K_OTHER);
        self.insert_raw(s)
    }
    pub fn backspace(&mut self, word: bool) -> bool {
        self.record(K_DELETE);
        if self.delete_selection() {
            return true;
        }
        if self.caret == 0 {
            return false;
        }
        let s = if word { self.prev_word(self.caret) } else { self.caret - 1 };
        self.delete_range(s, self.caret);
        true
    }
    pub fn delete_forward(&mut self, word: bool) -> bool {
        self.record(K_DELETE);
        if self.delete_selection() {
            return true;
        }
        let n = self.char_count();
        if self.caret >= n {
            return false;
        }
        let e = if word { self.next_word(self.caret) } else { self.caret + 1 };
        let c = self.caret;
        self.delete_range(c, e);
        true
    }
    /// Copy the selection to the clipboard (nothing selected: nothing copied).
    pub fn copy(&self) -> bool {
        if self.mask {
            return false;
        }
        let t = self.selected_text();
        if t.is_empty() {
            return false;
        }
        super::clip_write_text(&t);
        true
    }
    pub fn cut(&mut self) -> bool {
        if self.mask || !self.copy() {
            return false;
        }
        self.record(K_OTHER);
        self.delete_selection()
    }
    pub fn paste(&mut self) -> bool {
        let Some(s) = super::clip_read_text() else { return false };
        let s: String = if self.multiline { s.replace("\r\n", "\n") } else { s.replace("\r\n", " ").replace('\n', " ") };
        self.insert_str(&s)
    }
    pub fn undo(&mut self) -> bool {
        let Some((t, c)) = self.undo.pop() else { return false };
        self.redo.push((core::mem::replace(&mut self.text, t), self.caret));
        self.caret = c.min(self.char_count());
        self.anchor = None;
        self.last_kind = K_NONE;
        self.touch();
        true
    }
    pub fn redo(&mut self) -> bool {
        let Some((t, c)) = self.redo.pop() else { return false };
        self.undo.push((core::mem::replace(&mut self.text, t), self.caret));
        self.caret = c.min(self.char_count());
        self.anchor = None;
        self.last_kind = K_NONE;
        self.touch();
        true
    }

    // ── Movement helpers ─────────────────────────────────────────────────────
    /// Start of the word before `i` (skipping whitespace first).
    pub fn prev_word(&self, mut i: usize) -> usize {
        let ch = self.chars();
        i = i.min(ch.len());
        while i > 0 && ch[i - 1].is_whitespace() {
            i -= 1;
        }
        if i > 0 && is_word(ch[i - 1]) {
            while i > 0 && is_word(ch[i - 1]) {
                i -= 1;
            }
        } else if i > 0 {
            i -= 1; // a punctuation char is its own word
        }
        i
    }
    /// End of the word after `i` (then the whitespace after it).
    pub fn next_word(&self, mut i: usize) -> usize {
        let ch = self.chars();
        let n = ch.len();
        i = i.min(n);
        if i < n && is_word(ch[i]) {
            while i < n && is_word(ch[i]) {
                i += 1;
            }
        } else if i < n && !ch[i].is_whitespace() {
            i += 1;
        }
        while i < n && ch[i].is_whitespace() && ch[i] != '\n' {
            i += 1;
        }
        i
    }
    /// The word (or whitespace run / punctuation char) around char `i`.
    pub fn word_at(&self, i: usize) -> (usize, usize) {
        let ch = self.chars();
        let n = ch.len();
        if n == 0 {
            return (0, 0);
        }
        // Clicking just after the last char of a word selects that word.
        let i = if i >= n || (ch[i] == '\n' && i > 0) { i.min(n).saturating_sub(1) } else { i };
        let class = |c: char| if is_word(c) { 0 } else if c.is_whitespace() && c != '\n' { 1 } else { 2 };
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
    /// The paragraph (text between newlines) holding char `i`: `[start, end)`.
    fn para_at(&self, i: usize) -> (usize, usize) {
        let ch = self.chars();
        let n = ch.len();
        let i = i.min(n);
        let mut s = i;
        while s > 0 && ch[s - 1] != '\n' {
            s -= 1;
        }
        let mut e = i;
        while e < n && ch[e] != '\n' {
            e += 1;
        }
        (s, e)
    }
    /// Is the paragraph under the caret right-to-left?
    fn caret_rtl(&self) -> bool {
        if self.mask || self.force_ltr {
            return false;
        }
        let (s, e) = self.para_at(self.caret);
        super::para_is_rtl(&self.substr(s, e))
    }

    /// Horizontal arrow (visual: ← is "forward" in an RTL paragraph).
    fn arrow(&mut self, right: bool, word: bool, extend: bool) {
        self.goal_x = None;
        let forward = right != self.caret_rtl();
        if !extend {
            if let Some((s, e)) = self.selection() {
                // Collapse to the side the arrow points at.
                self.move_to(if forward { e } else { s }, false);
                return;
            }
        }
        let n = if forward {
            if word { self.next_word(self.caret) } else { (self.caret + 1).min(self.char_count()) }
        } else if word {
            self.prev_word(self.caret)
        } else {
            self.caret.saturating_sub(1)
        };
        self.move_to(n, extend);
    }

    /// Line index (in the last layout) holding the caret.
    fn caret_line(&self) -> Option<usize> {
        let lines = &self.geo.lines;
        if !self.geo.valid || lines.is_empty() {
            return None;
        }
        let c = self.caret;
        for (k, l) in lines.iter().enumerate() {
            if c >= l.start && (c < l.end || (c == l.end && (l.hard || k + 1 == lines.len()))) {
                return Some(k);
            }
        }
        Some(lines.len() - 1)
    }
    /// Screen x of the caret in line `k`.
    fn caret_x_in(&self, k: usize, c: usize) -> i32 {
        let l = &self.geo.lines[k];
        l.x + l.carets.x.get(c.saturating_sub(l.start)).copied().unwrap_or(0)
    }
    /// Char index nearest to screen x in line `k`.
    fn hit_in_line(&self, k: usize, x: i32) -> usize {
        let l = &self.geo.lines[k];
        if l.carets.x.is_empty() {
            return l.start;
        }
        let mut i = l.start + l.carets.hit(x - l.x);
        // Past the end of a soft-wrapped line: stay on this line (before
        // the trailing space the wrap broke at).
        if !l.hard && i >= l.end && l.end > l.start {
            i = l.end - 1;
        }
        i.min(l.end)
    }
    /// Up / Down by `d` visual lines (multi-line). False when there is no
    /// line in that direction (the caret then goes to the start / end).
    fn vertical(&mut self, d: i32, extend: bool) {
        let Some(k) = self.caret_line() else {
            let to = if d < 0 { 0 } else { self.char_count() };
            self.move_to(to, extend);
            return;
        };
        let x = self.goal_x.unwrap_or_else(|| self.caret_x_in(k, self.caret));
        let nk = k as i32 + d;
        let last = self.geo.lines.len() as i32 - 1;
        let to = if nk < 0 {
            0
        } else if nk > last {
            self.char_count()
        } else {
            self.hit_in_line(nk as usize, x)
        };
        self.move_to(to, extend);
        self.goal_x = Some(x);
    }
    /// Home / End of the visual line (multi-line) or the whole field.
    fn line_edge(&mut self, end: bool, doc: bool, extend: bool) {
        self.goal_x = None;
        if !self.multiline || doc {
            let to = if end { self.char_count() } else { 0 };
            self.move_to(to, extend);
            return;
        }
        let to = match self.caret_line() {
            Some(k) => {
                let l = &self.geo.lines[k];
                if end {
                    if !l.hard && l.end > l.start { l.end - 1 } else { l.end }
                } else {
                    l.start
                }
            }
            None => {
                let (s, e) = self.para_at(self.caret);
                if end { e } else { s }
            }
        };
        self.move_to(to, extend);
    }
    fn page_lines(&self) -> i32 {
        if self.geo.valid && self.geo.lh > 0 {
            (self.geo.rect.h / self.geo.lh - 1).max(1)
        } else {
            8
        }
    }

    // ── Keyboard: KeyEvent ───────────────────────────────────────────────────
    /// Handle a key event (key-ups are ignored).
    pub fn key_event(&mut self, ev: &KeyEvent) -> EditResult {
        if !ev.down() {
            return EditResult::Ignored;
        }
        let shift = ev.mods & KMOD_SHIFT != 0;
        let ctrl = ev.mods & KMOD_CTRL != 0;
        let alt = ev.mods & KMOD_ALT != 0;
        let sup = ev.mods & KMOD_SUPER != 0;
        let altgr = ev.mods & KMOD_ALTGR != 0;
        let word = ctrl || alt;
        let moved = EditResult::Handled;
        match ev.code {
            KEY_LEFT | KEY_RIGHT if !sup => {
                self.arrow(ev.code == KEY_RIGHT, word, shift);
                return moved;
            }
            KEY_UP | KEY_DOWN if self.multiline && !sup => {
                if ctrl {
                    self.line_edge(ev.code == KEY_DOWN, true, shift);
                } else {
                    self.vertical(if ev.code == KEY_UP { -1 } else { 1 }, shift);
                }
                return moved;
            }
            KEY_PGUP | KEY_PGDN if self.multiline => {
                let p = self.page_lines();
                self.vertical(if ev.code == KEY_PGUP { -p } else { p }, shift);
                return moved;
            }
            KEY_HOME | KEY_END => {
                self.line_edge(ev.code == KEY_END, ctrl, shift);
                return moved;
            }
            KEY_BACKSPACE => {
                return if self.backspace(word) { EditResult::Changed } else { moved };
            }
            KEY_DELETE => {
                if shift && !ctrl {
                    return if self.cut() { EditResult::Changed } else { moved };
                }
                return if self.delete_forward(word) { EditResult::Changed } else { moved };
            }
            KEY_ENTER => {
                if self.multiline && !ctrl {
                    return if self.insert_char('\n') { EditResult::Changed } else { moved };
                }
                return EditResult::Submit;
            }
            KEY_ESC => return EditResult::Cancel,
            _ => {}
        }
        if ctrl && !alt && !altgr && ev.code >= KEY_A && ev.code < KEY_A + 26 {
            return match ev.code - KEY_A {
                0 => {
                    self.select_all();
                    moved
                }
                2 => {
                    self.copy();
                    moved
                }
                23 => res(self.cut()),
                21 => res(self.paste()),
                25 if shift => res(self.redo()),
                25 => res(self.undo()),
                24 => res(self.redo()),
                _ => EditResult::Ignored,
            };
        }
        if (ctrl || alt || sup) && !altgr {
            return EditResult::Ignored;
        }
        match char::from_u32(ev.ch) {
            Some(c) if !c.is_control() && c != '\u{7f}' => {
                if self.accept(c).is_none() {
                    return moved; // a rejected char is still "typed into" the field
                }
                res(self.insert_char(c))
            }
            _ => EditResult::Ignored,
        }
    }


    // ── Keyboard: legacy bytes ───────────────────────────────────────────────
    /// Handle one byte of the legacy key stream: ANSI CSI sequences
    /// (`ESC[D`, `ESC[1;2D` = Shift+Left, `ESC[1;5C` = Ctrl+Right, `ESC[3~`
    /// = Delete, `ESC[H`/`ESC[F`), control bytes (Ctrl+A/C/V/X/Z/Y/W, BS,
    /// CR/LF) and UTF-8 text one byte per call. A lone ESC starts a
    /// sequence, so it reports `Handled` (callers that need Esc use
    /// [`key_event`](Self::key_event) or check the byte themselves).
    pub fn key_byte(&mut self, b: u8) -> EditResult {
        if self.utf8_need > 0 {
            if b & 0xC0 == 0x80 {
                self.utf8_buf[self.utf8_len as usize] = b;
                self.utf8_len += 1;
                if self.utf8_len < self.utf8_need {
                    return EditResult::Handled;
                }
                let n = self.utf8_len as usize;
                self.utf8_need = 0;
                self.utf8_len = 0;
                let c = core::str::from_utf8(&self.utf8_buf[..n]).ok().and_then(|s| s.chars().next());
                return match c {
                    Some(c) => res(self.insert_char(c)),
                    None => EditResult::Handled,
                };
            }
            self.utf8_need = 0;
            self.utf8_len = 0;
        }
        match self.csi {
            1 => {
                if b == b'[' || b == b'O' {
                    self.csi = 2;
                    self.csi_num = 0;
                    self.csi_p1 = 0;
                    self.csi_semi = false;
                    return EditResult::Handled;
                }
                self.csi = 0;
                if b == 0x1b {
                    // ESC ESC: the first was a real Esc.
                    self.csi = 1;
                    return EditResult::Cancel;
                }
            }
            2 => {
                if b.is_ascii_digit() {
                    self.csi_num = self.csi_num.saturating_mul(10).saturating_add((b - b'0') as u32);
                    return EditResult::Handled;
                }
                if b == b';' {
                    self.csi_p1 = self.csi_num;
                    self.csi_num = 0;
                    self.csi_semi = true;
                    return EditResult::Handled;
                }
                self.csi = 0;
                let first = if self.csi_semi { self.csi_p1 } else { self.csi_num };
                let m = if self.csi_semi { self.csi_num.saturating_sub(1) } else { 0 };
                let (shift, alt, ctrl) = (m & 1 != 0, m & 2 != 0, m & 4 != 0);
                let word = ctrl || alt;
                return match b {
                    b'D' | b'C' => {
                        self.arrow(b == b'C', word, shift);
                        EditResult::Handled
                    }
                    b'A' | b'B' if self.multiline => {
                        self.vertical(if b == b'A' { -1 } else { 1 }, shift);
                        EditResult::Handled
                    }
                    b'A' | b'B' => EditResult::Ignored,
                    b'H' => {
                        self.line_edge(false, ctrl, shift);
                        EditResult::Handled
                    }
                    b'F' => {
                        self.line_edge(true, ctrl, shift);
                        EditResult::Handled
                    }
                    b'~' => match first {
                        3 => res(self.delete_forward(word)),
                        1 | 7 => {
                            self.line_edge(false, ctrl, shift);
                            EditResult::Handled
                        }
                        4 | 8 => {
                            self.line_edge(true, ctrl, shift);
                            EditResult::Handled
                        }
                        5 | 6 if self.multiline => {
                            let p = self.page_lines();
                            self.vertical(if first == 5 { -p } else { p }, shift);
                            EditResult::Handled
                        }
                        _ => EditResult::Ignored,
                    },
                    _ => EditResult::Ignored,
                };
            }
            _ => {}
        }
        match b {
            0x1b => {
                self.csi = 1;
                EditResult::Handled
            }
            0x01 => {
                self.select_all();
                EditResult::Handled
            }
            0x03 => {
                self.copy();
                EditResult::Handled
            }
            0x16 => res(self.paste()),
            0x18 => res(self.cut()),
            0x1a => res(self.undo()),
            0x19 => res(self.redo()),
            0x17 => res(self.backspace(true)),
            0x08 | 0x7f => res(self.backspace(false)),
            b'\r' | b'\n' => {
                if self.multiline {
                    res(self.insert_char('\n'))
                } else {
                    EditResult::Submit
                }
            }
            0x20..=0x7e => {
                if self.accept(b as char).is_none() {
                    return EditResult::Handled;
                }
                res(self.insert_char(b as char))
            }
            0xC2..=0xF4 => {
                self.utf8_buf[0] = b;
                self.utf8_len = 1;
                self.utf8_need = if b >= 0xF0 { 4 } else if b >= 0xE0 { 3 } else { 2 };
                EditResult::Handled
            }
            _ => EditResult::Ignored,
        }
    }

    // ── Pointer ──────────────────────────────────────────────────────────────
    /// Char index under (`x`, `y`) per the last layout (end of text if none).
    pub fn hit(&self, x: i32, y: i32) -> usize {
        if !self.geo.valid || self.geo.lines.is_empty() {
            return self.char_count();
        }
        let lines = &self.geo.lines;
        let mut k = 0;
        for (i, l) in lines.iter().enumerate() {
            if y >= l.y {
                k = i;
            }
        }
        self.hit_in_line(k, x)
    }

    /// A button press at (`x`, `y`) at time `now_ms`: one click places the
    /// caret (Shift extends the selection) and arms a drag, a double click
    /// selects the word, a triple click the line (paragraph).
    pub fn press(&mut self, x: i32, y: i32, shift: bool, now_ms: i64) {
        let (t, lx, ly) = self.last_click;
        let near = (x - lx).abs() <= MULTI_CLICK_SLOP && (y - ly).abs() <= MULTI_CLICK_SLOP;
        self.clicks = if now_ms - t <= MULTI_CLICK_MS && near && !shift { (self.clicks % 3) + 1 } else { 1 };
        self.last_click = (now_ms, x, y);
        self.press_n(x, y, shift, self.clicks);
    }

    /// [`press`](Self::press) with an explicit click count (1, 2, 3).
    pub fn press_n(&mut self, x: i32, y: i32, shift: bool, clicks: u8) {
        let i = self.hit(x, y);
        self.goal_x = None;
        self.last_kind = K_NONE;
        self.follow = true;
        match clicks {
            2 => {
                let (s, e) = self.word_at(i);
                self.select_range(s, e);
                self.dragging = false;
            }
            3 => {
                let (s, e) = if self.multiline { self.para_at(i) } else { (0, self.char_count()) };
                self.select_range(s, e);
                self.dragging = false;
            }
            _ => {
                if shift {
                    if self.anchor.is_none() {
                        self.anchor = Some(self.caret);
                    }
                    self.caret = i;
                } else {
                    self.caret = i;
                    self.anchor = Some(i);
                }
                self.dragging = true;
            }
        }
    }

    /// Pointer moved with the button held: extend the drag selection.
    /// Returns true if the caret moved.
    pub fn drag(&mut self, x: i32, y: i32) -> bool {
        if !self.dragging {
            return false;
        }
        let i = self.hit(x, y);
        if i == self.caret {
            return false;
        }
        self.caret = i;
        self.follow = true;
        true
    }

    /// Button released: end a drag (a plain click leaves no selection).
    pub fn release(&mut self) {
        if self.dragging {
            self.dragging = false;
            if self.anchor == Some(self.caret) {
                self.anchor = None;
            }
        }
    }

    /// Scroll a multi-line field by `dy` px (wheel); the caret may leave the
    /// view until the next edit / caret move.
    pub fn scroll_by(&mut self, dy: i32) -> bool {
        if !self.multiline || !self.geo.valid {
            return false;
        }
        let max = (self.geo.content_h - self.geo.rect.h).max(0);
        let ns = (self.scroll + dy).clamp(0, max);
        if ns == self.scroll {
            return false;
        }
        let d = ns - self.scroll;
        self.scroll = ns;
        self.follow = false;
        for l in self.geo.lines.iter_mut() {
            l.y -= d;
        }
        true
    }

    // ── Layout + painting ────────────────────────────────────────────────────
    /// The string drawn for chars `[s, e)` (masked for passwords).
    fn display(&self, s: usize, e: usize) -> String {
        if self.mask {
            core::iter::repeat('•').take(e.saturating_sub(s)).collect()
        } else {
            self.substr(s, e)
        }
    }

    /// Line height for glyph height `px`.
    pub fn line_height(px: u32) -> i32 {
        px as i32 + (px as i32 + 2) / 3
    }

    /// Lay the text out in `rect` at glyph height `px` (done by `draw`; call
    /// it directly to hit-test before the first paint).
    pub fn layout(&mut self, canvas: &mut Canvas, rect: Rect, px: u32) {
        let r = Rect0 { x: rect.x, y: rect.y, w: rect.w as i32, h: rect.h as i32 };
        let px = px.max(1);
        let lh = if self.line_px > 0 { self.line_px } else { Self::line_height(px) };
        if self.multiline {
            // Re-wrap only when the text / width / size changed.
            if !(self.geo.valid && self.geo.rev == self.rev && self.geo.px == px && self.geo.rect.w == r.w) {
                let maxw = if self.wrap { r.w.max(1) } else { i32::MAX / 4 };
                self.geo.lines = self.wrap_lines(canvas, px, maxw);
                self.geo.rev = self.rev;
            }
            let n_lines = self.geo.lines.len() as i32;
            let content_h = n_lines * lh;
            self.geo.content_h = content_h;
            self.geo.rect = r;
            self.geo.px = px;
            self.geo.lh = lh;
            self.geo.valid = true;
            // Keep the caret's line in view.
            let max = (content_h - r.h).max(0);
            if self.follow {
                if let Some(k) = self.caret_line() {
                    let top = k as i32 * lh;
                    if top < self.scroll {
                        self.scroll = top;
                    }
                    if top + lh > self.scroll + r.h {
                        self.scroll = top + lh - r.h;
                    }
                }
            }
            self.scroll = self.scroll.clamp(0, max);
            for k in 0..self.geo.lines.len() {
                let rtl = self.geo.lines[k].carets.rtl;
                let w = self.geo.lines[k].carets.width;
                let l = &mut self.geo.lines[k];
                l.y = r.y + k as i32 * lh - self.scroll;
                l.x = if self.align == Align::Center {
                    r.x + (r.w - w) / 2
                } else if self.align == Align::Left {
                    r.x
                } else if rtl {
                    r.x + r.w - w
                } else {
                    r.x
                };
            }
            return;
        }
        // Single line.
        let n = self.char_count();
        let shown = self.display(0, n);
        let carets = canvas.text_carets(&shown, px);
        let rtl = if self.force_ltr { false } else if n == 0 { crate::i18n::is_rtl() } else { carets.rtl && !self.mask };
        let pad = 2; // room for the caret at either end
        let avail = (r.w - 2 * pad).max(1);
        let x = if carets.width <= avail {
            self.scroll = 0;
            match self.align {
                Align::Center => r.x + (r.w - carets.width) / 2,
                Align::Start if rtl => r.x + r.w - pad - carets.width,
                Align::Start | Align::Left => r.x + pad,
            }
        } else {
            let max = carets.width - avail;
            // `scroll` = laid-out text x shown at the field's left edge; a
            // fresh RTL value starts at its right end (its logical start).
            let mut s = if self.geo.valid { self.scroll } else if rtl { max } else { 0 };
            if self.follow {
                let cx = carets.x.get(self.caret.min(n)).copied().unwrap_or(0);
                if cx - s > avail {
                    s = cx - avail;
                }
                if cx - s < 0 {
                    s = cx;
                }
            }
            self.scroll = s.clamp(0, max);
            r.x + pad - self.scroll
        };
        let y = r.y + (r.h - px as i32) / 2;
        self.geo.lines.clear();
        self.geo.lines.push(VLine { start: 0, end: n, hard: true, x, y, carets });
        self.geo.rect = r;
        self.geo.px = px;
        self.geo.lh = lh;
        self.geo.content_h = lh;
        self.geo.rev = self.rev;
        self.geo.valid = true;
    }

    /// Word-wrap the text into visual lines `maxw` px wide (long words are
    /// broken anywhere). Spaces stay at the end of the line they follow.
    fn wrap_lines(&self, canvas: &mut Canvas, px: u32, maxw: i32) -> Vec<VLine> {
        let ch = self.chars();
        let n = ch.len();
        let mut out: Vec<VLine> = Vec::new();
        let mut ps = 0usize;
        loop {
            let mut pe = ps;
            while pe < n && ch[pe] != '\n' {
                pe += 1;
            }
            // Per-char advances of the paragraph (one shaping pass).
            let para = self.display(ps, pe);
            let pc = canvas.text_carets(&para, px);
            let adv = |i: usize| -> i32 { pc.boxes.get(i - ps).map_or(0, |b| (b.1 - b.0).max(0)) };
            let mut ls = ps;
            while ls < pe {
                let mut w = 0;
                let mut i = ls;
                let mut brk = None; // last break opportunity (after a space)
                while i < pe {
                    let a = adv(i);
                    if w + a > maxw && i > ls && !ch[i].is_whitespace() {
                        break;
                    }
                    w += a;
                    if ch[i].is_whitespace() {
                        brk = Some(i + 1);
                    }
                    i += 1;
                }
                let le = if i >= pe { pe } else { brk.filter(|&b| b > ls && b <= i).unwrap_or(i) };
                let le = le.max(ls + 1);
                out.push(VLine { start: ls, end: le, hard: le >= pe, x: 0, y: 0, carets: TextCarets::default() });
                ls = le;
            }
            if ps == pe {
                out.push(VLine { start: ps, end: pe, hard: true, x: 0, y: 0, carets: TextCarets::default() });
            }
            if pe >= n {
                break;
            }
            ps = pe + 1;
        }
        for l in out.iter_mut() {
            let s = self.display(l.start, l.end);
            l.carets = canvas.text_carets(&s, px);
        }
        out
    }

    /// Paint the field's content into `rect` (the caller draws the box):
    /// selection band, text (clipped + scrolled), placeholder when empty and
    /// — while `focused` — the caret.
    pub fn draw(&mut self, canvas: &mut Canvas, rect: Rect, px: u32, colors: &EditColors, focused: bool) {
        self.layout(canvas, rect, px);
        let px = px.max(1);
        let clip = canvas.push_clip(rect.x, rect.y, rect.w, rect.h);
        let lh = self.geo.lh;
        let band_h = (lh as u32).max(px + 2);
        // Selection.
        if let Some((s, e)) = self.selection() {
            let mut a = colors.selection;
            if !focused {
                // Unfocused: a fainter band.
                a = (((a >> 24) / 2) << 24) | (a & 0xFF_FFFF);
            }
            for l in &self.geo.lines {
                let (ss, se) = (s.max(l.start), e.min(l.end));
                let mut spans: Vec<(i32, i32)> = Vec::new();
                if se > ss {
                    spans.extend(l.carets.boxes.get(ss - l.start..se - l.start).unwrap_or(&[]).iter().copied());
                }
                // A selected newline shows as a small block at the line end.
                if l.hard && l.end < self.char_count() && s <= l.end && e > l.end {
                    let x = l.carets.x.get(l.end - l.start).copied().unwrap_or(0);
                    spans.push((x, x + (px as i32 / 3).max(3)));
                }
                if spans.is_empty() {
                    continue;
                }
                spans.sort();
                let mut merged: Vec<(i32, i32)> = Vec::new();
                for (l0, r0) in spans {
                    match merged.last_mut() {
                        Some(m) if l0 <= m.1 + 1 => m.1 = m.1.max(r0),
                        _ => merged.push((l0, r0)),
                    }
                }
                let by = l.y + (px as i32 - band_h as i32) / 2 + 1;
                for (l0, r0) in merged {
                    canvas.fill_rect_alpha(l.x + l0, by, (r0 - l0).max(1) as u32, band_h, a);
                }
            }
        }
        // Text / placeholder.
        if self.text.is_empty() {
            if !self.placeholder.is_empty() {
                let pw = canvas.measure_text_px(&self.placeholder, px);
                let y = self.geo.lines.first().map_or(rect.y, |l| l.y);
                let rtl = crate::i18n::is_rtl();
                let x = match self.align {
                    Align::Center => rect.x + (rect.w as i32 - pw) / 2,
                    Align::Start if rtl => rect.x + rect.w as i32 - 2 - pw,
                    Align::Start | Align::Left => rect.x + if self.multiline { 0 } else { 2 },
                };
                canvas.draw_text_px(x, y, &self.placeholder, colors.placeholder, px);
            }
        } else {
            let top = rect.y - lh;
            let bottom = rect.y + rect.h as i32;
            for k in 0..self.geo.lines.len() {
                let (x, y, s, e) = {
                    let l = &self.geo.lines[k];
                    (l.x, l.y, l.start, l.end)
                };
                if y < top || y > bottom || e <= s {
                    continue;
                }
                let t = self.display(s, e);
                canvas.draw_text_px(x, y, &t, colors.text, px);
            }
        }
        // Caret.
        if focused {
            if let Some(k) = self.caret_line() {
                let mut cx = self.caret_x_in(k, self.caret);
                let l = &self.geo.lines[k];
                if self.text.is_empty() {
                    let rtl = crate::i18n::is_rtl();
                    cx = match self.align {
                        Align::Center => rect.x + rect.w as i32 / 2,
                        Align::Start if rtl => rect.x + rect.w as i32 - 2,
                        Align::Start | Align::Left => rect.x + if self.multiline { 0 } else { 1 },
                    };
                }
                let cw = (px / 10).max(1).min(3);
                let cx = cx.clamp(rect.x, rect.x + rect.w as i32 - cw as i32);
                canvas.fill_rect(cx, l.y - 1, cw, px + 3, colors.caret);
            }
        }
        canvas.restore_clip(clip);
    }

    /// Screen position (x, top y) of the caret per the last layout.
    pub fn caret_pos(&self) -> Option<(i32, i32)> {
        let k = self.caret_line()?;
        Some((self.caret_x_in(k, self.caret), self.geo.lines[k].y))
    }

    /// The selection as rects (x, y, w, h) per the last layout — for callers
    /// that paint the text themselves.
    pub fn selection_rects(&self) -> Vec<(i32, i32, i32, i32)> {
        let mut out = Vec::new();
        let Some((s, e)) = self.selection() else { return out };
        for l in &self.geo.lines {
            let (ss, se) = (s.max(l.start), e.min(l.end));
            let mut spans: Vec<(i32, i32)> = Vec::new();
            if se > ss {
                spans.extend(l.carets.boxes.get(ss - l.start..se - l.start).unwrap_or(&[]).iter().copied());
            }
            if l.hard && l.end < self.char_count() && s <= l.end && e > l.end {
                let x = l.carets.x.get(l.end - l.start).copied().unwrap_or(0);
                spans.push((x, x + (self.geo.px as i32 / 3).max(3)));
            }
            spans.sort();
            let mut merged: Vec<(i32, i32)> = Vec::new();
            for (a, b) in spans {
                match merged.last_mut() {
                    Some(m) if a <= m.1 + 1 => m.1 = m.1.max(b),
                    _ => merged.push((a, b)),
                }
            }
            for (a, b) in merged {
                out.push((l.x + a, l.y, (b - a).max(1), self.geo.lh));
            }
        }
        out
    }

    /// Line height of the last layout.
    pub fn laid_line_height(&self) -> i32 {
        self.geo.lh
    }

    /// Width of the laid-out text (single line) per the last layout.
    pub fn text_width(&self) -> i32 {
        self.geo.lines.iter().map(|l| l.carets.width).max().unwrap_or(0)
    }
}

fn res(changed: bool) -> EditResult {
    if changed { EditResult::Changed } else { EditResult::Handled }
}

/// A word char for word movement / double-click selection.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

