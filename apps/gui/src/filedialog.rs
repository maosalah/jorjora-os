//! Reusable Open/Save file dialog (a modal) for GUI apps and the in-process
//! Settings window.
//!
//! Self-contained: it browses the filesystem (readdir + stat), and renders
//! itself onto a `Canvas` at a given scale (`s`: logical → canvas px) into
//! whatever `w`×`h` logical area it is given, degrading gracefully when that
//! is small (the sidebar, columns, preview pane and hidden-files toggle drop
//! out in turn). Drive it by forwarding keys/mouse and acting on the
//! [`Outcome`]; call [`FileDialog::tick`] every loop iteration while it is open
//! (it resolves a lone Esc and decodes image thumbnails, one per call).
//!
//! Features: a places sidebar (Home, Desktop, Documents, Pictures, Downloads
//! when they exist, Root, mounted volumes under `/Volumes`), a path bar with
//! clickable segments plus Back / Up / New Folder, a list with icon, name,
//! size and modification date (click a header to sort, again to reverse), a
//! file-type filter dropdown ("Images (png, jpg, …)", "Text files (…)", "All
//! files"), show/hide hidden files, a filename field with extension handling
//! and an overwrite confirmation in Save mode, image thumbnails + a preview
//! pane while the filter is images (decoded lazily, cached, bounded, huge
//! files skipped), double-click to open, and the last folder shown is
//! remembered for the process (a dialog opened with an empty `dir` starts
//! there).
//!
//! Keys: ↑/↓ (PgUp/PgDn, Home/End in the list) walk the list; Enter opens a
//! folder / accepts; Backspace in the list goes up; typing in the list jumps
//! to the first name with that prefix; Tab / Shift+Tab move between the list
//! and the name field; ←/→/Home/End/Delete/Backspace edit the field; Ctrl+V
//! pastes; Ctrl+N creates a folder. A lone Esc closes the topmost layer (the
//! overwrite / new-folder prompt, the filter list, then the dialog) — an
//! arrow key's escape sequence also starts with ESC, so a lone Esc is
//! resolved by `tick` once no `[` followed within a few ms.
//!
//! Right-to-left locales mirror the whole layout. Every rect comes from one
//! layout function ([`FileDialog::lay`]) used by both the painter and the
//! hit-tester. Colours follow the system appearance (`apptheme`), text the
//! system text size, and every string is looked up at draw time so a live
//! language switch re-translates an open dialog.

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use crate::canvas::Canvas;
use crate::i18n::{is_rtl, mirror_x, tr, trf};
use crate::widget::{menu_style, tpx, Rect};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DialogMode {
    Open,
    Save,
}

/// What a key/mouse event did to the dialog.
pub enum Outcome {
    /// Still open; the bool is whether a repaint is needed.
    Pending(bool),
    /// Dismissed without a choice.
    Cancel,
    /// The user accepted `path` (an absolute path).
    Accept(String),
}

// ── Process-wide memory ─────────────────────────────────────────────────────
struct LastDir(UnsafeCell<Option<String>>);
// SAFETY: GUI processes (and the compositor) are single-threaded.
unsafe impl Sync for LastDir {}
static LAST_DIR: LastDir = LastDir(UnsafeCell::new(None));
static SHOW_HIDDEN: AtomicBool = AtomicBool::new(false);
/// Sort column (0 name, 1 size, 2 date) | 0x80 for descending.
static SORT: AtomicU8 = AtomicU8::new(0);

fn remember_dir(d: &str) {
    // SAFETY: single-threaded; no reference into the cell outlives this call.
    unsafe { *LAST_DIR.0.get() = Some(String::from(d)) }
}

// ── Palette (follows the system appearance) ─────────────────────────────────
fn pk(l: u32, d: u32) -> u32 {
    crate::apptheme::pick(l, d)
}
fn c_card() -> u32 { pk(0xFFFFFF, 0x21242E) }
fn c_side() -> u32 { pk(0xF4F5F9, 0x1B1E27) }
fn c_fg() -> u32 { pk(0x1B2230, 0xD7DAE4) }
fn c_muted() -> u32 { pk(0x6A7286, 0x9498A8) }
fn c_faint() -> u32 { pk(0xA0A6B5, 0x5A5E6E) }
fn c_hover() -> u32 { pk(0xEEF0F5, 0x2E3340) }
fn c_field() -> u32 { pk(0xF7F8FB, 0x14161E) }
fn c_border() -> u32 { pk(0xD9DCE5, 0x363B49) }
fn c_btn() -> u32 { pk(0xECEEF3, 0x2E3340) }
fn c_btn_hover() -> u32 { pk(0xDFE3EC, 0x3A3F4E) }
fn c_danger() -> u32 { pk(0xC93636, 0xF0716B) }
fn c_accent() -> u32 { crate::design::color::accent() }
fn c_sel() -> u32 { crate::design::mix(c_card(), c_accent(), if crate::apptheme::dark() { 95 } else { 55 }) }
fn c_dim() -> u32 { pk(0x5A_10121A, 0xAA_05_06_08) }

/// A lone ESC older than this (with no `[` after it) closes the top layer.
const ESC_MS: i64 = 40;
/// Two presses on the same row within this many ms are a double-click.
const DOUBLE_MS: i64 = 450;
/// Typing-to-jump buffer resets after this pause.
const JUMP_MS: i64 = 900;
/// Entries read from one folder (a huge folder is truncated, not stalled on).
const MAX_ENTRIES: usize = 4000;

// Thumbnails: bounded cache, huge files skipped.
const IMAGE_EXTS: &[&str] = &["png", "jpg", "jpeg", "gif", "bmp", "ico", "svg"];
const TEXT_EXTS: &[&str] = &[
    "txt", "md", "log", "conf", "cfg", "ini", "rs", "toml", "json", "sh", "c", "h", "py", "js", "html", "css", "xml", "csv",
];
const THUMB_MAX_BYTES: u64 = 2 * 1024 * 1024;
const PREVIEW_MAX_BYTES: u64 = 6 * 1024 * 1024;
/// Decoded-pixel ceiling (checked from the header before decoding).
const MAX_PIXELS: u64 = 2560 * 1600;
const THUMB_EDGE: u32 = 48;
const PREVIEW_EDGE: u32 = 384;
const THUMB_CACHE: usize = 64;
const PREVIEW_CACHE: usize = 3;

/// Text size `base` scaled by the system text size.
fn px(base: i32) -> i32 {
    tpx(base as u32) as i32
}
/// List row pitch: 28 px at the default text size.
fn row_h() -> i32 {
    28.max(px(13) + 15)
}
/// Button / field height.
fn ctl_h() -> i32 {
    30.max(px(13) + 14)
}

struct Entry {
    name: String,
    is_dir: bool,
    size: u64,
    mtime: u32,
    hidden: bool,
}

struct Filter {
    key: &'static str,
    exts: Vec<String>,
}
impl Filter {
    fn label(&self) -> String {
        if self.exts.is_empty() {
            return String::from(tr(self.key));
        }
        let mut s = String::from(tr(self.key));
        s.push_str(" (");
        for (i, e) in self.exts.iter().enumerate() {
            if i > 0 {
                s.push_str(", ");
            }
            s.push_str(e);
        }
        s.push(')');
        s
    }
    fn matches(&self, name: &str) -> bool {
        self.exts.is_empty() || self.exts.iter().any(|e| has_ext(name, e))
    }
    fn is_images(&self) -> bool {
        !self.exts.is_empty() && self.exts.iter().all(|e| IMAGE_EXTS.iter().any(|i| i.eq_ignore_ascii_case(e)))
    }
}

enum PlaceLabel {
    Key(&'static str),
    Name(String),
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum PlaceKind {
    Home,
    Folder,
    Root,
    Drive,
}
struct Place {
    label: PlaceLabel,
    path: String,
    kind: PlaceKind,
}

/// A one-line text field (filename, new-folder name): a toolkit
/// [`LineEdit`](crate::widget::LineEdit) — caret, selection (Shift+keys,
/// mouse), word keys, clipboard, undo, bidi-aware.
struct Field {
    ed: crate::widget::LineEdit,
}
impl Default for Field {
    fn default() -> Self {
        Field { ed: crate::widget::LineEdit::new().max_bytes(255) }
    }
}
impl Field {
    fn set(&mut self, s: &str) {
        self.ed.set_text(s);
    }
    fn text(&self) -> &str {
        self.ed.value()
    }
    /// Select the name's stem (before the extension), so typing renames it.
    fn select_stem(&mut self) {
        let t = self.ed.value();
        let n = match t.rfind('.').filter(|&i| i > 0) {
            Some(dot) => t[..dot].chars().count(),
            None => self.ed.char_count(),
        };
        self.ed.select_range(0, n);
    }
    fn insert(&mut self, ch: char) -> bool {
        self.ed.insert_char(ch)
    }
    fn backspace(&mut self) -> bool {
        self.ed.backspace(false)
    }
    /// A CSI key (final byte, first param, xterm modifier param or 0):
    /// re-encoded for the editor's own decoder.
    fn csi(&mut self, fin: u8, num: u32, modp: u32) -> bool {
        let mut seq: Vec<u8> = alloc::vec![0x1b, b'['];
        if modp > 0 {
            seq.extend_from_slice(alloc::format!("{};{}", num.max(1), modp).as_bytes());
        } else if num > 0 {
            seq.extend_from_slice(alloc::format!("{}", num).as_bytes());
        }
        seq.push(fin);
        let mut r = false;
        for b in seq {
            r = self.ed.key_byte(b).handled();
        }
        r
    }
    /// A control byte (Ctrl+A / C / X / Z / Y / W).
    fn ctrl(&mut self, b: u8) -> bool {
        self.ed.key_byte(b).handled()
    }
    fn paste(&mut self) -> bool {
        self.ed.paste()
    }
}

enum Prompt {
    NewFolder(Field),
    Overwrite(String),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sort {
    Name,
    Size,
    Date,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Focus {
    List,
    Name,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Hit {
    None,
    Row(usize),
    Place(usize),
    Crumb(usize),
    Back,
    Up,
    NewFolder,
    Header(Sort),
    Filter,
    FilterItem(usize),
    Hidden,
    Name,
    Ok,
    Cancel,
    PromptOk,
    PromptCancel,
    PromptField,
    Card,
    Outside,
}

/// A decoded, shrunk image.
struct Img {
    w: u32,
    h: u32,
    px: Vec<u32>,
}
struct Thumb {
    path: String,
    img: Option<Img>,
}
struct PreviewImg {
    path: String,
    img: Option<Img>,
    /// Original dimensions.
    ow: u32,
    oh: u32,
}

/// Layout of one frame (logical px, already mirrored for RTL).
struct L {
    card: Rect,
    title: Rect,
    back: Rect,
    up: Rect,
    newf: Rect,
    path: Rect,
    side: Option<Rect>,
    list: Rect,
    head_h: i32,
    size_col: bool,
    date_col: bool,
    preview: Option<Rect>,
    label: Rect,
    field: Rect,
    filter: Rect,
    hidden: Option<Rect>,
    status: Rect,
    ok: Rect,
    cancel: Rect,
}

/// List columns (logical x spans, mirrored inside the list for RTL).
struct Cols {
    icon_x: i32,
    name: (i32, i32),
    size: Option<(i32, i32)>,
    date: Option<(i32, i32)>,
}

/// The modal prompt's rects.
struct PL {
    card: Rect,
    field: Rect,
    ok: Rect,
    cancel: Rect,
}

pub struct FileDialog {
    mode: DialogMode,
    title: Option<String>,
    dir: String,
    history: Vec<String>,
    all: Vec<Entry>,
    /// Indices into `all` that are shown (filtered + sorted).
    view: Vec<usize>,
    scroll: usize,
    hover: Hit,
    sel: i32,
    focus: Focus,
    name: Field,
    filters: Vec<Filter>,
    filter: usize,
    filter_open: bool,
    filter_hot: i32,
    sort: Sort,
    sort_desc: bool,
    places: Vec<Place>,
    prompt: Option<Prompt>,
    /// An error line (already translated) shown on the button row.
    error: Option<String>,
    /// `Some(false)` disables thumbnails + the preview pane; `Some(true)`
    /// forces them on; `None` = on while the filter is images.
    image_preview: Option<bool>,
    thumbs: Vec<Thumb>,
    previews: Vec<PreviewImg>,
    // Key parsing: escape sequences + UTF-8 assembly.
    esc: u8, // 0 ground, 1 got ESC, 2 in CSI
    esc_at: i64,
    csi_num: u32,
    csi_p1: u32,
    csi_semi: bool,
    /// xterm modifier parameter of the last CSI (0 = none).
    csi_mod: u32,
    u8buf: [u8; 4],
    u8len: u8,
    u8need: u8,
    jump: String,
    jump_at: i64,
    last_click: (i32, i64),
    // Measured at render (text widths need the canvas); hit-testing reuses them.
    m_label_w: i32,
    m_hidden_w: i32,
    m_pop_w: i32,
    crumbs: Vec<(Rect, String)>,
    has_preview: bool,
    last_rows: usize,
}

impl FileDialog {
    /// An Open dialog rooted at `dir` (empty = the last folder a dialog
    /// showed in this process, else home), showing only files matching
    /// `exts` (e.g. `&["txt","md"]`; empty = all files). Directories are
    /// always shown.
    pub fn open(dir: &str, exts: &[&str]) -> FileDialog {
        Self::make(DialogMode::Open, dir, "", exts)
    }
    /// A Save dialog rooted at `dir` (empty = last folder / home),
    /// pre-filled with `default_name`.
    pub fn save(dir: &str, default_name: &str, exts: &[&str]) -> FileDialog {
        Self::make(DialogMode::Save, dir, default_name, exts)
    }
    fn make(mode: DialogMode, dir: &str, name: &str, exts: &[&str]) -> FileDialog {
        let mut filters = Vec::new();
        if !exts.is_empty() {
            let list: Vec<String> = exts.iter().map(|e| String::from(e.trim_start_matches('.'))).collect();
            let all_in = |set: &[&str]| list.iter().all(|e| set.iter().any(|s| s.eq_ignore_ascii_case(e)));
            let key = if all_in(IMAGE_EXTS) {
                "fd2.filter_images"
            } else if all_in(TEXT_EXTS) {
                "fd2.filter_text"
            } else {
                "fd2.filter_supported"
            };
            filters.push(Filter { key, exts: list });
        }
        filters.push(Filter { key: "fd2.all_files", exts: Vec::new() });
        let sort = SORT.load(Ordering::Relaxed);
        let mut d = FileDialog {
            mode,
            title: None,
            dir: String::new(),
            history: Vec::new(),
            all: Vec::new(),
            view: Vec::new(),
            scroll: 0,
            hover: Hit::None,
            sel: -1,
            focus: if mode == DialogMode::Save { Focus::Name } else { Focus::List },
            name: Field::default(),
            filters,
            filter: 0,
            filter_open: false,
            filter_hot: -1,
            sort: match sort & 3 {
                1 => Sort::Size,
                2 => Sort::Date,
                _ => Sort::Name,
            },
            sort_desc: sort & 0x80 != 0,
            places: build_places(),
            prompt: None,
            error: None,
            image_preview: None,
            thumbs: Vec::new(),
            previews: Vec::new(),
            esc: 0,
            esc_at: 0,
            csi_num: 0,
            csi_p1: 0,
            csi_semi: false,
            csi_mod: 0,
            u8buf: [0; 4],
            u8len: 0,
            u8need: 0,
            jump: String::new(),
            jump_at: 0,
            last_click: (-1, 0),
            m_label_w: 44,
            m_hidden_w: 120,
            m_pop_w: 200,
            crumbs: Vec::new(),
            has_preview: false,
            last_rows: 8,
        };
        d.name.set(name);
        // The stem is selected, so typing renames it but keeps the type.
        d.name.select_stem();
        // Start folder: the caller's, else the last one shown, else home.
        let start = if dir.is_empty() {
            // SAFETY: single-threaded read of the process-wide cell.
            unsafe { (*LAST_DIR.0.get()).clone() }.filter(|p| is_dir(p)).unwrap_or_else(home_dir)
        } else if is_dir(dir) {
            String::from(dir)
        } else {
            home_dir()
        };
        d.dir = start;
        d.refresh();
        remember_dir(&d.dir);
        d
    }

    pub fn is_save(&self) -> bool {
        self.mode == DialogMode::Save
    }
    /// Override the title ("Open File" / "Save File" by default), e.g.
    /// "Choose a Wallpaper". Already-translated text.
    pub fn set_title(&mut self, title: &str) {
        self.title = Some(String::from(title));
    }
    /// Thumbnails + the preview pane: `true` forces them on, `false` turns
    /// them off (e.g. when hosted somewhere a decode must never stall); by
    /// default they show while the type filter is images.
    pub fn set_image_preview(&mut self, on: bool) {
        self.image_preview = Some(on);
    }
    /// The folder currently shown.
    pub fn dir(&self) -> &str {
        &self.dir
    }
    /// The last folder any file dialog showed in this process.
    pub fn last_dir() -> Option<String> {
        // SAFETY: single-threaded read of the process-wide cell.
        unsafe { (*LAST_DIR.0.get()).clone() }
    }

    fn image_mode(&self) -> bool {
        self.image_preview.unwrap_or_else(|| self.filters[self.filter].is_images())
    }
    fn sel_entry(&self) -> Option<&Entry> {
        usize::try_from(self.sel).ok().and_then(|i| self.view.get(i)).map(|&k| &self.all[k])
    }

    // ── Directory contents ──────────────────────────────────────────────────
    fn refresh(&mut self) {
        self.all.clear();
        let mut path = self.dir.clone();
        path.push('\0');
        let mut idx = 0u64;
        while self.all.len() < MAX_ENTRIES {
            let mut de = crate::sys::DirEntry::zeroed();
            if crate::sys::readdir(path.as_bytes(), idx, &mut de) <= 0 {
                break;
            }
            idx += 1;
            let name = String::from(de.name_str());
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            let full = join(&self.dir, &name);
            let mtime = stat(&full).map_or(0, |s| s.mtime);
            let hidden = name.starts_with('.') || de.flags & 1 != 0;
            self.all.push(Entry { name, is_dir: de.is_dir(), size: de.size, mtime, hidden });
        }
        self.rebuild_view();
    }

    /// Re-filter + re-sort; keeps the selected entry selected when it stays.
    fn rebuild_view(&mut self) {
        let keep = self.sel_entry().map(|e| e.name.clone());
        let hidden = SHOW_HIDDEN.load(Ordering::Relaxed);
        let f = &self.filters[self.filter];
        self.view = (0..self.all.len())
            .filter(|&i| {
                let e = &self.all[i];
                (hidden || !e.hidden) && (e.is_dir || f.matches(&e.name))
            })
            .collect();
        let (all, sort, desc) = (&self.all, self.sort, self.sort_desc);
        self.view.sort_by(|&a, &b| {
            let (x, y) = (&all[a], &all[b]);
            // Folders first in either direction.
            let dirs = (y.is_dir as u8).cmp(&(x.is_dir as u8));
            let by_name = || cmp_names(&x.name, &y.name);
            let o = match sort {
                Sort::Name => by_name(),
                Sort::Size => x.size.cmp(&y.size).then_with(by_name),
                Sort::Date => x.mtime.cmp(&y.mtime).then_with(by_name),
            };
            dirs.then(if desc { o.reverse() } else { o })
        });
        self.sel = match keep {
            Some(n) => self.view.iter().position(|&i| self.all[i].name == n).map_or(-1, |p| p as i32),
            None => -1,
        };
        let max = self.view.len().saturating_sub(self.last_rows.max(1));
        self.scroll = self.scroll.min(max);
        self.keep_sel_visible();
    }

    fn navigate(&mut self, dir: String) {
        if dir != self.dir {
            self.history.push(core::mem::replace(&mut self.dir, dir));
            if self.history.len() > 32 {
                self.history.remove(0);
            }
        }
        self.enter_dir();
    }
    fn go_back(&mut self) -> bool {
        match self.history.pop() {
            Some(d) => {
                self.dir = d;
                self.enter_dir();
                true
            }
            None => false,
        }
    }
    fn enter_dir(&mut self) {
        self.sel = -1;
        self.scroll = 0;
        self.hover = Hit::None;
        self.error = None;
        self.jump.clear();
        if self.mode == DialogMode::Open {
            self.name.set("");
        }
        remember_dir(&self.dir);
        self.refresh();
    }

    /// Select view row `i` (fills the name field for a file).
    fn select(&mut self, i: usize) {
        self.sel = i as i32;
        self.error = None;
        if let Some(e) = self.sel_entry() {
            if !e.is_dir {
                let n = e.name.clone();
                self.name.set(&n);
            }
        }
        self.keep_sel_visible();
    }

    fn keep_sel_visible(&mut self) {
        let rows = self.last_rows.max(1);
        if self.sel < 0 {
            return;
        }
        let s = self.sel as usize;
        if s < self.scroll {
            self.scroll = s;
        } else if s >= self.scroll + rows {
            self.scroll = s + 1 - rows;
        }
    }

    fn move_sel(&mut self, d: i32) -> bool {
        if self.view.is_empty() {
            return false;
        }
        let n = self.view.len() as i32;
        let ns = if self.sel < 0 { if d > 0 { 0 } else { n - 1 } } else { (self.sel + d).clamp(0, n - 1) };
        if ns == self.sel {
            return false;
        }
        self.select(ns as usize);
        true
    }

    /// Typing in the list: jump to the first name with the typed prefix.
    fn jump_to(&mut self, ch: char) -> bool {
        let now = crate::sys::vdso_uptime_ms();
        if now - self.jump_at > JUMP_MS {
            self.jump.clear();
        }
        self.jump_at = now;
        self.jump.extend(ch.to_lowercase());
        let pre = self.jump.clone();
        let found = self.view.iter().position(|&i| self.all[i].name.to_lowercase().starts_with(&pre));
        match found {
            Some(p) if p as i32 != self.sel => {
                self.select(p);
                true
            }
            _ => false,
        }
    }

    fn set_sort(&mut self, s: Sort) {
        if self.sort == s {
            self.sort_desc = !self.sort_desc;
        } else {
            self.sort = s;
            self.sort_desc = false;
        }
        let code = match s {
            Sort::Name => 0,
            Sort::Size => 1,
            Sort::Date => 2,
        } | if self.sort_desc { 0x80 } else { 0 };
        SORT.store(code, Ordering::Relaxed);
        self.rebuild_view();
    }

    fn set_filter(&mut self, i: usize) {
        if i >= self.filters.len() || i == self.filter {
            self.filter_open = false;
            return;
        }
        let old = self.filter;
        self.filter = i;
        self.filter_open = false;
        // Save mode: a name carrying the old filter's extension takes the new one's.
        if self.is_save() && !self.filters[i].exts.is_empty() {
            let name = String::from(self.name.text());
            if let Some(dot) = name.rfind('.').filter(|&d| d > 0) {
                let ext = &name[dot + 1..];
                let in_old = self.filters[old].exts.iter().any(|e| e.eq_ignore_ascii_case(ext));
                if in_old && !self.filters[i].matches(&name) {
                    let n = String::from(&name[..dot + 1]) + &self.filters[i].exts[0];
                    self.name.set(&n);
                    self.name.ed.set_caret(name[..dot].chars().count(), false);
                }
            }
        }
        self.rebuild_view();
    }

    fn toggle_hidden(&mut self) {
        SHOW_HIDDEN.store(!SHOW_HIDDEN.load(Ordering::Relaxed), Ordering::Relaxed);
        self.rebuild_view();
    }

    fn open_new_folder(&mut self) {
        let mut f = Field::default();
        f.set(tr("fd2.new_folder"));
        f.ed.select_all();
        self.prompt = Some(Prompt::NewFolder(f));
        self.filter_open = false;
    }

    fn create_folder(&mut self, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return false;
        }
        let p = join(&self.dir, name);
        if stat(&p).is_some() {
            self.error = Some(trf("fd2.exists", name));
            return true;
        }
        if crate::sys::mkdir(&cpath(&p), 0o755) < 0 {
            self.error = Some(String::from(tr("fd2.mkdir_failed")));
            return true;
        }
        self.refresh();
        if let Some(pos) = self.view.iter().position(|&i| self.all[i].name == name) {
            self.sel = pos as i32;
            self.focus = Focus::List;
            self.keep_sel_visible();
        }
        true
    }

    /// Enter / the OK button.
    fn accept(&mut self) -> Outcome {
        self.error = None;
        // A folder chosen in the list opens.
        if let Some(e) = self.sel_entry() {
            if e.is_dir && (self.focus == Focus::List || self.name.text().trim().is_empty()) {
                let p = join(&self.dir, &e.name);
                self.navigate(p);
                return Outcome::Pending(true);
            }
        }
        let typed = String::from(self.name.text().trim());
        if typed.is_empty() {
            return Outcome::Pending(false);
        }
        let mut path = if typed.starts_with('/') { typed.clone() } else { join(&self.dir, &typed) };
        while path.len() > 1 && path.ends_with('/') {
            path.pop();
        }
        // A typed folder name (or path) opens that folder.
        if is_dir(&path) {
            self.name.set("");
            self.navigate(path);
            return Outcome::Pending(true);
        }
        match self.mode {
            DialogMode::Open => {
                if stat(&path).is_some() {
                    remember_dir(&parent_of(&path));
                    Outcome::Accept(path)
                } else {
                    self.error = Some(trf("fd2.not_found", base(&typed)));
                    Outcome::Pending(true)
                }
            }
            DialogMode::Save => {
                // No extension typed: take the filter's first one.
                let f = &self.filters[self.filter];
                if !f.exts.is_empty() && !base(&path).contains('.') {
                    path.push('.');
                    path.push_str(&f.exts[0]);
                }
                let parent = parent_of(&path);
                if !is_dir(&parent) {
                    self.error = Some(trf("fd2.no_folder", &parent));
                    return Outcome::Pending(true);
                }
                if stat(&path).is_some() {
                    self.prompt = Some(Prompt::Overwrite(path));
                    return Outcome::Pending(true);
                }
                remember_dir(&parent);
                Outcome::Accept(path)
            }
        }
    }

    /// Activate view row `i` (double-click / Enter on it).
    fn activate(&mut self, i: usize) -> Outcome {
        self.select(i);
        let Some(e) = self.sel_entry() else { return Outcome::Pending(true) };
        if e.is_dir {
            let p = join(&self.dir, &e.name);
            self.navigate(p);
            return Outcome::Pending(true);
        }
        self.focus = Focus::Name;
        self.accept()
    }

    fn prompt_confirm(&mut self) -> Outcome {
        match self.prompt.take() {
            Some(Prompt::NewFolder(f)) => {
                if !self.create_folder(f.text()) {
                    self.prompt = Some(Prompt::NewFolder(f));
                    return Outcome::Pending(false);
                }
                Outcome::Pending(true)
            }
            Some(Prompt::Overwrite(p)) => {
                remember_dir(&parent_of(&p));
                Outcome::Accept(p)
            }
            None => Outcome::Pending(false),
        }
    }

    /// A lone Esc: close the topmost layer.
    fn escape(&mut self) -> Outcome {
        if self.prompt.take().is_some() {
            return Outcome::Pending(true);
        }
        if self.filter_open {
            self.filter_open = false;
            return Outcome::Pending(true);
        }
        Outcome::Cancel
    }

    // ── Layout (logical coords) ─────────────────────────────────────────────
    fn lay(&self, w: i32, h: i32) -> L {
        let margin = if w < 480 || h < 400 { 4 } else { 20 };
        let cw = (w - 2 * margin).clamp(120.min(w.max(1)), 840);
        let ch = (h - 2 * margin).clamp(140.min(h.max(1)), 580);
        let card = Rect::new((w - cw) / 2, (h - ch) / 2, cw as u32, ch as u32);
        let pad = if cw < 420 { 10 } else { 16 };
        let (x0, x1) = (card.x + pad, card.x + cw - pad);
        let title_h = px(16);
        let title = Rect::new(x0, card.y + 12, (x1 - x0).max(0) as u32, title_h as u32);
        let tb_y = card.y + 12 + title_h + 10;
        let ib = 28;
        let back = Rect::new(x0, tb_y, ib as u32, ib as u32);
        let up = Rect::new(x0 + ib + 4, tb_y, ib as u32, ib as u32);
        let newf = Rect::new(x1 - ib, tb_y, ib as u32, ib as u32);
        let path_x = x0 + 2 * ib + 12;
        let path = Rect::new(path_x, tb_y, (x1 - ib - 8 - path_x).max(0) as u32, ib as u32);
        let bh = ctl_h();
        let by = card.y + ch - pad - bh;
        let fy = by - 10 - bh;
        let body_y = tb_y + ib + 10;
        let body_h = (fy - 10 - body_y).max(0);
        let side = if cw >= 560 {
            let sw = if cw >= 720 { 168 } else { 140 };
            Some(Rect::new(x0, body_y, sw, body_h as u32))
        } else {
            None
        };
        let list_x = side.map_or(x0, |s| s.x + s.w as i32 + 10);
        let mut list_r = x1;
        let preview = if self.image_mode() && x1 - list_x >= 400 + 190 {
            let pw = 200.min((x1 - list_x) / 3);
            list_r = x1 - pw - 10;
            Some(Rect::new(x1 - pw, body_y, pw as u32, body_h as u32))
        } else {
            None
        };
        let list = Rect::new(list_x, body_y, (list_r - list_x).max(0) as u32, body_h as u32);
        let head_h = 26.max(px(12) + 12);
        // Field row: label | field | filter (the filter drops to the button
        // row when the card is narrow).
        let wide = cw >= 560;
        let label_w = self.m_label_w.max(30);
        let label = Rect::new(x0, fy, label_w as u32, bh as u32);
        let filter_w = if wide { (cw / 3).clamp(170, 270) } else { 0 };
        let field_x = x0 + label_w + 10;
        let field_r = if wide { x1 - filter_w - 10 } else { x1 };
        let field = Rect::new(field_x, fy, (field_r - field_x).max(20) as u32, bh as u32);
        // Button row: [hidden toggle | status] … [Cancel] [OK].
        let mut bw = 80.max(px(13) * 7);
        if 2 * bw + 8 > x1 - x0 {
            bw = ((x1 - x0 - 8) / 2).max(30);
        }
        let ok = Rect::new(x1 - bw, by, bw as u32, bh as u32);
        let cancel = Rect::new(x1 - 2 * bw - 8, by, bw as u32, bh as u32);
        let lead_r = cancel.x - 10;
        let (filter, hidden, status_x) = if wide {
            let hw = (22 + self.m_hidden_w).min(lead_r - x0);
            let hidden = if hw >= 22 { Some(Rect::new(x0, by, hw as u32, bh as u32)) } else { None };
            (Rect::new(x1 - filter_w, fy, filter_w as u32, bh as u32), hidden, x0 + hw.max(0) + 14)
        } else {
            let fw = (lead_r - x0).min(190).max(0);
            (Rect::new(x0, by, fw as u32, bh as u32), None, x0 + fw + 8)
        };
        let status = Rect::new(status_x, by, (lead_r - status_x).max(0) as u32, bh as u32);
        let m = |r: Rect| Rect::new(mirror_x(r.x, r.w as i32, card.x, cw), r.y, r.w, r.h);
        L {
            card,
            title: m(title),
            back: m(back),
            up: m(up),
            newf: m(newf),
            path: m(path),
            side: side.map(m),
            list: m(list),
            head_h,
            size_col: list.w >= 380,
            date_col: list.w >= 480,
            preview: preview.map(m),
            label: m(label),
            field: m(field),
            filter: m(filter),
            hidden: hidden.map(m),
            status: m(status),
            ok: m(ok),
            cancel: m(cancel),
        }
    }

    /// List columns (logical, mirrored inside the list).
    fn cols(l: &L) -> Cols {
        let li = l.list;
        let lw = li.w as i32;
        let mut right = li.x + lw - 12;
        let date = if l.date_col {
            let w = 130.max(px(12) * 10);
            let x = right - w;
            right = x - 10;
            Some((x, w))
        } else {
            None
        };
        let size = if l.size_col {
            let w = 72.max(px(12) * 6);
            let x = right - w;
            right = x - 10;
            Some((x, w))
        } else {
            None
        };
        let name_x = li.x + 38;
        let mx = |s: (i32, i32)| (mirror_x(s.0, s.1, li.x, lw), s.1);
        Cols {
            icon_x: mirror_x(li.x + 10, 20, li.x, lw),
            name: mx((name_x, (right - name_x).max(10))),
            size: size.map(mx),
            date: date.map(mx),
        }
    }

    fn rows_rect(l: &L) -> Rect {
        Rect::new(l.list.x, l.list.y + l.head_h, l.list.w, (l.list.h as i32 - l.head_h).max(0) as u32)
    }
    fn rows_fit(l: &L) -> usize {
        (Self::rows_rect(l).h as i32 / row_h()).max(1) as usize
    }
    fn place_y(l: &L, i: usize) -> i32 {
        l.side.map_or(0, |s| s.y) + 8 + px(11) + 10 + i as i32 * row_h()
    }

    /// The filter popup (opens above the dropdown, or below when there is
    /// no room), as a system-style menu card.
    fn filter_pop(&self, l: &L) -> Rect {
        let n = self.filters.len();
        let h = menu_style::height_of(core::iter::repeat(false).take(n));
        let w = self.m_pop_w.max(l.filter.w as i32).min(l.card.w as i32 - 16);
        let x = if is_rtl() { l.filter.x + l.filter.w as i32 - w } else { l.filter.x };
        let x = x.clamp(l.card.x + 8, (l.card.x + l.card.w as i32 - 8 - w).max(l.card.x + 8));
        let y = if l.filter.y - h - 4 >= l.card.y + 4 { l.filter.y - h - 4 } else { l.filter.y + l.filter.h as i32 + 4 };
        Rect::new(x, y, w.max(40) as u32, h as u32)
    }

    fn prompt_lay(l: &L) -> PL {
        let bh = ctl_h();
        let pw = (l.card.w as i32 - 32).min(420).max(60);
        let ph = 18 + px(15) + 14 + bh + 18 + bh + 16;
        let card = Rect::new(l.card.x + (l.card.w as i32 - pw) / 2, l.card.y + (l.card.h as i32 - ph) / 2, pw as u32, ph as u32);
        let field = Rect::new(card.x + 18, card.y + 18 + px(15) + 14, (pw - 36).max(10) as u32, bh as u32);
        let bw = 80.max(px(13) * 7).min((pw - 44) / 2);
        let by = card.y + ph - 16 - bh;
        let ok = Rect::new(card.x + pw - 18 - bw, by, bw as u32, bh as u32);
        let cancel = Rect::new(card.x + pw - 26 - 2 * bw, by, bw as u32, bh as u32);
        let m = |r: Rect| Rect::new(mirror_x(r.x, r.w as i32, card.x, pw), r.y, r.w, r.h);
        PL { card, field, ok: m(ok), cancel: m(cancel) }
    }

    fn hit_test(&self, mx: i32, my: i32, w: i32, h: i32) -> Hit {
        let l = self.lay(w, h);
        if self.prompt.is_some() {
            let p = Self::prompt_lay(&l);
            return if p.ok.contains(mx, my) {
                Hit::PromptOk
            } else if p.cancel.contains(mx, my) {
                Hit::PromptCancel
            } else if matches!(self.prompt, Some(Prompt::NewFolder(_))) && p.field.contains(mx, my) {
                Hit::PromptField
            } else if l.card.contains(mx, my) {
                Hit::Card
            } else {
                Hit::Outside
            };
        }
        if self.filter_open {
            let pop = self.filter_pop(&l);
            if let Some(i) = menu_style::row_at_of(pop, core::iter::repeat(false).take(self.filters.len()), mx, my) {
                return Hit::FilterItem(i);
            }
            if pop.contains(mx, my) {
                return Hit::Card;
            }
        }
        if !l.card.contains(mx, my) {
            return Hit::Outside;
        }
        for (r, hit) in [(l.ok, Hit::Ok), (l.cancel, Hit::Cancel), (l.back, Hit::Back), (l.up, Hit::Up), (l.newf, Hit::NewFolder), (l.filter, Hit::Filter), (l.field, Hit::Name)] {
            if r.w > 0 && r.contains(mx, my) {
                return hit;
            }
        }
        if l.hidden.map_or(false, |r| r.contains(mx, my)) {
            return Hit::Hidden;
        }
        if let Some(i) = self.crumbs.iter().position(|(r, _)| r.contains(mx, my)) {
            return Hit::Crumb(i);
        }
        if let Some(s) = l.side {
            if s.contains(mx, my) {
                for i in 0..self.places.len() {
                    let y = Self::place_y(&l, i);
                    if my >= y && my < y + row_h() && my < s.y + s.h as i32 {
                        return Hit::Place(i);
                    }
                }
                return Hit::Card;
            }
        }
        if l.list.contains(mx, my) {
            if my < l.list.y + l.head_h {
                let c = Self::cols(&l);
                let inside = |s: Option<(i32, i32)>| s.map_or(false, |(x, w)| mx >= x - 5 && mx < x + w + 5);
                return if inside(c.size) {
                    Hit::Header(Sort::Size)
                } else if inside(c.date) {
                    Hit::Header(Sort::Date)
                } else {
                    Hit::Header(Sort::Name)
                };
            }
            let rr = Self::rows_rect(&l);
            let vi = (my - rr.y) / row_h();
            let i = self.scroll + vi.max(0) as usize;
            if vi >= 0 && (vi as usize) < Self::rows_fit(&l) && i < self.view.len() {
                return Hit::Row(i);
            }
            return Hit::Card;
        }
        Hit::Card
    }

    // ── Render ──────────────────────────────────────────────────────────────
    pub fn render(&mut self, c: &mut Canvas, s: i32, w: i32, h: i32) {
        // Dim the app behind the modal.
        c.fill_rect_alpha(0, 0, (w * s).max(0) as u32, (h * s).max(0) as u32, c_dim());
        let mut d = Dc { c, s };
        // Measurements the layout needs.
        self.m_label_w = d.measure(tr("fd.name"), px(12)) + 2;
        self.m_hidden_w = d.measure(tr("fd2.show_hidden"), px(12)) + 8;
        let mut pw = 160;
        for f in &self.filters {
            pw = pw.max(menu_style_width(&mut d, &f.label()));
        }
        self.m_pop_w = pw;
        let l = self.lay(w, h);
        self.has_preview = l.preview.is_some();
        self.last_rows = Self::rows_fit(&l);
        let rtl = is_rtl();
        let card = l.card;

        // No drop shadow on the big card: the dim backdrop already separates
        // it, and a soft shadow this size costs a full extra pass under TCG.
        d.rrect(card, 14, c_card());
        d.ring(card, 14, c_border());

        // Title.
        let title = match &self.title {
            Some(t) => t.clone(),
            None => String::from(if self.is_save() { tr("fd.save_title") } else { tr("fd.open_title") }),
        };
        let t = d.elide(&title, px(16), l.title.w as i32);
        d.text_start(l.title.x, l.title.w as i32, l.title.y, &t, c_fg(), px(16));

        // Toolbar: Back, Up, path segments, New Folder.
        let fg = c_fg();
        let can_back = !self.history.is_empty();
        let can_up = self.dir != "/";
        self.icon_button(&mut d, l.back, Hit::Back, can_back);
        d.arrow_h(l.back, rtl, if can_back { fg } else { c_faint() });
        self.icon_button(&mut d, l.up, Hit::Up, can_up);
        d.arrow_up(l.up, if can_up { fg } else { c_faint() });
        self.icon_button(&mut d, l.newf, Hit::NewFolder, true);
        d.folder_plus(l.newf, fg);
        self.render_crumbs(&mut d, &l);

        // Sidebar.
        if let Some(sr) = l.side {
            d.rrect(sr, 10, c_side());
            let saved = d.clip(sr);
            d.text_start(sr.x + 12, sr.w as i32 - 24, sr.y + 8, tr("fd2.places"), c_muted(), px(11));
            for (i, p) in self.places.iter().enumerate() {
                let y = Self::place_y(&l, i);
                if y + row_h() > sr.y + sr.h as i32 {
                    break;
                }
                let r = Rect::new(sr.x + 5, y, sr.w - 10, row_h() as u32);
                if self.dir == p.path {
                    d.rrect(r, 7, c_sel());
                } else if self.hover == Hit::Place(i) {
                    d.rrect(r, 7, c_hover());
                }
                let ix = mirror_x(sr.x + 13, 18, sr.x, sr.w as i32);
                d.place_icon(ix, y + row_h() / 2 - 8, p.kind, c_accent());
                let label = match &p.label {
                    PlaceLabel::Key(k) => String::from(tr(k)),
                    PlaceLabel::Name(n) => n.clone(),
                };
                let lw = sr.w as i32 - 48;
                let label = d.elide(&label, px(13), lw);
                let lx = mirror_x(sr.x + 38, lw, sr.x, sr.w as i32);
                d.text_start(lx, lw, y + (row_h() - px(13)) / 2, &label, fg, px(13));
            }
            d.unclip(saved);
        }

        self.render_list(&mut d, &l);
        if let Some(pr) = l.preview {
            self.render_preview(&mut d, pr);
        }

        // Field row.
        let label = tr("fd.name");
        d.text_start(l.label.x, l.label.w as i32, l.label.y + (l.label.h as i32 - px(12)) / 2, label, c_muted(), px(12));
        let focused = self.focus == Focus::Name && self.prompt.is_none() && !self.filter_open;
        draw_field(&mut d, l.field, &mut self.name, focused);
        // Filter dropdown.
        if l.filter.w > 0 {
            let fr = l.filter;
            let hot = self.hover == Hit::Filter || self.filter_open;
            d.rrect(fr, 8, if hot { c_btn_hover() } else { c_btn() });
            let lab = self.filters[self.filter].label();
            let tw = fr.w as i32 - 40;
            let lab = d.elide(&lab, px(12), tw);
            let tx = mirror_x(fr.x + 12, tw, fr.x, fr.w as i32);
            d.text_start(tx, tw, fr.y + (fr.h as i32 - px(12)) / 2, &lab, fg, px(12));
            let cx = mirror_x(fr.x + fr.w as i32 - 20, 10, fr.x, fr.w as i32) + 5;
            d.chevron_down(cx, fr.y + fr.h as i32 / 2, c_muted());
        }

        // Button row.
        if let Some(hr) = l.hidden {
            let on = SHOW_HIDDEN.load(Ordering::Relaxed);
            let bx = mirror_x(hr.x, 16, hr.x, hr.w as i32);
            let by = hr.y + (hr.h as i32 - 16) / 2;
            d.checkbox(bx, by, on, self.hover == Hit::Hidden);
            let tw = hr.w as i32 - 22;
            let lx = mirror_x(hr.x + 22, tw, hr.x, hr.w as i32);
            let lab = d.elide(tr("fd2.show_hidden"), px(12), tw);
            d.text_start(lx, tw, hr.y + (hr.h as i32 - px(12)) / 2, &lab, c_muted(), px(12));
        }
        let st = l.status;
        if st.w > 20 {
            let (msg, col) = match &self.error {
                Some(e) => (e.clone(), c_danger()),
                None => {
                    let n = self.view.len();
                    let s = if n == 1 { String::from(tr("fd2.item_one")) } else { trf("fd2.items", &crate::i18n::fmt().int(n as i64)) };
                    (s, c_faint())
                }
            };
            let msg = d.elide(&msg, px(12), st.w as i32);
            d.text_start(st.x, st.w as i32, st.y + (st.h as i32 - px(12)) / 2, &msg, col, px(12));
        }
        let (cr, okr) = (l.cancel, l.ok);
        d.rrect(cr, 8, if self.hover == Hit::Cancel { c_btn_hover() } else { c_btn() });
        d.text_c_in(cr, tr("common.cancel"), fg, px(13));
        let ok_col = if self.hover == Hit::Ok { crate::design::mix(c_accent(), 0xFFFFFF, 30) } else { c_accent() };
        d.rrect(okr, 8, ok_col);
        let ok = if self.is_save() { tr("common.save") } else { tr("common.open") };
        d.text_c_in(okr, ok, 0xFFFFFF, px(13));

        // Filter popup (system menu card).
        if self.filter_open {
            let pop = self.filter_pop(&l);
            let labels: Vec<String> = self.filters.iter().map(|f| f.label()).collect();
            let rows: Vec<menu_style::Row> = labels
                .iter()
                .enumerate()
                .map(|(i, lab)| Some(menu_style::Item { label: lab.as_str(), hint: "", enabled: true, check: Some(i == self.filter) }))
                .collect();
            let hot = match self.hover {
                Hit::FilterItem(i) => i as i32,
                _ => self.filter_hot,
            };
            let pal = menu_style::MenuPalette::system(crate::apptheme::dark());
            d.with_logical(|c| menu_style::draw(c, pop, &rows, hot, &pal));
        }

        if self.prompt.is_some() {
            self.render_prompt(&mut d, &l);
        }
    }

    fn icon_button(&self, d: &mut Dc, r: Rect, hit: Hit, enabled: bool) {
        if enabled && self.hover == hit {
            d.rrect(r, 7, c_hover());
        }
    }

    fn render_crumbs(&mut self, d: &mut Dc, l: &L) {
        self.crumbs.clear();
        let pr = l.path;
        d.rrect(pr, 8, c_field());
        if pr.w < 40 {
            return;
        }
        // Segments: Root, then each component.
        let mut segs: Vec<(String, String)> = Vec::new();
        segs.push((String::from(tr("files.place.root")), String::from("/")));
        let mut acc = String::new();
        for comp in self.dir.split('/').filter(|c| !c.is_empty()) {
            acc.push('/');
            acc.push_str(comp);
            segs.push((String::from(comp), acc.clone()));
        }
        let f = px(12);
        let gap = 16;
        let widths: Vec<i32> = segs.iter().map(|(t, _)| d.measure(t, f) + 14).collect();
        let avail = pr.w as i32 - 8;
        // Keep the tail that fits; elided leading segments become "…".
        let mut first = 0;
        let total = |from: usize| widths[from..].iter().sum::<i32>() + gap * (widths.len() - from) as i32 + if from > 0 { 20 } else { 0 };
        while first + 1 < segs.len() && total(first) > avail {
            first += 1;
        }
        let rtl = is_rtl();
        let mut x = pr.x + 4;
        let yc = pr.y + pr.h as i32 / 2;
        let saved = d.clip(pr);
        if first > 0 {
            let ex = mirror_x(x, 16, pr.x, pr.w as i32);
            d.text(ex, yc - f / 2, "…", c_muted(), f);
            x += 20;
        }
        let last = segs.len() - 1;
        for i in first..segs.len() {
            let w = widths[i].min(pr.x + pr.w as i32 - 4 - x).max(0);
            let r = Rect::new(mirror_x(x, w, pr.x, pr.w as i32), pr.y + 3, w as u32, pr.h - 6);
            if self.hover == Hit::Crumb(self.crumbs.len()) && i != last {
                d.rrect(r, 6, c_hover());
            }
            let col = if i == last { c_fg() } else { c_muted() };
            let t = d.elide(&segs[i].0, f, w - 14);
            d.text_c_in(r, &t, col, f);
            self.crumbs.push((r, segs[i].1.clone()));
            x += w;
            if i != last {
                let cx = mirror_x(x + gap / 2 - 2, 4, pr.x, pr.w as i32);
                d.chevron_side(cx, yc, rtl, c_faint());
                x += gap;
            }
        }
        d.unclip(saved);
    }

    fn render_list(&mut self, d: &mut Dc, l: &L) {
        let li = l.list;
        d.rrect(li, 10, c_field());
        let c = Self::cols(l);
        let f12 = px(12);
        let hy = li.y + (l.head_h - f12) / 2;
        let arrow = |d: &mut Dc, s: Sort, x: i32, w: i32, me: &Self| {
            if me.sort == s {
                d.sort_arrow(x, w, hy + f12 / 2, me.sort_desc, c_muted());
            }
        };
        // Header: Name · Size · Modified (click to sort).
        let (nx, nw) = c.name;
        let nlab = d.elide(tr("fd.name"), f12, nw - 16);
        d.text_start(nx, nw, hy, &nlab, c_muted(), f12);
        let ntw = d.measure(&nlab, f12);
        arrow(d, Sort::Name, if is_rtl() { nx + nw - ntw - 14 } else { nx + ntw + 6 }, 8, self);
        if let Some((x, w)) = c.size {
            let t = tr("fd2.col_size");
            let tw = d.measure(t, f12);
            d.text_end(x, w, hy, t, c_muted(), f12);
            arrow(d, Sort::Size, if is_rtl() { x + tw + 6 } else { x + w - tw - 14 }, 8, self);
        }
        if let Some((x, w)) = c.date {
            let t = tr("fd2.col_date");
            let tw = d.measure(t, f12);
            d.text_start(x, w, hy, t, c_muted(), f12);
            arrow(d, Sort::Date, if is_rtl() { x + w - tw - 14 } else { x + tw + 6 }, 8, self);
        }
        d.rect(Rect::new(li.x + 8, li.y + l.head_h - 1, li.w.saturating_sub(16), 1), c_border());

        let rr = Self::rows_rect(l);
        let saved = d.clip(rr);
        let rh = row_h();
        if self.view.is_empty() {
            d.text_c_in(rr, tr("fd.empty"), c_faint(), px(13));
        }
        let rows = Self::rows_fit(l);
        let images = self.image_mode();
        let fmt = crate::i18n::fmt();
        for vi in 0..rows {
            let i = self.scroll + vi;
            let Some(&k) = self.view.get(i) else { break };
            let ry = rr.y + vi as i32 * rh;
            let row = Rect::new(rr.x + 4, ry + 1, rr.w.saturating_sub(8), (rh - 2) as u32);
            if self.sel == i as i32 {
                d.rrect(row, 7, c_sel());
            } else if self.hover == Hit::Row(i) {
                d.rrect(row, 7, c_hover());
            }
            let e = &self.all[k];
            let iy = ry + rh / 2 - 8;
            if e.is_dir {
                d.folder(c.icon_x, iy + 1, c_accent());
            } else if images && is_image_name(&e.name) {
                let path = join(&self.dir, &e.name);
                match self.thumbs.iter().find(|t| t.path == path) {
                    Some(Thumb { img: Some(img), .. }) => d.image_fit(Rect::new(c.icon_x - 2, ry + 3, 22, (rh - 6) as u32), img),
                    _ => d.image_glyph(c.icon_x, iy, c_faint()),
                }
            } else {
                d.page(c.icon_x, iy, c_faint());
            }
            let ncol = if e.hidden { c_muted() } else { c_fg() };
            let (nx, nw) = c.name;
            let name = d.elide(&e.name, px(13), nw);
            d.text_start(nx, nw, ry + (rh - px(13)) / 2, &name, ncol, px(13));
            if let Some((x, w)) = c.size {
                let t = if e.is_dir { String::from("—") } else { fmt.bytes_short(e.size) };
                d.text_end(x, w, ry + (rh - f12) / 2, &t, c_muted(), f12);
            }
            if let Some((x, w)) = c.date {
                let t = fmt_time(e.mtime);
                let t = d.elide(&t, f12, w);
                d.text_start(x, w, ry + (rh - f12) / 2, &t, c_muted(), f12);
            }
        }
        // Scroll thumb when the list overflows.
        let n = self.view.len();
        if n > rows && rr.h > 20 {
            let th = ((rr.h as usize * rows / n) as i32).max(18);
            let max = n - rows;
            let ty = rr.y + ((rr.h as i32 - th) as usize * self.scroll.min(max) / max.max(1)) as i32;
            let tx = mirror_x(rr.x + rr.w as i32 - 7, 4, rr.x, rr.w as i32);
            d.rrect(Rect::new(tx, ty, 4, th as u32), 2, c_faint());
        }
        d.unclip(saved);
    }

    fn render_preview(&self, d: &mut Dc, pr: Rect) {
        d.rrect(pr, 10, c_field());
        let saved = d.clip(pr);
        let inner = pr.w as i32 - 20;
        let box_r = Rect::new(pr.x + 10, pr.y + 10, inner.max(0) as u32, inner.min(pr.h as i32 - 20).max(0) as u32);
        let f12 = px(12);
        let msg_at = |d: &mut Dc, t: &str| {
            let t = d.elide(t, f12, inner);
            d.text_c_in(box_r, &t, c_faint(), f12);
        };
        match self.sel_entry().filter(|e| !e.is_dir && is_image_name(&e.name)) {
            None => msg_at(d, tr("fd2.preview_hint")),
            Some(e) => {
                let path = join(&self.dir, &e.name);
                match self.previews.iter().find(|p| p.path == path) {
                    None => msg_at(d, tr("fd2.loading")),
                    Some(PreviewImg { img: None, .. }) => msg_at(d, tr("fd2.no_preview")),
                    Some(p) => {
                        if let Some(img) = &p.img {
                            d.image_fit(box_r, img);
                        }
                        let mut y = box_r.y + box_r.h as i32 + 10;
                        let name = d.elide(&e.name, px(13), inner);
                        d.text_c(pr.x + pr.w as i32 / 2, y, &name, c_fg(), px(13));
                        y += px(13) + 6;
                        let f = crate::i18n::fmt();
                        let dims = f.int(p.ow as i64) + " × " + &f.int(p.oh as i64);
                        d.text_c(pr.x + pr.w as i32 / 2, y, &dims, c_muted(), f12);
                        y += f12 + 4;
                        d.text_c(pr.x + pr.w as i32 / 2, y, &f.bytes_short(e.size), c_muted(), f12);
                    }
                }
            }
        }
        d.unclip(saved);
    }

    fn render_prompt(&mut self, d: &mut Dc, l: &L) {
        let p = Self::prompt_lay(l);
        d.dim(l.card, 14, pk(0x30_10121A, 0x60_000000));
        d.shadow(p.card, 12);
        d.rrect(p.card, 12, c_card());
        d.ring(p.card, 12, c_border());
        let pw = p.card.w as i32;
        let tx = p.card.x + 18;
        let (title, ok) = match &self.prompt {
            Some(Prompt::NewFolder(_)) => (String::from(tr("fd2.new_folder")), tr("fd2.create")),
            Some(Prompt::Overwrite(path)) => (trf("fd2.replace_title", base(path)), tr("fd2.replace")),
            None => return,
        };
        let t = d.elide(&title, px(15), pw - 36);
        d.text_start(tx, pw - 36, p.card.y + 18, &t, c_fg(), px(15));
        let focused = true;
        match self.prompt.as_mut() {
            Some(Prompt::NewFolder(f)) => draw_field(d, p.field, f, focused),
            Some(Prompt::Overwrite(_)) => {
                let body = tr("fd2.replace_body");
                let lines = crate::widget::wrap_text_px(d.c, body, (px(12) * d.s) as u32, ((pw - 36) * d.s).max(1));
                let mut y = p.field.y;
                for line in lines.iter().take(2) {
                    d.text_start(tx, pw - 36, y, line, c_muted(), px(12));
                    y += px(12) + 4;
                }
            }
            None => {}
        }
        d.rrect(p.cancel, 8, if self.hover == Hit::PromptCancel { c_btn_hover() } else { c_btn() });
        d.text_c_in(p.cancel, tr("common.cancel"), c_fg(), px(13));
        let danger = matches!(self.prompt, Some(Prompt::Overwrite(_)));
        let base_col = if danger { c_danger() } else { c_accent() };
        d.rrect(p.ok, 8, if self.hover == Hit::PromptOk { crate::design::mix(base_col, 0xFFFFFF, 30) } else { base_col });
        d.text_c_in(p.ok, ok, 0xFFFFFF, px(13));
    }

    // ── Input ───────────────────────────────────────────────────────────────
    pub fn on_mouse(&mut self, kind: u8, mx: i32, my: i32, w: i32, h: i32) -> Outcome {
        self.on_mouse_mods(kind, mx, my, w, h, false)
    }

    /// [`on_mouse`](Self::on_mouse) with the Shift state: a Shift+press in
    /// a text field extends its selection from the caret.
    pub fn on_mouse_mods(&mut self, kind: u8, mx: i32, my: i32, w: i32, h: i32, shift: bool) -> Outcome {
        // A text field's drag selection.
        let field = match self.prompt.as_mut() {
            Some(Prompt::NewFolder(f)) => Some(f),
            Some(_) => None,
            None => Some(&mut self.name),
        };
        if let Some(f) = field.filter(|f| f.ed.is_dragging()) {
            if kind == crate::wsproto::MOUSE_RELEASE {
                f.ed.release();
                return Outcome::Pending(true);
            }
            if kind == crate::wsproto::MOUSE_MOVE {
                return Outcome::Pending(f.ed.drag(mx, my));
            }
        }
        let hit = self.hit_test(mx, my, w, h);
        if kind == crate::wsproto::MOUSE_MOVE {
            if hit != self.hover {
                self.hover = hit;
                return Outcome::Pending(true);
            }
            return Outcome::Pending(false);
        }
        if kind != crate::wsproto::MOUSE_PRESS {
            return Outcome::Pending(false);
        }
        self.jump.clear();
        if self.prompt.is_some() {
            return match hit {
                Hit::PromptOk => self.prompt_confirm(),
                Hit::PromptCancel => {
                    self.prompt = None;
                    Outcome::Pending(true)
                }
                Hit::PromptField => {
                    if let Some(Prompt::NewFolder(f)) = self.prompt.as_mut() {
                        f.ed.press(mx, my, shift, crate::sys::vdso_uptime_ms());
                    }
                    Outcome::Pending(true)
                }
                _ => Outcome::Pending(false),
            };
        }
        if self.filter_open {
            if let Hit::FilterItem(i) = hit {
                self.set_filter(i);
                return Outcome::Pending(true);
            }
            self.filter_open = false;
            if hit == Hit::Filter || hit == Hit::Card {
                return Outcome::Pending(true);
            }
        }
        match hit {
            Hit::Outside | Hit::Cancel => Outcome::Cancel,
            Hit::Ok => self.accept(),
            Hit::Back => Outcome::Pending(self.go_back()),
            Hit::Up => {
                if self.dir == "/" {
                    return Outcome::Pending(false);
                }
                let p = parent_of(&self.dir);
                self.navigate(p);
                Outcome::Pending(true)
            }
            Hit::NewFolder => {
                self.open_new_folder();
                Outcome::Pending(true)
            }
            Hit::Crumb(i) => {
                let p = self.crumbs[i].1.clone();
                if p != self.dir {
                    self.navigate(p);
                }
                Outcome::Pending(true)
            }
            Hit::Place(i) => {
                let p = self.places[i].path.clone();
                if p != self.dir {
                    self.navigate(p);
                }
                Outcome::Pending(true)
            }
            Hit::Header(s) => {
                self.set_sort(s);
                Outcome::Pending(true)
            }
            Hit::Filter => {
                self.filter_open = true;
                self.filter_hot = self.filter as i32;
                Outcome::Pending(true)
            }
            Hit::Hidden => {
                self.toggle_hidden();
                Outcome::Pending(true)
            }
            Hit::Name => {
                self.focus = Focus::Name;
                self.name.ed.press(mx, my, shift, crate::sys::vdso_uptime_ms());
                Outcome::Pending(true)
            }
            Hit::Row(i) => {
                let now = crate::sys::vdso_uptime_ms();
                let double = self.last_click.0 == i as i32 && now - self.last_click.1 <= DOUBLE_MS;
                self.last_click = if double { (-1, 0) } else { (i as i32, now) };
                if double {
                    return self.activate(i);
                }
                self.select(i);
                // Save mode keeps typing in the name field after picking a file.
                self.focus = if self.is_save() && self.sel_entry().map_or(false, |e| !e.is_dir) { Focus::Name } else { Focus::List };
                Outcome::Pending(true)
            }
            _ => Outcome::Pending(false),
        }
    }

    /// Is (`mx`, `my`) over an editable text field (the file name, the
    /// new-folder name)? Hosts show the I-beam pointer there.
    pub fn is_text_at(&self, mx: i32, my: i32, w: i32, h: i32) -> bool {
        matches!(self.hit_test(mx, my, w, h), Hit::Name | Hit::PromptField)
    }

    pub fn on_scroll(&mut self, delta: i16) -> bool {
        if self.prompt.is_some() {
            return false;
        }
        let max = self.view.len().saturating_sub(self.last_rows.max(1)) as i32;
        let ns = (self.scroll as i32 - delta as i32 * 3).clamp(0, max.max(0)) as usize;
        if ns != self.scroll {
            self.scroll = ns;
            return true;
        }
        false
    }

    /// Resolve a pending lone ESC (closes the top layer) and decode one image
    /// thumbnail / preview when the list shows images. Call every loop
    /// iteration while the dialog is open.
    pub fn tick(&mut self) -> Outcome {
        if self.esc == 1 && crate::sys::vdso_uptime_ms() - self.esc_at >= ESC_MS {
            self.esc = 0;
            return self.escape();
        }
        Outcome::Pending(self.thumb_work())
    }

    /// Decode at most one image; true when something new can be drawn.
    fn thumb_work(&mut self) -> bool {
        if !self.image_mode() {
            return false;
        }
        // The selected image's preview first.
        if self.has_preview {
            if let Some(e) = self.sel_entry().filter(|e| !e.is_dir && is_image_name(&e.name)) {
                let path = join(&self.dir, &e.name);
                let size = e.size;
                if !self.previews.iter().any(|p| p.path == path) {
                    let dec = if size <= PREVIEW_MAX_BYTES { decode_image(&path, PREVIEW_EDGE) } else { None };
                    let (img, ow, oh) = match &dec {
                        Some((im, ow, oh)) => (Some(shrink(im, PREVIEW_EDGE)), *ow, *oh),
                        None => (None, 0, 0),
                    };
                    if !self.thumbs.iter().any(|t| t.path == path) && size <= THUMB_MAX_BYTES {
                        let t = dec.as_ref().map(|(im, ..)| shrink(im, THUMB_EDGE));
                        self.push_thumb(path.clone(), t);
                    }
                    drop(dec);
                    if self.previews.len() >= PREVIEW_CACHE {
                        self.previews.remove(0);
                    }
                    self.previews.push(PreviewImg { path, img, ow, oh });
                    return true;
                }
            }
        }
        // Then the visible rows' thumbnails, one per call.
        for vi in 0..self.last_rows {
            let Some(&k) = self.view.get(self.scroll + vi) else { break };
            let e = &self.all[k];
            if e.is_dir || !is_image_name(&e.name) || e.size > THUMB_MAX_BYTES {
                continue;
            }
            let path = join(&self.dir, &e.name);
            if self.thumbs.iter().any(|t| t.path == path) {
                continue;
            }
            let t = decode_image(&path, THUMB_EDGE).map(|(im, ..)| shrink(&im, THUMB_EDGE));
            self.push_thumb(path, t);
            return true;
        }
        false
    }

    fn push_thumb(&mut self, path: String, img: Option<Img>) {
        if self.thumbs.len() >= THUMB_CACHE {
            self.thumbs.remove(0);
        }
        self.thumbs.push(Thumb { path, img });
    }

    /// An assembled character from the keyboard.
    fn on_char(&mut self, ch: char) -> bool {
        if let Some(Prompt::NewFolder(f)) = self.prompt.as_mut() {
            return ch != '/' && f.insert(ch);
        }
        if self.prompt.is_some() || self.filter_open {
            return false;
        }
        match self.focus {
            Focus::Name => {
                let r = self.name.insert(ch);
                // Typing a name drops a list-selected folder.
                if r && self.sel_entry().map_or(false, |e| e.is_dir) {
                    self.sel = -1;
                }
                self.error = None;
                r
            }
            Focus::List => self.jump_to(ch),
        }
    }

    fn handle_csi(&mut self, fin: u8, first: u32) -> Outcome {
        if let Some(p) = self.prompt.as_mut() {
            return Outcome::Pending(match p {
                Prompt::NewFolder(f) => f.csi(fin, first, self.csi_mod),
                Prompt::Overwrite(_) => false,
            });
        }
        if fin == b'Z' {
            // Shift+Tab.
            self.focus = if self.focus == Focus::List { Focus::Name } else { Focus::List };
            return Outcome::Pending(true);
        }
        if self.filter_open {
            let n = self.filters.len() as i32;
            let changed = match fin {
                b'A' => {
                    self.filter_hot = (self.filter_hot - 1).rem_euclid(n);
                    true
                }
                b'B' => {
                    self.filter_hot = (self.filter_hot + 1).rem_euclid(n);
                    true
                }
                _ => false,
            };
            return Outcome::Pending(changed);
        }
        let page = self.last_rows.max(1) as i32;
        let changed = match (fin, first, self.focus) {
            (b'A', _, _) => self.move_sel(-1),
            (b'B', _, _) => self.move_sel(1),
            (b'~', 5, _) => self.move_sel(-page),
            (b'~', 6, _) => self.move_sel(page),
            (b'H', _, Focus::List) | (b'~', 1 | 7, Focus::List) => {
                let c = self.sel != 0 && !self.view.is_empty();
                if c {
                    self.select(0);
                }
                c
            }
            (b'F', _, Focus::List) | (b'~', 4 | 8, Focus::List) => {
                let last = self.view.len() as i32 - 1;
                let c = last >= 0 && self.sel != last;
                if c {
                    self.select(last as usize);
                }
                c
            }
            (_, _, Focus::Name) => self.name.csi(fin, first, self.csi_mod),
            _ => false,
        };
        Outcome::Pending(changed)
    }

    /// Handle a key event (keycode + modifiers + decoded char; key-ups are
    /// ignored). Editing keys in the active text field (the file name, the
    /// new-folder name) go to its `LineEdit::key_event`: arrows with
    /// Shift / Ctrl / Alt, Home / End, Backspace / Delete (Ctrl / Alt = word),
    /// Ctrl+A / C / X / V / Z / Y and Ctrl+Shift+Z. Everything else — Esc,
    /// Enter, Tab, list navigation (Up / Down / PgUp / PgDn, Home / End /
    /// Backspace in the list), Ctrl+N, typed text — behaves exactly like
    /// the byte path ([`on_key`](Self::on_key)).
    pub fn key_event(&mut self, ev: &crate::sys::KeyEvent) -> Outcome {
        use crate::sys::{
            KEY_A, KEY_BACKSPACE, KEY_DELETE, KEY_END, KEY_ESC, KEY_HOME, KEY_LEFT, KEY_RIGHT, KMOD_ALT, KMOD_ALTGR, KMOD_CTRL, KMOD_SUPER,
        };
        if !ev.down() {
            return Outcome::Pending(false);
        }
        // A key event ends any half-parsed byte sequence.
        self.esc = 0;
        self.u8need = 0;
        self.u8len = 0;
        let ctrl = ev.mods & KMOD_CTRL != 0;
        let alt = ev.mods & KMOD_ALT != 0;
        let sup = ev.mods & KMOD_SUPER != 0;
        let altgr = ev.mods & KMOD_ALTGR != 0;
        if ev.code == KEY_ESC {
            return self.escape();
        }
        let letter = if ctrl && !alt && !altgr && !sup && ev.code >= KEY_A && ev.code < KEY_A + 26 { Some(ev.code - KEY_A) } else { None };
        let editing = (!sup && matches!(ev.code, KEY_LEFT | KEY_RIGHT | KEY_HOME | KEY_END | KEY_BACKSPACE | KEY_DELETE))
            || matches!(letter, Some(0 | 2 | 21 | 23 | 24 | 25));
        if editing {
            if let Some(p) = self.prompt.as_mut() {
                return Outcome::Pending(match p {
                    Prompt::NewFolder(f) => f.ed.key_event(ev).handled(),
                    Prompt::Overwrite(_) => false,
                });
            }
            if !self.filter_open {
                // Ctrl+V pastes into the name even from the list.
                if letter == Some(21) {
                    self.focus = Focus::Name;
                }
                if self.focus == Focus::Name {
                    let r = self.name.ed.key_event(ev);
                    if r.changed() {
                        self.error = None;
                    }
                    return Outcome::Pending(r.handled());
                }
            }
        }
        // Everything else takes the byte path (the event's legacy bytes).
        let mut dirty = false;
        let text = ev.text();
        if text.is_empty() {
            if let Some(c) = char::from_u32(ev.ch).filter(|c| ev.ch != 0 && !c.is_control()) {
                if !(ctrl || alt || sup) || altgr {
                    return Outcome::Pending(self.on_char(c));
                }
            }
            return Outcome::Pending(false);
        }
        let mut buf = [0u8; 8];
        let n = text.len();
        buf[..n].copy_from_slice(text);
        for &b in &buf[..n] {
            match self.on_key(b) {
                Outcome::Pending(d) => dirty |= d,
                o => return o,
            }
        }
        Outcome::Pending(dirty)
    }

    pub fn on_key(&mut self, b: u8) -> Outcome {
        // Escape sequences (arrive one byte per message).
        match self.esc {
            1 => {
                if b == b'[' || b == b'O' {
                    self.esc = 2;
                    self.csi_num = 0;
                    self.csi_p1 = 0;
                    self.csi_semi = false;
                    return Outcome::Pending(false);
                }
                // ESC followed by something else: it was a lone Esc.
                self.esc = 0;
                return self.escape();
            }
            2 => {
                if b.is_ascii_digit() {
                    self.csi_num = self.csi_num.saturating_mul(10).saturating_add((b - b'0') as u32);
                    return Outcome::Pending(false);
                }
                if b == b';' {
                    // Modifier parameter follows: keep the first number.
                    self.csi_p1 = self.csi_num;
                    self.csi_num = 0;
                    self.csi_semi = true;
                    return Outcome::Pending(false);
                }
                self.esc = 0;
                let first = if self.csi_semi { self.csi_p1 } else { self.csi_num };
                self.csi_mod = if self.csi_semi { self.csi_num } else { 0 };
                return self.handle_csi(b, first);
            }
            _ => {}
        }
        // UTF-8 assembly.
        if b >= 0x80 || self.u8need != 0 {
            if b & 0xC0 == 0x80 && self.u8need != 0 {
                self.u8buf[self.u8len as usize] = b;
                self.u8len += 1;
                if self.u8len < self.u8need {
                    return Outcome::Pending(false);
                }
                let n = self.u8need as usize;
                self.u8need = 0;
                self.u8len = 0;
                let ch = core::str::from_utf8(&self.u8buf[..n]).ok().and_then(|s| s.chars().next());
                return Outcome::Pending(ch.map_or(false, |c| self.on_char(c)));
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
                return Outcome::Pending(false);
            }
            if b >= 0x80 {
                return Outcome::Pending(false);
            }
        }
        match b {
            0x1b => {
                self.esc = 1;
                self.esc_at = crate::sys::vdso_uptime_ms();
                Outcome::Pending(false)
            }
            b'\n' | b'\r' => {
                if self.prompt.is_some() {
                    return self.prompt_confirm();
                }
                if self.filter_open {
                    let i = self.filter_hot.max(0) as usize;
                    self.set_filter(i);
                    return Outcome::Pending(true);
                }
                if self.focus == Focus::List {
                    if let Ok(i) = usize::try_from(self.sel) {
                        return self.activate(i);
                    }
                }
                self.accept()
            }
            b'\t' => {
                if self.prompt.is_some() || self.filter_open {
                    return Outcome::Pending(false);
                }
                self.focus = if self.focus == Focus::List { Focus::Name } else { Focus::List };
                Outcome::Pending(true)
            }
            8 | 127 => {
                if let Some(Prompt::NewFolder(f)) = self.prompt.as_mut() {
                    return Outcome::Pending(f.backspace());
                }
                if self.prompt.is_some() || self.filter_open {
                    return Outcome::Pending(false);
                }
                match self.focus {
                    Focus::Name => {
                        self.error = None;
                        Outcome::Pending(self.name.backspace())
                    }
                    // Backspace in the list goes up a folder.
                    Focus::List => {
                        if self.dir == "/" {
                            return Outcome::Pending(false);
                        }
                        let p = parent_of(&self.dir);
                        self.navigate(p);
                        Outcome::Pending(true)
                    }
                }
            }
            0x16 => {
                // Ctrl+V pastes into the active field.
                if let Some(Prompt::NewFolder(f)) = self.prompt.as_mut() {
                    return Outcome::Pending(f.paste());
                }
                if self.prompt.is_none() {
                    self.focus = Focus::Name;
                    return Outcome::Pending(self.name.paste());
                }
                Outcome::Pending(false)
            }
            // Ctrl+A / C / X / Z / Y / W edit the active field.
            0x01 | 0x03 | 0x18 | 0x1a | 0x19 | 0x17 => {
                if let Some(Prompt::NewFolder(f)) = self.prompt.as_mut() {
                    return Outcome::Pending(f.ctrl(b));
                }
                if self.prompt.is_none() && !self.filter_open && self.focus == Focus::Name {
                    self.error = None;
                    return Outcome::Pending(self.name.ctrl(b));
                }
                Outcome::Pending(false)
            }
            0x0e => {
                // Ctrl+N: new folder.
                if self.prompt.is_none() {
                    self.open_new_folder();
                    return Outcome::Pending(true);
                }
                Outcome::Pending(false)
            }
            0x20..=0x7e => Outcome::Pending(self.on_char(b as char)),
            _ => Outcome::Pending(false),
        }
    }
}

/// Width of a filter label row in the popup (logical px; measured on the
/// canvas at its own scale, which `Dc::with_logical` multiplies by `s`).
fn menu_style_width(d: &mut Dc, label: &str) -> i32 {
    menu_style::item_width(d.c, label, "", true)
}

/// A text field: the editor draws its text clipped and scrolled to the
/// caret, with the selection and (focused) the caret.
fn draw_field(d: &mut Dc, r: Rect, f: &mut Field, focused: bool) {
    d.rrect(r, 8, c_field());
    d.ring(r, 8, if focused { c_accent() } else { c_border() });
    let fpx = px(13).max(1) as u32;
    let inner = Rect::new(r.x + 8, r.y + 3, r.w.saturating_sub(16), r.h.saturating_sub(6));
    let col = crate::widget::EditColors::new(c_fg(), c_muted(), c_accent());
    d.with_logical(|c| f.ed.draw(c, inner, fpx, &col, focused));
}

// ── Small scaled draw helper ────────────────────────────────────────────────
struct Dc<'a> {
    c: &'a mut Canvas,
    s: i32,
}
impl Dc<'_> {
    fn sc(&self, v: i32) -> i32 {
        v * self.s
    }
    fn su(&self, v: u32) -> u32 {
        v * self.s.max(1) as u32
    }
    fn rect(&mut self, r: Rect, col: u32) {
        self.c.fill_rect(self.sc(r.x), self.sc(r.y), self.su(r.w), self.su(r.h), col);
    }
    fn rrect(&mut self, r: Rect, rad: u32, col: u32) {
        let (x, y, w, h, rr) = (self.sc(r.x), self.sc(r.y), self.su(r.w), self.su(r.h), self.su(rad));
        self.c.fill_round_rect_aa(x, y, w, h, rr, col);
    }
    /// Translucent rounded fill (`argb`).
    fn dim(&mut self, r: Rect, rad: u32, argb: u32) {
        let (x, y, w, h, rr) = (self.sc(r.x), self.sc(r.y), self.su(r.w), self.su(r.h), self.su(rad));
        self.c.fill_round_rect_blend(x, y, w, h, rr, argb);
    }
    fn ring(&mut self, r: Rect, rad: u32, col: u32) {
        let (x, y, w, h, rr) = (self.sc(r.x), self.sc(r.y), self.su(r.w), self.su(r.h), self.su(rad));
        self.c.stroke_round_rect_aa(x, y, w, h, rr, col);
    }
    fn shadow(&mut self, r: Rect, rad: u32) {
        let (x, y, w, h, rr) = (self.sc(r.x), self.sc(r.y), self.su(r.w), self.su(r.h), self.su(rad));
        let (dy, spread) = (self.sc(6), self.sc(20));
        self.c.soft_shadow_round(x, y, w, h, rr, dy, spread, if crate::apptheme::dark() { 0x50 } else { 0x2C });
    }
    fn line(&mut self, x0: i32, y0: i32, x1: i32, y1: i32, col: u32) {
        let s = self.s;
        self.c.stroke_line_aa(x0 * s, y0 * s, x1 * s, y1 * s, (2 * s).max(1) as u32 * 3 / 4 + 1, col);
    }
    fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        self.c.draw_text_px(x * self.s, y * self.s, t, col, (px * self.s).max(1) as u32);
    }
    fn measure(&mut self, t: &str, px: i32) -> i32 {
        self.c.measure_text_px(t, (px * self.s).max(1) as u32) / self.s
    }
    /// Caret geometry of `t` in logical px.
    fn carets(&mut self, t: &str, px: i32) -> crate::text_layout::TextCarets {
        let mut c = self.c.text_carets(t, (px * self.s).max(1) as u32);
        for x in c.x.iter_mut() {
            *x /= self.s;
        }
        c.width /= self.s;
        c
    }
    /// `t` shortened with "…" to fit `maxw`.
    fn elide(&mut self, t: &str, px: i32, maxw: i32) -> String {
        if self.measure(t, px) <= maxw {
            return String::from(t);
        }
        let chars: Vec<char> = t.chars().collect();
        let (mut lo, mut hi) = (0usize, chars.len());
        while lo < hi {
            let mid = (lo + hi + 1) / 2;
            let mut s: String = chars[..mid].iter().collect();
            s.push('…');
            if self.measure(&s, px) <= maxw {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let mut s: String = chars[..lo].iter().collect();
        s.push('…');
        s
    }
    /// Text in the span `[x, x+w)`: at its start for LTR, right-aligned for RTL.
    fn text_start(&mut self, x: i32, w: i32, y: i32, t: &str, col: u32, px: i32) {
        let tw = self.measure(t, px);
        self.text(crate::i18n::align_start(x, w, tw, 0), y, t, col, px);
    }
    /// Text at the span's end (numbers: right-aligned, left in RTL).
    fn text_end(&mut self, x: i32, w: i32, y: i32, t: &str, col: u32, px: i32) {
        let tw = self.measure(t, px);
        self.text(if is_rtl() { x } else { x + w - tw }, y, t, col, px);
    }
    fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(cx - w / 2, y, t, col, px);
    }
    fn text_c_in(&mut self, r: Rect, t: &str, col: u32, px: i32) {
        self.text_c(r.x + r.w as i32 / 2, r.y + (r.h as i32 - px) / 2, t, col, px);
    }
    fn clip(&mut self, r: Rect) -> (i32, i32, i32, i32) {
        let (x, y, w, h) = (self.sc(r.x), self.sc(r.y), self.su(r.w), self.su(r.h));
        self.c.push_clip(x, y, w, h)
    }
    fn unclip(&mut self, saved: (i32, i32, i32, i32)) {
        self.c.restore_clip(saved);
    }
    /// Run `f` on the canvas in logical coordinates (scale × `s`).
    fn with_logical(&mut self, f: impl FnOnce(&mut Canvas)) {
        let old = self.c.scale();
        self.c.set_scale(old * self.s);
        f(self.c);
        self.c.set_scale(old);
    }
    fn image_fit(&mut self, r: Rect, img: &Img) {
        if img.w == 0 || img.h == 0 || r.w == 0 || r.h == 0 {
            return;
        }
        // Fit inside `r`, keeping the aspect ratio, centred.
        let (bw, bh) = (r.w as u64, r.h as u64);
        let (w, h) = if img.w as u64 * bh > img.h as u64 * bw {
            (bw, (img.h as u64 * bw / img.w as u64).max(1))
        } else {
            ((img.w as u64 * bh / img.h as u64).max(1), bh)
        };
        let x = r.x + (r.w as i32 - w as i32) / 2;
        let y = r.y + (r.h as i32 - h as i32) / 2;
        let s = self.s;
        self.c.blit_image_fit(x * s, y * s, w as u32 * s as u32, h as u32 * s as u32, &img.px, img.w, img.h, None);
    }
    // ── Glyphs (logical px) ──
    fn folder(&mut self, x: i32, y: i32, col: u32) {
        self.rrect(Rect::new(x, y, 8, 5), 2, col);
        self.rrect(Rect::new(x, y + 2, 18, 12), 2, col);
    }
    fn page(&mut self, x: i32, y: i32, col: u32) {
        self.rrect(Rect::new(x + 3, y, 13, 16), 2, col);
        self.rect(Rect::new(x + 6, y + 6, 7, 1), c_card());
        self.rect(Rect::new(x + 6, y + 9, 7, 1), c_card());
    }
    fn image_glyph(&mut self, x: i32, y: i32, col: u32) {
        self.rrect(Rect::new(x + 1, y + 1, 17, 14), 3, col);
        let s = self.s;
        self.c.fill_circle_aa((x + 6) * s, (y + 5) * s, (2 * s) as u32, c_card());
        self.line(x + 3, y + 13, x + 8, y + 8, c_card());
        self.line(x + 8, y + 8, x + 16, y + 13, c_card());
    }
    fn place_icon(&mut self, x: i32, y: i32, kind: PlaceKind, col: u32) {
        match kind {
            PlaceKind::Home => {
                self.line(x + 1, y + 8, x + 9, y + 1, col);
                self.line(x + 9, y + 1, x + 17, y + 8, col);
                self.rrect(Rect::new(x + 4, y + 7, 10, 9), 2, col);
            }
            PlaceKind::Root | PlaceKind::Drive => {
                self.rrect(Rect::new(x, y + 3, 18, 11), 3, col);
                let s = self.s;
                self.c.fill_circle_aa((x + 13) * s, (y + 9) * s, (s * 3 / 2).max(1) as u32, c_side());
            }
            PlaceKind::Folder => self.folder(x, y + 1, col),
        }
    }
    fn arrow_h(&mut self, r: Rect, rtl: bool, col: u32) {
        let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
        let d = if rtl { -1 } else { 1 };
        self.line(cx - 6 * d, cy, cx + 6 * d, cy, col);
        self.line(cx - 6 * d, cy, cx - d, cy - 5, col);
        self.line(cx - 6 * d, cy, cx - d, cy + 5, col);
    }
    fn arrow_up(&mut self, r: Rect, col: u32) {
        let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
        self.line(cx, cy - 6, cx, cy + 6, col);
        self.line(cx, cy - 6, cx - 5, cy - 1, col);
        self.line(cx, cy - 6, cx + 5, cy - 1, col);
    }
    fn folder_plus(&mut self, r: Rect, col: u32) {
        let (x, y) = (r.x + r.w as i32 / 2 - 9, r.y + r.h as i32 / 2 - 7);
        self.folder(x, y, col);
        let (cx, cy) = (x + 9, y + 8);
        let bg = if crate::apptheme::dark() { c_card() } else { 0xFFFFFF };
        self.line(cx - 3, cy, cx + 3, cy, bg);
        self.line(cx, cy - 3, cx, cy + 3, bg);
    }
    fn chevron_down(&mut self, cx: i32, cy: i32, col: u32) {
        self.line(cx - 4, cy - 2, cx, cy + 2, col);
        self.line(cx, cy + 2, cx + 4, cy - 2, col);
    }
    /// A small › (‹ in RTL) path separator.
    fn chevron_side(&mut self, cx: i32, cy: i32, rtl: bool, col: u32) {
        let d = if rtl { -1 } else { 1 };
        self.line(cx - 2 * d, cy - 4, cx + 2 * d, cy, col);
        self.line(cx + 2 * d, cy, cx - 2 * d, cy + 4, col);
    }
    /// A sort-direction caret in the span `[x, x+w)` centred at `cy`.
    fn sort_arrow(&mut self, x: i32, w: i32, cy: i32, desc: bool, col: u32) {
        let cx = x + w / 2;
        let d = if desc { 1 } else { -1 };
        self.line(cx - 4, cy - 2 * d, cx, cy + 2 * d, col);
        self.line(cx, cy + 2 * d, cx + 4, cy - 2 * d, col);
    }
    fn checkbox(&mut self, x: i32, y: i32, on: bool, hover: bool) {
        let r = Rect::new(x, y, 16, 16);
        if on {
            self.rrect(r, 4, c_accent());
            self.line(x + 4, y + 8, x + 7, y + 11, 0xFFFFFF);
            self.line(x + 7, y + 11, x + 12, y + 5, 0xFFFFFF);
        } else {
            self.rrect(r, 4, if hover { c_hover() } else { c_field() });
            self.ring(r, 4, c_border());
        }
    }
}

// ── Images ─────────────────────────────────────────────────────────────────
fn is_image_name(name: &str) -> bool {
    IMAGE_EXTS.iter().any(|e| has_ext(name, e))
}

/// Decode `path` when its header says it is small enough to hold in memory,
/// for display shrunk to fit `fit`×`fit`: JPEGs decode at the smallest DCT
/// scale that still covers that fitted size. Also returns the image's full
/// (displayed) size.
fn decode_image(path: &str, fit: u32) -> Option<(crate::image::Image, u32, u32)> {
    let bytes = crate::sys::read_file_all(&cpath(path))?;
    match peek_dims(&bytes) {
        Some((w, h)) if w as u64 * h as u64 > MAX_PIXELS || w == 0 || h == 0 => return None,
        // Unknown header (SVG, ICO): only small files.
        None if bytes.len() > 512 * 1024 => return None,
        _ => {}
    }
    if let Some((w, h)) = crate::image::jpeg::dimensions(&bytes) {
        // The size `shrink` would give the full image (aspect kept).
        let (w, h) = (w.max(1), h.max(1));
        let (tw, th) = if w <= fit && h <= fit {
            (w, h)
        } else if w >= h {
            (fit, (h * fit / w).max(1))
        } else {
            ((w * fit / h).max(1), fit)
        };
        let img = crate::image::decode_thumbnail(&bytes, tw, th).ok()?;
        return Some((img, w, h));
    }
    crate::image::decode(&bytes).ok().map(|i| {
        let (w, h) = (i.w, i.h);
        (i, w, h)
    })
}

/// Width × height from a PNG / GIF / BMP / JPEG header.
fn peek_dims(b: &[u8]) -> Option<(u32, u32)> {
    let be16 = |i: usize| -> Option<u32> { Some(((*b.get(i)? as u32) << 8) | *b.get(i + 1)? as u32) };
    let be32 = |i: usize| -> Option<u32> { Some((be16(i)? << 16) | be16(i + 2)?) };
    let le16 = |i: usize| -> Option<u32> { Some(*b.get(i)? as u32 | ((*b.get(i + 1)? as u32) << 8)) };
    let le32 = |i: usize| -> Option<u32> { Some(le16(i)? | (le16(i + 2)? << 16)) };
    if b.len() >= 24 && &b[..8] == b"\x89PNG\r\n\x1a\n" {
        return Some((be32(16)?, be32(20)?));
    }
    if b.len() >= 10 && (&b[..6] == b"GIF87a" || &b[..6] == b"GIF89a") {
        return Some((le16(6)?, le16(8)?));
    }
    if b.len() >= 26 && &b[..2] == b"BM" {
        return Some(((le32(18)? as i32).unsigned_abs(), (le32(22)? as i32).unsigned_abs()));
    }
    if b.len() >= 4 && b[0] == 0xFF && b[1] == 0xD8 {
        let mut i = 2;
        while i + 9 < b.len() {
            if b[i] != 0xFF {
                return None;
            }
            let m = b[i + 1];
            if m == 0xFF {
                i += 1;
                continue;
            }
            if (0xD0..=0xD9).contains(&m) || m == 0x01 {
                i += 2;
                continue;
            }
            if (0xC0..=0xCF).contains(&m) && m != 0xC4 && m != 0xC8 && m != 0xCC {
                return Some((be16(i + 7)?, be16(i + 5)?));
            }
            i += 2 + be16(i + 2)? as usize;
        }
        return None;
    }
    None
}

/// Box-filtered copy no larger than `max`×`max` (aspect kept).
fn shrink(img: &crate::image::Image, max: u32) -> Img {
    let (w, h) = (img.w.max(1), img.h.max(1));
    if img.px.len() < (w as usize) * (h as usize) {
        return Img { w: 1, h: 1, px: alloc::vec![0] };
    }
    if w <= max && h <= max {
        return Img { w, h, px: img.px.clone() };
    }
    let (tw, th) = if w >= h { (max, (h * max / w).max(1)) } else { ((w * max / h).max(1), max) };
    let mut px = alloc::vec![0u32; (tw * th) as usize];
    for ty in 0..th {
        let (y0, y1) = (ty * h / th, ((ty + 1) * h / th).max(ty * h / th + 1));
        for tx in 0..tw {
            let (x0, x1) = (tx * w / tw, ((tx + 1) * w / tw).max(tx * w / tw + 1));
            let (mut a, mut r, mut g, mut bl, mut n) = (0u32, 0u32, 0u32, 0u32, 0u32);
            // Sample at most a 4×4 grid per output pixel (bounded work on big images).
            let sy = ((y1 - y0) / 4).max(1);
            let sx = ((x1 - x0) / 4).max(1);
            let mut y = y0;
            while y < y1.min(h) {
                let row = (y * w) as usize;
                let mut x = x0;
                while x < x1.min(w) {
                    let p = img.px[row + x as usize];
                    a += p >> 24;
                    r += (p >> 16) & 0xFF;
                    g += (p >> 8) & 0xFF;
                    bl += p & 0xFF;
                    n += 1;
                    x += sx;
                }
                y += sy;
            }
            let n = n.max(1);
            px[(ty * tw + tx) as usize] = ((a / n) << 24) | ((r / n) << 16) | ((g / n) << 8) | (bl / n);
        }
    }
    Img { w: tw, h: th, px }
}

// ── Places ─────────────────────────────────────────────────────────────────
/// The logged-in user's home folder (root → `/root`, else `/Users/<name>`;
/// falls back to `/Users/user`, then `/`).
pub fn home_dir() -> String {
    let si = crate::sys::session_info();
    let uid = if si.has_session != 0 { si.uid } else { crate::sys::getuid() };
    let end = si.username.iter().position(|&c| c == 0).unwrap_or(si.username.len());
    let user = core::str::from_utf8(&si.username[..end]).unwrap_or("");
    if uid == 0 && is_dir("/root") {
        return String::from("/root");
    }
    if !user.is_empty() {
        let h = join("/Users", user);
        if is_dir(&h) {
            return h;
        }
    }
    if is_dir("/Users/user") {
        return String::from("/Users/user");
    }
    String::from("/")
}

fn build_places() -> Vec<Place> {
    let home = home_dir();
    let mut v = Vec::new();
    v.push(Place { label: PlaceLabel::Key("files.place.home"), path: home.clone(), kind: PlaceKind::Home });
    for (key, sub) in [
        ("files.desktop", "Desktop"),
        ("fd2.documents", "Documents"),
        ("fd2.pictures", "Pictures"),
        ("fd2.downloads", "Downloads"),
    ] {
        let p = join(&home, sub);
        if is_dir(&p) {
            v.push(Place { label: PlaceLabel::Key(key), path: p, kind: PlaceKind::Folder });
        }
    }
    v.push(Place { label: PlaceLabel::Key("files.place.root"), path: String::from("/"), kind: PlaceKind::Root });
    // Mounted volumes.
    let mut idx = 0u64;
    while v.len() < 14 {
        let mut de = crate::sys::DirEntry::zeroed();
        if crate::sys::readdir(b"/Volumes\0", idx, &mut de) <= 0 {
            break;
        }
        idx += 1;
        let name = de.name_str();
        if name.is_empty() || name.starts_with('.') || !de.is_dir() {
            continue;
        }
        v.push(Place { label: PlaceLabel::Name(String::from(name)), path: join("/Volumes", name), kind: PlaceKind::Drive });
    }
    v
}

// ── path/string helpers ──────────────────────────────────────────────────────
fn cpath(p: &str) -> Vec<u8> {
    let mut v = Vec::with_capacity(p.len() + 1);
    v.extend_from_slice(p.as_bytes());
    v.push(0);
    v
}
fn stat(p: &str) -> Option<crate::sys::Stat> {
    let mut st = crate::sys::Stat::zeroed();
    (crate::sys::stat(&cpath(p), &mut st) >= 0).then_some(st)
}
fn is_dir(p: &str) -> bool {
    stat(p).map_or(false, |s| s.is_dir())
}
/// "Oct 14 14:05" / "14 oct. 14:05" (UTC, localized digits); 0 → "—".
fn fmt_time(secs: u32) -> String {
    if secs == 0 {
        return String::from("—");
    }
    let d = crate::i18n::DateTime::from_unix(secs as i64);
    let f = crate::i18n::fmt();
    let (day, mo) = (f.int(d.day as i64), f.month_short(d.month));
    let mut s = if f.loc == crate::i18n::Locale::En { String::from(mo) + " " + &day } else { day + " " + mo };
    s.push(' ');
    s.push_str(&f.time(d.hour, d.minute, true));
    s
}
/// Case-insensitive name order (natural for ASCII digits runs is overkill here).
fn cmp_names(a: &str, b: &str) -> core::cmp::Ordering {
    let la = a.chars().flat_map(|c| c.to_lowercase());
    let lb = b.chars().flat_map(|c| c.to_lowercase());
    la.cmp(lb).then_with(|| a.cmp(b))
}
fn byte_of(s: &str, col: usize) -> usize {
    s.char_indices().nth(col).map(|(b, _)| b).unwrap_or(s.len())
}
fn has_ext(name: &str, ext: &str) -> bool {
    let (n, e) = (name.len(), ext.len());
    if n < e + 1 || name.as_bytes()[n - e - 1] != b'.' || !name.is_char_boundary(n - e) {
        return false;
    }
    name[n - e..].eq_ignore_ascii_case(ext)
}
fn base(p: &str) -> &str {
    match p.trim_end_matches('/').rfind('/') {
        Some(i) => &p[i + 1..],
        None => p,
    }
}
fn parent_of(p: &str) -> String {
    if p == "/" {
        return String::from("/");
    }
    let t = p.trim_end_matches('/');
    match t.rfind('/') {
        Some(0) | None => String::from("/"),
        Some(i) => String::from(&t[..i]),
    }
}
fn join(dir: &str, name: &str) -> String {
    let mut p = String::from(dir);
    if !p.ends_with('/') {
        p.push('/');
    }
    p.push_str(name);
    p
}
