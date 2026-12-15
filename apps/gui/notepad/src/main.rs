//! MikroOS Notepad — a windowed multi-line text editor (window-server client).
//!
//! The editor itself is the toolkit's [`TextArea`] (caret, Shift/mouse
//! selection, undo/redo, global clipboard, UTF-8 input, soft word wrap and a
//! line-number gutter). This app adds:
//!
//! * a menu bar (File / Edit / Format / View / Help) whose dropdowns are the
//!   system menu cards (`widget::menu_style`), with mouse hover and keyboard
//!   navigation (↑/↓/←/→/Enter/Esc; F10 opens the first menu);
//! * New / Open / Save / Save As via the shared [`FileDialog`], a persisted
//!   recent-files list in the File menu, drag-and-drop a file onto the window
//!   to open it, and an unsaved-changes prompt before New, Open, Exit and
//!   window close; the menu bar shows the document name with a • while it
//!   has unsaved changes;
//! * a find / replace bar (match case, whole word, next / previous, replace,
//!   replace all, "n of m") and a go-to-line bar;
//! * word wrap, line numbers, zoom (Ctrl+= / Ctrl+- / Ctrl+0), the UI font or
//!   JetBrains Mono (the terminal's face, swapped in through the canvas's
//!   alternate TTF), auto-indent, the Tab key's width in spaces, and LF / CRLF
//!   line endings (detected on open, kept on save);
//! * a status bar: Ln / Col, character count, line endings, UTF-8, zoom.
//!
//! View preferences + recent files persist in `~/.notepad.conf`. Chrome +
//! text render at 2× supersampling (× the system UI scale); every string is
//! localized live; right-to-left locales mirror the chrome.
//!
//! Shortcuts: Ctrl+N new, Ctrl+O open, Ctrl+S save, Ctrl+Shift+S save as,
//! Ctrl+Q exit, Ctrl+F find, Ctrl+R replace, Ctrl+G go to line, F3 /
//! Shift+F3 next / previous match, Ctrl+= / Ctrl+- / Ctrl+0 zoom, plus the
//! TextArea's Ctrl+Z/Y/X/C/V/A and Shift+arrows. Tabs of several documents
//! are not supported (one document per window).

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

// The 2× supersampled canvas is sized for the largest window the surface can
// show (up to MAX_SURF_W×MAX_SURF_H at 2× = ~20 MiB), reserved once up front so
// maximize/resize never reallocates (or fragments) the heap.
pub const GUI_HEAP_SIZE: usize = 32 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
use mikro_gui::canvas;
use mikro_gui::filedialog::{self, FileDialog, Outcome};
use mikro_gui::i18n::{self, is_rtl, mirror_x, tr, trf};
use mikro_gui::ttf;
use mikro_gui::widget::{self, menu_style, tpx, Dialog, DrawCtx, EventCtx, Rect, TextArea, TextAreaStyle, TextInput, Widget, WidgetEvent};
use mikro_gui::wsproto;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use canvas::Canvas;

/// Initial window size; the live size (`State::vw/vh`) follows RESIZE.
const W: u32 = 920;
const H: u32 = 640;
/// Largest 2× supersampled canvas (bytes); bigger screens render at 1× so the
/// surface can still cover the whole screen (a maximized window has no blank
/// band).
const SS_CANVAS_BUDGET: u64 = 22 * 1024 * 1024;
static SS_FACTOR: core::sync::atomic::AtomicI32 = core::sync::atomic::AtomicI32::new(2);
/// Supersample factor (2, or 1 on very large screens).
fn ss() -> i32 { SS_FACTOR.load(core::sync::atomic::Ordering::Relaxed) }
/// System UI scale (1 or 2): logical px = window px ÷ scale.
fn us() -> i32 { mikro_gui::apptheme::ui_scale() }
/// Drawing scale: logical → canvas pixels (supersampling × UI scale).
fn ds() -> i32 { ss() * us() }

// Palette (follows the system appearance).
#[allow(non_snake_case)]
fn BG() -> u32 { mikro_gui::apptheme::pick(0xFFFFFF, 0x16181F) }
#[allow(non_snake_case)]
fn TOOLBAR_BG() -> u32 { mikro_gui::apptheme::pick(0xF5F6FA, 0x1B1E28) }
#[allow(non_snake_case)]
fn FG() -> u32 { mikro_gui::apptheme::pick(0x1B2230, 0xD7DAE4) }
#[allow(non_snake_case)]
fn MUTED() -> u32 { mikro_gui::apptheme::pick(0x6A7286, 0x9498A8) }
#[allow(non_snake_case)]
fn FAINT() -> u32 { mikro_gui::apptheme::pick(0xA0A6B5, 0x5A5E6E) }
#[allow(non_snake_case)]
fn ACCENT() -> u32 { mikro_gui::design::color::accent() }
#[allow(non_snake_case)]
fn BTN_HOVER() -> u32 { mikro_gui::apptheme::pick(0xE8EAF1, 0x323748) }
#[allow(non_snake_case)]
fn BTN_ON() -> u32 { mikro_gui::design::mix(TOOLBAR_BG(), ACCENT(), if mikro_gui::apptheme::dark() { 110 } else { 70 }) }
#[allow(non_snake_case)]
fn DIVIDER() -> u32 { mikro_gui::apptheme::pick(0xE4E6EE, 0x262A36) }
#[allow(non_snake_case)]
fn MENU_CARD() -> u32 { mikro_gui::apptheme::pick(0xFFFFFF, 0x2A2E3C) }
#[allow(non_snake_case)]
fn DANGER() -> u32 { mikro_gui::apptheme::pick(0xC93636, 0xF0716B) }

/// Chrome heights grow with the system text size.
fn toolbar_h() -> i32 { 42.max(tpx(14) as i32 + 28) }
fn status_h() -> i32 { 26.max(tpx(12) as i32 + 14) }
fn bar_row_h() -> i32 { 40.max(tpx(13) as i32 + 24) }

/// Handoff file the file manager writes (the path to open) before spawning us.
const OPEN_HANDOFF: &[u8] = b"/tmp/.open-notepad\0";
/// JetBrains Mono — the terminal's face — for the monospace font choice.
const MONO_FONT: &[u8] = b"/etc/system/assets/fonts/JetBrainsMono-Regular.ttf\0";

/// File extensions the notepad's Open/Save dialog shows (directories always show).
const TEXT_EXTS: &[&str] = &["txt", "md", "log", "conf", "cfg", "rs", "toml", "json", "sh"];
const MAX_RECENT: usize = 8;
const ZOOM_MIN: u32 = 50;
const ZOOM_MAX: u32 = 300;

// ── Preferences (persisted) ─────────────────────────────────────────────────
#[derive(Clone)]
struct Prefs {
    wrap: bool,
    gutter: bool,
    mono: bool,
    zoom: u32,
    tab: u8,
    indent: bool,
    recent: Vec<String>,
}
impl Prefs {
    fn defaults() -> Prefs {
        Prefs { wrap: false, gutter: true, mono: false, zoom: 100, tab: 4, indent: true, recent: Vec::new() }
    }
}
/// `~/.notepad.conf`.
fn prefs_path() -> String {
    let mut p = filedialog::home_dir();
    while p.ends_with('/') { p.pop(); }
    p + "/.notepad.conf"
}

fn load_prefs() -> Prefs {
    let mut p = Prefs::defaults();
    let Some(bytes) = sys::read_file_all(&cstr(&prefs_path())) else { return p };
    let text = String::from_utf8_lossy(&bytes);
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        let on = v.trim() == "1";
        match k.trim() {
            "wrap" => p.wrap = on,
            "gutter" => p.gutter = on,
            "mono" => p.mono = on,
            "indent" => p.indent = on,
            "zoom" => p.zoom = v.trim().parse().unwrap_or(100u32).clamp(ZOOM_MIN, ZOOM_MAX),
            "tab" => p.tab = match v.trim() { "2" => 2, "8" => 8, _ => 4 },
            "recent" if p.recent.len() < MAX_RECENT && !v.is_empty() => p.recent.push(String::from(v)),
            _ => {}
        }
    }
    p
}
fn save_prefs(p: &Prefs) {
    let b = |v: bool| if v { "1" } else { "0" };
    let mut s = String::new();
    for (k, v) in [("wrap", b(p.wrap)), ("gutter", b(p.gutter)), ("mono", b(p.mono)), ("indent", b(p.indent))] {
        s.push_str(k);
        s.push('=');
        s.push_str(v);
        s.push('\n');
    }
    s.push_str(&alloc::format!("zoom={}\ntab={}\n", p.zoom, p.tab));
    for r in &p.recent {
        s.push_str("recent=");
        s.push_str(r);
        s.push('\n');
    }
    sys::write_file(&cstr(&prefs_path()), s.as_bytes());
}

// ── Menu bar ─────────────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
enum Act {
    New, Open, Save, SaveAs, Recent(usize), ClearRecent, Exit,
    Undo, Redo, Cut, Copy, Paste, SelectAll, Find, FindNext, FindPrev, Replace, GotoLine,
    FontUi, FontMono, AutoIndent, Tab(u8), EolLf, EolCrlf,
    WordWrap, LineNumbers, ZoomIn, ZoomOut, ZoomReset,
    About, Noop,
}

const MENU_TITLES: [&str; 5] = ["notepad.menu_file", "notepad.menu_edit", "np.menu_format", "np.menu_view", "np.menu_help"];

/// A dropdown row (`None` = separator).
struct MItem {
    act: Act,
    label: String,
    hint: &'static str,
    check: Option<bool>,
}
type MRow = Option<MItem>;

fn item(act: Act, key: &'static str, hint: &'static str) -> MRow {
    Some(MItem { act, label: String::from(tr(key)), hint, check: None })
}
fn check(act: Act, label: String, on: bool) -> MRow {
    Some(MItem { act, label, hint: "", check: Some(on) })
}

fn menu_items(st: &State, menu: usize) -> Vec<MRow> {
    let p = &st.prefs;
    match menu {
        0 => {
            let mut v = alloc::vec![
                item(Act::New, "notepad.new", "Ctrl+N"),
                item(Act::Open, "notepad.open", "Ctrl+O"),
                item(Act::Save, "common.save", "Ctrl+S"),
                item(Act::SaveAs, "notepad.save_as", "Ctrl+Shift+S"),
                None,
            ];
            if p.recent.is_empty() {
                v.push(item(Act::Noop, "np.no_recent", ""));
            } else {
                let f = i18n::fmt();
                for (i, r) in p.recent.iter().enumerate() {
                    let label = f.int(i as i64 + 1) + "   " + base(r);
                    v.push(Some(MItem { act: Act::Recent(i), label, hint: "", check: None }));
                }
                v.push(item(Act::ClearRecent, "np.clear_recent", ""));
            }
            v.push(None);
            v.push(item(Act::Exit, "notepad.exit", "Ctrl+Q"));
            v
        }
        1 => alloc::vec![
            item(Act::Undo, "notepad.undo", "Ctrl+Z"),
            item(Act::Redo, "notepad.redo", "Ctrl+Y"),
            None,
            item(Act::Cut, "notepad.cut", "Ctrl+X"),
            item(Act::Copy, "notepad.copy", "Ctrl+C"),
            item(Act::Paste, "notepad.paste", "Ctrl+V"),
            None,
            item(Act::SelectAll, "notepad.select_all", "Ctrl+A"),
            None,
            item(Act::Find, "np.find", "Ctrl+F"),
            item(Act::FindNext, "np.find_next", "F3"),
            item(Act::FindPrev, "np.find_prev", "Shift+F3"),
            item(Act::Replace, "np.replace", "Ctrl+R"),
            item(Act::GotoLine, "np.goto_line", "Ctrl+G"),
        ],
        2 => alloc::vec![
            check(Act::FontUi, String::from(tr("np.font_ui")), !p.mono),
            check(Act::FontMono, String::from(tr("np.font_mono")), p.mono),
            None,
            check(Act::AutoIndent, String::from(tr("np.auto_indent")), p.indent),
            None,
            check(Act::Tab(2), trf("np.tab_spaces", &i18n::fmt().int(2)), p.tab == 2),
            check(Act::Tab(4), trf("np.tab_spaces", &i18n::fmt().int(4)), p.tab == 4),
            check(Act::Tab(8), trf("np.tab_spaces", &i18n::fmt().int(8)), p.tab == 8),
            None,
            check(Act::EolLf, String::from(tr("np.eol_lf")), !st.crlf),
            check(Act::EolCrlf, String::from(tr("np.eol_crlf")), st.crlf),
        ],
        3 => alloc::vec![
            check(Act::WordWrap, String::from(tr("notepad.word_wrap")), st.area.wrap),
            check(Act::LineNumbers, String::from(tr("np.line_numbers")), st.area.gutter),
            None,
            item(Act::ZoomIn, "np.zoom_in", "Ctrl+="),
            item(Act::ZoomOut, "np.zoom_out", "Ctrl+-"),
            item(Act::ZoomReset, "np.zoom_reset", "Ctrl+0"),
        ],
        _ => alloc::vec![item(Act::About, "notepad.about_title", "")],
    }
}

/// Menu rows in the shared menu-card form.
fn style_rows<'a>(st: &State, items: &'a [MRow]) -> Vec<menu_style::Row<'a>> {
    items
        .iter()
        .map(|r| r.as_ref().map(|m| menu_style::Item { label: m.label.as_str(), hint: m.hint, enabled: act_enabled(st, m.act), check: m.check }))
        .collect()
}

/// What to do once the unsaved-changes prompt (and any Save As) resolves.
#[derive(Clone, PartialEq, Eq)]
enum After { New, Open, OpenPath(String), Exit }

// ── Find / go-to bars ─────────────────────────────────────────────────────────
struct FindBar {
    query: Box<TextInput>,
    repl: Box<TextInput>,
    replace: bool,
    /// Focused input: 0 query, 1 replacement.
    field: u8,
    case: bool,
    word: bool,
    /// Matches (line, col) of the current query, and which one is selected.
    matches: Vec<(usize, usize)>,
    cur: Option<usize>,
    /// Where an incremental search starts (the caret when the bar opened).
    anchor: (usize, usize),
    last_query: String,
}

struct GotoBar {
    input: Box<TextInput>,
}

/// Bar controls (find / go-to).
#[derive(Clone, Copy, PartialEq, Eq)]
enum BHit { None, Query, Repl, Case, Word, Prev, Next, Close, One, All, Goto }

/// Bar rects (logical, mirrored for RTL).
struct BarRects {
    query: Rect,
    repl: Option<Rect>,
    case: Rect,
    word: Rect,
    prev: Rect,
    next: Rect,
    count: Rect,
    close: Rect,
    one: Option<Rect>,
    all: Option<Rect>,
}

// ── State ────────────────────────────────────────────────────────────────────
struct State {
    area: Box<TextArea>,
    path: Option<String>,
    /// The document's line endings (true = CRLF), and whether it ended in one.
    crlf: bool,
    trailing_nl: bool,
    // Menu bar
    menu_open: i32,  // -1 none, else open menu index
    menu_hover: i32, // hovered dropdown item index
    title_hover: i32,
    /// Menu-title (x, w) spans and dropdown widths, measured at draw time.
    titles: [(i32, i32); 5],
    menu_w: [i32; 5],
    about: bool,     // About box open
    want_exit: bool, // Exit confirmed (handled by the main loop)
    /// Open/Save file dialog, when one is showing.
    dialog: Option<FileDialog>,
    /// Unsaved-changes prompt.
    confirm: Box<Dialog>,
    /// Action deferred behind the prompt / a Save As.
    after: Option<After>,
    /// Status line as an i18n key + optional `{}` argument (translated at
    /// draw time, so a language switch updates it).
    status: (&'static str, Option<String>),
    /// The welcome text currently in the editor, while it is untouched (it is
    /// re-translated on a language switch).
    welcome: Option<String>,
    // Live window content size (logical px) — starts W×H, follows RESIZE.
    vw: i32,
    vh: i32,
    prefs: Prefs,
    find: Option<FindBar>,
    goto: Option<GotoBar>,
    /// Keys go to the find / go-to bar (else to the editor).
    bar_focus: bool,
    bar_hover: BHit,
    /// Measured widths: Replace, Replace All, the match count, "Go to line".
    m_one: i32,
    m_all: i32,
    m_count: i32,
    m_goto: i32,
    /// The monospace face is loaded into the canvas's alternate slot.
    mono_loaded: bool,
    /// Modifiers held (from KEYEV): Shift+click extends the selection.
    mods: u8,
}

impl State {
    fn set_status(&mut self, key: &'static str, arg: Option<&str>) {
        self.status = (key, arg.map(String::from));
    }
    fn status_text(&self) -> String {
        match &self.status.1 {
            Some(a) => trf(self.status.0, a),
            None => String::from(tr(self.status.0)),
        }
    }
    /// The dropdown's left edge: under its title's leading edge (mirrored in
    /// RTL), kept inside the window.
    fn menu_rect(&self) -> Rect {
        let m = self.menu_open.max(0) as usize;
        let (tx, tw) = self.titles[m];
        let mw = self.menu_w[m];
        let x = if is_rtl() { tx + tw - mw } else { tx };
        let x = x.min(self.vw - mw - 4).max(4);
        let items = menu_items(self, m);
        let h = menu_style::height_of(items.iter().map(|r| r.is_none()));
        Rect::new(x, toolbar_h() - 4, mw as u32, h as u32)
    }
    fn bar_h(&self) -> i32 {
        match (&self.find, &self.goto) {
            (Some(f), _) => bar_row_h() * if f.replace { 2 } else { 1 },
            (None, Some(_)) => bar_row_h(),
            _ => 0,
        }
    }
    fn area_rect(&self) -> Rect {
        let top = toolbar_h() + self.bar_h();
        Rect::new(0, top, self.vw.max(1) as u32, (self.vh - top - status_h()).max(1) as u32)
    }
    /// Re-lay out the editor and the bar inputs.
    fn relayout(&mut self) {
        // Only on a real change: `set_bounds` re-reveals the caret, which
        // would undo a wheel scroll on every repaint.
        let r = self.area_rect();
        if self.area.bounds != r {
            self.area.set_bounds(r);
        }
        if self.find.is_some() {
            let b = self.bar_rects();
            let f = self.find.as_mut().unwrap();
            f.query.set_bounds(b.query);
            if let Some(r) = b.repl {
                f.repl.set_bounds(r);
            }
        }
        if self.goto.is_some() {
            let r = self.goto_rect();
            self.goto.as_mut().unwrap().input.set_bounds(r);
        }
    }
    fn bar_rects(&self) -> BarRects {
        let rh = bar_row_h();
        let y0 = toolbar_h();
        let ch = rh - 12;
        let w = self.vw;
        let m = |x: i32, y: i32, bw: i32, bh: i32| Rect::new(mirror_x(x, bw, 0, w), y, bw.max(0) as u32, bh.max(0) as u32);
        let ib = 28;
        let iy = y0 + (rh - ib) / 2;
        let mut x = w - 10 - ib;
        let close = m(x, iy, ib, ib);
        x -= 8 + self.m_count;
        let count = m(x, y0, self.m_count, rh);
        x -= 6 + ib;
        let next = m(x, iy, ib, ib);
        x -= 4 + ib;
        let prev = m(x, iy, ib, ib);
        x -= 10 + 32;
        let word = m(x, iy, 32, ib);
        x -= 4 + 32;
        let case = m(x, iy, 32, ib);
        let fw = (x - 10 - 12).max(60);
        let query = m(12, y0 + 6, fw, ch);
        let (repl, one, all) = match &self.find {
            Some(f) if f.replace => {
                let y1 = y0 + rh;
                let by = y1 + 6;
                let mut x = w - 10 - self.m_all;
                let all = m(x, by, self.m_all, ch);
                x -= 6 + self.m_one;
                let one = m(x, by, self.m_one, ch);
                (Some(m(12, y1 + 6, fw, ch)), Some(one), Some(all))
            }
            _ => (None, None, None),
        };
        BarRects { query, repl, case, word, prev, next, count, close, one, all }
    }
    fn goto_rect(&self) -> Rect {
        let rh = bar_row_h();
        let x = 12 + self.m_goto + 10;
        Rect::new(mirror_x(x, 140, 0, self.vw), toolbar_h() + 6, 140, (rh - 12) as u32)
    }
    fn goto_close(&self) -> Rect {
        let rh = bar_row_h();
        Rect::new(mirror_x(self.vw - 38, 28, 0, self.vw), toolbar_h() + (rh - 28) / 2, 28, 28)
    }
    fn bar_hit(&self, mx: i32, my: i32) -> BHit {
        if self.find.is_some() {
            let b = self.bar_rects();
            let opt = |r: Option<Rect>| r.map_or(false, |r| r.contains(mx, my));
            for (r, h) in [(b.query, BHit::Query), (b.case, BHit::Case), (b.word, BHit::Word), (b.prev, BHit::Prev), (b.next, BHit::Next), (b.close, BHit::Close)] {
                if r.contains(mx, my) {
                    return h;
                }
            }
            if opt(b.repl) { return BHit::Repl; }
            if opt(b.one) { return BHit::One; }
            if opt(b.all) { return BHit::All; }
        } else if self.goto.is_some() {
            if self.goto_rect().contains(mx, my) { return BHit::Goto; }
            if self.goto_close().contains(mx, my) { return BHit::Close; }
        }
        BHit::None
    }
    fn doc_name(&self) -> String {
        match self.path.as_deref() {
            Some(p) => String::from(base(p)),
            None => String::from(tr("fd.untitled")),
        }
    }
    fn new_doc(&mut self) {
        self.area.set_text("");
        self.path = None;
        self.crlf = false;
        self.trailing_nl = true;
        self.welcome = None;
        self.set_status("notepad.new_document", None);
    }
    fn push_recent(&mut self, path: &str) {
        self.prefs.recent.retain(|p| p != path);
        self.prefs.recent.insert(0, String::from(path));
        self.prefs.recent.truncate(MAX_RECENT);
        save_prefs(&self.prefs);
    }

    fn load(&mut self, path: &str) -> bool {
        match sys::read_file_all(&cstr(path)) {
            Some(bytes) => {
                let text = String::from_utf8_lossy(&bytes);
                self.crlf = text.contains("\r\n");
                self.trailing_nl = text.ends_with('\n');
                // One trailing newline is implied (written back on save).
                let t = text.strip_suffix("\r\n").or_else(|| text.strip_suffix('\n')).unwrap_or(&text);
                self.area.set_text(t);
                self.path = Some(String::from(path));
                self.welcome = None;
                if let Some(f) = self.find.as_mut() {
                    f.matches.clear();
                    f.cur = None;
                }
                self.set_status("notepad.opened", Some(base(path)));
                self.push_recent(path);
                true
            }
            None => {
                self.set_status("notepad.open_failed", Some(path));
                self.prefs.recent.retain(|p| p != path);
                false
            }
        }
    }

    /// Save to an explicit path (from the Save dialog), adopting it as the document.
    fn save_to(&mut self, path: &str) -> bool {
        let mut text = self.area.text();
        if self.trailing_nl {
            text.push('\n');
        }
        if self.crlf {
            text = text.replace('\n', "\r\n");
        }
        if sys::write_file(&cstr(path), text.as_bytes()) {
            self.path = Some(String::from(path));
            self.area.mark_saved();
            self.welcome = None;
            self.set_status("notepad.saved", Some(base(path)));
            self.push_recent(path);
            true
        } else {
            self.set_status("notepad.save_failed", Some(path));
            false
        }
    }

    fn open_save_dialog(&mut self) {
        let dir = dir_of(self.path.as_deref());
        let name = match self.path.as_deref() {
            Some(p) => String::from(base(p)),
            None => String::from("untitled.txt"),
        };
        self.dialog = Some(FileDialog::save(&dir, &name, TEXT_EXTS));
    }

    /// Run `a` now, or ask about unsaved changes first.
    fn guard(&mut self, a: After) {
        if self.area.modified {
            let title = trf("fd.save_changes", &self.doc_name());
            self.confirm.open_tagged(0, &title, tr("fd.unsaved_body"), &[tr("common.save"), tr("fd.dont_save"), tr("common.cancel")]);
            self.after = Some(a);
        } else {
            self.perform(a);
        }
    }
    fn perform(&mut self, a: After) {
        self.after = None;
        match a {
            After::New => self.new_doc(),
            After::Open => {
                let dir = dir_of(self.path.as_deref());
                self.dialog = Some(FileDialog::open(&dir, TEXT_EXTS));
            }
            After::OpenPath(p) => {
                self.load(&p);
            }
            After::Exit => self.want_exit = true,
        }
    }
    /// The unsaved-changes prompt resolved to button `i`.
    fn on_confirm(&mut self, i: usize) {
        let Some(a) = self.after.clone() else { return };
        match i {
            0 => {
                if let Some(p) = self.path.clone() {
                    if self.save_to(&p) { self.perform(a); } else { self.after = None; }
                } else {
                    self.open_save_dialog(); // `after` runs once the Save As succeeds
                }
            }
            1 => self.perform(a),
            _ => self.after = None,
        }
    }
    fn take_note(&mut self) {
        if self.area.note.take().is_some() {
            self.set_status("notepad.clip_truncated", None);
        }
    }

    // ── Editor preferences ──
    fn apply_style(&mut self) {
        let mut s = if mikro_gui::apptheme::dark() { TextAreaStyle::dark_editor() } else { TextAreaStyle::from_theme(&mikro_gui::apptheme::theme()) };
        let z = self.prefs.zoom;
        s.font_px = ((15 * z + 50) / 100).max(6);
        s.line_h = ((22 * z + 50) / 100).max(9);
        self.area.style = s;
    }
    fn set_zoom(&mut self, z: u32) {
        let z = z.clamp(ZOOM_MIN, ZOOM_MAX);
        if z != self.prefs.zoom {
            self.prefs.zoom = z;
            self.apply_style();
            save_prefs(&self.prefs);
        }
        self.set_status("np.zoom_status", Some(&i18n::fmt().percent(z as i64)));
    }
    /// The wrap cache is keyed by text + size, not font: force a re-measure.
    fn invalidate_layout(&mut self) {
        let b = self.area.bounds;
        self.area.set_bounds(Rect::new(b.x, b.y, b.w + 1, b.h));
        self.area.set_bounds(b);
    }

    // ── Find / replace ──
    fn open_find(&mut self, replace: bool) {
        self.goto = None;
        let sel = self.area.selected_text();
        let (crow, ccol) = self.area.caret();
        let bar = self.find.get_or_insert_with(|| FindBar {
            query: TextInput::new(""),
            repl: TextInput::new(""),
            replace,
            field: 0,
            case: false,
            word: false,
            matches: Vec::new(),
            cur: None,
            anchor: (crow, ccol),
            last_query: String::new(),
        });
        bar.replace = replace;
        if !sel.is_empty() && !sel.contains('\n') {
            bar.query.set_text(&sel);
        }
        bar.field = 0;
        bar.anchor = (crow, ccol);
        bar.query.set_focus(true);
        bar.repl.set_focus(false);
        self.bar_focus = true;
        self.area.set_focus(false);
        self.relayout();
        self.refresh_matches();
    }
    fn close_bars(&mut self) {
        self.find = None;
        self.goto = None;
        self.bar_focus = false;
        self.area.set_focus(true);
        self.relayout();
    }
    fn focus_editor(&mut self) {
        self.bar_focus = false;
        if let Some(f) = self.find.as_mut() {
            f.query.set_focus(false);
            f.repl.set_focus(false);
        }
        if let Some(g) = self.goto.as_mut() {
            g.input.set_focus(false);
        }
        self.area.set_focus(true);
    }
    fn refresh_matches(&mut self) {
        let Some(f) = self.find.as_mut() else { return };
        let q = String::from(f.query.value());
        f.matches = find_all(self.area.lines(), &q, f.case, f.word);
        f.cur = None;
        f.last_query = q;
    }
    /// Select the next (or previous) match after the caret, wrapping around.
    fn find_step(&mut self, forward: bool) -> bool {
        if self.find.is_none() {
            self.open_find(false);
        }
        self.refresh_matches();
        let caret = self.area.caret();
        let has_sel = self.area.has_selection();
        let Some(f) = self.find.as_mut() else { return false };
        let qlen = f.last_query.chars().count();
        if f.last_query.is_empty() {
            return false;
        }
        if f.matches.is_empty() {
            let q = f.last_query.clone();
            self.set_status("np.not_found", Some(&q));
            return true;
        }
        // The selection is a match ending at the caret → step from its start.
        let here = if has_sel && caret.1 >= qlen { f.matches.iter().position(|&m| m == (caret.0, caret.1 - qlen)) } else { None };
        let n = f.matches.len();
        let idx = match (here, forward) {
            (Some(i), true) => (i + 1) % n,
            (Some(i), false) => (i + n - 1) % n,
            (None, true) => f.matches.iter().position(|&m| m >= caret).unwrap_or(0),
            (None, false) => f.matches.iter().rposition(|&m| m < caret).unwrap_or(n - 1),
        };
        let (r, c) = f.matches[idx];
        f.cur = Some(idx);
        select_range(&mut self.area, r, c, qlen);
        self.set_status("notepad.ready", None);
        true
    }
    /// The query changed: search again from where the bar opened.
    fn incremental(&mut self) {
        self.refresh_matches();
        let Some(f) = self.find.as_mut() else { return };
        let qlen = f.last_query.chars().count();
        if f.matches.is_empty() || qlen == 0 {
            let (r, c) = f.anchor;
            self.area.set_caret(r, c);
            if qlen > 0 {
                let q = f.last_query.clone();
                self.set_status("np.not_found", Some(&q));
            }
            return;
        }
        let idx = f.matches.iter().position(|&m| m >= f.anchor).unwrap_or(0);
        let (r, c) = f.matches[idx];
        f.cur = Some(idx);
        select_range(&mut self.area, r, c, qlen);
        self.set_status("notepad.ready", None);
    }
    fn replace_one(&mut self) {
        let Some(f) = self.find.as_ref() else { return };
        let (q, rep, case, word) = (String::from(f.query.value()), String::from(f.repl.value()), f.case, f.word);
        if q.is_empty() {
            return;
        }
        let sel = self.area.selected_text();
        if !sel.is_empty() && same_text(&sel, &q, case) && (!word || {
            let (r, c) = self.area.caret();
            let start = c.saturating_sub(q.chars().count());
            is_word_match(&self.area.lines()[r], start, q.chars().count())
        }) {
            self.area.insert_text(&rep);
        }
        self.find_step(true);
    }
    fn replace_all(&mut self) {
        self.refresh_matches();
        let Some(f) = self.find.as_ref() else { return };
        let (rep, qlen) = (String::from(f.repl.value()), f.last_query.chars().count());
        let matches = f.matches.clone();
        if matches.is_empty() || qlen == 0 {
            if qlen > 0 {
                let q = f.last_query.clone();
                self.set_status("np.not_found", Some(&q));
            }
            return;
        }
        let caret = self.area.caret();
        let has_tab = self.area.lines().iter().any(|l| l.contains('\t'));
        if !has_tab {
            // One undo step: rebuild the text and swap it in.
            let mut out = String::new();
            let mut mi = 0;
            for (li, line) in self.area.lines().iter().enumerate() {
                if li > 0 {
                    out.push('\n');
                }
                let chars: Vec<char> = line.chars().collect();
                let mut c = 0;
                while mi < matches.len() && matches[mi].0 == li {
                    let mc = matches[mi].1;
                    out.extend(chars[c..mc].iter());
                    out.push_str(&rep);
                    c = mc + qlen;
                    mi += 1;
                }
                out.extend(chars[c.min(chars.len())..].iter());
            }
            self.area.select_all();
            self.area.insert_text(&out);
        } else {
            // insert_text would expand the document's tabs: replace in place,
            // last match first so earlier positions stay valid.
            for &(r, c) in matches.iter().rev() {
                select_range(&mut self.area, r, c, qlen);
                self.area.insert_text(&rep);
            }
        }
        self.area.set_caret(caret.0, caret.1);
        self.refresh_matches();
        self.set_status("np.replaced", Some(&i18n::fmt().int(matches.len() as i64)));
    }

    fn open_goto(&mut self) {
        self.find = None;
        let mut g = GotoBar { input: TextInput::new("") };
        g.input.set_text(&i18n::fmt().int(self.area.caret().0 as i64 + 1));
        g.input.set_focus(true);
        self.goto = Some(g);
        self.bar_focus = true;
        self.area.set_focus(false);
        self.relayout();
    }
    fn goto_commit(&mut self) {
        let Some(g) = self.goto.as_ref() else { return };
        let n = parse_num(g.input.value());
        match n {
            Some(n) if n >= 1 && n <= self.area.line_count() => {
                self.area.set_caret(n - 1, 0);
                self.close_bars();
            }
            _ => self.set_status("np.goto_invalid", Some(&i18n::fmt().int(self.area.line_count() as i64))),
        }
    }

    /// Enter in the editor: a newline carrying the current line's indent.
    fn newline_indent(&mut self) -> bool {
        let (r, c) = self.area.caret();
        let indent: String = self.area.lines()[r].chars().take(c).take_while(|ch| *ch == ' ' || *ch == '\t').collect();
        let mut s = String::from("\n");
        s.push_str(&indent);
        self.area.insert_text(&s)
    }
}

fn base(p: &str) -> &str { match p.rfind('/') { Some(i) => &p[i + 1..], None => p } }

fn cstr(p: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(p.len() + 1);
    v.extend_from_slice(p.as_bytes());
    v.push(0);
    v
}

fn num(n: u64) -> String { i18n::fmt().int(n as i64) }

/// A number typed with Western or Arabic-Indic digits.
fn parse_num(s: &str) -> Option<usize> {
    let mut v: usize = 0;
    let mut any = false;
    for ch in s.trim().chars() {
        let d = match ch {
            '0'..='9' => ch as u32 - '0' as u32,
            '\u{660}'..='\u{669}' => ch as u32 - 0x660,
            '\u{6F0}'..='\u{6F9}' => ch as u32 - 0x6F0,
            _ => return None,
        };
        v = v.checked_mul(10)?.checked_add(d as usize)?;
        any = true;
    }
    any.then_some(v)
}

/// "{} of {}" style two-placeholder lookup.
fn tr2(key: &'static str, a: &str, b: &str) -> String {
    tr(key).replacen("{}", a, 1).replacen("{}", b, 1)
}

fn welcome_text() -> String {
    String::from(tr("notepad.welcome1")) + "\n\n" + tr("notepad.welcome2") + "\n" + tr("notepad.welcome3")
}

// ── Search helpers ─────────────────────────────────────────────────────────
fn fold(c: char) -> char { c.to_lowercase().next().unwrap_or(c) }
fn is_word_char(c: char) -> bool { c.is_alphanumeric() || c == '_' }
fn same_text(a: &str, b: &str, case: bool) -> bool {
    if case { a == b } else { a.chars().map(fold).eq(b.chars().map(fold)) }
}
/// Is `[col, col+len)` of `line` a whole word?
fn is_word_match(line: &str, col: usize, len: usize) -> bool {
    let chars: Vec<char> = line.chars().collect();
    let before = col == 0 || !chars.get(col - 1).map_or(false, |&c| is_word_char(c));
    let after = !chars.get(col + len).map_or(false, |&c| is_word_char(c));
    before && after
}
/// Every match of `q` (line, char column), at most 20 000.
fn find_all(lines: &[String], q: &str, case: bool, word: bool) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    if q.is_empty() {
        return out;
    }
    let qc: Vec<char> = q.chars().map(|c| if case { c } else { fold(c) }).collect();
    let m = qc.len();
    for (li, line) in lines.iter().enumerate() {
        let lc: Vec<char> = line.chars().map(|c| if case { c } else { fold(c) }).collect();
        if lc.len() < m {
            continue;
        }
        let mut i = 0;
        while i + m <= lc.len() {
            if lc[i..i + m] == qc[..] && (!word || is_word_match(line, i, m)) {
                out.push((li, i));
                if out.len() >= 20_000 {
                    return out;
                }
                i += m;
            } else {
                i += 1;
            }
        }
    }
    out
}
/// Select `len` chars from (row, col): the TextArea has no selection setter,
/// so the caret is placed and Shift+→ is fed (Shift+← on a right-to-left
/// line, whose arrows follow the visual direction).
fn select_range(area: &mut TextArea, row: usize, col: usize, len: usize) {
    area.set_caret(row, col);
    let rtl = widget::para_is_rtl(&area.lines()[row]);
    let seq: &[u8] = if rtl { b"\x1b[1;2D" } else { b"\x1b[1;2C" };
    let was = area.has_focus();
    area.set_focus(true);
    for _ in 0..len {
        for &b in seq {
            area.on_key(b);
        }
    }
    area.set_focus(was);
}

// ── Pen ──────────────────────────────────────────────────────────────────────
/// Scaled drawing helper; text sizes are base px, scaled by the system text size.
struct Pen<'a> { c: &'a mut Canvas, s: i32 }
impl<'a> Pen<'a> {
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: u32) {
        self.c.fill_rect(x * self.s, y * self.s, (w * self.s).max(0) as u32, (h * self.s).max(0) as u32, col);
    }
    fn rrect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, col: u32) {
        self.c.fill_round_rect_aa(x * self.s, y * self.s, (w * self.s).max(0) as u32, (h * self.s).max(0) as u32, (r * self.s).max(0) as u32, col);
    }
    fn rr(&mut self, r: Rect, rad: i32, col: u32) {
        self.rrect(r.x, r.y, r.w as i32, r.h as i32, rad, col);
    }
    fn measure(&mut self, t: &str, px: i32) -> i32 {
        self.c.measure_text_px(t, (tpx(px as u32) as i32 * self.s).max(1) as u32) / self.s
    }
    /// Text with its top at `y` (callers centre vertically with `th(px)`).
    fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        self.c.draw_text_px(x * self.s, y * self.s, t, col, (tpx(px as u32) as i32 * self.s).max(1) as u32);
    }
    fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px); self.text(cx - w / 2, y, t, col, px);
    }
    fn text_r(&mut self, rx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px); self.text(rx - w, y, t, col, px);
    }
    fn text_in(&mut self, r: Rect, t: &str, col: u32, px: i32) {
        self.text_c(r.x + r.w as i32 / 2, r.y + (r.h as i32 - th(px)) / 2, t, col, px);
    }
    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, col: u32) {
        let s = self.s;
        self.c.stroke_line_aa(x0 * s, y0 * s, x1 * s, y1 * s, (s * 3 / 2).max(1) as u32, col);
    }
}
/// Scaled text height for base size `px`.
fn th(px: i32) -> i32 { tpx(px as u32) as i32 }

/// Is a menu action currently applicable (else it's drawn greyed-out)?
fn act_enabled(st: &State, act: Act) -> bool {
    let a = &st.area;
    match act {
        Act::Undo => a.can_undo(),
        Act::Redo => a.can_redo(),
        Act::Cut => a.has_selection(),
        Act::Copy => a.has_selection() || !a.lines()[a.caret().0].is_empty(),
        Act::ZoomIn => st.prefs.zoom < ZOOM_MAX,
        Act::ZoomOut => st.prefs.zoom > ZOOM_MIN,
        Act::ZoomReset => st.prefs.zoom != 100,
        Act::Noop => false,
        _ => true,
    }
}

/// Chrome under the editor: background, menu bar, status bar. Also measures
/// the menu geometry used for hit-testing.
fn render_chrome(p: &mut Pen, st: &mut State) {
    let (w, h) = (st.vw, st.vh);
    p.rect(0, 0, w, h, BG());
    // Menu bar.
    let tb = toolbar_h();
    p.rect(0, 0, w, tb, TOOLBAR_BG());
    p.rect(0, tb - 1, w, 1, DIVIDER());
    // Titles run from the leading edge (right to left in RTL).
    let rtl = is_rtl();
    let mut x = 8;
    for i in 0..MENU_TITLES.len() {
        let tw = p.measure(tr(MENU_TITLES[i]), 14) + 24;
        let tx = mirror_x(x, tw, 0, w);
        st.titles[i] = (tx, tw);
        x += tw;
    }
    let tpx14 = tpx(14);
    let (s, titles, open, hover) = (p.s, st.titles, st.menu_open, st.title_hover);
    widget::with_scale(p.c, s, |c| {
        for (i, &(tx, tw)) in titles.iter().enumerate() {
            let r = Rect::new(tx, 6, tw as u32, (tb - 12) as u32);
            menu_style::draw_bar_title(c, r, tr(MENU_TITLES[i]), tpx14, FG(), open == i as i32, open < 0 && hover == i as i32);
        }
    });
    // Dropdown widths.
    for m in 0..MENU_TITLES.len() {
        let items = menu_items(st, m);
        let rows = style_rows(st, &items);
        st.menu_w[m] = widget::with_scale(p.c, s, |c| menu_style::width(c, &rows, 230));
    }
    // Document name on the trailing side, • when modified.
    let name = st.doc_name();
    let modified = st.area.modified;
    let title = if modified { String::from("• ") + &name } else { name };
    let col = if modified { FG() } else { MUTED() };
    let ty = (tb - th(14)) / 2;
    if rtl { p.text(16, ty, &title, col, 14); } else { p.text_r(w - 16, ty, &title, col, 14); }

    // Status bar: Ln/Col and the message lead; characters · EOL · UTF-8 · zoom trail.
    let sh = status_h();
    let y = h - sh;
    p.rect(0, y, w, sh, TOOLBAR_BG());
    p.rect(0, y, w, 1, DIVIDER());
    let (row, col) = st.area.caret();
    let pos = trf("notepad.ln", &num(row as u64 + 1)) + ", " + &trf("notepad.col", &num(col as u64 + 1));
    let ty = y + (sh - th(12)) / 2;
    let chars: usize = st.area.lines().iter().map(|l| l.chars().count()).sum::<usize>() + st.area.line_count().saturating_sub(1);
    let segs = [
        trf("np.chars", &num(chars as u64)),
        String::from(if st.crlf { "CRLF" } else { "LF" }),
        String::from("UTF-8"),
        i18n::fmt().percent(st.prefs.zoom as i64),
    ];
    // Trailing segments, laid out from the trailing edge inwards.
    let mut tx = 14;
    for (i, seg) in segs.iter().rev().enumerate() {
        let sw = p.measure(seg, 12);
        let sx = mirror_x(w - tx - sw, sw, 0, w);
        p.text(sx, ty, seg, MUTED(), 12);
        tx += sw;
        if i + 1 < segs.len() {
            tx += 9;
            p.rect(mirror_x(w - tx, 1, 0, w), y + 7, 1, sh - 14, DIVIDER());
            tx += 10;
        }
    }
    let pw = p.measure(&pos, 12);
    p.text(mirror_x(14, pw, 0, w), ty, &pos, MUTED(), 12);
    let msg = st.status_text();
    let mw = p.measure(&msg, 12);
    let room = w - tx - 14 - pw - 28;
    if mw <= room {
        p.text(mirror_x(14 + pw + 24, mw, 0, w), ty, &msg, FAINT(), 12);
    }
}

/// The find / go-to bar (background + buttons; the inputs draw themselves).
fn render_bar(p: &mut Pen, st: &mut State) {
    let bh = st.bar_h();
    if bh == 0 {
        return;
    }
    let (w, y0) = (st.vw, toolbar_h());
    p.rect(0, y0, w, bh, TOOLBAR_BG());
    p.rect(0, y0 + bh - 1, w, 1, DIVIDER());
    let hover = st.bar_hover;
    if st.goto.is_some() {
        st.m_goto = p.measure(tr("np.goto_label"), 12);
        let lw = st.m_goto;
        p.text(mirror_x(12, lw, 0, w), y0 + (bar_row_h() - th(12)) / 2, tr("np.goto_label"), MUTED(), 12);
        let r = st.goto_rect();
        let hint = tr2("np.goto_range", &num(1), &num(st.area.line_count() as u64));
        let hw = p.measure(&hint, 12);
        // The valid range, after the input (its rect is `goto_rect`).
        let hx = 12 + lw + 10 + r.w as i32 + 10;
        p.text(mirror_x(hx, hw, 0, w), y0 + (bar_row_h() - th(12)) / 2, &hint, FAINT(), 12);
        let c = st.goto_close();
        close_glyph(p, c, hover == BHit::Close);
        return;
    }
    let Some(f) = st.find.as_ref() else { return };
    // Measure the variable-width parts for the next layout.
    let count = match (f.matches.len(), f.cur) {
        (0, _) if !f.last_query.is_empty() => String::from(tr("np.no_results")),
        (0, _) => String::new(),
        (n, Some(i)) => tr2("np.match_of", &num(i as u64 + 1), &num(n as u64)),
        (n, None) => trf("np.matches", &num(n as u64)),
    };
    let (case, word, replace, has_results) = (f.case, f.word, f.replace, !f.matches.is_empty() || f.last_query.is_empty());
    st.m_count = p.measure(&count, 12).max(64);
    st.m_one = p.measure(tr("np.replace_one"), 12) + 24;
    st.m_all = p.measure(tr("np.replace_all"), 12) + 24;
    let b = st.bar_rects();
    let toggle = |p: &mut Pen, r: Rect, on: bool, hot: bool, label: &str| {
        p.rr(r, 6, if on { BTN_ON() } else if hot { BTN_HOVER() } else { TOOLBAR_BG() });
        p.text_in(r, label, if on { FG() } else { MUTED() }, 12);
    };
    toggle(p, b.case, case, hover == BHit::Case, "Aa");
    toggle(p, b.word, word, hover == BHit::Word, "W");
    // ‹ previous / › next (chevrons point along the reading direction).
    let rtl = is_rtl();
    for (r, back, hot) in [(b.prev, true, hover == BHit::Prev), (b.next, false, hover == BHit::Next)] {
        if hot {
            p.rr(r, 6, BTN_HOVER());
        }
        let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
        let d = if back != rtl { -1 } else { 1 };
        p.line(cx - 2 * d, cy - 5, cx + 3 * d, cy, FG());
        p.line(cx + 3 * d, cy, cx - 2 * d, cy + 5, FG());
    }
    let cw = p.measure(&count, 12);
    let cr = b.count;
    let cx = if rtl { cr.x + cr.w as i32 - cw } else { cr.x };
    p.text(cx, cr.y + (cr.h as i32 - th(12)) / 2, &count, if has_results { MUTED() } else { DANGER() }, 12);
    close_glyph(p, b.close, hover == BHit::Close);
    if replace {
        for (r, key, hot) in [(b.one, "np.replace_one", hover == BHit::One), (b.all, "np.replace_all", hover == BHit::All)] {
            if let Some(r) = r {
                p.rr(r, 7, if hot { BTN_HOVER() } else { mikro_gui::apptheme::pick(0xE9ECF2, 0x272B37) });
                p.text_in(r, tr(key), FG(), 12);
            }
        }
    }
}

fn close_glyph(p: &mut Pen, r: Rect, hot: bool) {
    if hot {
        p.rr(r, 6, BTN_HOVER());
    }
    let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
    p.line(cx - 5, cy - 5, cx + 5, cy + 5, MUTED());
    p.line(cx + 5, cy - 5, cx - 5, cy + 5, MUTED());
}

/// Item index under (mx,my) in the open dropdown, or -1.
fn dropdown_at(st: &State, mx: i32, my: i32) -> i32 {
    let items = menu_items(st, st.menu_open as usize);
    menu_style::row_at_of(st.menu_rect(), items.iter().map(|r| r.is_none()), mx, my).map_or(-1, |i| i as i32)
}
fn menu_title_at(st: &State, mx: i32, my: i32) -> i32 {
    if my < 0 || my >= toolbar_h() { return -1; }
    for (i, &(x, w)) in st.titles.iter().enumerate() {
        if mx >= x && mx < x + w { return i as i32; }
    }
    -1
}

fn render_dropdown(canvas: &mut Canvas, st: &State) {
    let items = menu_items(st, st.menu_open as usize);
    let rows = style_rows(st, &items);
    let card = st.menu_rect();
    let pal = menu_style::MenuPalette::system(mikro_gui::apptheme::dark());
    let hot = st.menu_hover;
    widget::with_scale(canvas, ds(), |c| menu_style::draw(c, card, &rows, hot, &pal));
}

fn render_about(p: &mut Pen, w: i32, h: i32) {
    let dw = 400.max(th(13) * 26).min(w - 24); let dh = 200 + (th(13) - 13) * 6;
    let dx = (w - dw) / 2; let dy = (h - dh) / 2;
    p.rrect(dx, dy, dw, dh, 12, MENU_CARD());
    let mut y = dy + 26;
    p.text_c(w / 2, y, tr("notepad.about_name"), FG(), 18);
    y += th(18) + 14;
    p.text_c(w / 2, y, tr("notepad.about_desc"), MUTED(), 13);
    y += th(13) + 10;
    p.text_c(w / 2, y, &trf("notepad.about_version", &i18n::fmt().digits("1.2")), MUTED(), 13);
    y += th(13) + 10;
    p.text_c(w / 2, y, tr("notepad.about_features"), FAINT(), 12);
    let bh = 30.max(th(13) + 14);
    p.rrect(w / 2 - 44, dy + dh - bh - 16, 88, bh, 8, ACCENT());
    p.text_c(w / 2, dy + dh - bh - 16 + (bh - th(13)) / 2, tr("common.ok"), 0xFFFFFF, 13);
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    mikro_gui::apptheme::init();
    sys::debug(b"[notepad] starting (text editor)");

    // Shared-memory surface sized to the whole SCREEN once (`sw` is the row
    // stride). The window content lives in its top-left sub-region; a RESIZE just
    // changes that sub-region — no new SHM, so no leaked kernel frames on resize.
    let (sw, sh) = match sys::fb_info() {
        Some(i) => (i.width.max(W), i.height.max(H)),
        None => (1024u32, 768u32),
    };
    if (sw as u64 * 2) * (sh as u64 * 2) * 4 > SS_CANVAS_BUDGET {
        SS_FACTOR.store(1, core::sync::atomic::Ordering::Relaxed);
    }
    let shm = sys::shm_create((sw * sh * 4) as usize);
    if shm <= 0 { return 1; }
    let map = match sys::shm_attach(shm as u64) { Some(m) => m, None => return 1 };
    let shm_px = unsafe { core::slice::from_raw_parts_mut(map.ptr as *mut u32, (sw * sh) as usize) };

    let mut server = 0u64;
    for _ in 0..3000 {
        server = sys::display_server_pid();
        if server != 0 { break; }
        sys::sleep(1);
    }
    if server == 0 { return 1; }
    // The window title stays "Notepad": the compositor matches it to the dock entry.
    // KEYEV delivery: real key codes + modifiers (zoom chords, F3, Shift+Enter…).
    let mut phys = ((W * us() as u32).min(sw), (H * us() as u32).min(sh));
    let reg = wsproto::register_ex(phys.0 as u16, phys.1 as u16, sw as u16, shm as u64, b"Notepad", wsproto::REG_KEY_EVENTS, 0);
    sys::display_send_to(server, reg.as_slice());

    let mut window_id = 0u32;
    let mut buf = [0u8; 512]; // room for drag-and-drop payload chunks
    let mut dropped: Vec<u8> = Vec::new();
    for _ in 0..3000 {
        let (n, _from) = sys::msgrecv_from_server(&mut buf);
        if n > 0 && wsproto::tag(&buf[..n]) == wsproto::REGISTERED {
            window_id = wsproto::parse_window_id(&buf[..n]);
            break;
        }
        sys::sleep(1);
    }

    // Reserve the canvas at the full surface size, then shrink to the window:
    // `Canvas::resize` keeps the capacity, so a later maximize never reallocates.
    let mut canvas = Canvas::new(sw * ss() as u32, sh * ss() as u32);
    canvas.resize(phys.0 * ss() as u32, phys.1 * ss() as u32);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    // Per-glyph fallback faces (Arabic, …) for chars Noto Sans lacks.
    canvas.load_fallback_fonts();

    let prefs = load_prefs();
    let mut area = TextArea::new();
    area.wrap = prefs.wrap;
    area.gutter = prefs.gutter;
    let welcome = welcome_text();
    area.set_text(&welcome);
    area.set_focus(true);
    let mut pointer = sys::PointerShape::new();
    let mut st = State {
        area,
        path: None,
        crlf: false,
        trailing_nl: true,
        menu_open: -1, menu_hover: -1, title_hover: -1,
        titles: [(8, 60); 5],
        menu_w: [230; 5],
        about: false, want_exit: false,
        dialog: None,
        confirm: Dialog::new("", "", &[tr("common.ok")]),
        after: None,
        status: ("notepad.ready", None),
        welcome: Some(welcome),
        vw: phys.0 as i32 / us(), vh: phys.1 as i32 / us(),
        prefs,
        find: None,
        goto: None,
        bar_focus: false,
        bar_hover: BHit::None,
        m_one: 90, m_all: 110, m_count: 64, m_goto: 80,
        mono_loaded: false,
        mods: 0,
    };
    st.apply_style();
    st.relayout();

    // File to open at startup: argv[1], else the file manager's handoff file.
    if let Some(path) = startup_path(argc, argv) {
        st.load(&path);
    }

    let mut redraw = |canvas: &mut Canvas, st: &mut State| {
        // The monospace face loads on first use.
        if st.prefs.mono && !st.mono_loaded {
            st.mono_loaded = true;
            match sys::read_file_all(MONO_FONT).and_then(|b| ttf::Ttf::load(&b)) {
                Some(f) => canvas.set_alt_ttf(f),
                None => st.prefs.mono = false,
            }
            st.invalidate_layout();
        }
        { let mut p = Pen { c: canvas, s: ds() }; render_chrome(&mut p, st); render_bar(&mut p, st); }
        st.relayout();
        let theme = mikro_gui::apptheme::theme();
        widget::with_scale(canvas, ds(), |c| {
            let mut ctx = DrawCtx { canvas: c, theme: &theme };
            if let Some(f) = st.find.as_mut() {
                f.query.draw(&mut ctx);
                if f.replace { f.repl.draw(&mut ctx); }
            }
            if let Some(g) = st.goto.as_mut() {
                g.input.draw(&mut ctx);
            }
            // The editor text in the chosen face.
            let mono = st.prefs.mono && ctx.canvas.swap_alt_ttf();
            st.area.draw(&mut ctx);
            if mono { ctx.canvas.swap_alt_ttf(); }
        });
        if st.menu_open >= 0 { render_dropdown(canvas, st); }
        if st.about { let mut p = Pen { c: canvas, s: ds() }; render_about(&mut p, st.vw, st.vh); }
        if st.confirm.is_open() {
            st.confirm.set_bounds(Rect::new(0, 0, st.vw as u32, st.vh as u32));
            widget::with_scale(canvas, ds(), |c| {
                let mut ctx = DrawCtx { canvas: c, theme: &theme };
                st.confirm.draw_overlay(&mut ctx);
            });
        }
        // The file dialog draws straight onto the canvas (own scaled helper),
        // floating over the editor.
        if let Some(d) = st.dialog.as_mut() {
            d.render(canvas, ds(), st.vw, st.vh);
        }
        // Diff-resolve into the SHM (row stride `sw`): write + COMMIT only the row
        // span that actually changed; identical frames skip the commit.
        if let Some((y0, y1)) = canvas.resolve_downsample_diff(ss() as u32, shm_px, sw) {
            sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, (st.vw * us()) as u16, (y1 - y0) as u16).as_slice());
        }
    };
    redraw(&mut canvas, &mut st);

    loop {
        let mut dirty = false;
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 { break; }
            match wsproto::tag(&buf[..n]) {
                wsproto::KEY => {
                    let (_wid, bytes) = wsproto::parse_key(&buf[..n]);
                    for &b in bytes {
                        if feed_byte(&mut st, b) { dirty = true; }
                    }
                }
                wsproto::KEYEV => {
                    let (_wid, k) = wsproto::parse_keyev(&buf[..n]);
                    st.mods = k.mods;
                    if k.down() {
                        if handle_keyev(&mut st, &k) {
                            dirty = true;
                        } else {
                            // A KEYEV client gets no KEY messages: anything the
                            // chord handler didn't take is typed as its bytes.
                            for &b in &k.bytes[..(k.len as usize).min(k.bytes.len())] {
                                if feed_byte(&mut st, b) { dirty = true; }
                            }
                        }
                    }
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, btn) = wsproto::parse_mouse(&buf[..n]);
                    let (x, y) = (mx as i32 / us(), my as i32 / us());
                    if handle_mouse(&mut st, kind, x, y, btn) { dirty = true; }
                    // I-beam over the text area / fields (sent only on change).
                    if kind == wsproto::MOUSE_MOVE || kind == wsproto::MOUSE_PRESS || kind == wsproto::MOUSE_RELEASE {
                        pointer.set(server, window_id, cursor_at(&st, x, y));
                    }
                }
                // A file dropped onto the window opens in it.
                wsproto::DND_PAYLOAD => {
                    if dropped.len() < wsproto::DND_MAX { dropped.extend_from_slice(wsproto::parse_dnd_chunk(&buf[..n])); }
                }
                wsproto::DND_DROP => {
                    if let Some(p) = wsproto::dnd_paths(&core::mem::take(&mut dropped)).into_iter().next() {
                        if st.dialog.is_none() && !st.confirm.is_open() {
                            st.menu_open = -1;
                            st.guard(After::OpenPath(p));
                            dirty = true;
                        }
                    }
                }
                wsproto::SCROLL => {
                    let (_wid, _x, _y, delta) = wsproto::parse_scroll(&buf[..n]);
                    if let Some(d) = st.dialog.as_mut() {
                        if d.on_scroll(delta) { dirty = true; }
                    } else if !st.confirm.is_open() && !st.about {
                        // Scroll the editor wherever the wheel is over the window.
                        let r = st.area.bounds;
                        let ev = EventCtx::wheel_at(r.x + 1, r.y + 1, delta as i32);
                        if st.area.on_event(&ev) != WidgetEvent::None { dirty = true; }
                    }
                }
                wsproto::RESIZE => {
                    // Maximize / resize-drag end: re-lay out at the new size (clamped
                    // to what the surface holds).
                    let (_wid, rw, rh) = wsproto::parse_resize(&buf[..n]);
                    let (nw, nh) = wsproto::clamp_resize(rw, rh, sw, sh);
                    if (nw, nh) != phys {
                        phys = (nw, nh);
                        canvas.resize(nw * ss() as u32, nh * ss() as u32);
                        st.vw = nw as i32 / us();
                        st.vh = nh as i32 / us();
                        st.relayout();
                        redraw(&mut canvas, &mut st);
                        // The diff-commit only covers rows whose pixels changed;
                        // the compositor needs the whole new area once.
                        sys::display_send_to(server, wsproto::commit(window_id, 0, 0, nw as u16, nh as u16).as_slice());
                    }
                }
                wsproto::CLOSEREQ => {
                    // Ask about unsaved changes instead of exiting outright.
                    if !st.confirm.is_open() && st.dialog.is_none() {
                        st.menu_open = -1;
                        st.about = false;
                        st.guard(After::Exit);
                        dirty = true;
                    }
                }
                _ => {}
            }
        }
        // A lone Esc in the file dialog resolves after a short delay; it also
        // decodes thumbnails (one per call).
        if let Some(o) = st.dialog.as_mut().map(|d| d.tick()) {
            if apply_outcome(&mut st, o) { dirty = true; }
        }
        if st.want_exit {
            sys::display_send_to(server, wsproto::close(window_id).as_slice());
            let _ = sys::shm_detach(shm as u64);
            sys::exit(0);
        }
        if mikro_gui::apptheme::poll() {
            st.vw = phys.0 as i32 / us();
            st.vh = phys.1 as i32 / us();
            st.apply_style();
            st.relayout();
            // The language may have changed: swap an untouched welcome text.
            if let Some(w) = st.welcome.take() {
                if st.path.is_none() && !st.area.modified && st.area.text() == w {
                    let nw = welcome_text();
                    if nw != w { st.area.set_text(&nw); }
                    st.welcome = Some(nw);
                }
            }
            dirty = true;
        }
        if dirty { redraw(&mut canvas, &mut st); }
        sys::sleep(1);
    }
}

/// The path to open at launch: `argv[1]` if given, else the contents of the
/// `/tmp/.open-notepad` handoff file (consumed: it is unlinked after reading).
fn startup_path(argc: usize, argv: *const *const u8) -> Option<String> {
    if argc >= 2 && !argv.is_null() {
        // SAFETY: the SysV entry stack gives `argc` valid NUL-terminated strings.
        let p = unsafe { *argv.add(1) };
        if !p.is_null() {
            let mut n = 0usize;
            while n < 4096 && unsafe { *p.add(n) } != 0 { n += 1; }
            let bytes = unsafe { core::slice::from_raw_parts(p, n) };
            if let Ok(s) = core::str::from_utf8(bytes) {
                let s = s.trim();
                if !s.is_empty() { return Some(String::from(s)); }
            }
        }
    }
    let bytes = sys::read_file(OPEN_HANDOFF)?;
    sys::unlink(OPEN_HANDOFF);
    let s = String::from_utf8_lossy(&bytes);
    let s = s.trim_matches(|c: char| c == '\0' || c.is_whitespace());
    if s.is_empty() { None } else { Some(String::from(s)) }
}

/// The directory to open a dialog in: the current document's folder, else
/// "" (the dialog then starts in the last folder it showed, or home).
fn dir_of(path: Option<&str>) -> String {
    match path {
        Some(p) => {
            let t = p.trim_end_matches('/');
            match t.rfind('/') {
                Some(0) | None => String::from("/"),
                Some(i) => String::from(&t[..i]),
            }
        }
        None => String::new(),
    }
}

/// Apply a file-dialog outcome to the editor. Returns whether a repaint is needed.
fn apply_outcome(st: &mut State, out: Outcome) -> bool {
    match out {
        Outcome::Pending(repaint) => repaint,
        Outcome::Cancel => {
            st.dialog = None;
            st.after = None; // a Save As behind the unsaved prompt was abandoned
            true
        }
        Outcome::Accept(path) => {
            let save = st.dialog.as_ref().map(|d| d.is_save()).unwrap_or(false);
            st.dialog = None;
            if save {
                if st.save_to(&path) {
                    if let Some(a) = st.after.clone() { st.perform(a); }
                } else {
                    st.after = None;
                }
            } else {
                st.load(&path);
            }
            true
        }
    }
}

fn do_action(st: &mut State, act: Act) {
    match act {
        Act::New => st.guard(After::New),
        Act::Open => st.guard(After::Open),
        Act::Save => {
            // Save to the current path if there is one, else prompt with Save As.
            match st.path.clone() {
                Some(p) => { st.save_to(&p); }
                None => st.open_save_dialog(),
            }
        }
        Act::SaveAs => st.open_save_dialog(),
        Act::Recent(i) => {
            if let Some(p) = st.prefs.recent.get(i).cloned() {
                st.guard(After::OpenPath(p));
            }
        }
        Act::ClearRecent => {
            st.prefs.recent.clear();
            save_prefs(&st.prefs);
        }
        Act::Exit => st.guard(After::Exit),
        Act::Undo => { st.area.undo(); }
        Act::Redo => { st.area.redo(); }
        Act::Cut => { st.area.cut(); st.take_note(); }
        Act::Copy => { st.area.copy(); st.take_note(); }
        Act::Paste => { st.area.paste(); }
        Act::SelectAll => st.area.select_all(),
        Act::Find => st.open_find(false),
        Act::Replace => st.open_find(true),
        Act::FindNext => { st.find_step(true); }
        Act::FindPrev => { st.find_step(false); }
        Act::GotoLine => st.open_goto(),
        Act::WordWrap => {
            st.area.wrap = !st.area.wrap;
            st.prefs.wrap = st.area.wrap;
            save_prefs(&st.prefs);
            st.set_status(if st.area.wrap { "notepad.wrap_on" } else { "notepad.wrap_off" }, None);
        }
        Act::LineNumbers => {
            st.area.gutter = !st.area.gutter;
            st.prefs.gutter = st.area.gutter;
            save_prefs(&st.prefs);
        }
        Act::ZoomIn => { let z = st.prefs.zoom + 10; st.set_zoom(z); }
        Act::ZoomOut => { let z = st.prefs.zoom.saturating_sub(10); st.set_zoom(z); }
        Act::ZoomReset => st.set_zoom(100),
        Act::FontUi | Act::FontMono => {
            let mono = act == Act::FontMono;
            if mono != st.prefs.mono {
                st.prefs.mono = mono;
                save_prefs(&st.prefs);
                st.invalidate_layout();
            }
        }
        Act::AutoIndent => {
            st.prefs.indent = !st.prefs.indent;
            save_prefs(&st.prefs);
        }
        Act::Tab(n) => {
            st.prefs.tab = n;
            save_prefs(&st.prefs);
        }
        Act::EolLf | Act::EolCrlf => {
            let crlf = act == Act::EolCrlf;
            if crlf != st.crlf {
                st.crlf = crlf;
                // A line-ending change is an unsaved change.
                st.area.modified = true;
            }
        }
        Act::About => st.about = true,
        Act::Noop => {}
    }
}

/// Run the hovered dropdown row (if enabled) and close the menu.
fn activate_menu_row(st: &mut State, row: i32) -> bool {
    let menu = st.menu_open.max(0) as usize;
    let items = menu_items(st, menu);
    let Some(Some(it)) = usize::try_from(row).ok().and_then(|r| items.get(r)) else { return false };
    let act = it.act;
    if !act_enabled(st, act) {
        return false;
    }
    st.menu_open = -1;
    st.menu_hover = -1;
    do_action(st, act);
    true
}

/// Returns true if a redraw is needed.
fn handle_mouse(st: &mut State, kind: u8, mx: i32, my: i32, btn: u8) -> bool {
    // Right/middle edges have their own kinds — Notepad has no context menu.
    if kind == wsproto::MOUSE_AUX_PRESS || kind == wsproto::MOUSE_AUX_RELEASE {
        return false;
    }
    if st.confirm.is_open() {
        let ev = EventCtx::from_ws_mouse(kind, mx, my, btn);
        return match st.confirm.on_event(&ev) {
            WidgetEvent::Selected(i) => { st.on_confirm(i); true }
            WidgetEvent::None => false,
            _ => true,
        };
    }
    if st.about {
        if kind == wsproto::MOUSE_PRESS { st.about = false; return true; }
        return false;
    }
    if st.dialog.is_some() {
        let (vw, vh) = (st.vw, st.vh);
        let shift = st.mods & sys::KMOD_SHIFT != 0;
        let out = st.dialog.as_mut().map(|d| d.on_mouse_mods(kind, mx, my, vw, vh, shift));
        return out.map_or(false, |o| apply_outcome(st, o));
    }
    if st.menu_open >= 0 {
        return match kind {
            wsproto::MOUSE_MOVE => {
                let mut dirty = false;
                let t = menu_title_at(st, mx, my);
                if t >= 0 && t != st.menu_open { st.menu_open = t; st.menu_hover = -1; dirty = true; }
                let h = dropdown_at(st, mx, my);
                if h != st.menu_hover { st.menu_hover = h; dirty = true; }
                dirty
            }
            wsproto::MOUSE_PRESS => {
                let t = menu_title_at(st, mx, my);
                if t >= 0 {
                    st.menu_open = if t == st.menu_open { -1 } else { t };
                    st.menu_hover = -1;
                } else {
                    let h = dropdown_at(st, mx, my);
                    if h >= 0 {
                        activate_menu_row(st, h);
                    } else if !st.menu_rect().contains(mx, my) {
                        st.menu_open = -1; st.menu_hover = -1; // click outside → close
                    }
                }
                true
            }
            _ => false,
        };
    }
    let mut dirty = false;
    if kind == wsproto::MOUSE_MOVE {
        let t = menu_title_at(st, mx, my);
        if t != st.title_hover { st.title_hover = t; dirty = true; }
        let b = st.bar_hit(mx, my);
        if b != st.bar_hover { st.bar_hover = b; dirty = true; }
    }
    if kind == wsproto::MOUSE_PRESS {
        let t = menu_title_at(st, mx, my);
        if t >= 0 {
            st.menu_open = t; st.menu_hover = -1;
            return true;
        }
        let bh = st.bar_h();
        if bh > 0 && my >= toolbar_h() && my < toolbar_h() + bh {
            return bar_press(st, kind, mx, my, btn);
        }
        // Presses outside the text area (status bar) don't reach it.
        if !st.area.bounds.contains(mx, my) {
            return dirty;
        }
        st.focus_editor();
    }
    // Drags / releases also reach a bar input (text selection in it).
    if st.bar_focus {
        let ev = EventCtx::from_ws_mouse(kind, mx, my, btn);
        if let Some(f) = st.find.as_mut() {
            let inp = if f.field == 1 { &mut f.repl } else { &mut f.query };
            if inp.on_event(&ev) != WidgetEvent::None { dirty = true; }
        } else if let Some(g) = st.goto.as_mut() {
            if g.input.on_event(&ev) != WidgetEvent::None { dirty = true; }
        }
        return dirty;
    }
    let ev = EventCtx::from_ws_mouse(kind, mx, my, btn);
    if kind == wsproto::MOUSE_PRESS {
        return editor_press(st, &ev) || dirty;
    }
    let r = st.area.on_event(&ev);
    st.area.set_focus(true); // the editor is the focus target outside the bars
    dirty || r != WidgetEvent::None
}

/// A left press in the text area: place the caret (and arm a drag), Shift
/// extends the selection from the caret, a double-click selects the word,
/// a triple-click the line (all in `TextArea::press_at`).
fn editor_press(st: &mut State, ev: &EventCtx) -> bool {
    let shift = st.mods & sys::KMOD_SHIFT != 0 && st.area.has_focus();
    st.area.press_at(ev.mx, ev.my, shift);
    st.area.set_focus(true);
    true
}

/// The pointer shape at (`mx`, `my`): the I-beam over the text area, the
/// find / go-to inputs and the file dialog's name fields; else the arrow.
fn cursor_at(st: &State, mx: i32, my: i32) -> u8 {
    use wsproto::{CURSOR_ARROW, CURSOR_TEXT};
    if st.confirm.is_open() {
        return sys::cursor_wire(st.confirm.cursor_hint(mx, my));
    }
    if st.about || st.menu_open >= 0 {
        return CURSOR_ARROW;
    }
    if let Some(d) = st.dialog.as_ref() {
        return if d.is_text_at(mx, my, st.vw, st.vh) { CURSOR_TEXT } else { CURSOR_ARROW };
    }
    match st.bar_hit(mx, my) {
        BHit::Query | BHit::Repl | BHit::Goto => CURSOR_TEXT,
        BHit::None if st.area.cursor_hint(mx, my) == widget::CursorKind::Text => CURSOR_TEXT,
        _ => CURSOR_ARROW,
    }
}

/// A press inside the find / go-to bar.
fn bar_press(st: &mut State, kind: u8, mx: i32, my: i32, btn: u8) -> bool {
    let _ = (kind, btn);
    let hit = st.bar_hit(mx, my);
    let shift = st.mods & sys::KMOD_SHIFT != 0;
    match hit {
        BHit::Query | BHit::Repl => {
            st.bar_focus = true;
            st.area.set_focus(false);
            if let Some(f) = st.find.as_mut() {
                f.field = if hit == BHit::Repl { 1 } else { 0 };
                f.query.set_focus(false);
                f.repl.set_focus(false);
                let inp = if f.field == 1 { &mut f.repl } else { &mut f.query };
                inp.press_at(mx, my, shift);
            }
        }
        BHit::Goto => {
            st.bar_focus = true;
            st.area.set_focus(false);
            if let Some(g) = st.goto.as_mut() { g.input.press_at(mx, my, shift); }
        }
        BHit::Case | BHit::Word => {
            if let Some(f) = st.find.as_mut() {
                if hit == BHit::Case { f.case = !f.case; } else { f.word = !f.word; }
            }
            st.incremental();
        }
        BHit::Prev => { st.find_step(false); }
        BHit::Next => { st.find_step(true); }
        BHit::One => st.replace_one(),
        BHit::All => st.replace_all(),
        BHit::Close => st.close_bars(),
        BHit::None => {}
    }
    true
}

/// Menu keyboard navigation (an open dropdown takes the keyboard).
fn menu_nav(st: &mut State, code: u8) -> bool {
    let n = MENU_TITLES.len() as i32;
    match code {
        sys::KEY_ESC => { st.menu_open = -1; st.menu_hover = -1; }
        sys::KEY_UP | sys::KEY_DOWN => {
            let items = menu_items(st, st.menu_open as usize);
            let flags: Vec<bool> = items.iter().map(|r| r.as_ref().map_or(false, |m| act_enabled(st, m.act))).collect();
            st.menu_hover = menu_style::step(&flags, st.menu_hover, if code == sys::KEY_UP { -1 } else { 1 });
        }
        sys::KEY_LEFT | sys::KEY_RIGHT => {
            let fwd = (code == sys::KEY_RIGHT) != is_rtl();
            st.menu_open = (st.menu_open + if fwd { 1 } else { n - 1 }) % n;
            st.menu_hover = -1;
        }
        sys::KEY_ENTER | sys::KEY_SPACE => {
            let h = st.menu_hover;
            activate_menu_row(st, h);
        }
        _ => return false,
    }
    true
}

/// A KEYEV key-down. Chords without a byte form (zoom, F3, Shift+F3,
/// Ctrl+Shift+S, F10) and the bars' Enter / Tab / Esc are handled here;
/// everything else goes through the byte path.
fn handle_keyev(st: &mut State, k: &sys::KeyEvent) -> bool {
    let ctrl = k.mods & sys::KMOD_CTRL != 0;
    let shift = k.mods & sys::KMOD_SHIFT != 0;
    // The file dialog and the unsaved prompt take the full key-event model
    // (field editing with Shift / Ctrl / Alt, word deletes, undo / redo).
    if st.dialog.is_some() {
        if let Some(o) = st.dialog.as_mut().map(|d| d.key_event(k)) {
            apply_outcome(st, o);
        }
        return true;
    }
    if st.confirm.is_open() {
        st.confirm.key_event(k);
        if let Some(i) = st.confirm.take_choice() { st.on_confirm(i); }
        return true;
    }
    let modal = st.about;
    if !modal {
        if st.menu_open >= 0 {
            return menu_nav(st, k.code);
        }
        let ch = if k.ch != 0 { k.ch } else if k.len > 0 { k.bytes[0] as u32 } else { 0 };
        let letter = |c: u8| k.code == sys::KEY_A + (c - b'a');
        if k.code == sys::KEY_F1 + 2 {
            do_action(st, if shift { Act::FindPrev } else { Act::FindNext });
            return true;
        }
        if k.code == sys::KEY_F1 + 9 {
            st.menu_open = 0;
            st.menu_hover = -1;
            let items = menu_items(st, 0);
            let flags: Vec<bool> = items.iter().map(|r| r.as_ref().map_or(false, |m| act_enabled(st, m.act))).collect();
            st.menu_hover = menu_style::step(&flags, -1, 1);
            return true;
        }
        if ctrl {
            if k.code == sys::KEY_0 { do_action(st, Act::ZoomReset); return true; }
            if ch == '=' as u32 || ch == '+' as u32 { do_action(st, Act::ZoomIn); return true; }
            if ch == '-' as u32 || ch == 0x1f { do_action(st, Act::ZoomOut); return true; }
            if shift && letter(b's') { do_action(st, Act::SaveAs); return true; }
            if shift && letter(b'z') && !st.bar_focus { do_action(st, Act::Redo); return true; }
        }
        if st.bar_focus {
            match k.code {
                sys::KEY_ESC => { st.close_bars(); return true; }
                sys::KEY_ENTER => {
                    if st.goto.is_some() {
                        st.goto_commit();
                    } else if st.find.as_ref().map_or(false, |f| f.field == 1) {
                        st.replace_one();
                    } else {
                        st.find_step(!shift);
                    }
                    return true;
                }
                sys::KEY_TAB => {
                    if let Some(f) = st.find.as_mut() {
                        if f.replace {
                            f.field ^= 1;
                            f.query.set_focus(f.field == 0);
                            f.repl.set_focus(f.field == 1);
                        }
                    }
                    return true;
                }
                _ => {}
            }
            // The bar inputs take the full editing model (Shift / Ctrl / Alt
            // arrows, Home / End, word deletes, clipboard, undo); the app's
            // Ctrl+letter commands still reach the byte path.
            let app_chord = ctrl && [b'n', b'o', b's', b'q', b'f', b'r', b'g'].iter().any(|&c| letter(c));
            if !app_chord {
                if let Some(f) = st.find.as_mut() {
                    let inp = if f.field == 1 { &mut f.repl } else { &mut f.query };
                    if inp.key_event(k).handled() {
                        if f.query.value() != f.last_query { st.incremental(); }
                        return true;
                    }
                } else if let Some(g) = st.goto.as_mut() {
                    if g.input.key_event(k).handled() { return true; }
                }
            }
        } else {
            match k.code {
                // Esc in the editor closes an open bar.
                sys::KEY_ESC => {
                    if st.find.is_some() || st.goto.is_some() { st.close_bars(); return true; }
                    return false;
                }
                sys::KEY_ENTER if !ctrl && st.prefs.indent => {
                    st.welcome = None;
                    return st.newline_indent();
                }
                sys::KEY_TAB if !ctrl => {
                    let spaces: String = core::iter::repeat(' ').take(st.prefs.tab as usize).collect();
                    st.welcome = None;
                    return st.area.insert_text(&spaces);
                }
                _ => {}
            }
            if let Some(r) = editor_word_key(st, k) {
                return r;
            }
        }
    }
    let mut dirty = false;
    for &b in k.text() {
        if feed_byte(st, b) { dirty = true; }
    }
    dirty
}

/// Word keys — Ctrl/Alt+Left / Right jump words (Shift extends),
/// Ctrl/Alt+Backspace / Delete delete a word — through the TextArea's
/// key-event model.
fn editor_word_key(st: &mut State, k: &sys::KeyEvent) -> Option<bool> {
    let ctrl = k.mods & sys::KMOD_CTRL != 0;
    let alt = k.mods & sys::KMOD_ALT != 0;
    let shift = k.mods & sys::KMOD_SHIFT != 0;
    if !(ctrl || alt) {
        return None;
    }
    st.area.set_focus(true);
    match k.code {
        sys::KEY_LEFT | sys::KEY_RIGHT if alt && !ctrl => Some(st.area.key_event(k)),
        sys::KEY_BACKSPACE | sys::KEY_DELETE if !shift => {
            if st.area.key_event(k) {
                st.welcome = None;
                if let Some(f) = st.find.as_mut() { f.cur = None; }
            }
            st.take_note();
            Some(true)
        }
        _ => None,
    }
}

/// One input byte: to the file dialog when it is open, else the app.
fn feed_byte(st: &mut State, b: u8) -> bool {
    match st.dialog.as_mut().map(|d| d.on_key(b)) {
        Some(o) => apply_outcome(st, o),
        None => handle_key(st, b),
    }
}

/// Returns true if a redraw is needed.
fn handle_key(st: &mut State, b: u8) -> bool {
    if st.confirm.is_open() {
        st.confirm.on_key(b);
        if let Some(i) = st.confirm.take_choice() { st.on_confirm(i); }
        return true;
    }
    if st.about {
        if matches!(b, 0x1b | b'\r' | b'\n' | b' ') { st.about = false; return true; }
        return false;
    }
    if st.menu_open >= 0 {
        if b == 0x1b { st.menu_open = -1; st.menu_hover = -1; return true; }
        return false;
    }
    match b {
        0x0e => { do_action(st, Act::New); return true; }   // Ctrl+N
        0x0f => { do_action(st, Act::Open); return true; }  // Ctrl+O
        0x13 => { do_action(st, Act::Save); return true; }  // Ctrl+S
        0x11 => { do_action(st, Act::Exit); return true; }  // Ctrl+Q
        0x06 => { do_action(st, Act::Find); return true; }  // Ctrl+F
        0x12 => { do_action(st, Act::Replace); return true; } // Ctrl+R
        0x07 => { do_action(st, Act::GotoLine); return true; } // Ctrl+G
        _ => {}
    }
    if st.bar_focus {
        if let Some(f) = st.find.as_mut() {
            let inp = if f.field == 1 { &mut f.repl } else { &mut f.query };
            if b == b'\r' || b == b'\n' {
                return false;
            }
            let r = inp.on_key(b);
            let changed = f.query.value() != f.last_query;
            if changed {
                st.incremental();
            }
            return r || changed;
        }
        if let Some(g) = st.goto.as_mut() {
            if b == b'\r' || b == b'\n' {
                st.goto_commit();
                return true;
            }
            return g.input.on_key(b);
        }
    }
    st.area.set_focus(true);
    let r = st.area.on_key(b);
    if r {
        st.welcome = None;
        if let Some(f) = st.find.as_mut() {
            // The text changed under the match list.
            f.cur = None;
        }
    }
    st.take_note();
    r
}
