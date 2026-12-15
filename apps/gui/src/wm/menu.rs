//! Right-click system context menu: actions, items, and the floating menu.

use alloc::string::String;
use alloc::vec::Vec;

use crate::widget::Rect;

/// What activating a menu item does. `Win*` actions apply to the menu's
/// `target_win` (a stable window id).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum MenuAction {
    NewTerminal,
    OpenFiles,
    OpenSettings,
    ChangeWallpaper,  // Settings → Wallpaper
    DisplaySettings,  // Settings → Display
    OpenMonitor,      // System Monitor app
    ToggleDark,       // flip light/dark shell theme
    Screenshot,       // capture the screen to ~/Pictures
    ScreenshotTool,   // the capture toolbar (screen / area / window)
    LauncherPin,      // pin/unpin the launcher tile the menu was opened on
    WinMinimize,
    WinMaximize,
    WinClose,
    WinTopmost,          // toggle always-on-top
    WinFullscreen,       // toggle fullscreen (same as F11)
    WinToWorkspace(u8),  // move the window to virtual desktop N
    // System ("home") menu actions.
    About,      // "About This Device" info window
    Clipboard,  // clipboard manager (history) window
    LockScreen, // re-show the login greeter over the desktop
    LogOut,     // end the session → greeter
    Sleep,      // blank the screen until input
    Restart,    // power(1)
    ShutDown,   // power(0)
    // Desktop (icons / widgets) actions — see desktop.rs, widgets.rs.
    DeskNewFolder,
    DeskNewFile,
    DeskSort,
    DeskOpenFolder,
    DeskOpen,
    DeskRename,
    DeskTrash,
    DeskReveal,
    DeskEmptyTrash,
    DeskWidgetsMenu, // the widget show/hide list
    DeskWidget(u8), // show / hide widget kind N
    DeskRemoveWidget,
    /// A desktop / widget command code (`desktop.rs` CMD_SORT_*…, `widgets.rs` CMD_*).
    DeskCmd(u8),
}

/// One row of a context menu: a labelled action, a disabled label, or a divider.
/// A row may carry a keyboard-shortcut hint (drawn in a trailing column: right
/// in LTR, left in RTL) and a submenu chevron.
pub struct MenuItem {
    pub(super) label: String,
    pub(super) hint: String,
    pub(super) submenu: bool,
    pub(super) action: Option<MenuAction>, // None = greyed-out (no-op)
    pub(super) separator: bool,
}

impl MenuItem {
    pub fn new(label: &str, action: MenuAction) -> Self {
        MenuItem { label: String::from(label), hint: String::new(), submenu: false, action: Some(action), separator: false }
    }
    /// A greyed-out, non-actionable row.
    pub fn disabled(label: &str) -> Self {
        MenuItem { label: String::from(label), hint: String::new(), submenu: false, action: None, separator: false }
    }
    pub fn sep() -> Self {
        MenuItem { label: String::new(), hint: String::new(), submenu: false, action: None, separator: true }
    }
    /// Show a shortcut (e.g. "F2") in the trailing column.
    pub fn hint(mut self, hint: &str) -> Self {
        self.hint = String::from(hint);
        self
    }
    /// Mark the row as opening a submenu (a chevron on the trailing side).
    pub fn submenu(mut self) -> Self {
        self.submenu = true;
        self
    }
}

pub(super) const MENU_ITEM_H: i32 = 30;
pub(super) const MENU_SEP_H: i32 = 9;
pub(super) const MENU_PAD_Y: i32 = 6;

/// A floating, transient context menu anchored at a screen point. Built by the
/// window manager but usable as a general system API via `open_menu`.
pub struct ContextMenu {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) w: i32,
    pub(super) items: Vec<MenuItem>,
    pub(super) target_win: Option<u32>,
    pub(super) hot: i32, // hovered item index, or -1
}

impl ContextMenu {
    pub(super) fn height(&self) -> i32 {
        let mut h = 2 * MENU_PAD_Y;
        for it in &self.items {
            h += if it.separator { MENU_SEP_H } else { MENU_ITEM_H };
        }
        h
    }
    /// Top y of row `i`.
    pub(super) fn row_y(&self, i: usize) -> i32 {
        let mut y = self.y + MENU_PAD_Y;
        for it in &self.items[..i] {
            y += if it.separator { MENU_SEP_H } else { MENU_ITEM_H };
        }
        y
    }
    pub(super) fn rect(&self) -> Rect {
        Rect::new(self.x, self.y, self.w as u32, self.height() as u32)
    }
    /// Index of the actionable item under (mx, my), if any.
    pub(super) fn item_at(&self, mx: i32, my: i32) -> Option<usize> {
        if !self.rect().contains(mx, my) {
            return None;
        }
        for (i, it) in self.items.iter().enumerate() {
            if it.separator {
                continue;
            }
            let y = self.row_y(i);
            if my >= y && my < y + MENU_ITEM_H {
                return Some(i);
            }
        }
        None
    }
}
