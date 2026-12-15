//! Files app state and every user action: navigation, filtering (hidden files,
//! search), selection (single / multi / range), file operations (new folder,
//! new file, rename, trash / restore / permanent delete, copy / cut / paste),
//! opening files in other apps, the editable location bar, the context menu,
//! toolbar tooltips and the dialogs — plus the keyboard / mouse / wheel
//! dispatch that drives them.
//!
//! Selection model: `marked[i]` flags entries (indices into `entries`); the
//! `cursor` is a position in the filtered `vis` list. A plain click / arrow
//! selects exactly one item; the row checkbox, Ctrl+A and Shift+arrows (the
//! kernel encodes Shift into the escape sequence, `ESC[1;2B`) build a
//! multi-selection. Pointer events carry no modifier state, so Ctrl/Shift+click
//! isn't available — the checkbox column is the mouse multi-select affordance.
//!
//! Text entry: prompts (New Folder / New File / Rename) and confirmations
//! (permanent delete, Empty Trash) are toolkit [`Dialog`]s; the location bar
//! and the Properties owner field are toolkit [`TextInput`]s. While one of
//! them is active, raw key bytes go to it ([`State::raw_byte`]) and the decoded
//! Enter / Escape events resolve it ([`State::raw_ev`]).

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use mikro_gui::i18n::{tr, trf};
use mikro_gui::sys;
use mikro_gui::widget::line_edit::{EditResult, LineEdit};
use mikro_gui::widget::{Dialog, EventCtx, TextInput, Widget, WidgetEvent};

use crate::fsops::{self, base_name, cpath, errname, errstr, join_path, parent_path, Entry, Trash};
use crate::keys::{Key, KeyEv};
use crate::look::{self, Look};
use crate::search::{self, Filters};
use crate::ui::{self, classify, Kind, Pen, Tb};

/// How long a status-bar message stays up (main-loop ticks).
const STATUS_TICKS: u32 = 450;
/// Max gap between clicks of a double-click (main-loop ticks).
const DOUBLE_CLICK_TICKS: u32 = 40;
/// Pointer rest time before a toolbar tooltip appears.
const TIP_DELAY_MS: i64 = 500;

const NOTEPAD: &[u8] = b"/Applications/notepad";
const PREVIEW: &[u8] = b"/Applications/preview";
/// Handoff files: the absolute path to open, read + unlinked by the app at startup.
pub const OPEN_NOTEPAD: &str = "/tmp/.open-notepad";
pub const OPEN_PREVIEW: &str = "/tmp/.open-preview";

/// `key` with its two `{}` placeholders filled in order.
pub fn tr2(key: &'static str, a: &str, b: &str) -> String {
    tr(key).replacen("{}", a, 1).replacen("{}", b, 1)
}

/// `List` = Details (columns), `Grid` = Icons, `Compact` = List (dense rows).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum View { List, Grid, Compact }

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SortKey { Name, Type, Size, Modified }

/// A browser tab: its folder, history and scroll position. The active tab's
/// live values are in `State` (`cwd`, `back`, `fwd`, `scroll`); this copy is
/// refreshed whenever the user switches away from it.
pub struct Tab {
    pub cwd: String,
    pub back: Vec<String>,
    pub fwd: Vec<String>,
    pub scroll: usize,
}

/// Menu-bar menus, left to right.
pub const MENUBAR: [&str; 5] = ["files.mb.file", "files.mb.edit", "files.mb.view", "files.mb.go", "files.mb.help"];
const HISTORY_MAX: usize = 50;
pub const MAX_TABS: usize = 8;
/// Where a drag hovering over the window would drop.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DropAt {
    /// A folder in the listing (position in `vis`).
    Item(usize),
    /// A sidebar place.
    Place(usize),
    /// A tab (its folder).
    Tab(usize),
}

/// Pointer travel before a press on an item becomes a drag.
const DRAG_SLOP: i32 = 6;

/// Window-control requests to the compositor (`wsproto::WINCTL` ops).
pub const WINREQ_FULLSCREEN: u8 = 1;

pub struct Place {
    /// Catalog key (translated when drawn, so a language change is live).
    pub label: &'static str,
    pub path: String,
    pub icon: u8,
}

pub struct Status {
    pub text: String,
    pub err: bool,
    pub at: u32,
}

/// What the pointer is resting on (for the tooltip bubble).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Tip {
    Tb(Tb),
    /// Empty space in the breadcrumb row (click to type a location).
    Loc,
}

// ── Menus / dialogs ──────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Act {
    Open,
    OpenNotepad,
    Rename,
    Copy,
    Cut,
    Paste,
    Trash,
    DeleteForever,
    Restore,
    EmptyTrash,
    Props,
    FolderProps,
    NewFolder,
    NewFile,
    GoTo,
    ToggleHidden,
    SelectAll,
    Refresh,
    ViewList,
    ViewGrid,
    ViewCompact,
    NewTab,
    CloseTab,
    NewWindow,
    OpenInNewTab,
    Back,
    Forward,
    Up,
    GoHome,
    GoDesktop,
    GoTrash,
    TogglePreview,
    SortBy(SortKey),
    SortDesc,
    ZoomIn,
    ZoomOut,
    ZoomReset,
    FullScreen,
    QuickLook,
    Shortcuts,
    CloseWindow,
    FilterKind(u8),
    FilterSize(u8),
    FilterDate(u8),
    ClearSearch,
}

pub struct MenuItem {
    pub act: Act,
    pub label: &'static str,
    pub hint: &'static str,
    pub enabled: bool,
    pub check: bool,
    pub sep_before: bool,
}

pub struct Menu {
    pub x: i32,
    pub y: i32,
    pub items: Vec<MenuItem>,
    /// Keyboard-highlighted item (-1 none).
    pub sel: i32,
    pub from_toolbar: bool,
    /// Menu-bar menu index (-1: a context / toolbar menu).
    pub bar: i32,
}

/// What the open toolkit dialog (`State::dlg`) is asking.
pub enum DlgKind {
    None,
    NewFolder,
    NewFile,
    /// Rename; holds the original name.
    Rename(String),
    DeleteForever(Vec<String>),
    EmptyTrash,
}

/// The Properties card: info rows plus editable permissions (and owner, for root).
pub struct PropsDlg {
    pub path: String,
    pub title: String,
    pub kind: Kind,
    pub rows: Vec<(&'static str, String)>,
    /// On-disk mode at the last stat.
    pub mode: u32,
    /// Mode being edited (the low 9 bits are what the checkboxes show).
    pub new_mode: u32,
    pub uid: u32,
    pub gid: u32,
    /// Owner display text ("name (uid N)").
    pub owner: String,
    /// Owner uid field — only for root (`getuid() == 0`).
    pub uid_field: Option<Box<TextInput>>,
    /// Last Apply outcome: (message, is_error).
    pub result: Option<(String, bool)>,
}

impl PropsDlg {
    /// Something to apply: changed permission bits or a different uid.
    pub fn dirty(&self) -> bool {
        (self.new_mode ^ self.mode) & 0o777 != 0
            || self.uid_field.as_ref().map_or(false, |f| f.value().trim() != format!("{}", self.uid))
    }
}

pub enum Modal {
    None,
    Props(PropsDlg),
    /// Quick Look (Space): a large preview of the cursor item.
    Look(Look),
    /// Help → Keyboard Shortcuts.
    Help,
}

// ── State ────────────────────────────────────────────────────────────────────
pub struct State {
    pub cwd: String,
    pub entries: Vec<Entry>,
    /// Indices into `entries` that pass the hidden-file + search filters.
    pub vis: Vec<usize>,
    /// Multi-selection flags, parallel to `entries`.
    pub marked: Vec<bool>,
    /// Focused item: a position in `vis`.
    pub cursor: Option<usize>,
    /// Range-selection anchor (position in `vis`) for Shift+arrows.
    pub anchor: Option<usize>,
    /// First visible row (list rows / grid tile-rows).
    pub scroll: usize,
    pub view: View,
    pub show_hidden: bool,
    pub hidden_count: usize,
    /// The search query (mirrors `search_ed`, which edits it).
    pub search: String,
    pub search_ed: LineEdit,
    pub search_focus: bool,
    pub load_err: Option<String>,

    pub places: Vec<Place>,
    pub n_main_places: usize,
    pub home: String,
    pub trash: Trash,
    pub uid: u32,
    pub username: String,
    pub users: Vec<(u32, String)>,

    /// Clipboard: absolute paths, and whether Paste moves (cut) or copies.
    pub clip: Vec<String>,
    pub clip_cut: bool,

    pub menu: Option<Menu>,
    pub modal: Modal,
    /// Toolkit dialog (prompt / confirmation) and what it is for.
    pub dlg: Option<Box<Dialog>>,
    pub dlg_kind: DlgKind,
    /// The location bar while it is being edited (replaces the breadcrumb).
    pub loc_edit: Option<Box<TextInput>>,
    pub status: Option<Status>,
    /// Next render must repaint everything (not just an open modal's card).
    pub full_redraw: bool,

    pub hover: i32,
    pub last_click: (i32, u32),
    pub tick: u32,

    /// Tooltip target under the pointer, when it started resting there, and
    /// whether the bubble is up.
    pub tip: Option<Tip>,
    pub tip_since: i64,
    pub tip_shown: bool,
    pub mouse: (i32, i32),
    /// Right edge of the last breadcrumb segment (set at render).
    pub crumb_end: i32,

    pub tabs: Vec<Tab>,
    pub tab: usize,
    /// Back / forward history of the active tab.
    pub back: Vec<String>,
    pub fwd: Vec<String>,
    pub sort: SortKey,
    pub sort_desc: bool,
    /// The right-hand preview / details pane is shown (if the window is wide enough).
    pub show_preview: bool,
    /// Cached preview of the selected item for the pane.
    pub preview: Option<Look>,
    /// Modifier keys held (KMOD_*), tracked from key events: Ctrl/Shift+click.
    pub mods: u8,
    /// A window-control request for the compositor (WINREQ_*), sent by main.
    pub winreq: Option<u8>,
    /// Menu-bar label spans (x, w), set at render for hit-testing.
    pub bar_x: Vec<(i32, i32)>,
    /// The window should close (File → Close Window).
    pub quit: bool,
    /// Icons-view thumbnails (path → shrunk image), most recent last.
    pub thumbs: Vec<(String, Option<mikro_gui::image::Image>)>,
    /// Visible images still lacking a thumbnail (filled at render).
    pub thumb_want: Vec<(String, u64)>,

    /// Drag and drop: a press that may become a drag (x, y, item position).
    pub drag_cand: Option<(i32, i32, usize)>,
    /// A drag this window started is in flight (until DND_DONE).
    pub dragging: bool,
    /// A drag to start, for main to send: (label, count, payload).
    pub dnd_out: Option<(String, u16, String)>,
    /// Payload of an incoming drop (DND_PAYLOAD chunks).
    pub dnd_in: Vec<u8>,
    /// Drop target under a hovering drag.
    pub drop_hover: Option<DropAt>,

    /// Advanced search: include subfolders, the kind / size / date filters,
    /// whether `entries` currently holds recursive results (relative names),
    /// whether that walk hit its limits, and when a debounced search is due.
    pub search_rec: bool,
    pub filters: Filters,
    pub results: bool,
    pub results_truncated: bool,
    pub search_due: u32,
    /// UI locale id the cached text (Properties rows, sort order) was built in.
    pub lang: u8,
}

impl State {
    pub fn new() -> State {
        let si = sys::session_info();
        let uid = if si.has_session != 0 { si.uid } else { sys::getuid() };
        let users = sys::list_users();
        let mut username = if si.has_session != 0 {
            let end = si.username.iter().position(|&c| c == 0).unwrap_or(si.username.len());
            String::from(core::str::from_utf8(&si.username[..end]).unwrap_or(""))
        } else { String::new() };
        if username.is_empty() {
            if let Some((_, n)) = users.iter().find(|(u, _)| *u == uid) { username = n.clone(); }
        }
        let home = fsops::home_dir(uid, &username);
        let trash = Trash::new(&home);

        let mut places = Vec::new();
        let mut add = |label: &'static str, path: &str, icon: u8, always: bool| {
            if always || fsops::is_dir(path) {
                places.push(Place { label, path: String::from(path), icon });
            }
        };
        add("files.place.home", &home, ui::I_HOME, true);
        add("files.place.applications", "/Applications", ui::I_APP, false);
        add("files.place.system", "/System", ui::I_SYS, false);
        add("files.place.library", "/Library", ui::I_DOC, false);
        add("files.place.users", "/Users", ui::I_HOME, false);
        add("files.place.temp", "/tmp", ui::I_DL, false);
        add("files.place.trash", &trash.dir, ui::I_TRASH, true);
        let n_main_places = places.len();
        places.push(Place { label: "files.place.root", path: String::from("/"), icon: ui::I_SYS });
        for (l, p, i) in [
            ("files.place.volumes", "/Volumes", ui::I_SYS),
            ("files.place.developer", "/Developer", ui::I_STAR),
            ("files.place.devices", "/dev", ui::I_SYS),
        ] {
            if fsops::is_dir(p) { places.push(Place { label: l, path: String::from(p), icon: i }); }
        }

        let mut st = State {
            cwd: String::from("/"),
            entries: Vec::new(),
            vis: Vec::new(),
            marked: Vec::new(),
            cursor: None,
            anchor: None,
            scroll: 0,
            view: View::List,
            show_hidden: false,
            hidden_count: 0,
            search: String::new(),
            search_ed: LineEdit::new().max_bytes(200),
            search_focus: false,
            load_err: None,
            places,
            n_main_places,
            home: home.clone(),
            trash,
            uid,
            username,
            users,
            clip: Vec::new(),
            clip_cut: false,
            menu: None,
            modal: Modal::None,
            dlg: None,
            dlg_kind: DlgKind::None,
            loc_edit: None,
            status: None,
            full_redraw: true,
            hover: -1,
            last_click: (-1, 0),
            tick: 0,
            tip: None,
            tip_since: 0,
            tip_shown: false,
            mouse: (0, 0),
            crumb_end: 0,
            tabs: Vec::new(),
            tab: 0,
            back: Vec::new(),
            fwd: Vec::new(),
            sort: SortKey::Name,
            sort_desc: false,
            show_preview: true,
            preview: None,
            mods: 0,
            winreq: None,
            bar_x: Vec::new(),
            quit: false,
            thumbs: Vec::new(),
            thumb_want: Vec::new(),
            drag_cand: None,
            dragging: false,
            dnd_out: None,
            dnd_in: Vec::new(),
            drop_hover: None,
            search_rec: false,
            filters: Filters::default(),
            results: false,
            results_truncated: false,
            search_due: 0,
            lang: mikro_gui::i18n::locale().id(),
        };
        st.load_prefs();
        if !st.navigate(&home) { st.navigate("/"); }
        st.back.clear();
        st.tabs.push(Tab { cwd: st.cwd.clone(), back: Vec::new(), fwd: Vec::new(), scroll: 0 });
        st
    }

    // ── Preferences (~/.config/files.conf) ───────────────────────────────────
    fn prefs_path(&self) -> String { join_path(&join_path(&self.home, ".config"), "files.conf") }

    fn load_prefs(&mut self) {
        let Some(b) = sys::read_file(&cpath(&self.prefs_path())) else { return };
        let s = String::from_utf8_lossy(&b);
        for line in s.lines() {
            let Some((k, v)) = line.split_once('=') else { continue };
            match (k.trim(), v.trim()) {
                ("view", "icons") => self.view = View::Grid,
                ("view", "list") => self.view = View::Compact,
                ("view", "details") => self.view = View::List,
                ("zoom", z) => { if let Ok(z) = z.parse::<i32>() { ui::set_zoom(z); } }
                ("sort", "type") => self.sort = SortKey::Type,
                ("sort", "size") => self.sort = SortKey::Size,
                ("sort", "modified") => self.sort = SortKey::Modified,
                ("desc", v) => self.sort_desc = v == "1",
                ("preview", v) => self.show_preview = v != "0",
                ("hidden", v) => self.show_hidden = v == "1",
                _ => {}
            }
        }
        ui::set_preview(self.show_preview);
    }

    pub fn save_prefs(&self) {
        let view = match self.view { View::Grid => "icons", View::Compact => "list", View::List => "details" };
        let sort = match self.sort { SortKey::Name => "name", SortKey::Type => "type", SortKey::Size => "size", SortKey::Modified => "modified" };
        let s = format!(
            "view={}\nzoom={}\nsort={}\ndesc={}\npreview={}\nhidden={}\n",
            view, ui::zoom(), sort, self.sort_desc as u8, self.show_preview as u8, self.show_hidden as u8
        );
        let _ = sys::mkdir(&cpath(&join_path(&self.home, ".config")), 0o755);
        let _ = sys::write_file(&cpath(&self.prefs_path()), s.as_bytes());
    }

    // ── Status bar ───────────────────────────────────────────────────────────
    pub fn info(&mut self, t: String) { self.status = Some(Status { text: t, err: false, at: self.tick }); self.full_redraw = true; }
    pub fn error(&mut self, t: String) { self.status = Some(Status { text: t, err: true, at: self.tick }); self.full_redraw = true; }
    fn fail(&mut self, what: &str, e: i64) { self.error(tr2("files.failed", what, &errstr(e))); }

    /// Expire the status message. Returns true when the screen needs a redraw.
    pub fn expire_status(&mut self) -> bool {
        if let Some(s) = &self.status {
            if self.tick.wrapping_sub(s.at) > STATUS_TICKS {
                self.status = None;
                self.full_redraw = true;
                return true;
            }
        }
        false
    }

    // ── Navigation / listing ─────────────────────────────────────────────────
    pub fn in_trash(&self) -> bool { self.cwd == self.trash.dir }
    fn inside_trash(&self) -> bool { fsops::is_within(&self.cwd, &self.trash.dir) }

    /// Go to `path` (recorded in the tab's back history). On failure the
    /// current folder stays and the error is shown.
    pub fn navigate(&mut self, path: &str) -> bool {
        let from = self.cwd.clone();
        if !self.navigate_raw(path) { return false; }
        if from != self.cwd {
            self.back.push(from);
            if self.back.len() > HISTORY_MAX { self.back.remove(0); }
            self.fwd.clear();
        }
        true
    }

    /// Go to `path` without touching the history.
    fn navigate_raw(&mut self, path: &str) -> bool {
        if path == self.trash.dir {
            if let Err(e) = self.trash.ensure() { self.fail(tr("files.what.open_trash"), e); return false; }
        }
        match fsops::load_dir(path) {
            Ok(es) => {
                self.cwd = String::from(path);
                self.marked = alloc::vec![false; es.len()];
                self.entries = es;
                self.load_err = None;
                self.search.clear();
                self.search_ed.clear();
                self.search_focus = false;
                self.loc_edit = None;
                self.cursor = None;
                self.anchor = None;
                self.scroll = 0;
                self.hover = -1;
                self.menu = None;
                self.preview = None;
                self.results = false;
                self.search_due = 0;
                self.refilter();
                true
            }
            Err(e) => {
                self.error(tr2("files.err.cant_open", base_name(path), &errstr(e)));
                false
            }
        }
    }

    /// Re-read the current folder, keeping the selection (by name) and, if
    /// given, focusing `focus` instead.
    pub fn reload(&mut self, focus: Option<&str>) {
        let keep: Vec<String> = self.selected().iter().map(|&i| self.entries[i].name.clone()).collect();
        let cur_name = self.cursor.and_then(|c| self.vis.get(c)).map(|&i| self.entries[i].name.clone());
        if self.results {
            let (es, cut) = search::recursive(&self.cwd, &self.search, &self.filters, self.show_hidden, &self.trash.dir);
            self.entries = es;
            self.results_truncated = cut;
        } else {
            match fsops::load_dir(&self.cwd) {
                Ok(es) => { self.entries = es; self.load_err = None; }
                Err(e) => { self.entries.clear(); self.load_err = Some(trf("files.err.read_folder", &errstr(e))); }
            }
        }
        self.marked = alloc::vec![false; self.entries.len()];
        self.refilter();
        self.cursor = None;
        self.anchor = None;
        if let Some(f) = focus {
            self.focus_name(f, true);
        } else {
            for n in &keep {
                if let Some(i) = self.entries.iter().position(|e| &e.name == n) { self.marked[i] = true; }
            }
            if let Some(n) = cur_name {
                self.cursor = self.vis.iter().position(|&i| self.entries[i].name == n);
            }
            if self.cursor.is_none() && !self.vis.is_empty() && !keep.is_empty() {
                self.cursor = Some(0);
            }
        }
        self.clamp_scroll();
    }

    /// Rebuild `vis` from the hidden-file and search filters.
    pub fn refilter(&mut self) {
        let cur = self.cursor.and_then(|c| self.vis.get(c).copied());
        let trash = self.in_trash();
        let mut hidden = 0;
        self.vis.clear();
        let now = sys::gettime();
        for (i, e) in self.entries.iter().enumerate() {
            let name = base_name(&e.name);
            if trash && e.name == fsops::INFO_DIR { continue; }
            if name.starts_with('.') && !self.show_hidden { hidden += 1; continue; }
            if !search::name_matches(name, &self.search) { continue; }
            if !self.filters.accept(e, now) { continue; }
            self.vis.push(i);
        }
        self.sort_vis();
        self.hidden_count = hidden;
        // Drop marks on items that are no longer visible.
        for (i, m) in self.marked.iter_mut().enumerate() {
            if *m && !self.vis.contains(&i) { *m = false; }
        }
        self.cursor = cur.and_then(|ei| self.vis.iter().position(|&v| v == ei));
        self.anchor = None;
        self.clamp_scroll();
    }

    /// Order `vis` by the sort key (folders always first).
    fn sort_vis(&mut self) {
        let es = &self.entries;
        let (key, desc) = (self.sort, self.sort_desc);
        let lower: Vec<String> = es.iter().map(|e| e.name.to_lowercase()).collect();
        let kinds: Vec<&'static str> = es.iter().map(|e| classify(&e.name, e.is_dir, e.mode).label).collect();
        self.vis.sort_by(|&a, &b| {
            let (ea, eb) = (&es[a], &es[b]);
            if ea.is_dir != eb.is_dir {
                return eb.is_dir.cmp(&ea.is_dir);
            }
            let ord = match key {
                SortKey::Name => lower[a].cmp(&lower[b]),
                SortKey::Type => kinds[a].cmp(kinds[b]).then_with(|| lower[a].cmp(&lower[b])),
                SortKey::Size => ea.size.cmp(&eb.size).then_with(|| lower[a].cmp(&lower[b])),
                SortKey::Modified => ea.mtime.cmp(&eb.mtime).then_with(|| lower[a].cmp(&lower[b])),
            };
            if desc { ord.reverse() } else { ord }
        });
    }

    pub fn set_sort(&mut self, key: SortKey) {
        if self.sort == key { self.sort_desc = !self.sort_desc; } else { self.sort = key; self.sort_desc = false; }
        let keep = self.cursor.and_then(|c| self.vis.get(c).copied());
        self.refilter();
        self.cursor = keep.and_then(|ei| self.vis.iter().position(|&v| v == ei));
        self.save_prefs();
    }

    // ── Advanced search ──────────────────────────────────────────────────────
    /// The search filter row is shown.
    pub fn search_panel(&self) -> bool {
        self.search_focus || !self.search.is_empty() || self.filters.active() || self.search_rec
    }

    /// Run a due debounced search. True when the listing changed.
    pub fn search_tick(&mut self) -> bool {
        if self.search_due == 0 || (self.tick.wrapping_sub(self.search_due) as i32) < 0 { return false; }
        self.search_due = 0;
        self.run_search();
        true
    }

    /// Search the current folder and its subfolders now.
    pub fn run_search(&mut self) {
        if !self.search_rec || (self.search.is_empty() && !self.filters.active()) { return; }
        let (es, cut) = search::recursive(&self.cwd, &self.search, &self.filters, self.show_hidden, &self.trash.dir);
        self.marked = alloc::vec![false; es.len()];
        self.entries = es;
        self.results = true;
        self.results_truncated = cut;
        self.cursor = None;
        self.anchor = None;
        self.scroll = 0;
        self.preview = None;
        self.refilter();
        self.full_redraw = true;
    }

    /// Back from recursive results to the folder's own listing.
    pub fn leave_results(&mut self) {
        self.search_due = 0;
        if self.results {
            self.results = false;
            self.results_truncated = false;
            self.reload(None);
        }
    }

    pub fn set_scope(&mut self, subfolders: bool) {
        self.search_rec = subfolders;
        if subfolders { self.run_search(); } else { self.leave_results(); }
        self.refilter();
    }

    pub fn clear_search(&mut self) {
        self.search.clear();
        self.search_ed.clear();
        self.filters = Filters::default();
        self.search_rec = false;
        self.search_focus = false;
        self.leave_results();
        self.refilter();
    }

    // ── History / tabs ───────────────────────────────────────────────────────
    pub fn go_back(&mut self) {
        while let Some(p) = self.back.pop() {
            let from = self.cwd.clone();
            if self.navigate_raw(&p) {
                self.fwd.push(from.clone());
                self.focus_name(base_name(&from), true);
                return;
            }
        }
    }

    pub fn go_forward(&mut self) {
        while let Some(p) = self.fwd.pop() {
            let from = self.cwd.clone();
            if self.navigate_raw(&p) { self.back.push(from); return; }
        }
    }

    fn save_tab(&mut self) {
        if let Some(t) = self.tabs.get_mut(self.tab) {
            t.cwd = self.cwd.clone();
            t.back = self.back.clone();
            t.fwd = self.fwd.clone();
            t.scroll = self.scroll;
        }
    }

    pub fn switch_tab(&mut self, i: usize) {
        if i >= self.tabs.len() || i == self.tab { return; }
        self.save_tab();
        self.tab = i;
        let (cwd, back, fwd, scroll) = {
            let t = &self.tabs[i];
            (t.cwd.clone(), t.back.clone(), t.fwd.clone(), t.scroll)
        };
        if !self.navigate_raw(&cwd) { let h = self.home.clone(); self.navigate_raw(&h); }
        self.back = back;
        self.fwd = fwd;
        self.scroll = scroll;
        self.clamp_scroll();
    }

    pub fn new_tab(&mut self, path: &str) {
        if self.tabs.len() >= MAX_TABS { self.error(String::from(tr("files.err.too_many_tabs"))); return; }
        self.save_tab();
        self.tabs.push(Tab { cwd: String::from(path), back: Vec::new(), fwd: Vec::new(), scroll: 0 });
        let i = self.tabs.len() - 1;
        self.tab = i;
        if !self.navigate_raw(path) { let h = self.home.clone(); self.navigate_raw(&h); }
        self.back.clear();
        self.fwd.clear();
    }

    pub fn close_tab(&mut self, i: usize) {
        if self.tabs.len() <= 1 { self.quit = true; return; }
        if i >= self.tabs.len() { return; }
        self.save_tab();
        self.tabs.remove(i);
        let next = if i < self.tab || self.tab >= self.tabs.len() { self.tab.saturating_sub(1) } else { self.tab };
        // Force a reload of the (possibly same-index) tab now active.
        self.tab = usize::MAX;
        let t = next.min(self.tabs.len() - 1);
        let (cwd, back, fwd, scroll) = { let x = &self.tabs[t]; (x.cwd.clone(), x.back.clone(), x.fwd.clone(), x.scroll) };
        self.tab = t;
        if !self.navigate_raw(&cwd) { let h = self.home.clone(); self.navigate_raw(&h); }
        self.back = back;
        self.fwd = fwd;
        self.scroll = scroll;
        self.clamp_scroll();
    }

    /// Display name of tab `i` (its folder).
    pub fn tab_title(&self, i: usize) -> String {
        let cwd = if i == self.tab { &self.cwd } else { &self.tabs[i].cwd };
        if *cwd == self.home { String::from(tr("files.place.home")) }
        else if *cwd == self.trash.dir { String::from(tr("files.place.trash")) }
        else if cwd == "/" { String::from(tr("files.place.root")) }
        else { String::from(base_name(cwd)) }
    }

    // ── Zoom ─────────────────────────────────────────────────────────────────
    pub fn zoom_by(&mut self, d: i32) {
        let before = ui::zoom();
        ui::set_zoom(before + d);
        if ui::zoom() != before {
            self.clamp_scroll();
            if let Some(c) = self.cursor { self.ensure_visible(c); }
            self.save_prefs();
        }
    }

    // ── Thumbnails ───────────────────────────────────────────────────────────
    /// Cached thumbnail for `path`: Some(Some) ready, Some(None) failed, None not yet.
    pub fn thumb(&self, path: &str) -> Option<Option<&mikro_gui::image::Image>> {
        self.thumbs.iter().rev().find(|(p, _)| p == path).map(|(_, t)| t.as_ref())
    }

    /// Decode one pending thumbnail (one per frame keeps the UI responsive).
    /// Returns true if a redraw is needed.
    pub fn load_one_thumb(&mut self) -> bool {
        let Some((path, size)) = self.thumb_want.pop() else { return false };
        if self.thumb(&path).is_some() { return !self.thumb_want.is_empty(); }
        let t = look::thumbnail(&path, size);
        self.thumbs.push((path, t));
        if self.thumbs.len() > 96 { self.thumbs.remove(0); }
        self.full_redraw = true;
        true
    }

    // ── Quick Look / preview pane ────────────────────────────────────────────
    pub fn quick_look(&mut self) {
        let Some(pos) = self.cursor.or_else(|| self.selected().first().and_then(|&i| self.vis.iter().position(|&v| v == i))) else { return };
        let Some(&ei) = self.vis.get(pos) else { return };
        let e = &self.entries[ei];
        let path = join_path(&self.cwd, &e.name);
        let lk = look::load(&path, e.is_dir, e.size, 400);
        self.menu = None;
        self.modal = Modal::Look(lk);
        self.full_redraw = true;
    }

    /// The pane's preview for the single selected item (loaded on demand).
    pub fn pane_preview(&mut self) -> Option<&Look> {
        let sel = self.selected();
        if sel.len() != 1 { return None; }
        let e = &self.entries[sel[0]];
        if !look::previewable(&e.name, e.is_dir) { return None; }
        let path = join_path(&self.cwd, &e.name);
        if self.preview.as_ref().map_or(true, |p| p.path != path) {
            let (is_dir, size) = (e.is_dir, e.size);
            self.preview = Some(look::load(&path, is_dir, size, 14));
        }
        self.preview.as_ref()
    }

    fn focus_name(&mut self, name: &str, select: bool) {
        if let Some(pos) = self.vis.iter().position(|&i| self.entries[i].name == name) {
            if select { self.select_only(pos); } else { self.cursor = Some(pos); }
            self.ensure_visible(pos);
        }
    }

    // ── Selection ────────────────────────────────────────────────────────────
    /// Selected entries (indices into `entries`): the marked ones, or the
    /// cursor item when nothing is marked.
    pub fn selected(&self) -> Vec<usize> {
        let v: Vec<usize> = self.vis.iter().copied().filter(|&i| self.marked.get(i).copied().unwrap_or(false)).collect();
        if v.is_empty() {
            if let Some(&i) = self.cursor.and_then(|c| self.vis.get(c)) { return alloc::vec![i]; }
        }
        v
    }
    pub fn selected_paths(&self) -> Vec<String> {
        self.selected().iter().map(|&i| join_path(&self.cwd, &self.entries[i].name)).collect()
    }
    /// More than one item is marked (show checkboxes everywhere in grid view).
    pub fn multi(&self) -> bool { self.marked.iter().filter(|&&m| m).count() > 1 }
    pub fn is_cut(&self, name: &str) -> bool {
        self.clip_cut && !self.clip.is_empty() && self.clip.iter().any(|p| p == &join_path(&self.cwd, name))
    }

    fn clear_marks(&mut self) { for m in self.marked.iter_mut() { *m = false; } }

    pub fn select_only(&mut self, pos: usize) {
        self.clear_marks();
        if let Some(&i) = self.vis.get(pos) { self.marked[i] = true; self.cursor = Some(pos); self.anchor = Some(pos); }
    }

    fn toggle_mark(&mut self, pos: usize) {
        if let Some(&i) = self.vis.get(pos) {
            // Promote an implicit cursor-only selection to a real mark first.
            if !self.marked.iter().any(|&m| m) {
                if let Some(&ci) = self.cursor.and_then(|c| self.vis.get(c)) { if ci != i { self.marked[ci] = true; } }
            }
            self.marked[i] = !self.marked[i];
            self.cursor = Some(pos);
            self.anchor = Some(pos);
        }
    }

    pub fn select_all(&mut self) {
        for &i in &self.vis { self.marked[i] = true; }
        if self.cursor.is_none() && !self.vis.is_empty() { self.cursor = Some(0); }
    }

    /// Move the cursor by `d` items. With `extend`, select the range from the
    /// anchor to the new cursor (Shift+arrows).
    fn move_cursor(&mut self, d: i64, extend: bool) {
        let n = self.vis.len();
        if n == 0 { return; }
        let next = match self.cursor {
            None => if d < 0 { n - 1 } else { 0 },
            Some(c) => (c as i64 + d).clamp(0, n as i64 - 1) as usize,
        };
        if extend {
            let anchor = self.anchor.or(self.cursor).unwrap_or(next);
            self.clear_marks();
            let (a, b) = if anchor <= next { (anchor, next) } else { (next, anchor) };
            for pos in a..=b { let i = self.vis[pos]; self.marked[i] = true; }
            self.anchor = Some(anchor);
            self.cursor = Some(next);
        } else {
            self.select_only(next);
        }
        self.ensure_visible(next);
    }

    fn ensure_visible(&mut self, pos: usize) {
        let row = pos / ui::per_row(self);
        let vis = ui::rows_visible(self);
        if row < self.scroll { self.scroll = row; } else if row >= self.scroll + vis { self.scroll = row + 1 - vis; }
    }

    pub fn clamp_scroll(&mut self) {
        let max = ui::total_rows(self).saturating_sub(ui::rows_visible(self));
        if self.scroll > max { self.scroll = max; }
    }

    /// The window was resized: keep the cursor visible in the new layout.
    pub fn relayout(&mut self) {
        self.menu = None;
        self.tip = None;
        self.tip_shown = false;
        let lang = mikro_gui::i18n::locale().id();
        if lang != self.lang {
            self.lang = lang;
            self.relocalize();
        }
        self.clamp_scroll();
        if let Some(c) = self.cursor { self.ensure_visible(c); }
        self.full_redraw = true;
    }

    /// The UI language changed: rebuild text that was translated when built.
    fn relocalize(&mut self) {
        if self.load_err.is_some() { self.reload(None); }
        // Kind names sort differently per language.
        if self.sort == SortKey::Type { self.refilter(); }
        if let Modal::Props(old) = &mut self.modal {
            let (path, new_mode, field) = (old.path.clone(), old.new_mode, old.uid_field.take());
            if let Ok(mut pr) = self.build_props(&path) {
                pr.new_mode = new_mode;
                if field.is_some() { pr.uid_field = field; }
                self.modal = Modal::Props(pr);
            }
        }
    }

    // ── Opening ──────────────────────────────────────────────────────────────
    pub fn open_entry(&mut self, ei: usize) {
        let name = self.entries[ei].name.clone();
        let path = join_path(&self.cwd, &name);
        if self.entries[ei].is_dir {
            self.navigate(&path);
            return;
        }
        let ext = fsops::ext_of(&name).to_ascii_lowercase();
        let mode = self.entries[ei].mode;
        match ext.as_str() {
            "png" | "jpg" | "jpeg" | "bmp" | "svg" | "ico" | "gif" | "pdf" => self.launch_with(PREVIEW, OPEN_PREVIEW, &path, tr("app.preview")),
            "txt" | "md" | "conf" | "log" | "sh" | "json" | "toml" | "rs" | "html" | "htm" | "css" | "js" | "cfg" | "ini" | "csv" | "xml" | "c" | "h" | "py" => {
                self.launch_with(NOTEPAD, OPEN_NOTEPAD, &path, tr("app.notepad"))
            }
            _ => {
                if mode & 0o111 != 0 || fsops::is_elf(&path) {
                    let r = sys::spawn(path.as_bytes());
                    if r < 0 { self.fail(tr("files.what.launch"), r); } else { self.info(trf("files.launched", &name)); }
                } else if ext.is_empty() {
                    self.launch_with(NOTEPAD, OPEN_NOTEPAD, &path, tr("app.notepad"));
                } else {
                    self.error(trf("files.err.no_app", &ext));
                }
            }
        }
    }

    /// Hand `path` to an app via its handoff file, then spawn it.
    fn launch_with(&mut self, app: &[u8], handoff: &str, path: &str, app_name: &str) {
        if !sys::write_file(&cpath(handoff), path.as_bytes()) {
            self.error(trf("files.err.handoff", handoff));
            return;
        }
        let r = sys::spawn(app);
        if r < 0 {
            let _ = sys::unlink(&cpath(handoff));
            self.fail(&trf("files.what.opening", app_name), r);
        } else {
            self.info(tr2("files.opening_in", base_name(path), app_name));
        }
    }

    fn open_selected(&mut self) {
        let sel = self.selected();
        match sel.len() {
            0 => {}
            1 => self.open_entry(sel[0]),
            _ => {
                // Open every selected file (folders can't all be "entered").
                let mut n = 0;
                for i in sel {
                    if !self.entries[i].is_dir { self.open_entry(i); n += 1; }
                }
                if n == 0 { self.error(String::from(tr("files.err.select_single_folder"))); }
            }
        }
    }

    // ── Dialogs (toolkit) ────────────────────────────────────────────────────
    fn open_dialog(&mut self, kind: DlgKind, mut d: Box<Dialog>) {
        self.menu = None;
        self.search_focus = false;
        self.loc_edit = None;
        self.tip = None;
        self.tip_shown = false;
        d.set_bounds(mikro_gui::widget::Rect::new(0, 0, ui::vw() as u32, ui::vh() as u32));
        d.open();
        self.dlg = Some(d);
        self.dlg_kind = kind;
        self.full_redraw = true;
    }

    /// Keep the dialog up with `msg` as its body (validation error); the typed
    /// value is kept.
    fn dialog_retry(&mut self, kind: DlgKind, msg: &str) {
        if let Some(d) = self.dlg.as_mut() {
            let t = d.title.clone();
            d.open_with(&t, msg);
        }
        self.dlg_kind = kind;
    }

    /// The dialog resolved to button `i` (0 = primary).
    pub fn dialog_choice(&mut self, i: usize) {
        self.full_redraw = true;
        let kind = core::mem::replace(&mut self.dlg_kind, DlgKind::None);
        let value = self.dlg.as_ref().map(|d| String::from(d.input_value().trim())).unwrap_or_default();
        if i != 0 {
            self.dlg = None;
            return;
        }
        match kind {
            DlgKind::None => self.dlg = None,
            DlgKind::NewFolder | DlgKind::NewFile => {
                if let Err(msg) = fsops::check_name(&value) { self.dialog_retry(kind, msg); return; }
                let newp = join_path(&self.cwd, &value);
                if fsops::exists(&newp) { self.dialog_retry(kind, tr("files.name.exists")); return; }
                self.dlg = None;
                let folder = matches!(kind, DlgKind::NewFolder);
                let r = if folder { fsops::make_dir(&newp) } else { fsops::create_file(&newp) };
                match r {
                    Ok(()) => {
                        self.reload(Some(&value));
                        self.info(trf(if folder { "files.created_folder" } else { "files.created_file" }, &value));
                    }
                    Err(e) => self.fail(tr(if folder { "files.new_folder" } else { "files.new_file" }), e),
                }
            }
            DlgKind::Rename(old) => {
                if let Err(msg) = fsops::check_name(&value) { self.dialog_retry(DlgKind::Rename(old), msg); return; }
                if base_name(&old) == value { self.dlg = None; return; }
                // Search results carry paths relative to the folder searched.
                let rel_dir = match old.rfind('/') { Some(i) => String::from(&old[..i]), None => String::new() };
                let dir = if rel_dir.is_empty() { self.cwd.clone() } else { join_path(&self.cwd, &rel_dir) };
                let newp = join_path(&dir, &value);
                let value = if rel_dir.is_empty() { value } else { format!("{}/{}", rel_dir, value) };
                if fsops::exists(&newp) && !old.eq_ignore_ascii_case(&value) {
                    self.dialog_retry(DlgKind::Rename(old), tr("files.name.exists"));
                    return;
                }
                self.dlg = None;
                match fsops::rename(&join_path(&self.cwd, &old), &newp) {
                    Ok(()) => {
                        // Keep the trash record attached to the renamed item.
                        if self.in_trash() {
                            let _ = fsops::rename(&join_path(&self.trash.info, &old), &join_path(&self.trash.info, &value));
                        }
                        self.reload(Some(&value));
                        self.info(trf("files.renamed_to", &value));
                    }
                    Err(e) => self.fail(tr("files.rename"), e),
                }
            }
            DlgKind::DeleteForever(paths) => {
                self.dlg = None;
                self.delete_forever(&paths);
            }
            DlgKind::EmptyTrash => {
                self.dlg = None;
                let r = self.trash.empty();
                self.reload(None);
                match r {
                    Ok(n) => self.info(if n == 1 { String::from(tr("files.emptied_one")) } else { trf("files.emptied_n", &ui::n(n as usize)) }),
                    Err(e) => self.fail(tr("files.empty_trash"), e),
                }
            }
        }
    }

    /// Pointer input while a dialog is up. Returns true when it needs a redraw.
    pub fn dialog_mouse(&mut self, ev: EventCtx) -> bool {
        let shift = self.mods & sys::KMOD_SHIFT != 0;
        let Some(d) = self.dlg.as_mut() else { return false };
        // A Shift+press in the name field extends its selection.
        let r = if ev.pressed { d.press_at(ev.mx, ev.my, shift) } else { d.on_event(&ev) };
        match r {
            WidgetEvent::Selected(i) => { self.dialog_choice(i); true }
            WidgetEvent::None => false,
            _ => { self.full_redraw = true; true }
        }
    }

    // ── New folder / new file / rename ───────────────────────────────────────
    fn can_create_here(&mut self) -> bool {
        if self.load_err.is_some() || self.inside_trash() {
            self.error(String::from(tr("files.err.cant_create_here")));
            return false;
        }
        true
    }

    pub fn start_new_folder(&mut self) {
        if !self.can_create_here() { return; }
        let name = fsops::unique_name(&self.cwd, tr("files.untitled_folder"));
        let d = Dialog::input(tr("files.new_folder"), &trf("files.new_folder.body", base_name(&self.cwd)), &name, &[tr("files.create"), tr("common.cancel")]);
        self.open_dialog(DlgKind::NewFolder, d);
    }

    pub fn start_new_file(&mut self) {
        if !self.can_create_here() { return; }
        let name = fsops::unique_name(&self.cwd, tr("files.untitled_file"));
        let d = Dialog::input(tr("files.new_file"), &trf("files.new_file.body", base_name(&self.cwd)), &name, &[tr("files.create"), tr("common.cancel")]);
        self.open_dialog(DlgKind::NewFile, d);
    }

    pub fn start_rename(&mut self) {
        let sel = self.selected();
        if sel.len() != 1 { self.error(String::from(tr("files.err.select_one_rename"))); return; }
        let name = self.entries[sel[0]].name.clone();
        let shown = String::from(base_name(&name));
        let d = Dialog::input(tr("files.rename"), &trf("files.rename.body", &shown), &shown, &[tr("files.rename"), tr("common.cancel")]);
        self.open_dialog(DlgKind::Rename(name), d);
    }

    // ── Location bar ─────────────────────────────────────────────────────────
    /// Turn the breadcrumb into a text field holding the current path.
    pub fn start_location(&mut self) {
        self.menu = None;
        self.search_focus = false;
        self.tip = None;
        self.tip_shown = false;
        let mut f = TextInput::new("");
        f.set_text(&self.cwd);
        f.set_focus_state(true); // focus + select all: typing replaces the path
        self.loc_edit = Some(f);
        self.full_redraw = true;
    }

    /// Enter in the location field: go there (folders), or to a file's folder
    /// with the file selected. Errors keep the field open.
    fn commit_location(&mut self) {
        let Some(f) = self.loc_edit.as_ref() else { return };
        let target = fsops::resolve_path(&self.cwd, &self.home, f.value());
        match fsops::stat_path(&target) {
            Ok(s) if s.file_type == 2 => {
                if target == self.cwd { self.loc_edit = None; } else { self.navigate(&target); }
            }
            Ok(_) => {
                let parent = parent_path(&target);
                let name = String::from(base_name(&target));
                if parent == self.cwd || self.navigate(&parent) {
                    self.loc_edit = None;
                    self.focus_name(&name, true);
                }
            }
            Err(e) => self.error(tr2("files.err.no_location", &target, &errstr(e))),
        }
    }

    // ── Delete / trash ───────────────────────────────────────────────────────
    /// Delete the selection: into the Trash, or (inside the Trash, or with
    /// `permanent`) permanently after a confirmation.
    pub fn delete_selected(&mut self, permanent: bool) {
        let paths = self.selected_paths();
        if paths.is_empty() { return; }
        if permanent || self.inside_trash() {
            let n = paths.len();
            let (title, body) = if n == 1 {
                (tr("files.confirm.delete_one_title"), trf("files.confirm.delete_one_body", base_name(&paths[0])))
            } else {
                (tr("files.confirm.delete_many_title"), trf("files.confirm.delete_many_body", &ui::n(n)))
            };
            let mut d = Dialog::new(title, &body, &[tr("files.delete"), tr("common.cancel")]);
            d.destructive = true;
            self.open_dialog(DlgKind::DeleteForever(paths), d);
            return;
        }
        let (mut ok, mut last_err) = (0, 0i64);
        for p in &paths {
            if fsops::is_within(&self.trash.dir, p) { last_err = fsops::EINVAL; continue; }
            match self.trash.put(p) { Ok(_) => ok += 1, Err(e) => last_err = e }
        }
        self.clear_marks();
        self.reload(None);
        if last_err != 0 {
            self.error(tr2("files.trash_failed", &ui::n(paths.len() - ok), &errstr(last_err)));
        } else if ok == 1 {
            self.info(trf("files.moved_one_to_trash", base_name(&paths[0])));
        } else {
            self.info(trf("files.moved_n_to_trash", &ui::n(ok)));
        }
    }

    fn delete_forever(&mut self, paths: &[String]) {
        let (mut ok, mut last_err) = (0, 0i64);
        let in_trash = self.in_trash();
        for p in paths {
            let r = if in_trash { self.trash.delete(base_name(p)) } else { fsops::remove_tree(p) };
            match r { Ok(()) => ok += 1, Err(e) => last_err = e }
        }
        self.clear_marks();
        self.reload(None);
        if last_err != 0 {
            self.fail(tr("files.delete"), last_err);
        } else {
            self.info(if ok == 1 { String::from(tr("files.deleted_one")) } else { trf("files.deleted_n", &ui::n(ok)) });
        }
    }

    pub fn restore_selected(&mut self) {
        if !self.in_trash() { return; }
        let names: Vec<String> = self.selected().iter().map(|&i| self.entries[i].name.clone()).collect();
        if names.is_empty() { self.error(String::from(tr("files.err.select_restore"))); return; }
        let (mut ok, mut last_err, mut dest) = (0, 0i64, String::new());
        for n in &names {
            match self.trash.restore(n, &self.home) { Ok(d) => { ok += 1; dest = d; } Err(e) => last_err = e }
        }
        self.clear_marks();
        self.reload(None);
        if last_err != 0 { self.fail(tr("files.restore"), last_err); }
        else if ok == 1 { self.info(trf("files.restored_to", &parent_path(&dest))); }
        else { self.info(trf("files.restored_n", &ui::n(ok))); }
    }

    pub fn ask_empty_trash(&mut self) {
        let n = fsops::list_names(&self.trash.dir).map(|v| v.iter().filter(|n| n.as_str() != fsops::INFO_DIR).count()).unwrap_or(0);
        if n == 0 { self.info(String::from(tr("files.trash_already_empty"))); return; }
        let body = if n == 1 { String::from(tr("files.empty_trash.body_one")) } else { trf("files.empty_trash.body", &ui::n(n)) };
        let mut d = Dialog::new(tr("files.empty_trash.title"), &body, &[tr("files.empty_trash"), tr("common.cancel")]);
        d.destructive = true;
        self.open_dialog(DlgKind::EmptyTrash, d);
    }

    // ── Clipboard ────────────────────────────────────────────────────────────
    pub fn copy_selected(&mut self, cut: bool) {
        let paths = self.selected_paths();
        if paths.is_empty() { return; }
        // Mirror to the system clipboard as text (one path per line).
        let mut txt = String::new();
        for p in &paths { if !txt.is_empty() { txt.push('\n'); } txt.push_str(p); }
        let _ = sys::clip_set(txt.as_bytes());
        let n = paths.len();
        self.clip = paths;
        self.clip_cut = cut;
        let msg = match (cut, n == 1) {
            (true, true) => String::from(tr("files.cut_one")),
            (true, false) => trf("files.cut_n", &ui::n(n)),
            (false, true) => String::from(tr("files.copied_one")),
            (false, false) => trf("files.copied_n", &ui::n(n)),
        };
        self.info(msg);
    }

    pub fn paste(&mut self) {
        if self.clip.is_empty() { self.error(String::from(tr("files.err.nothing_to_paste"))); return; }
        if self.load_err.is_some() || self.inside_trash() { self.error(String::from(tr("files.err.cant_paste_here"))); return; }
        let dest_dir = self.cwd.clone();
        let srcs = core::mem::take(&mut self.clip);
        let cut = self.clip_cut;
        let mut buf = alloc::vec![0u8; fsops::COPY_CHUNK];
        let (mut ok, mut last_err, mut err_what) = (0usize, 0i64, tr("files.paste"));
        let mut last_name = String::new();
        for src in &srcs {
            if fsops::is_within(&dest_dir, src) {
                last_err = fsops::EINVAL;
                err_what = tr("files.what.paste_into_itself");
                continue;
            }
            if cut && parent_path(src) == dest_dir { ok += 1; last_name = String::from(base_name(src)); continue; }
            let name = fsops::unique_name(&dest_dir, base_name(src));
            let dst = join_path(&dest_dir, &name);
            let r = if cut { fsops::rename(src, &dst) } else { fsops::copy_tree(src, &dst, &mut buf) };
            match r {
                Ok(()) => { ok += 1; last_name = name; }
                Err(e) => {
                    last_err = e;
                    // Don't leave a half-copied tree behind.
                    if !cut { let _ = fsops::remove_tree(&dst); }
                }
            }
        }
        drop(buf);
        // A cut is consumed by its paste; a copy can be pasted again.
        if !cut { self.clip = srcs; } else { self.clip_cut = false; }
        self.reload(if ok == 1 { Some(&last_name) } else { None });
        if last_err != 0 {
            self.fail(err_what, last_err);
        } else {
            let msg = match (cut, ok == 1) {
                (true, true) => String::from(tr("files.moved_one")),
                (true, false) => trf("files.moved_n", &ui::n(ok)),
                (false, true) => String::from(tr("files.pasted_one")),
                (false, false) => trf("files.pasted_n", &ui::n(ok)),
            };
            self.info(msg);
        }
    }

    // ── Properties ───────────────────────────────────────────────────────────
    fn user_name(&self, uid: u32) -> String {
        let id = ui::n(uid as usize);
        if let Some((_, n)) = self.users.iter().find(|(u, _)| *u == uid) { return tr2("files.props.user_uid", n, &id); }
        if uid == self.uid && !self.username.is_empty() { return tr2("files.props.user_uid", &self.username, &id); }
        if uid == 0 { return tr2("files.props.user_uid", "root", &id); }
        trf("files.props.uid", &id)
    }

    fn build_props(&self, path: &str) -> Result<PropsDlg, i64> {
        let st = fsops::stat_path(path)?;
        let name = String::from(base_name(path));
        let is_dir = st.file_type == 2;
        let kind = classify(&name, is_dir, st.mode);
        let mut rows: Vec<(&'static str, String)> = Vec::new();
        rows.push((tr("files.col.kind"), String::from(if st.file_type == 3 { tr("files.kind.symlink") } else { kind.label })));
        if self.in_trash() && parent_path(path) == self.trash.dir {
            rows.push((tr("files.col.original"), self.trash.original(&name).unwrap_or_else(|| String::from(tr("files.unknown")))));
        } else {
            rows.push((tr("files.col.location"), parent_path(path)));
        }
        if is_dir {
            let t = fsops::tree_size(path);
            let more = if t.truncated { "+" } else { "" };
            rows.push((tr("files.col.size"), tr2("files.props.size_bytes", &(ui::fmt_size(t.bytes) + more), &ui::n(t.bytes as usize))));
            rows.push((tr("files.col.contains"), tr2("files.props.contains", &(ui::n(t.files as usize) + more), &ui::n(t.dirs as usize))));
        } else {
            rows.push((tr("files.col.size"), tr2("files.props.size_bytes", &ui::fmt_size(st.size), &ui::n(st.size as usize))));
        }
        rows.push((tr("files.col.group"), trf("files.props.gid", &ui::n(st.gid as usize))));
        rows.push((tr("files.col.modified"), ui::fmt_time_full(st.mtime)));
        rows.push((tr("files.col.accessed"), ui::fmt_time_full(st.atime)));
        rows.push((tr("files.col.changed"), ui::fmt_time_full(st.ctime)));
        let title = if path == "/" { String::from(tr("files.place.root")) } else { name };
        let uid_field = if sys::getuid() == 0 {
            let mut f = TextInput::new("uid");
            f.set_text(&format!("{}", st.uid));
            Some(f)
        } else { None };
        Ok(PropsDlg {
            path: String::from(path),
            title,
            kind,
            rows,
            mode: st.mode,
            new_mode: st.mode,
            uid: st.uid,
            gid: st.gid,
            owner: self.user_name(st.uid),
            uid_field,
            result: None,
        })
    }

    pub fn show_props(&mut self, path: &str) {
        match self.build_props(path) {
            Ok(pr) => {
                self.menu = None;
                self.search_focus = false;
                self.loc_edit = None;
                self.tip = None;
                self.tip_shown = false;
                self.modal = Modal::Props(pr);
                self.full_redraw = true;
            }
            Err(e) => self.fail(tr("files.props.title"), e),
        }
    }

    fn close_modal(&mut self) { self.modal = Modal::None; self.full_redraw = true; }

    /// Apply edited permissions (chmod) and, for root, the owner (chown); then
    /// re-stat so the card shows what's really on disk, plus the outcome.
    fn apply_props(&mut self) {
        let Modal::Props(pr) = &mut self.modal else { return };
        if !pr.dirty() {
            pr.result = Some((String::from(tr("files.props.no_changes")), false));
            return;
        }
        let path = pr.path.clone();
        let mut err: Option<String> = None;
        let mut changed = false;
        if (pr.new_mode ^ pr.mode) & 0o777 != 0 {
            let m = (pr.mode & 0o7000) | (pr.new_mode & 0o777);
            match fsops::chmod(&path, m) {
                Ok(()) => changed = true,
                Err(e) => err = Some(tr2("files.props.chmod_failed", &errstr(e), &errname(e))),
            }
        }
        if err.is_none() {
            if let Some(f) = pr.uid_field.as_ref() {
                let v = f.value().trim();
                if v != format!("{}", pr.uid) {
                    match v.parse::<u32>() {
                        Ok(u) => match fsops::chown(&path, u, pr.gid) {
                            Ok(()) => changed = true,
                            Err(e) => err = Some(tr2("files.props.chown_failed", &errstr(e), &errname(e))),
                        },
                        Err(_) => err = Some(String::from(tr("files.props.bad_uid"))),
                    }
                }
            }
        }
        let result = match err { Some(m) => (m, true), None => (String::from(tr("files.props.applied")), false) };
        match self.build_props(&path) {
            Ok(mut np) => {
                np.result = Some(result);
                self.modal = Modal::Props(np);
            }
            Err(e) => {
                self.close_modal();
                self.fail(tr("files.props.title"), e);
            }
        }
        if changed { self.reload(None); }
    }

    fn props_selected(&mut self) {
        let sel = self.selected_paths();
        match sel.len() {
            0 => { let c = self.cwd.clone(); self.show_props(&c); }
            1 => self.show_props(&sel[0]),
            _ => self.error(String::from(tr("files.err.select_one_props"))),
        }
    }

    // ── Menus ────────────────────────────────────────────────────────────────
    fn item_menu(&self, x: i32, y: i32) -> Menu {
        let sel = self.selected();
        let one = sel.len() == 1;
        let one_file = one && !self.entries[sel[0]].is_dir;
        let trash = self.in_trash();
        let mut items = Vec::new();
        let mut it = |act, label, hint, enabled, sep_before| items.push(MenuItem { act, label, hint, enabled, check: false, sep_before });
        if trash {
            it(Act::Restore, tr("files.restore"), "", true, false);
            it(Act::DeleteForever, tr("files.delete_forever"), "Del", true, false);
            it(Act::Props, tr("files.props.title"), "Ctrl+P", one, true);
        } else {
            it(Act::Open, tr("common.open"), "Enter", true, false);
            if one && !one_file { it(Act::OpenInNewTab, tr("files.open_new_tab"), "", true, false); }
            it(Act::QuickLook, tr("files.quick_look"), "Space", one, false);
            it(Act::OpenNotepad, tr("files.open_with_notepad"), "", one_file, false);
            it(Act::Rename, tr("files.rename_menu"), "Ctrl+R", one, true);
            it(Act::Copy, tr("files.copy"), "Ctrl+C", true, false);
            it(Act::Cut, tr("files.cut"), "Ctrl+X", true, false);
            it(Act::Paste, tr("files.paste"), "Ctrl+V", !self.clip.is_empty(), false);
            it(Act::Trash, tr("files.move_to_trash"), "Del", true, true);
            it(Act::DeleteForever, tr("files.delete_forever"), "Shift+Del", true, false);
            it(Act::Props, tr("files.props.title"), "Ctrl+P", one, true);
        }
        Menu { x, y, items, sel: -1, from_toolbar: false, bar: -1 }
    }

    fn background_menu(&self, x: i32, y: i32, from_toolbar: bool) -> Menu {
        let trash = self.inside_trash();
        let mut items = Vec::new();
        let mut it = |act, label, hint, enabled, check, sep_before| items.push(MenuItem { act, label, hint, enabled, check, sep_before });
        it(Act::NewFolder, tr("files.new_folder_menu"), "Ctrl+N", !trash, false, false);
        it(Act::NewFile, tr("files.new_file_menu"), "Ctrl+E", !trash, false, false);
        it(Act::Paste, tr("files.paste"), "Ctrl+V", !self.clip.is_empty() && !trash, false, false);
        it(Act::SelectAll, tr("files.select_all"), "Ctrl+A", !self.vis.is_empty(), false, false);
        it(Act::GoTo, tr("files.go_to_location"), "Ctrl+L", true, false, true);
        it(Act::ToggleHidden, tr("files.show_hidden"), "", true, self.show_hidden, true);
        it(Act::ViewGrid, tr("files.view_icons"), "Ctrl+1", true, self.view == View::Grid, false);
        it(Act::ViewCompact, tr("files.view_compact"), "Ctrl+2", true, self.view == View::Compact, false);
        it(Act::ViewList, tr("files.view_details"), "Ctrl+3", true, self.view == View::List, false);
        it(Act::Refresh, tr("files.refresh"), "F5", true, false, true);
        if self.in_trash() { it(Act::EmptyTrash, tr("files.empty_trash"), "", !self.vis.is_empty(), false, false); }
        it(Act::FolderProps, tr("files.folder_props"), "", true, false, false);
        Menu { x, y, items, sel: -1, from_toolbar, bar: -1 }
    }

    /// Drop-down for menu-bar entry `i` (File, Edit, View, Go, Help).
    pub fn bar_menu(&self, i: usize) -> Menu {
        let sel = self.selected();
        let any = !sel.is_empty();
        let one = sel.len() == 1;
        let trash = self.inside_trash();
        let mut items = Vec::new();
        let mut it = |act, label, hint, enabled, check, sep_before| items.push(MenuItem { act, label, hint, enabled, check, sep_before });
        match i {
            0 => {
                it(Act::NewTab, tr("files.new_tab"), "Ctrl+T", self.tabs.len() < MAX_TABS, false, false);
                it(Act::NewWindow, tr("files.new_window"), "", true, false, false);
                it(Act::NewFolder, tr("files.new_folder_menu"), "Ctrl+N", !trash, false, true);
                it(Act::NewFile, tr("files.new_file_menu"), "Ctrl+E", !trash, false, false);
                it(Act::Open, tr("common.open"), "Enter", any, false, true);
                it(Act::QuickLook, tr("files.quick_look"), "Space", one, false, false);
                it(Act::Props, tr("files.props.title"), "Ctrl+P", true, false, false);
                it(Act::CloseTab, tr("files.close_tab"), "Ctrl+W", true, false, true);
                it(Act::CloseWindow, tr("files.close_window"), "", true, false, false);
            }
            1 => {
                it(Act::Cut, tr("files.cut"), "Ctrl+X", any && !trash, false, false);
                it(Act::Copy, tr("files.copy"), "Ctrl+C", any, false, false);
                it(Act::Paste, tr("files.paste"), "Ctrl+V", !self.clip.is_empty() && !trash, false, false);
                it(Act::Rename, tr("files.rename_menu"), "F2", one, false, true);
                it(Act::Trash, tr("files.move_to_trash"), "Del", any && !self.in_trash(), false, false);
                it(Act::DeleteForever, tr("files.delete_forever"), "Shift+Del", any, false, false);
                it(Act::SelectAll, tr("files.select_all"), "Ctrl+A", !self.vis.is_empty(), false, true);
                it(Act::ClearSearch, tr("files.clear_search"), "Esc", self.search_panel(), false, false);
            }
            2 => {
                it(Act::ViewGrid, tr("files.view_icons"), "Ctrl+1", true, self.view == View::Grid, false);
                it(Act::ViewCompact, tr("files.view_compact"), "Ctrl+2", true, self.view == View::Compact, false);
                it(Act::ViewList, tr("files.view_details"), "Ctrl+3", true, self.view == View::List, false);
                it(Act::SortBy(SortKey::Name), tr("files.sort_name"), "", true, self.sort == SortKey::Name, true);
                it(Act::SortBy(SortKey::Type), tr("files.sort_type"), "", true, self.sort == SortKey::Type, false);
                it(Act::SortBy(SortKey::Size), tr("files.sort_size"), "", true, self.sort == SortKey::Size, false);
                it(Act::SortBy(SortKey::Modified), tr("files.sort_modified"), "", true, self.sort == SortKey::Modified, false);
                it(Act::SortDesc, tr("files.sort_desc"), "", true, self.sort_desc, false);
                it(Act::ZoomIn, tr("files.zoom_in"), "Ctrl+=", ui::zoom() < ui::ZOOM_MAX, false, true);
                it(Act::ZoomOut, tr("files.zoom_out"), "Ctrl+-", ui::zoom() > 0, false, false);
                it(Act::ZoomReset, tr("files.zoom_reset"), "Ctrl+0", ui::zoom() != ui::ZOOM_DEFAULT, false, false);
                it(Act::TogglePreview, tr("files.show_preview"), "", true, self.show_preview, true);
                it(Act::ToggleHidden, tr("files.show_hidden"), "Ctrl+H", true, self.show_hidden, false);
                it(Act::FullScreen, tr("files.full_screen"), "F11", true, false, true);
                it(Act::Refresh, tr("files.refresh"), "F5", true, false, false);
            }
            3 => {
                it(Act::Back, tr("files.back"), "Alt+Left", !self.back.is_empty(), false, false);
                it(Act::Forward, tr("files.forward"), "Alt+Right", !self.fwd.is_empty(), false, false);
                it(Act::Up, tr("files.up"), "Alt+Up", self.cwd != "/", false, false);
                it(Act::GoHome, tr("files.place.home"), "", true, false, true);
                it(Act::GoDesktop, tr("files.desktop"), "", true, false, false);
                it(Act::GoTrash, tr("files.place.trash"), "", true, false, false);
                it(Act::GoTo, tr("files.go_to_location"), "Ctrl+L", true, false, true);
            }
            _ => {
                it(Act::Shortcuts, tr("files.shortcuts"), "F1", true, false, false);
            }
        }
        let x = self.bar_x.get(i).map_or(8, |b| b.0 - 8);
        Menu { x, y: ui::MENUBAR_H, items, sel: -1, from_toolbar: false, bar: i as i32 }
    }

    pub fn run(&mut self, act: Act) {
        self.menu = None;
        self.full_redraw = true;
        match act {
            Act::Open => self.open_selected(),
            Act::OpenNotepad => {
                if let Some(p) = self.selected_paths().first().cloned() { self.launch_with(NOTEPAD, OPEN_NOTEPAD, &p, tr("app.notepad")); }
            }
            Act::Rename => self.start_rename(),
            Act::Copy => self.copy_selected(false),
            Act::Cut => self.copy_selected(true),
            Act::Paste => self.paste(),
            Act::Trash => self.delete_selected(false),
            Act::DeleteForever => self.delete_selected(true),
            Act::Restore => self.restore_selected(),
            Act::EmptyTrash => self.ask_empty_trash(),
            Act::Props => self.props_selected(),
            Act::FolderProps => { let c = self.cwd.clone(); self.show_props(&c); }
            Act::NewFolder => self.start_new_folder(),
            Act::NewFile => self.start_new_file(),
            Act::GoTo => self.start_location(),
            Act::ToggleHidden => {
                self.show_hidden = !self.show_hidden;
                self.refilter();
                self.save_prefs();
                self.info(String::from(tr(if self.show_hidden { "files.showing_hidden" } else { "files.hiding_hidden" })));
            }
            Act::SelectAll => self.select_all(),
            Act::Refresh => self.reload(None),
            Act::ViewList => self.set_view(View::List),
            Act::ViewGrid => self.set_view(View::Grid),
            Act::ViewCompact => self.set_view(View::Compact),
            Act::NewTab => { let c = self.cwd.clone(); self.new_tab(&c); }
            Act::CloseTab => { let t = self.tab; self.close_tab(t); }
            Act::NewWindow => {
                let argv = format!("/Applications/filemanager\0{}\0", self.cwd);
                let r = sys::spawn_ex(argv.as_bytes(), None);
                if r < 0 { self.fail(tr("files.new_window"), r); }
            }
            Act::OpenInNewTab => {
                let sel = self.selected();
                if let Some(&i) = sel.first() {
                    if self.entries[i].is_dir { let p = join_path(&self.cwd, &self.entries[i].name); self.new_tab(&p); }
                }
            }
            Act::Back => self.go_back(),
            Act::Forward => self.go_forward(),
            Act::Up => self.go_up(),
            Act::GoHome => { let h = self.home.clone(); self.navigate(&h); }
            Act::GoDesktop => {
                let d = join_path(&self.home, "Desktop");
                let _ = sys::mkdir(&cpath(&d), 0o755);
                self.navigate(&d);
            }
            Act::GoTrash => { let t = self.trash.dir.clone(); self.navigate(&t); }
            Act::TogglePreview => {
                self.show_preview = !self.show_preview;
                ui::set_preview(self.show_preview);
                self.relayout();
                self.save_prefs();
            }
            Act::SortBy(k) => { if self.sort != k { self.set_sort(k); } }
            Act::SortDesc => { let k = self.sort; self.set_sort(k); }
            Act::ZoomIn => self.zoom_by(1),
            Act::ZoomOut => self.zoom_by(-1),
            Act::ZoomReset => { let d = ui::ZOOM_DEFAULT - ui::zoom(); self.zoom_by(d); }
            Act::FullScreen => self.winreq = Some(WINREQ_FULLSCREEN),
            Act::QuickLook => self.quick_look(),
            Act::Shortcuts => { self.modal = Modal::Help; }
            Act::CloseWindow => self.quit = true,
            Act::FilterKind(k) => { self.filters.kind = k; self.after_search_edit(); if self.search_rec { self.run_search(); } }
            Act::FilterSize(k) => { self.filters.size = k; self.after_search_edit(); if self.search_rec { self.run_search(); } }
            Act::FilterDate(k) => { self.filters.date = k; self.after_search_edit(); if self.search_rec { self.run_search(); } }
            Act::ClearSearch => self.clear_search(),
        }
    }

    /// Drop-down for a search filter chip (0 kind, 1 size, 2 date) at (x, y).
    pub fn filter_menu(&self, which: usize, x: i32, y: i32) -> Menu {
        let (labels, cur): (&[&'static str], u8) = match which {
            0 => (&search::KIND_LABELS, self.filters.kind),
            1 => (&search::SIZE_LABELS, self.filters.size),
            _ => (&search::DATE_LABELS, self.filters.date),
        };
        let items = labels
            .iter()
            .enumerate()
            .map(|(k, l)| {
                let act = match which { 0 => Act::FilterKind(k as u8), 1 => Act::FilterSize(k as u8), _ => Act::FilterDate(k as u8) };
                MenuItem { act, label: tr(l), hint: "", enabled: true, check: k as u8 == cur, sep_before: k == 1 }
            })
            .collect();
        Menu { x, y, items, sel: -1, from_toolbar: false, bar: -1 }
    }

    fn set_view(&mut self, v: View) {
        self.view = v;
        self.scroll = 0;
        self.clamp_scroll();
        if let Some(c) = self.cursor { self.ensure_visible(c); }
        self.save_prefs();
    }

    // ── Keyboard ─────────────────────────────────────────────────────────────
    /// A text target (dialog, location field, Properties card) owns the keyboard.
    pub fn wants_raw(&self) -> bool {
        self.dlg.is_some() || self.loc_edit.is_some() || matches!(self.modal, Modal::Props(_))
    }

    /// One raw key byte for the active text target (the toolkit widgets decode
    /// their own escape sequences / UTF-8).
    pub fn raw_byte(&mut self, b: u8) {
        self.tip_shown = false;
        if let Some(d) = self.dlg.as_mut() {
            d.on_key(b);
            self.full_redraw = true;
        } else if let Some(f) = self.loc_edit.as_mut() {
            if !matches!(b, b'\n' | b'\r' | 9) { f.on_key(b); }
            self.full_redraw = true;
        } else if let Modal::Props(pr) = &mut self.modal {
            if let Some(f) = pr.uid_field.as_mut() {
                if f.has_focus() && !matches!(b, b'\n' | b'\r' | 9) { f.on_key(b); }
            }
        }
    }

    /// A KEYEV key-down for the open toolkit dialog: its field takes the full
    /// editing model; Enter / Esc (or the field's submit / cancel) resolve it.
    pub fn dlg_keyev(&mut self, kev: &sys::KeyEvent) {
        self.tip_shown = false;
        let Some(d) = self.dlg.as_mut() else { return };
        d.key_event(kev);
        if let Some(i) = d.take_choice() { self.dialog_choice(i); }
        self.full_redraw = true;
    }

    /// A KEYEV key-down for the location field / the Properties uid field:
    /// the shared editor takes the full editing model (Shift / Ctrl / Alt
    /// arrows, Home / End, word deletes, clipboard, undo); keys it ignores
    /// (Tab, Enter / Esc on an unfocused field) go to [`State::raw_ev`].
    /// (Toolkit dialogs: [`State::dlg_keyev`].)
    pub fn raw_keyev(&mut self, kev: &sys::KeyEvent) {
        self.tip_shown = false;
        let r = if let Some(f) = self.loc_edit.as_mut() {
            self.full_redraw = true;
            f.key_event(kev)
        } else if let Modal::Props(pr) = &mut self.modal {
            self.full_redraw = false;
            pr.uid_field.as_mut().map_or(EditResult::Ignored, |f| f.key_event(kev))
        } else {
            EditResult::Ignored
        };
        let plain = |key| KeyEv { key, shift: false, ctrl: false, alt: false };
        match r {
            EditResult::Submit => self.raw_ev(plain(Key::Enter)),
            EditResult::Cancel => self.raw_ev(plain(Key::Escape)),
            EditResult::Ignored => {
                if let Some(ev) = crate::keys::from_keyev(kev) { self.raw_ev(ev); }
            }
            _ => {}
        }
    }

    /// A decoded key while a text target is active: Enter / Escape resolve it.
    pub fn raw_ev(&mut self, ev: KeyEv) {
        if let Some(d) = self.dlg.as_mut() {
            if matches!(ev.key, Key::Enter | Key::Escape) {
                if let Some(i) = d.take_choice() { self.dialog_choice(i); }
            }
            self.full_redraw = true;
            return;
        }
        if self.loc_edit.is_some() {
            match ev.key {
                Key::Enter => self.commit_location(),
                Key::Escape => self.loc_edit = None,
                _ => {}
            }
            self.full_redraw = true;
            return;
        }
        let dirty = match &mut self.modal {
            Modal::Props(pr) => {
                if ev.key == Key::Tab {
                    if let Some(f) = pr.uid_field.as_mut() { let on = !f.has_focus(); f.set_focus_state(on); }
                }
                pr.dirty()
            }
            _ => return,
        };
        // Only the card repaints unless it closes.
        self.full_redraw = false;
        match ev.key {
            Key::Enter => { if dirty { self.apply_props(); } else { self.close_modal(); } }
            Key::Escape => self.close_modal(),
            _ => {}
        }
    }

    pub fn key(&mut self, ev: KeyEv) {
        let ev = crate::keys::mirrored(ev);
        self.full_redraw = true;
        self.tip_shown = false;
        if self.menu.is_some() { self.menu_key(ev); return; }
        if matches!(self.modal, Modal::Help) {
            if matches!(ev.key, Key::Escape | Key::Enter | Key::Char(b' ') | Key::F(1)) { self.modal = Modal::None; }
            return;
        }
        if matches!(self.modal, Modal::Look(_)) { self.look_key(ev); return; }

        // Shortcuts that work in every view (also while typing a search).
        let handled = match ev.key {
            Key::F(1) => { self.modal = Modal::Help; true }
            Key::F(2) => { self.start_rename(); true }
            Key::F(5) => { self.reload(None); true }
            Key::F(10) => { self.menu = Some(self.bar_menu(0)); true }
            // Alt+Left / Right are word jumps while the search field edits.
            Key::Left if ev.alt && !self.search_focus => { self.go_back(); true }
            Key::Right if ev.alt && !self.search_focus => { self.go_forward(); true }
            Key::Up if ev.alt => { self.go_up(); true }
            Key::Tab if ev.ctrl => {
                let n = self.tabs.len();
                let t = if ev.shift { (self.tab + n - 1) % n } else { (self.tab + 1) % n };
                self.switch_tab(t);
                true
            }
            Key::Ctrl(b't') => { self.run(Act::NewTab); true }
            Key::Ctrl(b'w') => { self.run(Act::CloseTab); true }
            Key::Ctrl(b'h') => { self.run(Act::ToggleHidden); true }
            Key::Char(c) if ev.ctrl && (c == b'=' || c == b'+') => { self.zoom_by(1); true }
            Key::Char(b'-') if ev.ctrl => { self.zoom_by(-1); true }
            Key::Char(b'0') if ev.ctrl => { self.run(Act::ZoomReset); true }
            Key::Char(b'1') if ev.ctrl => { self.set_view(View::Grid); true }
            Key::Char(b'2') if ev.ctrl => { self.set_view(View::Compact); true }
            Key::Char(b'3') if ev.ctrl => { self.set_view(View::List); true }
            _ => false,
        };
        if handled { return; }

        if self.search_focus {
            match ev.key {
                Key::Escape => { self.clear_search(); return; }
                Key::Enter | Key::Tab => {
                    if self.search_rec && ev.key == Key::Enter { self.run_search(); }
                    self.search_focus = false;
                    if self.cursor.is_none() && !self.vis.is_empty() { self.select_only(0); }
                    return;
                }
                // Up/Down/PgUp/PgDn move in the list while typing.
                Key::Up | Key::Down | Key::PageUp | Key::PageDown => {}
                _ => {
                    // The field edits (caret, selection, clipboard, word keys).
                    // Copy / cut with nothing selected in the field act on the files.
                    let files_clip = matches!(ev.key, Key::Ctrl(b'c') | Key::Ctrl(b'x')) && !self.search_ed.has_selection();
                    if let Some(k) = edit_key(ev).filter(|_| !files_clip) {
                        let r = self.search_ed.key_event(&k);
                        if r.changed() { self.search_edited(); }
                        if r.handled() { return; }
                    }
                    // Never let editing keys act on files while typing a query.
                    if matches!(ev.key, Key::Delete | Key::Left | Key::Right | Key::Home | Key::End | Key::Backspace) { return; }
                }
            }
        }

        let page = (ui::rows_visible(self) * ui::per_row(self)) as i64;
        let pr = ui::per_row(self) as i64;
        match ev.key {
            Key::Up if ev.ctrl => self.go_up(),
            Key::Down if ev.ctrl => self.open_selected(),
            Key::Up => self.move_cursor(-pr, ev.shift),
            Key::Down => self.move_cursor(pr, ev.shift),
            Key::Left => if self.view == View::Grid { self.move_cursor(-1, ev.shift) } else { self.go_up() },
            Key::Right => if self.view == View::Grid { self.move_cursor(1, ev.shift) } else { self.enter_dir() },
            Key::Home => self.move_cursor(-(self.vis.len() as i64), ev.shift),
            Key::End => self.move_cursor(self.vis.len() as i64, ev.shift),
            Key::PageUp => self.move_cursor(-page, ev.shift),
            Key::PageDown => self.move_cursor(page, ev.shift),
            Key::Enter => self.open_selected(),
            Key::Backspace => self.go_up(),
            Key::Delete => self.delete_selected(ev.shift),
            Key::Escape => {
                if self.search_panel() { self.clear_search(); } else { self.clear_marks(); self.cursor = None; }
            }
            Key::Tab => {}
            Key::Char(b' ') => self.quick_look(),
            Key::Char(c) => {
                // Type-to-search: the first printable key focuses the search field.
                if !ev.ctrl {
                    self.type_to_search(c as char);
                }
            }
            Key::Text(c) => self.type_to_search(c),
            Key::F(_) => {}
            Key::Ctrl(c) => match c {
                b'a' => self.select_all(),
                b'c' => self.copy_selected(false),
                b'x' => self.copy_selected(true),
                b'v' => self.paste(),
                b'n' => self.start_new_folder(),
                b'e' => self.start_new_file(),
                b'r' => self.start_rename(),
                b'p' => self.props_selected(),
                b'f' => self.search_focus = true,
                b'l' => self.start_location(),
                b'g' => self.set_view(if self.view == View::List { View::Grid } else { View::List }),
                b'q' => self.quit = true,
                _ => {}
            },
        }
    }

    /// Keys while Quick Look is open: Space / Esc close, arrows browse,
    /// Enter opens the item.
    fn look_key(&mut self, ev: KeyEv) {
        let pr = ui::per_row(self) as i64;
        match ev.key {
            Key::Escape | Key::Char(b' ') => { self.modal = Modal::None; }
            Key::Enter => { self.modal = Modal::None; self.open_selected(); }
            Key::Left | Key::Up | Key::Right | Key::Down => {
                let d = match ev.key {
                    Key::Left => -1,
                    Key::Right => 1,
                    Key::Up => -pr,
                    _ => pr,
                };
                // In the list views every row is one item, so Left/Right step too.
                self.move_cursor(d, false);
                self.quick_look();
            }
            _ => {}
        }
    }

    /// The first printable key in the list focuses the search field.
    fn type_to_search(&mut self, c: char) {
        self.search_focus = true;
        let n = self.search_ed.char_count();
        self.search_ed.set_caret(n, false);
        if self.search_ed.insert_char(c) { self.search_edited(); }
    }

    /// The search field's text changed.
    fn search_edited(&mut self) {
        self.search = String::from(self.search_ed.value());
        self.after_search_edit();
    }

    /// The search box / scope / filters changed: filter now, and (searching
    /// subfolders) run the recursive walk shortly after typing pauses.
    fn after_search_edit(&mut self) {
        if self.search_rec {
            if self.search.is_empty() && !self.filters.active() {
                self.leave_results();
            } else {
                self.search_due = self.tick.wrapping_add(30).max(1);
            }
        }
        self.refilter();
        self.scroll = 0;
        if !self.vis.is_empty() { self.clear_marks(); self.cursor = Some(0); self.anchor = Some(0); }
    }

    fn go_up(&mut self) {
        if self.cwd == "/" { return; }
        let from = String::from(base_name(&self.cwd));
        let up = parent_path(&self.cwd);
        if self.navigate(&up) { self.focus_name(&from, true); }
    }

    fn enter_dir(&mut self) {
        let sel = self.selected();
        if sel.len() == 1 && self.entries[sel[0]].is_dir { self.open_entry(sel[0]); }
    }

    fn menu_key(&mut self, ev: KeyEv) {
        let Some(m) = self.menu.as_mut() else { return };
        let n = m.items.len() as i32;
        let step = |m: &mut Menu, d: i32| {
            for _ in 0..n {
                m.sel = ((m.sel + d) % n + n) % n;
                if m.items[m.sel as usize].enabled { break; }
            }
        };
        let bar = m.bar;
        match ev.key {
            Key::Up => step(m, -1),
            Key::Down => step(m, 1),
            Key::Left | Key::Right if bar >= 0 => {
                let n = MENUBAR.len() as i32;
                let next = (bar + if ev.key == Key::Left { n - 1 } else { 1 }) % n;
                self.menu = Some(self.bar_menu(next as usize));
            }
            Key::Escape => self.menu = None,
            Key::Enter => {
                if m.sel >= 0 && m.items[m.sel as usize].enabled {
                    let a = m.items[m.sel as usize].act;
                    self.run(a);
                }
            }
            _ => {}
        }
    }

    // ── Mouse ────────────────────────────────────────────────────────────────
    fn now_ms(&self) -> i64 {
        let t = sys::vdso_uptime_ms();
        if t >= 0 { t } else { self.tick as i64 * 10 }
    }

    /// Left button press at (x, y). `p` is only used to measure the breadcrumb.
    pub fn press(&mut self, p: &mut Pen, x: i32, y: i32) {
        self.tip_shown = false;
        self.tip_since = self.now_ms();
        if matches!(self.modal, Modal::Props(_)) {
            self.full_redraw = false;
            self.modal_click(x, y);
            return;
        }
        self.full_redraw = true;
        if matches!(self.modal, Modal::Help) { self.modal = Modal::None; return; }
        if matches!(self.modal, Modal::Look(_)) {
            if ui::hit(ui::look_open_rect(), x, y) {
                self.modal = Modal::None;
                self.open_selected();
            } else if ui::hit(ui::look_close_rect(), x, y) || !ui::hit(ui::look_rect(), x, y) {
                self.modal = Modal::None;
            }
            return;
        }
        if let Some(m) = self.menu.take() {
            if let Some(i) = ui::menu_item_at(&m, x, y) {
                if m.items[i].enabled { self.run(m.items[i].act); } else { self.menu = Some(m); }
                return;
            }
            // Click outside closes the menu; a click on the toolbar "more" button
            // or the menu-bar title that opened it should just close it.
            if m.from_toolbar && ui::tb_at(x, y) == Some(Tb::More) { return; }
            if m.bar >= 0 && ui::menubar_at(self, x, y) == Some(m.bar as usize) { return; }
        }

        // Menu bar.
        if y < ui::MENUBAR_H {
            if let Some(i) = ui::menubar_at(self, x, y) { self.menu = Some(self.bar_menu(i)); }
            return;
        }
        // Tab strip.
        if y < ui::TOP {
            match ui::tab_at(self, x, y) {
                Some(ui::TabHit::Close(i)) => self.close_tab(i),
                Some(ui::TabHit::Tab(i)) => self.switch_tab(i),
                Some(ui::TabHit::New) => { let c = self.cwd.clone(); self.new_tab(&c); }
                None => {}
            }
            return;
        }
        // Back / forward / up.
        if let Some(k) = ui::nav_at(x, y) {
            match k { 0 => self.go_back(), 1 => self.go_forward(), _ => self.go_up() }
            return;
        }
        // Search filter row: scope, filter chips, clear.
        if let Some(f) = ui::filter_at(self, x, y) {
            match f {
                ui::FilterHit::Scope(sub) => { self.set_scope(sub); }
                ui::FilterHit::Chip(i) => {
                    let r = ui::filter_chip_rect(i);
                    self.menu = Some(self.filter_menu(i, r.0, r.1 + r.3 + 4));
                }
                ui::FilterHit::Clear => self.clear_search(),
            }
            return;
        }
        // Details column headers sort.
        if let Some(k) = ui::header_at(self, x, y) { self.set_sort(k); return; }

        // Location field: clicks inside edit it, clicks elsewhere cancel it.
        if let Some(f) = self.loc_edit.as_mut() {
            if ui::hit(ui::loc_rect(), x, y) {
                // Toolkit fields hit-test in window coordinates.
                // (Shift+click extends the selection.)
                f.press_at(ui::lx(x), y, self.mods & sys::KMOD_SHIFT != 0);
                return;
            }
            self.loc_edit = None;
        }

        // Search field focus.
        if ui::hit(ui::search_rect(), x, y) {
            self.search_focus = true;
            // The field hit-tests in window coordinates (it mirrors itself).
            let shift = self.mods & sys::KMOD_SHIFT != 0;
            self.search_ed.press(ui::lx(x), y, shift, sys::vdso_uptime_ms());
            return;
        }
        self.search_focus = false;

        if let Some(i) = ui::sidebar_at(self, x, y) {
            let path = self.places[i].path.clone();
            if self.cwd != path { self.navigate(&path); }
            return;
        }
        if ui::crumb_row(x, y) {
            match ui::crumb_at(p, &self.cwd, x, y) {
                Some(path) => { if path != self.cwd { self.navigate(&path); } }
                None => self.start_location(),
            }
            return;
        }
        if let Some(tb) = ui::tb_at(x, y) {
            match tb {
                Tb::List => self.set_view(View::List),
                Tb::Grid => self.set_view(View::Grid),
                Tb::Compact => self.set_view(View::Compact),
                Tb::Preview => self.run(Act::TogglePreview),
                Tb::NewFolder => self.start_new_folder(),
                Tb::NewFile => self.start_new_file(),
                Tb::More => {
                    let r = ui::tb_rect(0);
                    self.menu = Some(self.background_menu(r.0 + r.2 - ui::MENU_W, r.1 + r.3 + 6, true));
                }
            }
            return;
        }
        if self.in_trash() {
            let (rr, er) = ui::banner_rects(self);
            if ui::hit(rr, x, y) { self.restore_selected(); return; }
            if ui::hit(er, x, y) { self.ask_empty_trash(); return; }
        }
        if ui::show_detail() && x >= ui::detail_x() { self.detail_click(x, y); return; }

        if let Some((pos, on_cb)) = ui::item_at(self, x, y) {
            if !on_cb { self.drag_cand = Some((x, y, pos)); }
            let dbl = self.last_click.0 == pos as i32 && self.tick.wrapping_sub(self.last_click.1) < DOUBLE_CLICK_TICKS;
            self.last_click = (pos as i32, self.tick);
            let (ctrl, shift) = (self.mods & sys::KMOD_CTRL != 0, self.mods & sys::KMOD_SHIFT != 0);
            if shift && !on_cb {
                // Range from the anchor to here.
                let anchor = self.anchor.or(self.cursor).unwrap_or(pos);
                self.clear_marks();
                let (a, b) = if anchor <= pos { (anchor, pos) } else { (pos, anchor) };
                for p in a..=b { let i = self.vis[p]; self.marked[i] = true; }
                self.anchor = Some(anchor);
                self.cursor = Some(pos);
                self.last_click = (-1, 0);
            } else if ctrl && !on_cb {
                self.toggle_mark(pos);
                self.last_click = (-1, 0);
            } else if on_cb {
                self.toggle_mark(pos);
                self.last_click = (-1, 0);
            } else if dbl {
                self.last_click = (-1, 0);
                let ei = self.vis[pos];
                self.open_entry(ei);
            } else {
                self.select_only(pos);
            }
            return;
        }
        // Empty list area: clear the selection.
        if x >= ui::main_x() && x < ui::main_r() && y >= ui::list_top(self) && y < ui::list_bottom() {
            self.clear_marks();
            self.cursor = None;
        }
    }

    /// Pointer drag / release for the active text field (mouse selection).
    /// Returns true when it needs a redraw.
    pub fn field_drag(&mut self, ev: EventCtx) -> bool {
        if !(ev.left_down || ev.released) { return false; }
        if self.search_ed.is_dragging() {
            if ev.released || !ev.left_down { self.search_ed.release(); } else { self.search_ed.drag(ev.mx, ev.my); }
            self.full_redraw = true;
            return true;
        }
        if let Some(f) = self.loc_edit.as_mut() {
            if !f.has_focus() { return false; }
            f.on_event(&ev);
            self.full_redraw = true;
            return true;
        }
        if let Modal::Props(pr) = &mut self.modal {
            if let Some(f) = pr.uid_field.as_mut() {
                if f.has_focus() {
                    f.on_event(&ev);
                    self.full_redraw = false;
                    return true;
                }
            }
        }
        false
    }

    /// Right button press: context menu for the item under the pointer (or
    /// the folder background).
    pub fn right_press(&mut self, x: i32, y: i32) {
        if !matches!(self.modal, Modal::None) { return; }
        self.full_redraw = true;
        self.tip_shown = false;
        self.search_focus = false;
        self.loc_edit = None;
        if let Some((pos, _)) = ui::item_at(self, x, y) {
            let ei = self.vis[pos];
            if !self.marked[ei] { self.select_only(pos); } else { self.cursor = Some(pos); }
            self.menu = Some(self.item_menu(x, y));
        } else if x >= ui::main_x() && x < ui::main_r() && y >= ui::list_top(self) {
            self.clear_marks();
            self.cursor = None;
            self.menu = Some(self.background_menu(x, y, false));
        } else {
            self.menu = None;
        }
    }

    // ── Drag and drop ────────────────────────────────────────────────────────
    /// Pointer moved with the left button held: past the slop, a press on an
    /// item starts a drag of the selection (or of that item).
    pub fn drag_motion(&mut self, x: i32, y: i32) {
        if self.dragging || self.dlg.is_some() || !matches!(self.modal, Modal::None) { return; }
        let Some((sx, sy, pos)) = self.drag_cand else { return };
        if (x - sx).abs() < DRAG_SLOP && (y - sy).abs() < DRAG_SLOP { return; }
        self.drag_cand = None;
        let Some(&ei) = self.vis.get(pos) else { return };
        let sel = self.selected();
        let items: Vec<usize> = if sel.contains(&ei) { sel } else { alloc::vec![ei] };
        let mut payload = String::new();
        for &i in &items {
            payload.push_str(&join_path(&self.cwd, &self.entries[i].name));
            payload.push('\n');
        }
        let label = if items.len() == 1 { self.entries[items[0]].name.clone() } else { trf("files.n_selected_items", &ui::n(items.len())) };
        self.dnd_out = Some((label, items.len() as u16, payload));
        self.dragging = true;
        self.menu = None;
    }

    /// The drop target at (x, y) for a hovering drag.
    fn drop_at(&self, x: i32, y: i32) -> Option<DropAt> {
        if let Some((pos, _)) = ui::item_at(self, x, y) {
            let ei = self.vis[pos];
            return self.entries[ei].is_dir.then_some(DropAt::Item(pos));
        }
        if let Some(i) = ui::sidebar_at(self, x, y) { return Some(DropAt::Place(i)); }
        if let Some(ui::TabHit::Tab(i)) = ui::tab_at(self, x, y) { return Some(DropAt::Tab(i)); }
        None
    }

    pub fn dnd_over(&mut self, x: i32, y: i32) -> bool {
        let t = self.drop_at(x, y);
        if t != self.drop_hover { self.drop_hover = t; self.full_redraw = true; return true; }
        false
    }
    pub fn dnd_leave(&mut self) -> bool {
        let had = self.drop_hover.take().is_some();
        if had { self.full_redraw = true; }
        had
    }
    /// The drag this window started has ended (dropped or cancelled).
    pub fn dnd_done(&mut self) {
        self.dragging = false;
        self.drag_cand = None;
        self.reload(None);
        self.full_redraw = true;
    }

    /// A drop at (x, y): move (or copy) the dropped paths into the folder
    /// under the pointer — a listed folder, a sidebar place, a tab — or into
    /// the current folder.
    pub fn dnd_drop(&mut self, x: i32, y: i32, copy: bool) {
        let paths = mikro_gui::wsproto::dnd_paths(&core::mem::take(&mut self.dnd_in));
        self.drop_hover = None;
        self.full_redraw = true;
        if paths.is_empty() { return; }
        let dest = match self.drop_at(x, y) {
            Some(DropAt::Item(pos)) => join_path(&self.cwd, &self.entries[self.vis[pos]].name),
            Some(DropAt::Place(i)) => self.places[i].path.clone(),
            Some(DropAt::Tab(i)) => if i == self.tab { self.cwd.clone() } else { self.tabs[i].cwd.clone() },
            None => self.cwd.clone(),
        };
        if dest == self.trash.dir && !copy {
            let mut n = 0;
            for p in &paths { if self.trash.put(p).is_ok() { n += 1; } }
            self.reload(None);
            self.info(trf("files.moved_n_to_trash", &ui::n(n)));
            return;
        }
        if fsops::is_within(&dest, &self.trash.dir) { self.error(String::from(tr("files.err.cant_paste_here"))); return; }
        let mut buf = alloc::vec![0u8; fsops::COPY_CHUNK];
        let (mut ok, mut last_err) = (0usize, 0i64);
        for src in &paths {
            if parent_path(src) == dest && !copy { continue; }
            if fsops::is_within(&dest, src) { last_err = fsops::EINVAL; continue; }
            let name = fsops::unique_name(&dest, base_name(src));
            let dst = join_path(&dest, &name);
            let r = if copy {
                fsops::copy_tree(src, &dst, &mut buf)
            } else {
                // A move across filesystems (e.g. /root ↔ /Users) can't be a
                // rename: copy, then remove the original.
                fsops::rename(src, &dst).or_else(|_| fsops::copy_tree(src, &dst, &mut buf).and_then(|_| fsops::remove_tree(src)))
            };
            match r { Ok(()) => ok += 1, Err(e) => { last_err = e; if copy { let _ = fsops::remove_tree(&dst); } } }
        }
        drop(buf);
        self.reload(None);
        if last_err != 0 {
            self.fail(tr(if copy { "files.paste" } else { "files.move" }), last_err);
        } else if ok > 0 {
            let where_ = String::from(base_name(&dest));
            self.info(tr2(if copy { "files.dropped_copied" } else { "files.dropped_moved" }, &ui::n(ok), if where_.is_empty() { "/" } else { &where_ }));
        }
    }

    /// Middle click: a folder opens in a new tab.
    pub fn middle_press(&mut self, x: i32, y: i32) {
        if !matches!(self.modal, Modal::None) || self.dlg.is_some() { return; }
        if let Some((pos, _)) = ui::item_at(self, x, y) {
            let ei = self.vis[pos];
            if self.entries[ei].is_dir {
                let p = join_path(&self.cwd, &self.entries[ei].name);
                self.new_tab(&p);
                self.full_redraw = true;
            }
        } else if let Some(ui::TabHit::Tab(i)) = ui::tab_at(self, x, y) {
            self.close_tab(i);
            self.full_redraw = true;
        }
    }

    fn detail_click(&mut self, x: i32, y: i32) {
        let sel = self.selected();
        if sel.len() > 1 {
            for i in 0..4 {
                if ui::hit(ui::detail_multi_rect(self, i), x, y) {
                    match i {
                        0 => self.copy_selected(false),
                        1 => self.copy_selected(true),
                        2 => self.delete_selected(false),
                        _ => if self.in_trash() { self.restore_selected() },
                    }
                    return;
                }
            }
        } else if sel.len() == 1 {
            for i in 0..4 {
                let r = ui::detail_btn_rect(self, i);
                if ui::hit(r, x, y) {
                    match i {
                        0 => self.open_selected(),
                        1 => self.start_rename(),
                        2 => self.copy_selected(false),
                        _ => self.menu = Some(self.item_menu(r.0 + r.2 - ui::MENU_W, r.1 + r.3 + 6)),
                    }
                    return;
                }
            }
        }
    }

    /// Click inside the Properties card: permission checkboxes, the uid field,
    /// Close / Apply.
    fn modal_click(&mut self, x: i32, y: i32) {
        for c in 0..3 {
            for b in 0..3 {
                let r = ui::props_cb_rect(self, c, b);
                if ui::hit((r.0 - 6, r.1 - 6, r.2 + 12, r.3 + 12), x, y) {
                    if let Modal::Props(pr) = &mut self.modal {
                        pr.new_mode ^= ui::props_bit(c, b);
                        pr.result = None;
                    }
                    return;
                }
            }
        }
        let ur = ui::props_uid_rect(self);
        if let Modal::Props(pr) = &mut self.modal {
            if let Some(f) = pr.uid_field.as_mut() {
                // Focus follows the click (in = focus + caret, out = blur).
                f.set_bounds(ui::wrect(ui::screen_rect(ur)));
                f.press_at(ui::lx(x), y, self.mods & sys::KMOD_SHIFT != 0);
                if ui::hit(ur, x, y) { return; }
            }
        }
        for (r, id) in ui::modal_buttons(self) {
            if ui::hit(r, x, y) {
                if id == 0 { self.close_modal(); } else { self.apply_props(); }
                return;
            }
        }
    }

    /// The pointer shape (`wsproto::CURSOR_*`) at window x `wx` / layout
    /// (`x`, `y`): the I-beam over an editable field (search, location,
    /// Properties uid, a dialog's input), else the arrow (the pointer hand
    /// over a dialog's buttons).
    pub fn cursor_at(&self, wx: i32, x: i32, y: i32) -> u8 {
        use mikro_gui::wsproto::{CURSOR_ARROW, CURSOR_TEXT};
        if let Some(d) = self.dlg.as_ref() {
            return sys::cursor_wire(d.cursor_hint(wx, y));
        }
        if self.dragging || self.menu.is_some() { return CURSOR_ARROW; }
        let text = match &self.modal {
            Modal::Props(pr) => pr.uid_field.is_some() && ui::hit(ui::props_uid_rect(self), x, y),
            Modal::None => {
                if self.loc_edit.is_some() && ui::hit(ui::loc_rect(), x, y) { true } else { ui::hit(ui::search_rect(), x, y) }
            }
            _ => false,
        };
        if text { CURSOR_TEXT } else { CURSOR_ARROW }
    }

    pub fn hover_at(&mut self, x: i32, y: i32) -> bool {
        self.mouse = (x, y);
        if !matches!(self.modal, Modal::None) || self.dlg.is_some() { return false; }
        // A menu-bar menu is open: sliding over another title switches to it.
        if let Some(bar) = self.menu.as_ref().map(|m| m.bar) {
            if bar >= 0 {
                if let Some(i) = ui::menubar_at(self, x, y) {
                    if i as i32 != bar { self.menu = Some(self.bar_menu(i)); self.full_redraw = true; return true; }
                }
            }
        }
        if let Some(m) = self.menu.as_mut() {
            let s = ui::menu_item_at(m, x, y).map(|i| i as i32).unwrap_or(-1);
            if s != m.sel { m.sel = s; self.full_redraw = true; return true; }
            return false;
        }
        let mut dirty = false;
        // Tooltip target: restart the delay whenever the pointer moves before
        // the bubble shows; moving off the target hides it.
        let t = self.tip_target(x, y);
        let now = self.now_ms();
        if t != self.tip {
            dirty = self.tip_shown || matches!(t, Some(Tip::Tb(_))) || matches!(self.tip, Some(Tip::Tb(_)));
            self.tip = t;
            self.tip_shown = false;
            self.tip_since = now;
        } else if t.is_some() && !self.tip_shown {
            self.tip_since = now;
        }
        let h = ui::item_at(self, x, y).map(|(p, _)| p as i32).unwrap_or(-1);
        if h != self.hover { self.hover = h; dirty = true; }
        if dirty { self.full_redraw = true; }
        dirty
    }

    fn tip_target(&self, x: i32, y: i32) -> Option<Tip> {
        if let Some(tb) = ui::tb_at(x, y) { return Some(Tip::Tb(tb)); }
        if self.loc_edit.is_none() && ui::crumb_row(x, y) && x > self.crumb_end + 8 { return Some(Tip::Loc); }
        None
    }

    /// Per-frame: show the tooltip once the pointer has rested long enough.
    /// Returns true when the screen needs a redraw.
    pub fn tick_tip(&mut self) -> bool {
        if self.tip.is_some() && !self.tip_shown && self.menu.is_none() && self.dlg.is_none() && matches!(self.modal, Modal::None) {
            if self.now_ms() - self.tip_since >= TIP_DELAY_MS {
                self.tip_shown = true;
                self.full_redraw = true;
                return true;
            }
        }
        false
    }

    /// Mouse wheel over the window (`delta` > 0 = away from the user = up).
    pub fn wheel(&mut self, x: i32, _y: i32, delta: i32) -> bool {
        if !matches!(self.modal, Modal::None) || self.menu.is_some() || self.dlg.is_some() { return false; }
        if x < ui::main_x() || x >= ui::main_r() { return false; }
        // Ctrl+wheel zooms.
        if self.mods & sys::KMOD_CTRL != 0 {
            self.zoom_by(if delta > 0 { 1 } else { -1 });
            self.full_redraw = true;
            return true;
        }
        let step = if self.view == View::Grid { 1 } else { 3 } * (delta.unsigned_abs() as usize).clamp(1, 10);
        let before = self.scroll;
        if delta > 0 { self.scroll = self.scroll.saturating_sub(step); } else { self.scroll += step; }
        self.clamp_scroll();
        if self.scroll != before { self.full_redraw = true; true } else { false }
    }
}

/// A Files key as a key event for a `LineEdit` (arrows un-mirrored: the
/// editor follows the text's own direction). None for keys it never takes.
fn edit_key(ev: KeyEv) -> Option<sys::KeyEvent> {
    let mut k = sys::KeyEvent::zeroed();
    k.flags = sys::KEYF_DOWN;
    k.mods = (if ev.shift { sys::KMOD_SHIFT } else { 0 }) | (if ev.ctrl { sys::KMOD_CTRL } else { 0 }) | (if ev.alt { sys::KMOD_ALT } else { 0 });
    let rtl = mikro_gui::i18n::is_rtl();
    k.code = match ev.key {
        Key::Left => if rtl { sys::KEY_RIGHT } else { sys::KEY_LEFT },
        Key::Right => if rtl { sys::KEY_LEFT } else { sys::KEY_RIGHT },
        Key::Home => sys::KEY_HOME,
        Key::End => sys::KEY_END,
        Key::Backspace => sys::KEY_BACKSPACE,
        Key::Delete => sys::KEY_DELETE,
        Key::Ctrl(c) if c.is_ascii_lowercase() => sys::KEY_A + (c - b'a'),
        Key::Char(c) if !ev.ctrl => {
            k.ch = c as u32;
            sys::KEY_OTHER
        }
        Key::Text(c) => {
            k.ch = c as u32;
            sys::KEY_OTHER
        }
        _ => return None,
    };
    Some(k)
}
