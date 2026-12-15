//! A working in-compositor terminal that drives the real OS.
//!
//! It is a scrollback text grid with a prompt, line editing (with cursor
//! movement + history), a block cursor, and full ANSI color support, rendered
//! with the loaded TrueType font in fixed cells. Keystrokes arrive through
//! `on_key` (fed by the compositor from `sys::kbd_poll`, with navigation keys
//! encoded as ANSI escape sequences); mouse clicks arrive through `on_mouse`.
//!
//! Two execution paths back the prompt:
//!   * **Real processes** — anything that resolves to an ELF under the cwd or
//!     `/bin` is launched via `sys::term_spawn` as a genuine, scheduler-managed
//!     Ring-3 process; its stdout/stderr streams back through `tick`/`term_poll`.
//!   * **Builtins** — `clear`, `cd`, `pwd`, and anything the kernel shell knows
//!     but that is not an ELF run synchronously through `sys::shell_exec`.
//!
//! A full-screen TUI (e.g. `edit`) that emits cursor-addressing / clear escapes
//! switches the terminal into `screen` (cell-grid) mode. Color (SGR 30–47,
//! 90–107, bold, inverse) is honored in both the scrollback and screen modes.
//!
//! A gear button in the top-right opens an overlay settings panel for live
//! customization of color theme, font, and text size.

#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::i18n::{is_rtl, tr};
use crate::sys::{self, TermStatus};
use crate::widget::{menu_style, DrawCtx, Rect, Widget};

mod child;
mod pipeline;
mod render;
mod select;
mod vt;
mod theme;
use select::{Hit, Sel};
use theme::{ansi256_to_16, rgb_to_16, TermTheme, THEMES};

const MAX_LINES: usize = 600;
const PAD: i32 = 10;
const OUT_CAP: usize = 16 * 1024;
const POLL_CAP: usize = 8 * 1024;
const MAX_HISTORY: usize = 100;

// ── menu bar ──────────────────────────────────────────────────────────────────
/// Height of the in-window menu strip drawn across the top of the terminal. The
/// scrollback/screen content is inset below it.
const MENU_H: i32 = 28;
/// Top-level menu titles (catalog keys), in reading order (left to right, or
/// right to left in an RTL locale).
const MENU_TITLES: [&str; 5] = ["term.menu.shell", "term.menu.edit", "term.menu.view", "term.menu.window", "term.menu.help"];
/// Minimum dropdown width; rows, padding and colours follow the system menu
/// look (`widget::menu_style`).
const MENU_CARD_W: i32 = 210;

/// An action a menu item performs. Some are handled inside the view; the ones that
/// touch tab/window lifecycle are surfaced to the host via [`Terminal::take_host_action`].
#[derive(Clone, Copy, PartialEq, Eq)]
enum MenuAct {
    // Handled by the host (terminal.rs owns tabs / the window).
    NewTab, CloseTab, NextTab, PrevTab, Quit, OpenSettings, NewWindow, MoveTabToWindow,
    // Handled inside the view.
    ClearScreen, ClearLine, Copy, Paste,
    BiggerText, SmallerText, NextTheme,
    HelpCommands, HelpShortcuts, About,
}

/// A menu dropdown row: an actionable item (`action`, `label` catalog key,
/// `shortcut`) or a separator (`None`).
type MenuRow = Option<(MenuAct, &'static str, &'static str)>;

fn menu_rows(menu: usize) -> &'static [MenuRow] {
    match menu {
        0 => &[ // Shell
            Some((MenuAct::NewTab, "term.item.new_tab", "Ctrl+T")),
            Some((MenuAct::NewWindow, "term.item.new_window", "Ctrl+Shift+N")),
            Some((MenuAct::CloseTab, "term.item.close_tab", "Ctrl+W")),
            None,
            Some((MenuAct::ClearScreen, "term.item.clear", "Ctrl+L")),
            None,
            Some((MenuAct::Quit, "term.item.quit", "")),
        ],
        1 => &[ // Edit
            Some((MenuAct::Copy, "term.item.copy", "Ctrl+Shift+C")),
            Some((MenuAct::Paste, "term.item.paste", "Ctrl+Shift+V")),
            None,
            Some((MenuAct::ClearLine, "term.item.clear_line", "Ctrl+U")),
        ],
        2 => &[ // View
            Some((MenuAct::BiggerText, "term.item.bigger_text", "")),
            Some((MenuAct::SmallerText, "term.item.smaller_text", "")),
            None,
            Some((MenuAct::NextTheme, "term.item.next_theme", "")),
            None,
            Some((MenuAct::OpenSettings, "term.item.settings", "Ctrl+,")),
        ],
        3 => &[ // Window
            Some((MenuAct::NextTab, "term.item.next_tab", "Ctrl+Tab")),
            Some((MenuAct::PrevTab, "term.item.prev_tab", "Ctrl+Shift+Tab")),
            None,
            Some((MenuAct::NewTab, "term.item.new_tab", "Ctrl+T")),
            Some((MenuAct::NewWindow, "term.item.new_window", "Ctrl+Shift+N")),
            Some((MenuAct::MoveTabToWindow, "term.item.move_tab", "")),
            None,
            Some((MenuAct::CloseTab, "term.item.close_tab", "Ctrl+W")),
        ],
        _ => &[ // Help
            Some((MenuAct::HelpCommands, "term.item.commands", "")),
            Some((MenuAct::HelpShortcuts, "term.item.shortcuts", "")),
            None,
            Some((MenuAct::About, "term.item.about", "")),
        ],
    }
}

/// `menu`'s rows as system-style menu rows (labels translated).
fn menu_style_rows(menu: usize) -> Vec<menu_style::Row<'static>> {
    menu_rows(menu).iter().map(|r| r.map(|(_, label, hint)| menu_style::Item::new(tr(label), hint))).collect()
}

/// A lifecycle action the host (terminal.rs) must perform — it owns the tab list
/// and the window. Polled each frame via [`Terminal::take_host_action`].
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum HostAction {
    NewTab,
    CloseTab,
    NextTab,
    PrevTab,
    Quit,
    NewWindow,
    MoveTabToWindow,
}

/// Longest common prefix of a set of `&str`s (for ambiguous Tab completion).
/// Compared by `char` so the result is never truncated mid-codepoint (a byte-wise
/// truncate would panic on a multi-byte filename).
fn longest_common_prefix<'a>(mut it: impl Iterator<Item = &'a str>) -> String {
    let mut common: String = match it.next() {
        Some(s) => String::from(s),
        None => return String::new(),
    };
    for s in it {
        let keep: usize = common
            .chars()
            .zip(s.chars())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum();
        common.truncate(keep);
        if common.is_empty() {
            break;
        }
    }
    common
}

// Text size presets (cell width, cell height) selectable in the settings panel.
// Text size presets: (glyph render px, line pitch px). Line mode renders text
// proportionally (real glyph advances), so only height/leading is fixed here.
const SIZES: [(u32, u32); 4] = [(13, 19), (15, 22), (18, 26), (22, 31)];
/// Displayed size names (catalog keys).
const SIZE_NAMES: [&str; 4] = ["term.size.s", "term.size.m", "term.size.l", "term.size.xl"];
// Font names mirror FONT_PATHS in `terminal/src/main.rs` (index == font_idx).
// 0/1 are the monospace JetBrains Mono faces; 2/3 are proportional Noto Sans.
// Displayed through the catalog (FONT_LABELS).
const FONT_NAMES: [&str; 4] = ["Mono", "Mono Bold", "Sans", "Condensed"];
const FONT_LABELS: [&str; 4] = ["term.font.mono", "term.font.mono_bold", "term.font.sans", "term.font.condensed"];

/// Whether incoming text folds box-drawing / symbol characters to ASCII:
/// only for the Noto faces, which lack them (JetBrains Mono draws them).
static FOLD_GLYPHS: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

fn set_font_folding(font_idx: usize) {
    FOLD_GLYPHS.store(font_idx >= 2, core::sync::atomic::Ordering::Relaxed);
}

/// Fold characters the UI font can't render (box-drawing, control chars) to a
/// readable ASCII equivalent, so `ls` trees etc. display cleanly. Renderable
/// Unicode (accents, common symbols Noto has) passes through unchanged.
fn fold_char(c: char) -> char {
    if !FOLD_GLYPHS.load(core::sync::atomic::Ordering::Relaxed) {
        return if (c as u32) < 0x20 { ' ' } else { c };
    }
    match c {
        '\u{2500}' | '\u{2501}' | '\u{2550}' => '-', // ─ ━ ═
        '\u{2502}' | '\u{2503}' | '\u{2551}' => '|', // │ ┃ ║
        '\u{250C}'..='\u{254B}' | '\u{2552}'..='\u{256C}' => '+', // box corners/junctions
        '\u{2022}' | '\u{25CF}' | '\u{25AA}' => '*', // bullets
        '\u{2192}' => '>',
        '\u{2190}' => '<',
        '\u{2713}' | '\u{2714}' => 'v', // checks
        '\u{2717}' | '\u{2718}' => 'x',
        c if (c as u32) < 0x20 => ' ', // other control chars
        c => c,
    }
}

/// Rewrite a command line whose leading token is a kernel-shell editor alias
/// (`nano`/`vi`/`vim`) to `edit`, preserving the arguments. Other commands pass
/// through unchanged. This lets the GUI terminal spawn the real `/bin/edit` ELF
/// (captured, full-screen) instead of falling through to the uncaptured builtin.
fn rewrite_editor_alias(cmd: &str) -> String {
    let mut it = cmd.splitn(2, char::is_whitespace);
    let head = it.next().unwrap_or("");
    if matches!(head, "nano" | "vi" | "vim") {
        let rest = it.next().unwrap_or("");
        if rest.is_empty() {
            String::from("edit")
        } else {
            alloc::format!("edit {}", rest)
        }
    } else {
        String::from(cmd)
    }
}


// ── styled cell ──────────────────────────────────────────────────────────────

/// Per-character style: palette indices (-1 = theme default) plus attributes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Style {
    fg: i8, // 0..15 palette index, or -1 = default
    bg: i8, // 0..15 palette index, or -1 = default
    bold: bool,
    inverse: bool,
}
const DEFAULT_STYLE: Style = Style { fg: -1, bg: -1, bold: false, inverse: false };

#[derive(Clone, Copy)]
struct Cell {
    ch: char,
    style: Style,
}
const BLANK: Cell = Cell { ch: ' ', style: DEFAULT_STYLE };

type Line = Vec<Cell>;

/// Build a styled line from plain text in one uniform style.
fn styled(text: &str, style: Style) -> Line {
    text.chars().map(|c| Cell { ch: fold_char(c), style }).collect()
}

/// Escape-sequence parser state for decoding ANSI navigation keys (key input).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Esc {
    Ground,
    Esc,
    Csi,
}

/// A program (or pipeline) launched by the terminal, with its output streaming in.
struct Child {
    /// The stage whose output ends the job and whose exit status is shown (the
    /// only stage for a plain command; the last program stage of a pipeline).
    pid: u64,
    /// The other stages of a pipeline, polled until they exit.
    others: Vec<u64>,
    /// The stage that receives typed keys (0 = none: its stdin is redirected).
    input: u64,
}

// ── VT (terminal-emulator) screen mode ───────────────────────────────────────

const GRID_COLS: usize = 80;
const GRID_ROWS: usize = 25;

struct Screen {
    cells: Vec<Cell>, // GRID_COLS * GRID_ROWS, row-major
    row: usize,
    col: usize,
}

impl Screen {
    fn new() -> Self {
        Screen { cells: alloc::vec![BLANK; GRID_COLS * GRID_ROWS], row: 0, col: 0 }
    }
    fn clear(&mut self) {
        for c in self.cells.iter_mut() {
            *c = BLANK;
        }
    }
    fn put(&mut self, ch: char, style: Style) {
        if self.row < GRID_ROWS && self.col < GRID_COLS {
            self.cells[self.row * GRID_COLS + self.col] = Cell { ch, style };
        }
        if self.col + 1 < GRID_COLS {
            self.col += 1;
        }
    }
    fn newline(&mut self) {
        self.col = 0;
        if self.row + 1 < GRID_ROWS {
            self.row += 1;
        }
    }
    fn cup(&mut self, r: usize, c: usize) {
        self.row = r.min(GRID_ROWS - 1);
        self.col = c.min(GRID_COLS - 1);
    }
    /// Erase from the cursor to the end of its line (CSI K).
    fn erase_to_eol(&mut self) {
        let base = self.row * GRID_COLS;
        for c in self.col..GRID_COLS {
            self.cells[base + c] = BLANK;
        }
    }
}

/// VT parser state for the child-output stream.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Vt {
    Ground,
    Esc,
    Csi,
}

pub struct Terminal {
    pub bounds: Rect,
    lines: Vec<Line>, // committed (styled) scrollback
    input: String,    // current input line (when idle)
    cursor: usize,    // caret position within `input` (char index; ASCII)
    pending: Line,    // the in-progress output line (no newline yet)
    history: Vec<String>,
    hist: Option<usize>, // index into `history` while browsing, else None
    scroll: usize,       // lines scrolled up from the bottom (0 = live bottom)
    running: Option<Child>,
    /// Name of the running job (its first program), for the tab label.
    job: String,
    // True while a synchronous builtin left the kernel shell awaiting interactive
    // line input (a password sub-flow). Keystrokes are then forwarded to the shell
    // via `sys::shell_key` until the shell leaves that mode.
    shell_await: bool,
    out_buf: Vec<u8>,  // reusable buffer for synchronous shell output
    poll_buf: Vec<u8>, // reusable buffer for draining a child's output
    esc: Esc,
    esc_param: String, // numeric parameter accumulated inside a key CSI sequence
    // VT screen mode (full-screen TUIs).
    screen: Option<Screen>,
    vt: Vt,
    vt_params: Vec<usize>,
    vt_cur: usize,
    vt_has: bool,
    cur_style: Style, // current SGR state for newly written output (both modes)
    // Appearance settings (live-customizable via the gear panel).
    theme_idx: usize,
    /// Follow the system appearance (Light theme in light mode, Dark in dark).
    theme_auto: bool,
    font_idx: usize,
    size_idx: usize,
    text_px: u32, // glyph render height (line mode: proportional)
    line_h: u32,  // row pitch
    cursor_style: u8, // 0=block, 1=underline, 2=bar (see settings::CURSOR_*)
    cursor_blink: bool,
    /// Background opacity level (index into `settings::OPACITY_ALPHA`).
    opacity_idx: usize,
    settings_open: bool,
    font_request: Option<usize>, // set when font changes; consumed by terminal.rs
    // Menu bar.
    menu_open: i32,  // -1 = closed, else the open top-level menu index
    menu_hover: i32, // hovered dropdown row (-1 none)
    menu_esc: u8,    // keyboard nav of an open menu: 0 ground, 1 ESC, 2 CSI
    /// Measured (in `draw`, UI face) width of each menu title button and
    /// each dropdown card — localized labels vary in length.
    menu_title_w: [i32; 5],
    menu_card_w: [i32; 5],
    host_action: Option<HostAction>, // a tab/window action for the host to run
    // Scrollbar drag: Some(grab) = dragging the thumb, `grab` is the y offset of the
    // grab point inside the thumb so the thumb doesn't jump to the cursor on press.
    sb_drag: Option<i32>,
    // Streaming ping.
    ping_active: bool,
    ping_host: String,
    ping_ip: u32,
    ping_seq: u32,
    ping_count: u32,
    ping_last: i64,
    // Mouse selection (see `select.rs`). Positions are absolute: scrollback
    // line `line_base + i` is `lines[i]`, so a selection survives scrolling and
    // the eviction of old lines.
    line_base: u64,
    sel: Option<Sel>,
    sel_drag: bool,              // left button held after a press in the content
    hit: Option<Hit>,            // a press / double-click awaiting resolution in draw
    hit_move: Option<(i32, i32)>, // latest drag point awaiting resolution in draw
    last_click: (i64, i32, i32), // (ms, x, y) of the last press, for double-click
    scr_geom: (i32, i32, i32, i32), // screen-mode grid (gx, gy, cw, ch), from draw
    kseq: Vec<u8>,               // held-back key bytes of a possible copy/paste chord
    bracketed_paste: bool,       // the child enabled DECSET 2004
    vt_private: bool,            // the CSI being parsed has a `?` marker
    tick_count: u32,
    /// Caret blink: uptime (ms) of the last keystroke (the caret shows solid
    /// while typing) and the phase last drawn.
    blink_epoch: i64,
    blink_phase: bool,
}

impl Terminal {
    pub fn new() -> Box<Terminal> {
        let banner = THEMES[0].accent;
        let st = Style { fg: -1, bg: -1, bold: true, inverse: false };
        let mut lines: Vec<Line> = Vec::new();
        lines.push(styled(tr("term.banner.title"), st));
        lines.push(styled(tr("term.banner.tips"), DEFAULT_STYLE));
        lines.push(Vec::new());
        let _ = banner;
        Box::new(Terminal {
            bounds: Rect::new(0, 0, 0, 0),
            lines,
            input: String::new(),
            cursor: 0,
            pending: Vec::new(),
            history: Vec::new(),
            hist: None,
            scroll: 0,
            running: None,
            job: String::new(),
            shell_await: false,
            out_buf: alloc::vec![0u8; OUT_CAP],
            poll_buf: alloc::vec![0u8; POLL_CAP],
            esc: Esc::Ground,
            esc_param: String::new(),
            screen: None,
            vt: Vt::Ground,
            vt_params: Vec::new(),
            vt_cur: 0,
            vt_has: false,
            cur_style: DEFAULT_STYLE,
            theme_idx: 0,
            theme_auto: true,
            font_idx: 0,
            size_idx: 1,
            text_px: SIZES[1].0,
            line_h: SIZES[1].1,
            cursor_style: 0,
            cursor_blink: true,
            opacity_idx: 0,
            settings_open: false,
            font_request: None,
            menu_open: -1,
            menu_hover: -1,
            menu_esc: 0,
            menu_title_w: [64; 5],
            menu_card_w: [MENU_CARD_W; 5],
            host_action: None,
            sb_drag: None,
            ping_active: false,
            ping_host: String::new(),
            ping_ip: 0,
            ping_seq: 1,
            ping_count: 0,
            ping_last: 0,
            line_base: 0,
            sel: None,
            sel_drag: false,
            hit: None,
            hit_move: None,
            last_click: (i64::MIN / 2, 0, 0),
            scr_geom: (0, 0, 8, 16),
            kseq: Vec::new(),
            bracketed_paste: false,
            vt_private: false,
            tick_count: 0,
            blink_epoch: 0,
            blink_phase: false,
        })
    }

    /// Caret is in its hidden blink phase right now.
    pub(super) fn caret_hidden(&self) -> bool {
        if !self.cursor_blink {
            return false;
        }
        let now = crate::sys::vdso_uptime_ms();
        now >= 0 && ((now - self.blink_epoch) / 530) % 2 == 1
    }

    fn theme(&self) -> &'static TermTheme {
        if self.theme_auto {
            return &THEMES[if crate::apptheme::dark() { 0 } else { 1 }];
        }
        &THEMES[self.theme_idx]
    }

    /// True while a child process is running or a streaming ping is in progress.
    pub fn is_busy(&self) -> bool {
        self.running.is_some() || self.ping_active
    }

    /// Pending font change requested via the settings panel, consumed by the host
    /// (terminal.rs reloads the canvas TTF). Returns the font index once.
    /// Window background alpha for the current opacity setting (255 = opaque).
    pub fn window_alpha(&self) -> u8 {
        crate::settings::OPACITY_ALPHA[self.opacity_idx.min(crate::settings::OPACITY_ALPHA.len() - 1)]
    }

    pub fn take_font_request(&mut self) -> Option<usize> {
        self.font_request.take()
    }

    /// Apply a persisted/updated `TermConfig` (theme, font, text size, cursor).
    /// Returns `true` if the font changed (the host must reload its canvas TTF).
    /// Live-reapplied whenever `/etc/terminal.conf` changes under us.
    pub fn apply_config(&mut self, cfg: &crate::settings::TermConfig) -> bool {
        self.theme_auto = cfg.theme == crate::settings::THEME_AUTO;
        if !self.theme_auto {
            self.theme_idx = (cfg.theme as usize).min(THEMES.len() - 1);
        }
        self.size_idx = (cfg.size as usize).min(SIZES.len() - 1);
        self.apply_size();
        self.cursor_style = cfg.cursor;
        self.cursor_blink = cfg.blink;
        self.opacity_idx = (cfg.opacity as usize).min(crate::settings::OPACITY_ALPHA.len() - 1);
        let new_font = (cfg.font as usize).min(FONT_NAMES.len() - 1);
        let changed = new_font != self.font_idx;
        if changed {
            self.font_idx = new_font;
        }
        set_font_folding(self.font_idx);
        changed
    }

    /// Top y of the content area (below the menu bar).
    fn content_top(&self) -> i32 {
        self.bounds.y + MENU_H
    }

    fn visible_rows(&self) -> usize {
        (((self.bounds.h as i32 - MENU_H - 2 * PAD) / self.line_h as i32).max(1)) as usize
    }

    /// Scroll the scrollback by `delta` lines: positive scrolls UP into history,
    /// negative scrolls back DOWN toward the live prompt. Returns true if the view
    /// position actually changed.
    pub fn scroll_lines(&mut self, delta: i32) -> bool {
        let before = self.scroll;
        if delta > 0 {
            self.scroll = (self.scroll + delta as usize).min(self.max_scroll());
        } else if delta < 0 {
            self.scroll = self.scroll.saturating_sub((-delta) as usize);
        }
        self.scroll != before
    }

    // ── scrollbar ─────────────────────────────────────────────────────────────
    const SB_W: i32 = 9; // scrollbar width
    const SB_MARGIN: i32 = 3; // gap from the content's right edge

    /// The scrollbar track rect (right edge of the content area), or None when the
    /// scrollback fits or a full-screen TUI owns the surface (nothing to scroll).
    fn scrollbar_track(&self) -> Option<Rect> {
        if self.max_scroll() == 0 || self.screen.is_some() {
            return None;
        }
        let b = self.bounds;
        let x = b.x + b.w as i32 - Self::SB_W - Self::SB_MARGIN;
        let y = self.content_top() + PAD;
        let h = (b.y + b.h as i32 - PAD) - y;
        if h < 24 {
            return None;
        }
        Some(Rect::new(x, y, Self::SB_W as u32, h as u32))
    }

    /// The thumb rect inside `track`: its height reflects the visible fraction and
    /// its position the scroll offset (scroll 0 = bottom, scroll max = top).
    fn scrollbar_thumb(&self, track: Rect) -> Rect {
        let total = (self.lines.len() + 1).max(1) as i32;
        let visible = self.visible_rows().max(1) as i32;
        let max_scroll = self.max_scroll().max(1) as i32;
        let track_h = track.h as i32;
        let thumb_h = ((track_h * visible) / total).clamp(24, track_h);
        let span = (track_h - thumb_h).max(0);
        // scroll==0 → frac_from_top==1 → thumb at the bottom of the track.
        let ty = track.y + span * (max_scroll - self.scroll as i32) / max_scroll;
        Rect::new(track.x, ty, track.w, thumb_h as u32)
    }

    /// Map a thumb-top y (already offset by the grab point) to a scroll value.
    fn scroll_from_thumb_y(&self, track: Rect, thumb_top: i32) -> usize {
        let thumb = self.scrollbar_thumb(track);
        let span = (track.h as i32 - thumb.h as i32).max(1);
        let rel = (thumb_top - track.y).clamp(0, span);
        let max_scroll = self.max_scroll() as i32;
        // rel==0 (thumb at top) → scroll==max; rel==span (bottom) → scroll==0.
        (max_scroll * (span - rel) / span) as usize
    }

    /// Drag the scrollbar thumb to `y` (called on mouse-move while the button is
    /// held). Returns true if the scroll position changed.
    pub fn on_mouse_drag(&mut self, y: i32) -> bool {
        if let (Some(grab), Some(track)) = (self.sb_drag, self.scrollbar_track()) {
            let new_scroll = self.scroll_from_thumb_y(track, y - grab);
            if new_scroll != self.scroll {
                self.scroll = new_scroll;
                return true;
            }
        }
        false
    }

    /// Pointer moved with the left button held (window coords): drags the
    /// scrollbar thumb or extends a text selection. Returns true if redraw.
    pub fn on_mouse_move(&mut self, x: i32, y: i32) -> bool {
        if self.menu_open >= 0 {
            return self.menu_hover_at(x, y);
        }
        if self.sb_drag.is_some() {
            return self.on_mouse_drag(y);
        }
        self.sel_motion(x, y)
    }

    /// End a scrollbar drag / selection drag (mouse released). Returns true if a
    /// drag was in progress.
    pub fn on_mouse_up(&mut self) -> bool {
        let sel = core::mem::replace(&mut self.sel_drag, false);
        self.sb_drag.take().is_some() || sel
    }

    /// Wipe the scrollback (Ctrl+L, `clear`, the Clear menu item).
    pub(super) fn clear_scrollback(&mut self) {
        let n = self.lines.len();
        self.lines.clear();
        self.pending.clear();
        self.scroll = 0;
        self.sel_lines_dropped(n);
        self.clear_selection();
    }

    fn max_scroll(&self) -> usize {
        (self.lines.len() + 1).saturating_sub(self.visible_rows())
    }

    fn push_line(&mut self, s: &str) {
        self.push_line_owned(styled(s, DEFAULT_STYLE));
    }

    fn push_styled(&mut self, s: &str, style: Style) {
        self.push_line_owned(styled(s, style));
    }

    fn push_line_owned(&mut self, s: Line) {
        self.lines.push(s);
        if self.lines.len() > MAX_LINES {
            let n = self.lines.len() - MAX_LINES;
            self.lines.drain(..n);
            self.sel_lines_dropped(n);
        }
        self.scroll = 0;
    }

    // ── line editing ────────────────────────────────────────────────────────

    fn reset_history_browse(&mut self) {
        self.hist = None;
    }

    fn history_prev(&mut self) {
        if self.history.is_empty() {
            return;
        }
        let idx = match self.hist {
            None => self.history.len() - 1,
            Some(0) => 0,
            Some(i) => i - 1,
        };
        self.hist = Some(idx);
        self.input = self.history[idx].clone();
        self.cursor = self.input.len();
    }

    fn history_next(&mut self) {
        match self.hist {
            None => {}
            Some(i) if i + 1 < self.history.len() => {
                self.hist = Some(i + 1);
                self.input = self.history[i + 1].clone();
                self.cursor = self.input.len();
            }
            Some(_) => {
                self.hist = None;
                self.input.clear();
                self.cursor = 0;
            }
        }
    }

    fn submit(&mut self) {
        let cmd = core::mem::take(&mut self.input);
        self.cursor = 0;
        self.reset_history_browse();
        let trimmed = cmd.trim();
        if !trimmed.is_empty() && self.history.last().map(|h| h.as_str()) != Some(trimmed) {
            self.history.push(String::from(trimmed));
            while self.history.len() > MAX_HISTORY {
                self.history.remove(0);
            }
        }
        self.run(&cmd);
    }

    // ── word-wise cursor motion (Alt/Ctrl + Left/Right) ───────────────────────

    /// Move the caret left to the start of the previous word (skip spaces, then the
    /// word). Input is ASCII, so char index == byte index.
    fn word_left(&mut self) {
        let b = self.input.as_bytes();
        let mut i = self.cursor.min(b.len());
        while i > 0 && b[i - 1] == b' ' { i -= 1; }
        while i > 0 && b[i - 1] != b' ' { i -= 1; }
        self.cursor = i;
    }

    /// Move the caret right to the start of the next word (skip the word, then spaces).
    fn word_right(&mut self) {
        let b = self.input.as_bytes();
        let n = self.input.len();
        let mut i = self.cursor.min(n);
        while i < n && b[i] != b' ' { i += 1; }
        while i < n && b[i] == b' ' { i += 1; }
        self.cursor = i;
    }

    // ── Tab completion (folder + file + command names) ────────────────────────

    /// Read directory `dir_abs`, appending entries whose name starts with `prefix`
    /// (as `(name, is_dir)`), skipping `.`/`..`.
    fn collect_dir(dir_abs: &str, prefix: &str, out: &mut Vec<(String, bool)>) {
        let mut path = String::from(if dir_abs.is_empty() { "/" } else { dir_abs });
        path.push('\0');
        let mut idx = 0u64;
        loop {
            let mut de = sys::DirEntry::zeroed();
            if sys::readdir(path.as_bytes(), idx, &mut de) <= 0 {
                break;
            }
            idx += 1;
            let name = de.name_str();
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            if name.starts_with(prefix) && !out.iter().any(|(n, _)| n == name) {
                out.push((String::from(name), de.is_dir()));
            }
        }
    }

    /// Current working directory as an owned string (falls back to "/").
    fn cwd(&self) -> String {
        let mut buf = [0u8; 256];
        let n = sys::getcwd(&mut buf);
        if n > 0 {
            String::from(core::str::from_utf8(&buf[..n as usize]).unwrap_or("/"))
        } else {
            String::from("/")
        }
    }

    /// Complete the token ending at the caret against the filesystem (Tab key).
    /// A single match is inserted fully (with a trailing `/` for a directory, or a
    /// space for a file/command); several matches extend the common prefix, and if
    /// that can't grow, the candidate list is printed to the scrollback.
    fn complete(&mut self) {
        // The token being completed is the run of non-space chars ending at the caret.
        let head: String = self.input[..self.cursor.min(self.input.len())].into();
        let tok_start = head.rfind(' ').map(|i| i + 1).unwrap_or(0);
        let token = String::from(&head[tok_start..]);
        // First token on the line = a command (also completes against /bin).
        let is_cmd = head[..tok_start].trim().is_empty();

        // Split the token into a directory part (keeps a trailing '/') and a prefix.
        let (dir_part, prefix) = match token.rfind('/') {
            Some(i) => (String::from(&token[..=i]), String::from(&token[i + 1..])),
            None => (String::new(), token.clone()),
        };

        // Resolve the directory to read.
        let cwd = self.cwd();
        let dir_abs = if dir_part.is_empty() {
            cwd.clone()
        } else if dir_part.starts_with('/') {
            let t = dir_part.trim_end_matches('/');
            if t.is_empty() { String::from("/") } else { String::from(t) }
        } else {
            let base = cwd.trim_end_matches('/');
            alloc::format!("{}/{}", base, dir_part.trim_end_matches('/'))
        };

        let mut cands: Vec<(String, bool)> = Vec::new();
        Self::collect_dir(&dir_abs, &prefix, &mut cands);
        if is_cmd && dir_part.is_empty() {
            Self::collect_dir("/bin", &prefix, &mut cands);
        }
        if cands.is_empty() {
            return;
        }
        cands.sort_by(|a, b| a.0.cmp(&b.0));

        if cands.len() == 1 {
            let (name, is_dir) = &cands[0];
            let mut repl = dir_part.clone();
            repl.push_str(name);
            repl.push(if *is_dir { '/' } else { ' ' });
            self.replace_token(tok_start, &repl);
        } else {
            let common = longest_common_prefix(cands.iter().map(|c| c.0.as_str()));
            if common.len() > prefix.len() {
                let mut repl = dir_part.clone();
                repl.push_str(&common);
                self.replace_token(tok_start, &repl);
            } else {
                // Ambiguous: list the candidates (dirs get a trailing '/').
                let mut listing = String::new();
                for (name, is_dir) in cands.iter().take(64) {
                    listing.push_str(name);
                    if *is_dir { listing.push('/'); }
                    listing.push_str("  ");
                }
                let prompt_line = alloc::format!("$ {}", self.input);
                self.push_styled(&prompt_line, Style { fg: -1, bg: -1, bold: false, inverse: false });
                self.push_styled(&listing, Style { fg: 6, bg: -1, bold: false, inverse: false });
            }
        }
        self.scroll = 0;
    }

    /// Replace the token starting at byte `tok_start` and ending at the caret with
    /// `repl`, preserving any text after the caret; the caret moves to the end of
    /// the replacement.
    fn replace_token(&mut self, tok_start: usize, repl: &str) {
        let tail = String::from(&self.input[self.cursor.min(self.input.len())..]);
        let mut out = String::from(&self.input[..tok_start]);
        out.push_str(repl);
        let new_cursor = out.len();
        out.push_str(&tail);
        self.input = out;
        self.cursor = new_cursor;
    }

    // ── menu bar ──────────────────────────────────────────────────────────────

    /// Edit → Copy (Ctrl+Shift+C): the selection, else the input line.
    pub fn copy(&mut self) {
        self.menu_dispatch(MenuAct::Copy);
    }
    /// Edit → Paste (Ctrl+Shift+V).
    pub fn paste(&mut self) {
        self.menu_dispatch(MenuAct::Paste);
    }

    /// The running job's program name (empty when idle) — the tab label.
    pub fn job_name(&self) -> Option<&str> {
        if self.running.is_some() && !self.job.is_empty() { Some(&self.job) } else if self.ping_active { Some("ping") } else { None }
    }

    /// A tab/window lifecycle action queued by the menu, consumed by the host.
    pub fn take_host_action(&mut self) -> Option<HostAction> {
        self.host_action.take()
    }

    /// Run a menu action: host-owned ones are queued; the rest act on the view.
    fn menu_dispatch(&mut self, act: MenuAct) {
        match act {
            MenuAct::NewTab => self.host_action = Some(HostAction::NewTab),
            MenuAct::CloseTab => self.host_action = Some(HostAction::CloseTab),
            MenuAct::NextTab => self.host_action = Some(HostAction::NextTab),
            MenuAct::PrevTab => self.host_action = Some(HostAction::PrevTab),
            MenuAct::Quit => self.host_action = Some(HostAction::Quit),
            MenuAct::NewWindow => self.host_action = Some(HostAction::NewWindow),
            MenuAct::MoveTabToWindow => self.host_action = Some(HostAction::MoveTabToWindow),
            MenuAct::OpenSettings => self.open_settings(),
            MenuAct::ClearScreen => self.clear_scrollback(),
            MenuAct::ClearLine => {
                self.input.clear();
                self.cursor = 0;
            }
            MenuAct::Copy => {
                // The selection if there is one, else the input line.
                if !self.copy_selection() && !self.input.is_empty() {
                    crate::widget::clip_write_text(&self.input);
                }
            }
            MenuAct::Paste => self.paste_clipboard(),
            MenuAct::BiggerText => {
                self.size_idx = (self.size_idx + 1).min(SIZES.len() - 1);
                self.apply_size();
            }
            MenuAct::SmallerText => {
                self.size_idx = self.size_idx.saturating_sub(1);
                self.apply_size();
            }
            MenuAct::NextTheme => {
                self.theme_idx = if self.theme_auto { 0 } else { (self.theme_idx + 1) % THEMES.len() };
                self.theme_auto = false;
            }
            MenuAct::HelpCommands => {
                let st = Style { fg: 4, bg: -1, bold: true, inverse: false };
                self.push_styled(tr("term.help.commands_title"), st);
                self.push_line(tr("term.help.commands1"));
                self.push_line(tr("term.help.commands2"));
            }
            MenuAct::HelpShortcuts => {
                let st = Style { fg: 4, bg: -1, bold: true, inverse: false };
                self.push_styled(tr("term.help.shortcuts_title"), st);
                for key in ["term.help.shortcuts1", "term.help.shortcuts2", "term.help.shortcuts3", "term.help.shortcuts4", "term.help.shortcuts5"] {
                    self.push_line(tr(key));
                }
            }
            MenuAct::About => {
                let st = Style { fg: -1, bg: -1, bold: true, inverse: false };
                self.push_styled(tr("term.about.name"), st);
                self.push_line(tr("term.about.line1"));
                self.push_line(tr("term.about.line2"));
            }
        }
        self.scroll = 0;
    }

    /// Rect of top-level menu title `i` in the menu bar: laid out from the
    /// left edge, or from the right edge in an RTL locale.
    fn menu_title_rect(&self, i: usize) -> Rect {
        let before: i32 = self.menu_title_w[..i].iter().sum();
        let w = self.menu_title_w[i];
        let x = if is_rtl() {
            self.bounds.x + self.bounds.w as i32 - 8 - before - w
        } else {
            self.bounds.x + 8 + before
        };
        Rect::new(x, self.bounds.y + 2, w as u32, (MENU_H - 4) as u32)
    }

    /// Measure the localized menu titles and dropdown widths (UI face).
    fn measure_menus(&mut self, ctx: &mut DrawCtx) {
        for (i, key) in MENU_TITLES.iter().enumerate() {
            self.menu_title_w[i] = ctx.canvas.measure_text_px(tr(*key), 14) + 20;
        }
        let max_w = (self.bounds.w as i32 - 12).max(MENU_CARD_W);
        for m in 0..MENU_TITLES.len() {
            let rows = menu_style_rows(m);
            self.menu_card_w[m] = menu_style::width(ctx.canvas, &rows, MENU_CARD_W).min(max_w);
        }
    }

    /// The dropdown card rect for the currently open menu.
    fn menu_card_rect(&self, menu: usize) -> Rect {
        let t = self.menu_title_rect(menu);
        let h = menu_style::height_of(menu_rows(menu).iter().map(|r| r.is_none()));
        // Anchored under the title's leading edge, kept inside the window.
        let cw = self.menu_card_w[menu];
        let (left, right) = (self.bounds.x + 6, self.bounds.x + self.bounds.w as i32 - 6);
        let x = if is_rtl() { t.x + t.w as i32 - cw } else { t.x };
        let x = x.min(right - cw).max(left);
        Rect::new(x, self.bounds.y + MENU_H + 2, cw as u32, h as u32)
    }

    /// Row index under (x, y) in the open dropdown, or -1.
    fn menu_row_at(&self, menu: usize, x: i32, y: i32) -> i32 {
        let card = self.menu_card_rect(menu);
        menu_style::row_at_of(card, menu_rows(menu).iter().map(|r| r.is_none()), x, y).map_or(-1, |i| i as i32)
    }

    /// Hover tracking while a dropdown is open: the row under the pointer
    /// lights up, and sliding onto another title switches menus (as in the
    /// system menus). Returns true when something changed.
    fn menu_hover_at(&mut self, x: i32, y: i32) -> bool {
        let Ok(menu) = usize::try_from(self.menu_open) else { return false };
        let mut changed = false;
        if let Some(i) = (0..MENU_TITLES.len()).find(|&i| self.menu_title_rect(i).contains(x, y)) {
            if i != menu {
                self.menu_open = i as i32;
                self.menu_hover = -1;
                return true;
            }
        }
        let row = self.menu_row_at(menu, x, y);
        if row != self.menu_hover {
            self.menu_hover = row;
            changed = true;
        }
        changed
    }

    /// Keyboard navigation of an open dropdown (↑/↓ rows, ←/→ menus — mirrored
    /// in RTL —, Enter/Space activates, Esc closes). Every key is consumed
    /// while a menu is open. A lone Esc resolves in `tick`.
    fn menu_key(&mut self, b: u8) -> bool {
        match self.menu_esc {
            1 => {
                if b == b'[' || b == b'O' {
                    self.menu_esc = 2;
                    return false;
                }
                self.menu_esc = 0;
                self.close_menu();
                return true;
            }
            2 => {
                if b.is_ascii_digit() || b == b';' {
                    return false;
                }
                self.menu_esc = 0;
                let n = MENU_TITLES.len() as i32;
                let rtl = is_rtl();
                let flags: Vec<bool> = menu_rows(self.menu_open as usize).iter().map(|r| r.is_some()).collect();
                match b {
                    b'A' => self.menu_hover = menu_style::step(&flags, self.menu_hover, -1),
                    b'B' => self.menu_hover = menu_style::step(&flags, self.menu_hover, 1),
                    b'C' | b'D' => {
                        let fwd = (b == b'C') != rtl;
                        self.menu_open = (self.menu_open + if fwd { 1 } else { n - 1 }) % n;
                        self.menu_hover = -1;
                    }
                    _ => return false,
                }
                return true;
            }
            _ => {}
        }
        match b {
            0x1b => {
                self.menu_esc = 1;
                false
            }
            b'\r' | b'\n' | b' ' => {
                let menu = self.menu_open as usize;
                if let Some(Some((act, _, _))) = usize::try_from(self.menu_hover).ok().and_then(|h| menu_rows(menu).get(h)) {
                    let act = *act;
                    self.close_menu();
                    self.menu_dispatch(act);
                }
                true
            }
            _ => false,
        }
    }

    fn close_menu(&mut self) {
        self.menu_open = -1;
        self.menu_hover = -1;
        self.menu_esc = 0;
    }

    // ── settings panel ────────────────────────────────────────────────────────

    /// Gear button rect (trailing end of the menu bar: right, or left in RTL).
    fn gear_rect(&self) -> Rect {
        let s = 22;
        let x = if is_rtl() { self.bounds.x + 8 } else { self.bounds.x + self.bounds.w as i32 - s - 8 };
        Rect::new(x, self.bounds.y + 3, s as u32, s as u32)
    }

    /// Layout of the Preferences sheet (centred over the terminal): the
    /// panel and every control. Theme index 0 is "Auto", 1.. are THEMES.
    fn settings_layout(&self) -> SettingsLayout {
        let b = self.bounds;
        // Offsets from the panel top: title, the theme cards (name below each),
        // then label | control rows, a switch row and the footer note.
        const THEMES_Y: i32 = 70;
        const CARD_H: i32 = 38;
        const ROWS_Y: i32 = THEMES_Y + CARD_H + 34;
        const ROW_H: i32 = 28;
        const ROW_STEP: i32 = 38;
        const BLINK_Y: i32 = ROWS_Y + 4 * ROW_STEP;
        const PANEL_H: i32 = BLINK_Y + 24 + 38;
        let pw = 520i32.min(b.w as i32 - 16);
        let ph = PANEL_H.min(b.h as i32 - 8);
        let px = b.x + (b.w as i32 - pw) / 2;
        let py = b.y + ((b.h as i32 - ph) / 2).max(4);
        let panel = Rect::new(px, py, pw as u32, ph as u32);
        let pad = 18;
        let close = Rect::new(px + pw - pad - 22, py + 12, 24, 24);
        // `n` equal cells across [x0, x0 + w).
        let cells = |n: usize, x0: i32, w: i32, y: i32, h: i32| -> Vec<Rect> {
            let gap = 6;
            let cw = (w - gap * (n as i32 - 1)) / n as i32;
            (0..n).map(|i| Rect::new(x0 + i as i32 * (cw + gap), y, cw as u32, h as u32)).collect()
        };
        let themes = cells(THEMES.len() + 1, px + pad, pw - 2 * pad, py + THEMES_Y, CARD_H);
        // Controls sit right of a label column.
        let label_w = (pw / 4).clamp(90, 130);
        let (cx0, cw) = (px + pad + label_w, pw - 2 * pad - label_w);
        let row_y = |k: i32| py + ROWS_Y + k * ROW_STEP;
        let fonts = cells(FONT_NAMES.len(), cx0, cw, row_y(0), ROW_H);
        let sizes = cells(SIZES.len(), cx0, cw, row_y(1), ROW_H);
        let cursors = cells(3, cx0, cw, row_y(2), ROW_H);
        let opacity = cells(crate::settings::OPACITY_ALPHA.len(), cx0, cw, row_y(3), ROW_H);
        let blink = Rect::new(px + pw - pad - 44, py + BLINK_Y + 2, 44, 24);
        let mut l = SettingsLayout { panel, close, themes, fonts, sizes, cursors, opacity, blink };
        if is_rtl() {
            // Mirror the sheet: labels go right, controls left, and every
            // segmented row / the theme cards read right to left.
            let m = |r: Rect| crate::i18n::mirror_rect(r, panel);
            l.close = m(l.close);
            l.blink = m(l.blink);
            for v in [&mut l.themes, &mut l.fonts, &mut l.sizes, &mut l.cursors, &mut l.opacity] {
                for r in v.iter_mut() {
                    *r = m(*r);
                }
            }
        }
        l
    }

    /// Open the Preferences sheet (the title-bar gear / View → Settings…).
    pub fn open_settings(&mut self) {
        self.settings_open = true;
        self.menu_open = -1;
    }

    /// Save the current appearance to /etc/terminal.conf: every terminal
    /// window (they poll it) and the next one to start pick it up.
    fn persist(&self) {
        let cfg = crate::settings::TermConfig {
            theme: if self.theme_auto { crate::settings::THEME_AUTO } else { self.theme_idx as u8 },
            font: self.font_idx as u8,
            size: self.size_idx as u8,
            cursor: self.cursor_style,
            blink: self.cursor_blink,
            opacity: self.opacity_idx as u8,
        };
        cfg.save();
    }

    /// A click on the Preferences sheet. Returns true if it was handled.
    fn settings_click(&mut self, x: i32, y: i32) -> bool {
        let l = self.settings_layout();
        if !l.panel.contains(x, y) || l.close.contains(x, y) {
            self.settings_open = false;
            return true;
        }
        let mut changed = false;
        if let Some(i) = l.themes.iter().position(|r| r.contains(x, y)) {
            self.theme_auto = i == 0;
            if i > 0 {
                self.theme_idx = i - 1;
            }
            changed = true;
        } else if let Some(i) = l.fonts.iter().position(|r| r.contains(x, y)) {
            if self.font_idx != i {
                self.font_idx = i;
                self.font_request = Some(i);
                set_font_folding(i);
            }
            changed = true;
        } else if let Some(i) = l.sizes.iter().position(|r| r.contains(x, y)) {
            self.size_idx = i;
            self.apply_size();
            changed = true;
        } else if let Some(i) = l.cursors.iter().position(|r| r.contains(x, y)) {
            self.cursor_style = i as u8;
            changed = true;
        } else if let Some(i) = l.opacity.iter().position(|r| r.contains(x, y)) {
            self.opacity_idx = i;
            changed = true;
        } else if l.blink.contains(x, y) {
            self.cursor_blink = !self.cursor_blink;
            changed = true;
        }
        if changed {
            self.persist();
        }
        true
    }

    /// Handle a mouse press at (x, y) (window coords). Returns true if redraw.
    pub fn on_mouse(&mut self, x: i32, y: i32, pressed: bool) -> bool {
        if !pressed {
            return false;
        }

        // 1) An open dropdown owns the click: a row activates it, anything else closes.
        if self.menu_open >= 0 {
            let menu = self.menu_open as usize;
            let row = self.menu_row_at(menu, x, y);
            if row >= 0 {
                if let Some((act, _, _)) = menu_rows(menu)[row as usize] {
                    self.menu_open = -1;
                    self.menu_hover = -1;
                    self.menu_dispatch(act);
                    return true;
                }
            }
            // Click on another title switches menus; anywhere else closes.
            for i in 0..MENU_TITLES.len() {
                if self.menu_title_rect(i).contains(x, y) {
                    // The open title toggles its menu closed; another switches.
                    if self.menu_open == i as i32 {
                        self.close_menu();
                    } else {
                        self.menu_open = i as i32;
                        self.menu_hover = -1;
                    }
                    return true;
                }
            }
            self.close_menu();
            return true;
        }

        // 2) A menu-bar title opens its dropdown.
        for i in 0..MENU_TITLES.len() {
            if self.menu_title_rect(i).contains(x, y) {
                self.menu_open = i as i32;
                self.menu_hover = -1;
                self.menu_esc = 0;
                self.settings_open = false;
                return true;
            }
        }

        // 3) Scrollbar: grab the thumb to drag, or click the track to page.
        if let Some(track) = self.scrollbar_track() {
            if track.contains(x, y) {
                let thumb = self.scrollbar_thumb(track);
                if thumb.contains(x, y) {
                    self.sb_drag = Some(y - thumb.y); // remember grab offset in the thumb
                } else {
                    // Click above/below the thumb pages toward the click.
                    let page = self.visible_rows() as i32;
                    if y < thumb.y {
                        self.scroll = (self.scroll + page as usize).min(self.max_scroll());
                    } else {
                        self.scroll = self.scroll.saturating_sub(page as usize);
                    }
                }
                return true;
            }
        }

        if self.gear_rect().contains(x, y) {
            self.settings_open = !self.settings_open;
            return true;
        }
        if self.settings_open {
            return self.settings_click(x, y);
        }
        // 4) The text area: start a selection (a plain click clears one).
        if y >= self.content_top() && self.bounds.contains(x, y) {
            return self.sel_press(x, y);
        }
        false
    }

    fn apply_size(&mut self) {
        self.text_px = SIZES[self.size_idx].0;
        self.line_h = SIZES[self.size_idx].1;
    }
}

struct SettingsLayout {
    panel: Rect,
    close: Rect,
    /// Auto + one per THEMES entry.
    themes: Vec<Rect>,
    fonts: Vec<Rect>,
    sizes: Vec<Rect>,
    cursors: Vec<Rect>,
    opacity: Vec<Rect>,
    blink: Rect,
}


impl Widget for Terminal {
    fn bounds(&self) -> Rect {
        self.bounds
    }

    /// I-beam over the text grid (scrollback or full-screen TUI), the arrow
    /// over the menu bar, an open dropdown, the scrollbar and the
    /// Preferences sheet.
    fn cursor_hint(&self, mx: i32, my: i32) -> crate::widget::CursorKind {
        use crate::widget::CursorKind;
        if self.menu_open >= 0 || self.settings_open || my < self.content_top() || !self.bounds.contains(mx, my) {
            return CursorKind::Default;
        }
        if self.scrollbar_track().is_some_and(|t| t.contains(mx, my)) {
            return CursorKind::Default;
        }
        CursorKind::Text
    }
    fn set_bounds(&mut self, r: Rect) {
        self.bounds = r;
    }

    fn draw(&mut self, ctx: &mut DrawCtx) {
        let th = self.theme();
        let b = self.bounds;
        ctx.canvas.fill_rect(b.x, b.y, b.w, b.h, th.bg);

        // The transcript / screen grid draws (and measures, for selection hits)
        // in the terminal's text face; the chrome below uses the UI face.
        let text_face = ctx.canvas.swap_alt_ttf();
        if self.screen.is_some() {
            // Full-screen TUIs (edit) need a monospace grid for cursor addressing,
            // so the cell width is the font's real mono advance at this glyph size.
            let mono_w = ctx.canvas.mono_cell_w(self.text_px).max(4);
            self.scr_geom = self.screen_geom(mono_w);
        }
        // Turn pending mouse hits into selection positions (needs the canvas).
        self.resolve_hits(ctx);

        if self.screen.is_some() {
            self.draw_screen(ctx);
        } else {
            self.draw_scrollback(ctx);
            self.draw_scrollbar(ctx);
        }
        if text_face {
            ctx.canvas.swap_alt_ttf();
        }

        self.measure_menus(ctx);
        self.draw_menubar(ctx);
        self.draw_gear(ctx);
        if self.settings_open {
            self.draw_settings(ctx);
        }
        if self.menu_open >= 0 {
            self.draw_dropdown(ctx, self.menu_open as usize);
        }
    }

    fn on_key(&mut self, b: u8) -> bool {
        // Typing shows the caret solid (restart the blink cycle).
        self.blink_epoch = crate::sys::vdso_uptime_ms();
        // An open dropdown takes the keyboard.
        if self.menu_open >= 0 {
            return self.menu_key(b);
        }
        // The Preferences sheet is modal: Esc closes it, other keys are ignored.
        if self.settings_open {
            if b == 0x1B {
                self.settings_open = false;
            }
            return true;
        }
        // Copy/paste chords. The window server delivers only the bytes a key
        // types, so Ctrl+Shift+C/V arrive as plain Ctrl+C (0x03) / Ctrl+V (0x16):
        // Ctrl+C copies (and clears) a selection when there is one, otherwise it
        // interrupts as usual; Ctrl+V always pastes. Ctrl+Insert / Shift+Insert
        // (distinct xterm sequences) copy / paste too.
        if b == 0x03 && self.active_sel().is_some() && self.kseq.is_empty() {
            self.copy_selection();
            self.clear_selection();
            return true;
        }
        if b == 0x16 && self.kseq.is_empty() {
            self.paste_clipboard();
            return true;
        }
        let b = if self.running.as_ref().map_or(false, |c| c.input != 0) {
            match self.child_chord(b) {
                Some(b) => b,
                None => return true,
            }
        } else {
            b
        };
        if let Some(child) = self.running.as_ref() {
            if b == 3 && (!child.others.is_empty() || child.input == 0) {
                // Ctrl-C on a pipeline / a stage without terminal stdin: stop it.
                self.kill_running();
            } else if child.input != 0 {
                sys::term_input(child.input, &[b]);
            }
            return true;
        }

        // Interactive kernel-shell sub-flow (a password prompt): forward the raw
        // byte to the shell, render its captured output (masked `*`, erase, result,
        // reprinted prompt), and leave forward mode once the shell is done asking.
        if self.shell_await {
            self.sel_live_changed();
            self.shell_feed(b);
            return true;
        }

        if self.ping_active {
            if b == 3 {
                self.ping_active = false;
                self.push_line("^C");
                return true;
            }
            return false;
        }

        match self.esc {
            Esc::Ground => {
                if b == 0x1b {
                    self.esc = Esc::Esc;
                    return false;
                }
            }
            Esc::Esc => {
                self.esc = if b == b'[' { Esc::Csi } else { Esc::Ground };
                self.esc_param.clear();
                return false;
            }
            Esc::Csi => {
                // Accumulate the parameter string, including the `;` that separates
                // the key code from the xterm modifier (e.g. `1;3` in ESC[1;3D =
                // Alt+Left). Without keeping `;` the modifier was lost and the final
                // letter leaked into the input as literal text.
                if b.is_ascii_digit() || b == b';' {
                    self.esc_param.push(b as char);
                    return false;
                }
                self.esc = Esc::Ground;
                return self.csi_final(b);
            }
        }

        // The line editor is about to change the live row's text.
        if matches!(b, 0x08 | 0x15 | 0x20..=0x7f) {
            self.sel_live_changed();
        }
        match b {
            b'\n' | b'\r' => {
                self.submit();
            }
            0x09 => {
                // Tab — complete the path/command token at the caret.
                self.complete();
            }
            0x0c => {
                // Ctrl+L — clear the scrollback.
                self.clear_scrollback();
            }
            0x15 => {
                // Ctrl+U — clear the current input line.
                self.input.clear();
                self.cursor = 0;
                self.reset_history_browse();
            }
            8 | 127 => {
                if self.cursor > 0 {
                    self.input.remove(self.cursor - 1);
                    self.cursor -= 1;
                    self.reset_history_browse();
                }
            }
            0x20..=0x7e => {
                self.input.insert(self.cursor, b as char);
                self.cursor += 1;
                self.scroll = 0;
                self.reset_history_browse();
            }
            _ => return false,
        }
        true
    }

    fn tick(&mut self) -> bool {
        self.tick_count = self.tick_count.wrapping_add(1);
        // Repaint when the caret blink phase flips.
        let ph = self.caret_hidden();
        let blink = ph != self.blink_phase;
        self.blink_phase = ph;
        // A lone Esc held back by the chord matcher: its KEY batch is over.
        self.flush_kseq();
        // A lone Esc (its KEY batch ended without a CSI) closes an open menu.
        let menu_closed = self.menu_esc == 1 && self.menu_open >= 0;
        if menu_closed {
            self.close_menu();
        }
        let a = self.poll_child();
        let b = self.step_ping();
        a || b || blink || menu_closed
    }
}


/// First `cols` characters of `s` (ASCII / single-cell glyphs).
fn truncate(s: &str, cols: usize) -> &str {
    match s.char_indices().nth(cols) {
        Some((byte_idx, _)) => &s[..byte_idx],
        None => s,
    }
}

/// Parse a dotted-quad IPv4 literal into a big-endian u32 (a.b.c.d → 0xAABBCCDD),
/// or None if it isn't a literal (a hostname).
fn parse_ipv4(s: &str) -> Option<u32> {
    let mut parts = s.split('.');
    let a = parts.next()?.parse::<u8>().ok()?;
    let b = parts.next()?.parse::<u8>().ok()?;
    let c = parts.next()?.parse::<u8>().ok()?;
    let d = parts.next()?.parse::<u8>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(((a as u32) << 24) | ((b as u32) << 16) | ((c as u32) << 8) | d as u32)
}
