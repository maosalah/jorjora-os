//! WindowManager geometry: work area + the screen-region/hit-rect queries
//! for the shelf, dock, launcher, tray, popups, and calendar.

use crate::widget::Rect;

use super::*;

impl WindowManager {

    /// Expand a shelf island by the soft-shadow margin and clamp to the screen,
    /// giving the tile rect to supersample.
    pub(super) fn shelf_region(island: Rect, w: u32, h: u32) -> Rect {
        const M: i32 = 28; // ≥ shadow spread (20) + offset (3) + slack
        let x0 = (island.x - M).max(0);
        let y0 = (island.y - M).max(0);
        let x1 = (island.x + island.w as i32 + M).min(w as i32);
        let y1 = (island.y + island.h as i32 + M).min(h as i32);
        Rect::new(x0, y0, (x1 - x0).max(0) as u32, (y1 - y0).max(0) as u32)
    }

    /// Index of the topmost visible (non-minimized) window, if any.
    pub(super) fn focused_idx(&self) -> Option<usize> {
        (0..self.windows.len()).rev().find(|&i| self.is_shown(i))
    }

    pub(super) fn work_area(w: u32, h: u32) -> Rect {
        Rect::new(0, MENU_H as i32, w, h.saturating_sub(MENU_H + dock_band()).max(1))
    }

    /// The shell's LOGICAL screen size: the physical screen divided by the UI
    /// scale. All shell chrome (shelf, tray, popups, launcher, menus, toasts)
    /// is laid out and hit-tested in this space and drawn with the canvas
    /// scale set to `ui()`.
    pub(super) fn shell_w(&self) -> u32 {
        self.screen_w / ui()
    }
    pub(super) fn shell_h(&self) -> u32 {
        self.screen_h / ui()
    }

    /// True if window id `id` has a shown modal transient (which then owns
    /// all of the parent's input).
    pub(super) fn has_modal_child(&self, id: u32) -> bool {
        (0..self.windows.len()).any(|i| self.windows[i].modal && self.windows[i].parent == id && self.is_shown(i))
    }

    /// The topmost shown modal child of window `id`, if any.
    pub(super) fn modal_child_idx(&self, id: u32) -> Option<usize> {
        (0..self.windows.len()).rev().find(|&i| self.windows[i].modal && self.windows[i].parent == id && self.is_shown(i))
    }

    /// Vertical position of the floating shelf (all three pills share it).
    pub(super) fn shelf_y(h: u32) -> i32 {
        h as i32 - SHELF_MB - PILL_H
    }

    /// Open windows in stable creation order.
    pub(super) fn taskbar_windows(&self) -> Vec<usize> {
        let mut idx: Vec<usize> = (0..self.windows.len()).collect();
        idx.sort_by_key(|&i| self.windows[i].id);
        idx
    }

    /// Windows grouped by app IDENTITY, in stable first-seen order:
    /// `(accent, icon, [window indices])`. Multiple windows of one app share a
    /// single taskbar tile. The identity is the app's title (what REGISTER /
    /// the launcher names it) — NOT its accent colour, which several apps share
    /// (Paint and Task Manager are both 0xE0584F, About and Clipboard both use
    /// the theme accent), so grouping by colour merged unrelated apps.
    pub(super) fn taskbar_groups(&self) -> Vec<(u32, Icon, Vec<usize>)> {
        let mut groups: Vec<(u32, Icon, Vec<usize>)> = Vec::new();
        let mut keys: Vec<&str> = Vec::new();
        for wi in self.taskbar_windows() {
            if !self.on_current_workspace(wi) {
                continue;
            }
            let key = self.windows[wi].title.as_str();
            if let Some(g) = keys.iter().position(|k| *k == key) {
                groups[g].2.push(wi);
            } else {
                keys.push(key);
                groups.push((self.windows[wi].accent, self.windows[wi].icon, alloc::vec![wi]));
            }
        }
        groups
    }

    /// Taskbar slots = launcher (0) + system menu (1) + one per app group (2..).
    pub(super) fn dock_slots(&self) -> usize {
        2 + self.taskbar_groups().len()
    }

    /// Bounds of the taskbar island holding `slots` tiles: on the leading
    /// side of the shelf (left, or right in RTL).
    pub(super) fn dock_island(slots: usize, w: u32, h: u32) -> Rect {
        let n = slots.max(1) as i32;
        let iw = n * DOCK_TILE + (n - 1) * DOCK_GAP + 2 * DOCK_PAD;
        Rect::new(mirror_x(SHELF_MS, iw, 0, w as i32), Self::shelf_y(h), iw as u32, PILL_H as u32)
    }

    /// The desktop switcher: a small pill centred on the shelf between the
    /// dock and the tray (nudged sideways when the dock grows, hidden when
    /// there is no room), one mini "screen" per virtual desktop.
    pub(super) fn desk_switch_rect(&self, w: u32, h: u32) -> Option<Rect> {
        let n = N_WORKSPACES as i32;
        let pw = n * DS_SLOT_W + (n - 1) * DS_GAP + 2 * DS_PAD;
        let y = Self::shelf_y(h) + (PILL_H - DS_H) / 2;
        let dock = Self::dock_island(self.dock_slots(), w, h);
        let tray = self.tray_rect(w, h);
        // The free span between the islands (dock and tray swap sides in RTL).
        let (lo, hi) = if dock.x < tray.x {
            (dock.x + dock.w as i32, tray.x)
        } else {
            (tray.x + tray.w as i32, dock.x)
        };
        let (lo, hi) = (lo + DS_MARGIN, hi - DS_MARGIN);
        if hi - lo < pw {
            return None;
        }
        let x = ((w as i32 - pw) / 2).clamp(lo, hi - pw);
        Some(Rect::new(x, y, pw as u32, DS_H as u32))
    }

    /// Mini-screen `k` of the desktop switcher `r` (desktop 1 on the leading side).
    pub(super) fn desk_switch_slot(r: Rect, k: u8) -> Rect {
        let x = r.x + DS_PAD + k as i32 * (DS_SLOT_W + DS_GAP);
        mirror_rect(Rect::new(x, r.y + (DS_H - DS_SLOT_H) / 2, DS_SLOT_W as u32, DS_SLOT_H as u32), r)
    }

    /// The desktop whose mini-screen is under logical (x, y), if any.
    pub(super) fn desk_switch_at(&self, x: i32, y: i32, w: u32, h: u32) -> Option<u8> {
        let r = self.desk_switch_rect(w, h)?;
        (0..N_WORKSPACES).find(|&k| Self::desk_switch_slot(r, k).expand(DS_GAP / 2).contains(x, y))
    }

    /// Bounds of taskbar slot `i` (0 = start button, 1.. = windows), counted
    /// from the island's leading edge.
    pub(super) fn dock_slot_rect(i: usize, slots: usize, w: u32, h: u32) -> Rect {
        let isle = Self::dock_island(slots, w, h);
        let tx = isle.x + DOCK_PAD + i as i32 * (DOCK_TILE + DOCK_GAP);
        let ty = isle.y + (PILL_H - DOCK_TILE) / 2;
        mirror_rect(Rect::new(tx, ty, DOCK_TILE as u32, DOCK_TILE as u32), isle)
    }

    /// The launcher search box (centred near the top).
    pub(super) fn search_box_rect(w: u32) -> Rect {
        let sw = 460;
        Rect::new((w as i32 - sw) / 2, 96, sw as u32, 46)
    }

    /// Indices into `DOCK` whose title matches the current search filter.
    /// (The launcher's on-screen tiles come from `launcher_layout`.)
    /// Matches the translated name as well as the English identity, so a
    /// query in either language finds the app.
    pub(super) fn launcher_apps(&self) -> Vec<usize> {
        let q = self.launcher_query.trim().to_lowercase();
        (0..DOCK.len())
            .filter(|&i| {
                q.is_empty()
                    || DOCK[i].name().to_lowercase().contains(&q)
                    || DOCK[i].title.to_lowercase().contains(&q)
                    || DOCK[i].label.to_lowercase().contains(&q)
            })
            .collect()
    }

    /// Settings pages matching the launcher query (by page name or keyword),
    /// best first; empty while the query is empty.
    pub(super) fn launcher_settings(&self) -> Vec<usize> {
        let q = self.launcher_query.trim().to_lowercase();
        if q.is_empty() {
            return Vec::new();
        }
        let mut hits: Vec<(u8, usize)> = Vec::new();
        let en = crate::i18n::Locale::En;
        for (k, (title, keys, _)) in SETTINGS_PAGES.iter().enumerate() {
            // The page name and keywords in the UI language AND in English.
            let (t, te) = (tr(title).to_lowercase(), crate::i18n::tr_in(title, en).to_lowercase());
            let kws = alloc::format!("{} {}", tr(keys), crate::i18n::tr_in(keys, en)).to_lowercase();
            let rank = if t.starts_with(&q) || te.starts_with(&q) {
                0
            } else if t.contains(&q) || te.contains(&q) {
                1
            } else if kws.split(' ').any(|kw| kw.starts_with(q.as_str())) {
                2
            } else {
                continue;
            };
            hits.push((rank, k));
        }
        hits.sort_by_key(|h| h.0);
        hits.into_iter().map(|h| h.1).take(SETTINGS_RESULTS_MAX).collect()
    }

    /// Launcher grid columns for a `w`-wide (logical) screen: as many cells as
    /// fit with side margins, between `LAUNCHER_COLS` and 8.
    pub(super) fn launcher_cols(w: u32) -> usize {
        (((w as i32 - 80) / LAUNCHER_CELL_W).max(0) as usize).clamp(LAUNCHER_COLS, 8)
    }

    /// The launcher's scrollable app area (logical y range): below the search
    /// box, above the hint line. Tiles outside it are clipped and not clickable.
    pub(super) fn launcher_band(h: u32) -> (i32, i32) {
        (LAUNCHER_TOP, (h as i32 - LAUNCHER_BOTTOM_PAD).max(LAUNCHER_TOP + 40))
    }

    /// Row `k` of the launcher's "Settings" results (below the app grid,
    /// scrolled with it).
    pub(super) fn launcher_setting_rect(&self, k: usize, w: u32) -> Rect {
        let n_apps = self.launcher_apps().len();
        let cols = Self::launcher_cols(w);
        let rows = if n_apps == 0 { 1 } else { (n_apps + cols - 1) / cols };
        let top = LAUNCHER_TOP + 18 + rows as i32 * LAUNCHER_CELL_H + 34 - self.launcher_scroll_eff(w);
        let rw = 460;
        Rect::new((w as i32 - rw) / 2, top + k as i32 * SETTINGS_ROW_H, rw as u32, (SETTINGS_ROW_H - 4) as u32)
    }

    /// Index (into `launcher_settings()`) of the Settings result under (x, y).
    pub(super) fn launcher_setting_at(&self, x: i32, y: i32, w: u32) -> Option<usize> {
        let (t, b) = Self::launcher_band(self.shell_h());
        if y < t || y >= b {
            return None;
        }
        (0..self.launcher_settings().len()).find(|&k| self.launcher_setting_rect(k, w).contains(x, y))
    }

    /// Grid cell `i` (of `n`) in the filtered launcher grid, `scroll` px up.
    /// Cells are uniform and the grid is centred as a whole, so a partial last
    /// row stays left-aligned under the columns above it.
    /// In RTL the grid runs right-to-left (a partial row hugs the right).
    pub(super) fn launcher_cell(i: usize, n: usize, w: u32, scroll: i32) -> Rect {
        let cols = n.clamp(1, Self::launcher_cols(w));
        let (cw, ch) = (LAUNCHER_CELL_W, LAUNCHER_CELL_H);
        let gw = cols as i32 * cw;
        let gx = (w as i32 - gw) / 2;
        let gy = LAUNCHER_TOP + 18 - scroll;
        let (col, row) = (i % cols, i / cols);
        Rect::new(mirror_x(gx + col as i32 * cw, cw, gx, gw), gy + row as i32 * ch, cw as u32, ch as u32)
    }

    /// Screen rect that a clock tick can change (the system tray holds the clock).
    /// Lets the compositor repaint just this region on a minute tick instead of
    /// recomposing the whole screen + wallpaper.
    pub fn clock_damage_rect(&self, w: u32, h: u32) -> Rect {
        let u = ui();
        let r = self.tray_rect(w / u, h / u);
        Rect::new(r.x * u as i32, r.y * u as i32, r.w * u, r.h * u)
    }

    /// The right system-tray bar (width sized tightly to its icons + clock).
    /// The battery icon (and its gap) only counts toward the width when a
    /// real battery was detected — see `battery_present`.
    pub(super) fn tray_rect(&self, w: u32, h: u32) -> Rect {
        // pad + bell(18) + gap(12) + divider(4) + icons (18 each, gaps) + text + pad
        // quick-settings + Wi-Fi + volume [+ battery]
        let (icons, gaps) = if self.battery_present { (4, 3) } else { (3, 2) };
        let tw = 2 * TRAY_PAD + 34 + icons * 18 + gaps * TRAY_ICON_GAP + TRAY_TEXT_GAP + self.clock_w;
        // The trailing side of the shelf (right, or left in RTL).
        Rect::new(mirror_x(w as i32 - SHELF_MS - tw, tw, 0, w as i32), Self::shelf_y(h), tw as u32, PILL_H as u32)
    }

    /// LTR x of each tray element inside the tray `r`: (bell, quick settings,
    /// Wi-Fi, volume, battery (if any), clock text). Callers mirror them with
    /// `mirror_x(x, width, r.x, r.w)` for RTL — `draw_tray` and `tray_items`
    /// share this so painting and hit-testing agree.
    pub(super) fn tray_xs(&self, r: Rect) -> (i32, i32, i32, i32, Option<i32>, i32) {
        let x0 = r.x + TRAY_PAD; // bell
        let xq = x0 + 34; // quick settings (after bell + gap + divider)
        let xw = xq + 18 + TRAY_ICON_GAP; // Wi-Fi
        let xv = xw + 18 + TRAY_ICON_GAP; // volume
        let (xb, xc) = if self.battery_present {
            let xb = xv + 18 + TRAY_ICON_GAP;
            (Some(xb), xb + 18 + TRAY_TEXT_GAP)
        } else {
            (None, xv + 18 + TRAY_TEXT_GAP)
        };
        (x0, xq, xw, xv, xb, xc)
    }

    /// Per-icon clickable hit rects in the tray, in draw order (bell, Wi-Fi,
    /// volume, [battery], clock) — mirrors the x-progression in `draw_tray`.
    /// Battery is omitted entirely (not just hidden) when no battery was
    /// detected, so it can never be clicked into an empty panel.
    pub(super) fn tray_items(&self, w: u32, h: u32) -> Vec<(TrayPanel, Rect)> {
        let r = self.tray_rect(w, h);
        let (y, hh) = (r.y, r.h);
        let (x0, xq, xw, xv, xb, xc) = self.tray_xs(r);
        let icon = |ix: i32| mirror_rect(Rect::new(ix - 5, y, 28, hh), r);
        let mut items = alloc::vec![
            (TrayPanel::Notifications, icon(x0)),
            (TrayPanel::Quick, icon(xq)),
            (TrayPanel::Network, icon(xw)),
            (TrayPanel::Volume, icon(xv)),
        ];
        if let Some(xb) = xb {
            items.push((TrayPanel::Battery, icon(xb)));
        }
        items.push((TrayPanel::Calendar, mirror_rect(Rect::new(xc - 6, y, (self.clock_w + 12) as u32, hh), r)));
        items
    }

    /// The flyout popup for a tray icon, floating above the shelf and right-
    /// aligned to the tray (clamped to the screen).
    pub(super) fn tray_popup_rect(&self, item: TrayPanel, w: u32, h: u32) -> Rect {
        let (pw, ph): (i32, i32) = match item {
            TrayPanel::Calendar => (320, Self::cal_row0_off() + 6 * CAL_ROW_H + 14),
            TrayPanel::Notifications => (360, (h as i32 - PILL_H - SHELF_MB - 40).min(440)),
            TrayPanel::Quick => (320, 252),
            TrayPanel::Network => (300, 176),
            TrayPanel::Volume => (300, 156),
            TrayPanel::Battery => (260, 112),
            TrayPanel::None => (0, 0),
        };
        let tr = self.tray_rect(w, h);
        // Aligned to the tray's outer edge (its right, or its left in RTL).
        let x = if is_rtl() { tr.x } else { tr.x + tr.w as i32 - pw };
        let x = x.max(SHELF_MS).min(w as i32 - pw - SHELF_MS);
        let y = Self::shelf_y(h) - ph - 10;
        Rect::new(x.max(SHELF_MS), y, pw as u32, ph as u32)
    }

    /// The calendar popup (clock icon), floating above the tray.
    pub(super) fn panel_rect(&self, w: u32, h: u32) -> Rect {
        self.tray_popup_rect(TrayPanel::Calendar, w, h)
    }


    /// Top of the calendar's month-title row (below the time/date header).
    pub(super) fn cal_top(p: Rect) -> i32 {
        p.y + CAL_HEADER_H
    }
    /// Offset from the popup top to the first day row (month row + weekday row).
    pub(super) fn cal_row0_off() -> i32 {
        CAL_HEADER_H + 32 + 26
    }
    /// "‹" previous-month button (round, 28px). Mirrored in RTL, as are the
    /// next / Today rects below.
    pub(super) fn cal_prev_rect(p: Rect) -> Rect {
        mirror_rect(Rect::new(p.x + p.w as i32 - 16 - 28 - 4 - 28, Self::cal_top(p), 28, 28), p)
    }
    /// "›" next-month button.
    pub(super) fn cal_next_rect(p: Rect) -> Rect {
        mirror_rect(Rect::new(p.x + p.w as i32 - 16 - 28, Self::cal_top(p), 28, 28), p)
    }
    /// "Today" reset pill (shown only when not viewing the current month).
    pub(super) fn cal_today_rect(p: Rect) -> Rect {
        let w = CAL_TODAY_W;
        mirror_rect(Rect::new(p.x + p.w as i32 - 16 - 28 - 4 - 28 - 8 - w, Self::cal_top(p) + 2, w as u32, 24), p)
    }

    /// The (year, month) currently shown by the calendar = current month shifted
    /// by `cal_offset`.
    pub(super) fn shown_month(&self) -> (i64, u32) {
        let (cy, cm, _) = civil_from_days(self.now_secs.div_euclid(86400));
        let mut total = cy * 12 + (cm as i64 - 1) + self.cal_offset as i64;
        let y = total.div_euclid(12);
        total = total.rem_euclid(12);
        (y, (total + 1) as u32)
    }
}

/// Launcher-searchable Settings pages: (title key, keywords key, page). The
/// keyword rows hold space-separated search terms per language; queries match
/// the UI language and English.
pub(super) const SETTINGS_PAGES: [(&str, &str, settings_panel::Tab); 15] = [
    ("settings.tab.appearance", "shell.kw_appearance", settings_panel::Tab::Appearance),
    ("settings.tab.theme", "shell.kw_theme", settings_panel::Tab::Theme),
    ("settings.tab.wallpaper", "shell.kw_wallpaper", settings_panel::Tab::Wallpaper),
    ("settings.tab.display", "shell.kw_display", settings_panel::Tab::Display),
    ("settings.tab.mouse", "shell.kw_mouse", settings_panel::Tab::Mouse),
    ("settings.tab.keyboard", "shell.kw_keyboard", settings_panel::Tab::Keyboard),
    ("settings.tab.sound", "shell.kw_sound", settings_panel::Tab::Sound),
    ("settings.tab.network", "shell.kw_network", settings_panel::Tab::Network),
    ("settings.tab.notifications", "shell.kw_notifications", settings_panel::Tab::Notifications),
    ("settings.tab.datetime", "shell.kw_datetime", settings_panel::Tab::DateTime),
    ("settings.tab.language", "shell.kw_language", settings_panel::Tab::Language),
    ("settings.tab.storage", "shell.kw_storage", settings_panel::Tab::Storage),
    ("settings.tab.users", "shell.kw_users", settings_panel::Tab::Users),
    ("settings.tab.accessibility", "shell.kw_accessibility", settings_panel::Tab::Accessibility),
    ("settings.tab.about", "shell.kw_about", settings_panel::Tab::About),
];
/// Most Settings results shown under the app grid.
pub(super) const SETTINGS_RESULTS_MAX: usize = 4;
/// Height of one Settings result row in the launcher.
pub(super) const SETTINGS_ROW_H: i32 = 40;
/// Width of the calendar's "Today" pill (fits the longest translation).
const CAL_TODAY_W: i32 = 84;
