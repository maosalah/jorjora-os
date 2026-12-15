//! The compositor's drawing pass: `WindowManager::compose` and the chrome it
//! paints (dock, start button, launcher, tray, panels, popups). Split out of
//! wm/mod.rs as a second `impl WindowManager` block; methods the rest of the
//! window manager calls are pub(super).

use alloc::vec::Vec;

use crate::canvas::Canvas;
use crate::design::{self, color as dc};
use crate::icon::{self};
use crate::widget::Rect;

use super::pen::Pen;
use super::*;

/// Draw `t` at pixel size `px` whose LTR start is `x` inside `cont`; in RTL
/// it is mirrored to hug the opposite edge (i.e. right-aligned). Returns the
/// text width.
pub(super) fn text_px_at(c: &mut Canvas, cont: Rect, x: i32, y: i32, t: &str, col: u32, px: u32) -> i32 {
    if !is_rtl() {
        return c.draw_text_px(x, y, t, col, px);
    }
    let tw = c.measure_text_px(t, px);
    c.draw_text_px(mirror_x(x, tw, cont.x, cont.w as i32), y, t, col, px);
    tw
}

/// `text_px_at` for the integer-scale `draw_text`.
pub(super) fn text_at(c: &mut Canvas, cont: Rect, x: i32, y: i32, t: &str, col: u32, scale: u32) {
    let x = if is_rtl() { mirror_x(x, c.measure_text(t, scale), cont.x, cont.w as i32) } else { x };
    c.draw_text(x, y, t, col, None, scale);
}

/// Integer `n` in the locale's digits (no grouping — days, years, counts).
pub(super) fn num(n: i64) -> alloc::string::String {
    crate::i18n::fmt().digits(&alloc::format!("{}", n))
}

impl WindowManager {
    pub fn compose(&mut self, canvas: &mut Canvas) {
        self.compose_scene(canvas);
        // The drag ghost goes above everything, whatever the scene drew.
        let u = canvas.scale();
        canvas.set_scale(1);
        self.draw_dnd_ghost(canvas);
        canvas.set_scale(u);
    }

    fn compose_scene(&mut self, canvas: &mut Canvas) {
        let (w, h) = (canvas.width(), canvas.height());
        if self.screen_w != w || self.screen_h != h {
            self.screen_w = w;
            self.screen_h = h;
            // First frame (or a new size): pick the shell UI scale for it.
            self.refresh_ui_scale(w, h);
        }
        self.clock_w = canvas.measure_text(&self.clock, 2);
        if self.wp_w == w && self.wp_h == h && !self.wallpaper.is_empty() {
            canvas.draw_wallpaper(&self.wallpaper);
        } else {
            canvas.gradient_v(0, 0, w, h, dc::BG_TOP, dc::BG_BOT);
        }

        // Boot splash / lock cover: until the login greeter has painted its first
        // frame there is nothing meaningful to show (and while locking, the
        // desktop must not stay visible behind a still-empty greeter).
        if self.splash_active() {
            self.draw_splash(canvas);
            return;
        }
        self.draw_desktop(canvas);

        let focus = self.focused_idx();
        // Refreshed every compose (one atomic load) rather than cached once at
        // startup, so picking a new accent in Settings → Theme takes effect on
        // the very next frame for every window's content, not just the shell
        // chrome (which reads `design::color::accent()` directly).
        self.theme.accent = design::color::accent();
        let theme = self.theme;
        // Dragging → skip the soft shadow for snappier frames (it would also need the
        // damage region widened to its spread); it reappears once the drag ends.
        let fast = self.grab.is_some();
        // Composite borderless overlays (the full-screen login greeter) LAST, so a
        // desktop window that spawns while the greeter is still showing its sign-in
        // animation stays hidden behind it until the greeter exits.
        // `paint_order` layers them: normal windows, always-on-top windows, a
        // focused fullscreen window, then the login overlay — and leaves out
        // minimized windows and those on other virtual desktops.
        {
            for i in self.paint_order() {
                // A window fully outside the damage clip contributes nothing —
                // skip it before paying for its offscreen work (surface render,
                // title-bar supersample, corner carve; the blits alone are
                // clipped). 36px margin covers the animation scale + the drag
                // path's 32px shadow expand; a skipped surface render just stays
                // dirty until the window is actually visible again.
                let wr = self.windows[i].rect;
                if !canvas.clip_intersects(wr.x - 36, wr.y - 36, wr.w + 72, wr.h + 72) {
                    continue;
                }
                let focused = Some(i) == focus;
                let (opacity, scale) = self.windows[i].transform();
                if opacity == 0 {
                    continue; // fully transparent mid-animation: nothing to draw
                }
                // (Drop shadow temporarily disabled while stabilizing render-path crashes.)
                let _ = fast;
                // External (client-process) windows paint straight onto the backbuffer
                // — their pixels already live in shared memory, so a per-window Surface
                // would just double the memory (and OOM on maximize). In-process windows
                // keep the cached-surface path (needed for the open/close animations).
                if self.is_external(self.windows[i].id) {
                    self.paint_external(canvas, i, focused);
                    continue;
                }
                self.windows[i].render_surface(canvas, &theme, focused);
                let r = self.windows[i].rect;
                if opacity == 255 && scale == 256 {
                    canvas.blit_surface(r.x, r.y, &self.windows[i].surface);
                } else {
                    canvas.blit_surface_anim(r.x, r.y, &self.windows[i].surface, scale, opacity);
                }
            }
        }
        // Before login (or while a borderless full-screen overlay like the greeter
        // owns the screen) there is no desktop shell — suppress the
        // shelf/tray/launcher/menu so the boot is a clean background → login.
        if !self.logged_in || (0..self.windows.len()).any(|i| self.is_login_overlay(i) && self.is_shown(i)) {
            return;
        }
        self.draw_snap_preview(canvas);
        // Everything below is shell chrome, drawn in LOGICAL coordinates with
        // the canvas scaled by the integer UI scale (see `ui()`).
        let u = ui();
        let (lw, lh) = (w / u, h / u);
        // A focused fullscreen window owns the screen: no shelf/tray/launcher,
        // but shortcuts' overlays (switcher, desktop toast, menu) still show.
        if focus.map_or(false, |i| self.windows[i].fullscreen) {
            self.draw_capture_scene(canvas);
            canvas.set_scale(u as i32);
            if self.menu.is_some() {
                self.draw_menu(canvas);
            }
            self.draw_switcher(canvas, lw, lh);
            self.draw_ws_toast(canvas, lw, lh);
            self.draw_toasts(canvas);
            self.draw_shot_toast(canvas, lw, lh);
            self.draw_session_end(canvas);
            self.draw_capture_chrome(canvas, lw, lh);
            canvas.set_scale(1);
            return;
        }

        // The floating shelf (dock + tray), 2×-supersampled. Hidden while the
        // full-screen launcher is open — it's a focused overlay that owns the
        // screen (and the dock would otherwise bleed through the frosted scrim).
        if !self.start_open {
            self.draw_shelf(canvas, w, h);
        }
        // Capture overlay (scrim / selection / window highlight), screen px.
        self.draw_capture_scene(canvas);
        canvas.set_scale(u as i32);
        let (w, h) = (lw, lh);
        // (Tray-popup supersampling temporarily disabled while stabilizing render
        // crashes — draw directly at 1×.)
        match self.tray_panel {
            TrayPanel::None => {}
            TrayPanel::Calendar => self.draw_panel(canvas, w, h),
            _ => self.draw_tray_popup(canvas, w, h),
        }
        if self.start_open {
            // Snapshot + downsample the composed desktop once per open, so the
            // launcher can show it blurred (frosted glass) behind the apps.
            if self.launcher_blur.is_empty() {
                let (bw, bh) = canvas.capture_downsample(&mut self.launcher_blur, 8);
                self.blur_w = bw;
                self.blur_h = bh;
            }
            self.draw_launcher(canvas, w, h);
        } else if !self.launcher_blur.is_empty() {
            self.launcher_blur = Vec::new(); // closed → free the snapshot
        }
        // The context menu floats above everything else.
        if self.menu.is_some() {
            self.draw_menu(canvas);
        }
        self.draw_ws_toast(canvas, w, h);
        self.draw_switcher(canvas, w, h);
        // Notification banners float over everything but the sleep blackout.
        self.draw_toasts(canvas);
        self.draw_shot_toast(canvas, w, h);
        self.draw_session_end(canvas);
        if !self.capturing {
            self.draw_tooltip(canvas);
        }
        // The capture toolbar / countdown floats over everything.
        self.draw_capture_chrome(canvas, w, h);
        // Sleep: a near-opaque blackout over everything; the next click wakes it.
        if self.asleep {
            canvas.fill_rect_alpha(0, 0, w, h, 0xF2050608);
        }
        canvas.set_scale(1);
    }

    /// Translucent "glass" floating pill: fully rounded (capsule), a soft shadow,
    /// and an alpha-tinted body that lets the wallpaper show through.
    fn pill_bg(p: &mut Pen, r: Rect, hot: bool) {
        let rad = (r.h / 2).min(r.w / 2);
        // A diffuse, low-opacity lift (not a tight dark ring that reads as a
        // border) + the frosted-white body. No top-sheen line (clean glass).
        p.soft_shadow(r.x, r.y, r.w, r.h, rad, 3, 20, 0x14);
        let tint = if hot { SHELF_GLASS_HOVER() } else { SHELF_GLASS() };
        p.rrect_blend(r.x, r.y, r.w, r.h, rad, tint);
    }

    /// The desktop switcher pill: a mini screen per virtual desktop — the
    /// current one filled in the accent with a little title strip, the others
    /// outlined; a dot marks a desktop that has windows. Click to switch.
    pub(super) fn draw_desk_switch(&self, p: &mut Pen, w: u32, h: u32) {
        let Some(r) = self.desk_switch_rect(w, h) else { return };
        Self::pill_bg(p, r, false);
        let acc = design::color::accent();
        for k in 0..N_WORKSPACES {
            let s = Self::desk_switch_slot(r, k);
            let busy = self.windows.iter().any(|win| {
                win.workspace == k && win.state != WinState::Minimized && !win.borderless
            });
            let (cx, cy) = (s.x + s.w as i32 / 2, s.y + s.h as i32 / 2 + 1);
            if k == self.workspace {
                p.rrect_aa(s.x, s.y, s.w, s.h, 4, acc);
                p.rrect_aa(s.x + 3, s.y + 3, s.w - 6, 2, 1, design::mix(acc, 0xFFFFFF, 140));
                if busy {
                    p.disc(cx, cy + 1, 2, 0xFFFFFF);
                }
            } else {
                p.ring_rrect(s.x, s.y, s.w, s.h, 4, SHELF_DIM());
                p.rect(s.x + 3, s.y + 3, s.w - 6, 1, SHELF_DIM());
                if busy {
                    p.disc(cx, cy + 1, 2, SHELF_ICON());
                }
            }
        }
    }

    /// Left taskbar: a start button then a tile per open window. Drawn through a
    /// scaled `Pen` into a 2×-supersampled tile (see `draw_shelf`).
    pub(super) fn draw_dock(&self, p: &mut Pen, w: u32, h: u32) {
        let groups = self.taskbar_groups();
        let slots = 2 + groups.len();
        let isle = Self::dock_island(slots, w, h);
        Self::pill_bg(p, isle, false);

        // Slot 0: launcher (app grid). Slot 1: system ("home") menu button.
        Self::draw_start_button(p, Self::dock_slot_rect(0, slots, w, h), self.start_open);
        Self::draw_system_button(p, Self::dock_slot_rect(1, slots, w, h), self.menu.is_some());
        let focus = self.focused_idx();
        for (k, (accent, icon, members)) in groups.iter().enumerate() {
            let r = Self::dock_slot_rect(k + 2, slots, w, h);
            let cx = r.x + r.w as i32 / 2;
            let cy = r.y + r.h as i32 / 2;
            let focused = focus.map_or(false, |f| members.contains(&f));
            let all_min = members.iter().all(|&i| self.windows[i].state == WinState::Minimized);

            // Gradient squircle tile in the app's colour with a white glyph;
            // minimized-only apps fade toward grey.
            let tcol = if all_min { design::mix(*accent, 0x8A8F9C, 150) } else { *accent };
            let ts = DOCK_TILE - 2;
            p.app_tile(cx - ts / 2, cy - ts / 2, ts as u32, tcol);
            let s = DOCK_TILE - 18;
            let glyph = self.icons.as_ref().and_then(|set| set.app(*icon));
            p.app_glyph(glyph, cx - s / 2, cy - s / 2, s as u32, 0xFFFFFF, *icon);

            // Running indicator: a wide accent bar when focused, else a small dot.
            // Uses the OS theme accent (not `accent`, this loop's per-app brand
            // color, which is shadowing it here) — a uniform highlight color
            // reads better than each app's own varying color for this.
            let uy = isle.y + PILL_H - 5;
            if focused {
                p.rrect_aa(cx - 9, uy, 18, 3, 1, design::color::accent());
            } else {
                p.disc(cx, uy + 1, 2, if all_min { SHELF_DIM() } else { SHELF_ICON() });
            }
            // Count badge when an app has more than one window.
            if members.len() > 1 {
                // On the tile's trailing shoulder (top-left in RTL).
                let bx = if is_rtl() { r.x + 4 } else { r.x + r.w as i32 - 4 };
                let by = r.y + 4;
                p.disc(bx, by, 7, *accent);
                p.disc(bx, by, 6, design::mix(SHELF_BG(), *accent, 120));
                let ds = num(members.len().min(9) as i64);
                let dw = p.measure(&ds, 1);
                p.text(bx - dw / 2, by - 6, &ds, 0xFFFFFF, 1);
            }
        }
    }

    /// The system ("home") menu button — a frosted disc with a 3-line menu glyph,
    /// distinct from the accent launcher button. Opens the system/power menu.
    fn draw_system_button(p: &mut Pen, r: Rect, open: bool) {
        let cx = r.x + r.w as i32 / 2;
        let cy = r.y + r.h as i32 / 2;
        let bg = if open { SHELF_HOVER() } else { SHELF_BG() };
        p.disc(cx, cy, (DOCK_TILE / 2) as u32, bg);
        for k in -1..=1i32 {
            p.rrect_aa(cx - 6, cy + k * 5 - 1, 12, 2, 1, SHELF_ICON());
        }
    }

    /// The start button — an accent disc with a 2×2 app-grid glyph.
    fn draw_start_button(p: &mut Pen, r: Rect, open: bool) {
        let cx = r.x + r.w as i32 / 2;
        let cy = r.y + r.h as i32 / 2;
        // Always an accent disc with a white grid (clear on the light pill).
        let bg = if open { design::mix(accent(), 0x000000, 40) } else { accent() };
        p.disc(cx, cy, (DOCK_TILE / 2) as u32, bg);
        let q = 6;
        let g = 3;
        let ox = cx - q - g / 2;
        let oy = cy - q - g / 2;
        for j in 0..2 {
            for i in 0..2 {
                p.rrect_aa(ox + i * (q + g), oy + j * (q + g), q as u32, q as u32, 1, 0xFFFFFF);
            }
        }
    }

    /// The fullscreen start launcher: a frosted overlay with a search box and a
    /// filtered grid of all apps. All text is centred with `measure_text` (the
    /// real proportional TTF width) — the static monospace estimate made every
    /// label sit visibly left of its icon.
    fn draw_launcher(&self, canvas: &mut Canvas, w: u32, h: u32) {
        // Blurred desktop snapshot + a light wash → frosted glass (matches the
        // light shelf). Falls back to a flat light frost if no snapshot was taken.
        if !self.launcher_blur.is_empty() {
            canvas.blit_blur_fill(&self.launcher_blur, self.blur_w, self.blur_h);
            canvas.fill_rect_alpha(0, 0, w, h, LAUNCHER_WASH());
        } else {
            canvas.fill_rect_alpha(0, 0, w, h, LAUNCHER_FLAT());
        }
        let mid = w as i32 / 2;
        let brand = "MIKROOS";
        let bw = canvas.measure_text_tracked(brand, 2, 3);
        canvas.draw_text_tracked(mid - bw / 2, 44, brand, accent(), 2, 3);

        // Frosted-glass search box with a soft lift.
        let s = Self::search_box_rect(w);
        canvas.soft_shadow_round(s.x, s.y, s.w, s.h, 23, 3, 16, 0x18);
        canvas.fill_round_rect_blend(s.x, s.y, s.w, s.h, 23, LAUNCHER_SEARCH());
        let scy = s.y + s.h as i32 / 2;
        // Magnifier and text on the leading side (mirrored in RTL).
        let rtl = is_rtl();
        draw_magnifier(canvas, if rtl { s.x + s.w as i32 - 28 } else { s.x + 24 }, scy, SHELF_ICON());
        {
            let mut edit = self.launcher_edit.borrow_mut();
            edit.placeholder = String::from(tr("shell.search_placeholder"));
            let colors = crate::widget::line_edit::EditColors::new(SHELF_TEXT(), SHELF_DIM(), accent());
            edit.draw(canvas, Self::launcher_text_rect(w), 16, &colors, true);
        }

        // App grid: uniform cells, icon disc + centred label. The hovered tile
        // gets a frosted card; while searching, the first match (what Enter
        // launches) gets an accent ring so the keyboard target is visible.
        // Tiles: Pinned / Recent / All apps sections (or the filtered grid while
        // searching — see `launcher_layout`).
        let (tiles, heads) = self.launcher_layout(w);
        let keyboard_pick = if self.launcher_query.is_empty() { None } else { Some(0) };
        // Everything below scrolls inside the app band (clipped, so it never
        // runs into the search box or the hint line).
        let (band_t, band_b) = Self::launcher_band(h);
        let saved_clip = canvas.push_clip(0, band_t, w, (band_b - band_t) as u32);
        for (title, y) in heads.iter() {
            // Above the grid's leading column (its right edge in RTL).
            let title = tr(title);
            let gx = match tiles.first() {
                Some((_, r)) if is_rtl() => r.x + r.w as i32 - 10 - canvas.measure_text_px(title, 13),
                Some((_, r)) => r.x + 10,
                None => 40,
            };
            canvas.draw_text_px(gx, *y + 4, title, SHELF_DIM(), 13);
        }
        for (k, &(ai, r)) in tiles.iter().enumerate() {
            let app = &DOCK[ai];
            let compact = r.h < 120;
            let card = Rect::new(r.x + 10, r.y + 4, r.w - 20, r.h - 12);
            let hovered = self.launcher_hover == Some(k);
            if hovered || keyboard_pick == Some(k) {
                canvas.fill_round_rect_blend(card.x, card.y, card.w, card.h, 18, if hovered { LAUNCHER_HOVER() } else { LAUNCHER_PICK() });
            }
            if keyboard_pick == Some(k) {
                canvas.stroke_round_rect_aa(card.x, card.y, card.w, card.h, 18, accent());
            }
            let (rad, isz, lab_dy): (i32, i32, i32) = if compact { (28, 34, 38) } else { (34, 42, 46) };
            let cx = r.x + r.w as i32 / 2;
            let cy = r.y + if compact { 40 } else { 50 };
            canvas.soft_shadow_round(cx - rad, cy - rad, (2 * rad) as u32, (2 * rad) as u32, (rad / 2) as u32, 3, 8, 40);
            icon::tile(canvas, cx - rad, cy - rad, 2 * rad, app.color);
            let glyph = self.icons.as_ref().and_then(|set| set.app(app.icon));
            let half = isz / 2;
            glyph_or(canvas, glyph, cx - half, cy - half, isz as u32, 0xFFFFFF, |c| {
                icon::draw(app.icon, c, cx - half, cy - half, isz, 0xFFFFFF)
            });
            if self.is_pinned(ai) && !heads.is_empty() {
                // Pin marker: a small accent dot on the icon's trailing shoulder.
                let px = if is_rtl() { cx - rad + 6 } else { cx + rad - 6 };
                canvas.fill_circle_aa(px, cy - rad + 6, 6, POP_BG());
                canvas.fill_circle_aa(px, cy - rad + 6, 4, accent());
            }
            let label = canvas.fit_text(app.name(), 2, card.w as i32 - 12);
            let tw = canvas.measure_text(&label, 2);
            canvas.draw_text(cx - tw / 2, cy + lab_dy, &label, SHELF_TEXT(), None, 2);
        }
        let settings = self.launcher_settings();
        if tiles.is_empty() && settings.is_empty() {
            let msg = tr("shell.no_apps_found");
            let mw = canvas.measure_text(msg, 2);
            canvas.draw_text(mid - mw / 2, 240, msg, SHELF_DIM(), None, 2);
        }
        // Matching Settings pages, as rows under the app grid.
        if !settings.is_empty() {
            let r0 = self.launcher_setting_rect(0, w);
            text_px_at(canvas, r0, r0.x + 10, r0.y - 24, tr("app.settings"), SHELF_DIM(), 13);
            for (k, &page) in settings.iter().enumerate() {
                let r = self.launcher_setting_rect(k, w);
                let hovered = self.launcher_setting_hover == Some(k);
                let pick = tiles.is_empty() && k == 0; // what Enter opens
                if hovered || pick {
                    canvas.fill_round_rect_blend(r.x, r.y, r.w, r.h, 12, if hovered { LAUNCHER_HOVER() } else { LAUNCHER_PICK() });
                }
                if pick {
                    canvas.stroke_round_rect_aa(r.x, r.y, r.w, r.h, 12, accent());
                }
                let cy = r.y + r.h as i32 / 2;
                let (tx, gx) = (mirror_x(r.x + 10, 24, r.x, r.w as i32), mirror_x(r.x + 14, 16, r.x, r.w as i32));
                icon::tile(canvas, tx, cy - 12, 24, 0x8E8E98);
                let glyph = self.icons.as_ref().map(|set| &set.settings);
                glyph_or(canvas, glyph, gx, cy - 8, 16, 0xFFFFFF, |c| icon::draw(icon::Icon::Settings, c, gx, cy - 8, 16, 0xFFFFFF));
                let (title, _, _) = layout::SETTINGS_PAGES[page];
                text_px_at(canvas, r, r.x + 44, cy - 9, tr(title), SHELF_TEXT(), 15);
                let hint = tr("app.settings");
                let hw = canvas.measure_text_px(hint, 13);
                canvas.draw_text_px(mirror_x(r.x + r.w as i32 - 14 - hw, hw, r.x, r.w as i32), cy - 8, hint, SHELF_DIM(), 13);
            }
        }
        canvas.restore_clip(saved_clip);
        // Scroll position, when the apps don't fit (trailing edge of the band).
        let max = self.launcher_max_scroll(w);
        if max > 0 {
            let band = band_b - band_t;
            let thumb = (band * band / (band + max)).max(28);
            let ty = band_t + (band - thumb) * self.launcher_scroll_eff(w) / max;
            let tx = mirror_x(w as i32 - 14, 4, 0, w as i32);
            canvas.fill_round_rect_blend(tx, band_t, 4, band as u32, 2, 0x22000000);
            canvas.fill_round_rect_blend(tx, ty, 4, thumb as u32, 2, 0x88000000 | (SHELF_DIM() & 0xFFFFFF));
        }
        let hint = tr("shell.launcher_hint");
        let hw = canvas.measure_text(hint, 1);
        canvas.draw_text(mid - hw / 2, h as i32 - 28, hint, SHELF_DIM(), None, 1);
    }

    /// Right system tray: Wi-Fi / volume / battery + date & time, glass bar.
    /// Drawn through a scaled `Pen` into a 2×-supersampled tile (see `draw_shelf`).
    pub(super) fn draw_tray(&self, p: &mut Pen, w: u32, h: u32) {
        let r = self.tray_rect(w, h);
        Self::pill_bg(p, r, self.tray_panel != TrayPanel::None);
        let cy = r.y + r.h as i32 / 2;
        // LTR positions from `tray_xs`, mirrored inside the tray for RTL (the
        // bell ends up rightmost, the clock leftmost).
        let (x0, xq, xw, xv, xb, xc) = self.tray_xs(r);
        let m = |x: i32, w: i32| mirror_x(x, w, r.x, r.w as i32);
        let x = m(x0, 18);

        // Notification area: a bell with an unread-count bubble, then a divider.
        let bell_img = self.icons.as_ref().map(|s| &s.bell);
        p.glyph(bell_img, x, cy - 9, 18, SHELF_ICON());
        let count = self.notif_count();
        if count > 0 {
            let (bcx, bcy) = (if is_rtl() { x + 4 } else { x + 14 }, cy - 7);
            p.disc(bcx, bcy, 8, SHELF_BG()); // halo cut-out
            p.disc(bcx, bcy, 7, 0xE8506E);
            // Cap the displayed digit at "9+" (same convention as any phone's
            // notification badge) — the bubble is sized for 1-2 characters,
            // not the full count once real senders push more than a handful.
            let ds = if count > 9 { alloc::format!("{}+", num(9)) } else { num(count as i64) };
            let dw = p.measure(&ds, 1);
            p.text(bcx - dw / 2, bcy - 4, &ds, 0xFFFFFF, 1);
        }
        if self.dnd {
            // Do Not Disturb: the bell is struck through.
            p.line(x - 1, cy - 9, x + 19, cy + 9, 2, SHELF_BG());
            p.line(x, cy - 10, x + 18, cy + 8, 2, SHELF_ICON());
        }
        p.rect(m(x0 + 18 + 12 - 6, 1), cy - 9, 1, 18, if palette::is_dark() { 0x30FFFFFF } else { 0x22000000 });

        // Quick settings: two stacked toggle switches (a symmetric glyph).
        let x = m(xq, 18);
        p.rrect_aa(x, cy - 8, 18, 7, 3, SHELF_ICON());
        p.disc(x + 14, cy - 5, 2, SHELF_BG());
        p.rrect_aa(x, cy + 1, 18, 7, 3, SHELF_ICON());
        p.disc(x + 4, cy + 4, 2, SHELF_BG());

        // System status icons (SVG glyphs, tinted dark for the light glass).
        let wifi_img = self.icons.as_ref().map(|s| &s.wifi);
        p.glyph(wifi_img, m(xw, 18), cy - 9, 18, SHELF_ICON());
        let vol_img = self.icons.as_ref().map(|s| &s.volume);
        p.glyph(vol_img, m(xv, 18), cy - 9, 18, SHELF_ICON());
        // No fabricated percentage: the icon (and its slot) simply doesn't
        // exist when no real battery was detected — see `battery_present`.
        if let Some(xb) = xb {
            let bat_img = self.icons.as_ref().map(|s| &s.battery);
            p.glyph(bat_img, m(xb, 18), cy - 9, 18, SHELF_ICON());
        }
        p.text(m(xc, self.clock_w), cy - 8, &self.clock, SHELF_TEXT(), 2);
    }

    /// Shared tray-flyout card: soft neutral shadow, opaque body, hairline border.
    pub(super) fn popup_card(canvas: &mut Canvas, p: Rect) {
        canvas.soft_shadow_round(p.x, p.y, p.w, p.h, 16, 4, 18, 0x22);
        canvas.fill_round_rect_aa(p.x, p.y, p.w, p.h, 16, POP_BORDER());
        canvas.fill_round_rect_aa(p.x + 1, p.y + 1, p.w - 2, p.h - 2, 15, POP_BG());
    }

    /// A popup button: label measured and centred both ways.
    pub(super) fn popup_button(canvas: &mut Canvas, r: Rect, label: &str, primary: bool) {
        let (bg, fg) = if primary { (accent(), 0xFFFFFF) } else { (BTN_SECONDARY(), SHELF_TEXT()) };
        canvas.fill_round_rect_aa(r.x, r.y, r.w, r.h, 10, bg);
        let label = canvas.fit_text(label, 2, r.w as i32 - 16);
        let tw = canvas.measure_text(&label, 2);
        canvas.draw_text(r.x + (r.w as i32 - tw) / 2, r.y + (r.h as i32 - 16) / 2, &label, fg, None, 2);
    }

    /// An on/off switch (track + knob), matching the Settings switches.
    pub(super) fn popup_switch(canvas: &mut Canvas, t: Rect, on: bool) {
        let col = if on { accent() } else { TRACK_BG() };
        canvas.fill_round_rect_aa(t.x, t.y, t.w, t.h, t.h / 2, col);
        let r = t.h as i32 / 2 - 3;
        let cx = if on { t.x + t.w as i32 - 3 - r } else { t.x + 3 + r };
        canvas.fill_circle_aa(cx, t.y + t.h as i32 / 2, r as u32, 0xFFFFFF);
    }

    /// A level slider (track, fill, knob) whose fill grows from the leading
    /// edge — the right in RTL (`set_volume_track` maps clicks the same way).
    pub(super) fn draw_slider(canvas: &mut Canvas, s: Rect, level: i32, fcol: u32) {
        let cy = s.y + s.h as i32 / 2;
        canvas.fill_round_rect_aa(s.x, s.y, s.w, s.h, 3, TRACK_BG());
        let fillw = (level * s.w as i32 / 100).clamp(0, s.w as i32);
        let rtl = is_rtl();
        if fillw > 0 {
            let fw = fillw.max(6);
            let fx = if rtl { s.x + s.w as i32 - fw } else { s.x };
            canvas.fill_round_rect_aa(fx, s.y, fw as u32, s.h, 3, fcol);
        }
        let kx = if rtl { s.x + s.w as i32 - fillw } else { s.x + fillw };
        canvas.fill_circle_aa(kx, cy, 10, POP_BORDER());
        canvas.fill_circle_aa(kx, cy, 9, 0xFFFFFF);
    }

    /// Thin chevron (‹ or ›) centred in `r`, drawn with AA lines (2px stroke).
    pub(super) fn draw_chevron(canvas: &mut Canvas, r: Rect, left: bool, col: u32) {
        let (cx, cy) = (r.x + r.w as i32 / 2, r.y + r.h as i32 / 2);
        let d = if left { 1 } else { -1 };
        for o in 0..2 {
            canvas.line_aa(cx + 2 * d + o * d, cy - 5, cx - 3 * d + o * d, cy, col);
            canvas.line_aa(cx - 3 * d + o * d, cy, cx + 2 * d + o * d, cy + 5, col);
        }
    }

    /// The clock/calendar flyout: large digital time + full date, then a
    /// navigable month grid (always 6 rows, adjacent months' days dimmed, so
    /// the card keeps one size and never shows an empty band).
    pub(super) fn draw_panel(&self, canvas: &mut Canvas, w: u32, h: u32) {
        let p = self.panel_rect(w, h);
        let pad = 20;
        Self::popup_card(canvas, p);

        let (year, month, day) = civil_from_days(self.now_secs.div_euclid(86400));
        let rem = self.now_secs.rem_euclid(86400);
        let (hour, minute) = ((rem / 3600) as i32, ((rem % 3600) / 60) as i32);
        let wd = weekday(year, month, day) as u8;
        let f = crate::i18n::fmt();
        let rtl = is_rtl();

        // ── Header: time + full date (leading side), analog clock (trailing) ──
        let time = f.time(hour as u8, minute as u8, self.clock_24h);
        text_px_at(canvas, p, p.x + pad, p.y + 16, &time, SHELF_TEXT(), 40);
        text_px_at(canvas, p, p.x + pad, p.y + 62, f.weekday_name(wd), accent(), 14);
        text_px_at(canvas, p, p.x + pad, p.y + 80, &date_text(day, month as u8, Some(year)), SHELF_DIM(), 13);
        draw_clock(canvas, mirror_x(p.x + p.w as i32 - pad - 72, 72, p.x, p.w as i32) + 36, p.y + 54, 36, hour, minute);
        canvas.fill_rect(p.x + pad, Self::cal_top(p) - 10, p.w - 2 * pad as u32, 1, POP_DIVIDER());

        // ── Month title + navigation ────────────────────────────────────────
        let cal_top = Self::cal_top(p);
        let (sy, sm) = self.shown_month();
        let title = alloc::format!("{} {}", f.month_name(sm as u8), num(sy));
        text_px_at(canvas, p, p.x + pad, cal_top + 6, &title, SHELF_TEXT(), 16);
        // "Previous" points back along the reading direction (→ in RTL).
        for (r, left) in [(Self::cal_prev_rect(p), !rtl), (Self::cal_next_rect(p), rtl)] {
            canvas.fill_circle_aa(r.x + r.w as i32 / 2, r.y + r.h as i32 / 2, r.w / 2, BTN_SECONDARY());
            Self::draw_chevron(canvas, r, left, SHELF_TEXT());
        }
        if self.cal_offset != 0 {
            let t = Self::cal_today_rect(p);
            canvas.fill_round_rect_aa(t.x, t.y, t.w, t.h, 12, design::mix(POP_BG(), accent(), 30));
            let today = tr("tray.today");
            let tw = canvas.measure_text_px(today, 13);
            canvas.draw_text_px(t.x + (t.w as i32 - tw) / 2, t.y + 5, today, accent(), 13);
        }

        // ── Weekday header + 6×7 day grid ───────────────────────────────────
        // Weeks start on the locale's first weekday; columns run right-to-left
        // in RTL.
        let grid_x = p.x + 16;
        let cell = (p.w as i32 - 32) / 7;
        let col_x = |col: i32| grid_x + if rtl { 6 - col } else { col } * cell;
        let first = f.first_weekday() as i32;
        let wk_y = cal_top + 36;
        // One style for the whole row (e.g. Arabic ثلاثاء → ث for every day).
        let narrow = (0..7u8).any(|wd| canvas.measure_text_px(f.weekday_short(wd), 12) > cell - 4);
        for i in 0..7 {
            let wd = ((first + i) % 7) as u8;
            let label = if narrow { f.weekday_narrow(wd) } else { f.weekday_short(wd) };
            let cx = col_x(i) + cell / 2;
            let lw = canvas.measure_text_px(label, 12);
            canvas.draw_text_px(cx - lw / 2, wk_y, label, SHELF_DIM(), 12);
        }
        let first_wd = (weekday(sy, sm, 1) as i32 - first).rem_euclid(7);
        let dim = days_in_month(sy, sm) as i32;
        let (py, pm) = if sm == 1 { (sy - 1, 12) } else { (sy, sm - 1) };
        let prev_dim = days_in_month(py, pm) as i32;
        let row0 = p.y + Self::cal_row0_off();
        let is_current = sy == year && sm == month;
        for slot in 0..42 {
            let n = slot - first_wd + 1;
            let (num_d, in_month) = if n < 1 {
                (prev_dim + n, false)
            } else if n > dim {
                (n - dim, false)
            } else {
                (n, true)
            };
            let (col, row) = (slot % 7, slot / 7);
            let cx = col_x(col) + cell / 2;
            let cy = row0 + row * CAL_ROW_H + CAL_ROW_H / 2;
            let today = in_month && is_current && num_d == day as i32;
            if today {
                canvas.fill_circle_aa(cx, cy, 15, accent());
            }
            let ds = num(num_d as i64);
            let dw = canvas.measure_text_px(&ds, 14);
            let tcol = if today { 0xFFFFFF } else if in_month { SHELF_TEXT() } else { CAL_FADED() };
            canvas.draw_text_px(cx - dw / 2, cy - 8, &ds, tcol, 14);
        }
    }

    /// Draw the open tray icon's flyout popup (notifications / network / volume /
    /// battery). The calendar popup is drawn by `draw_panel`.
    pub(super) fn draw_tray_popup(&self, canvas: &mut Canvas, w: u32, h: u32) {
        let item = self.tray_panel;
        if item == TrayPanel::None || item == TrayPanel::Calendar {
            return;
        }
        let p = self.tray_popup_rect(item, w, h);
        let pad = 20;
        Self::popup_card(canvas, p);
        let ic = self.icons.as_ref();
        // Header title, vertically centred on the 26px control row at y+18.
        let head = |c: &mut Canvas, text: &str| {
            text_px_at(c, p, p.x + pad, p.y + 22, text, SHELF_TEXT(), 17);
        };
        match item {
            TrayPanel::Network => {
                // The only NIC is wired (eth0); there is no wireless adapter.
                head(canvas, tr("tray.network"));
                Self::popup_switch(canvas, Self::netpop_toggle(p), self.wifi_on);
                // Status: icon badge + two lines (badge on the leading side).
                let (bx, by) = (mirror_x(p.x + pad, 40, p.x, p.w as i32) + 20, p.y + 82);
                let on = self.wifi_on && self.net_synced;
                let badge = if on { design::mix(POP_BG(), accent(), 40) } else { BTN_SECONDARY() };
                canvas.fill_circle_aa(bx, by, 20, badge);
                let gcol = if on { accent() } else { SHELF_DIM() };
                glyph_or(canvas, ic.map(|s| &s.wifi), bx - 10, by - 10, 20, gcol, |c| draw_wifi(c, bx - 10, by, gcol));
                let (line1, line2) = if !self.net_synced {
                    (alloc::string::String::from(tr("shell.net_checking")), alloc::string::String::new())
                } else if self.wifi_on {
                    (
                        alloc::format!("{} · {}", tr("settings.ethernet"), tr("tray.connected")),
                        // Addresses keep Western digits (they are typed/compared as such).
                        alloc::format!("{}.{}.{}.{} · eth0", self.net_ip[0], self.net_ip[1], self.net_ip[2], self.net_ip[3]),
                    )
                } else {
                    (alloc::string::String::from(tr("shell.net_off")), alloc::string::String::from(tr("shell.net_turn_on")))
                };
                let tx = p.x + pad + 52;
                if line2.is_empty() {
                    text_px_at(canvas, p, tx, by - 8, &line1, SHELF_TEXT(), 15);
                } else {
                    text_px_at(canvas, p, tx, by - 18, &line1, SHELF_TEXT(), 15);
                    text_px_at(canvas, p, tx, by + 3, &line2, SHELF_DIM(), 13);
                }
                Self::popup_button(canvas, Self::netpop_renew(p), tr("settings.renew_lease"), false);
                Self::popup_button(canvas, Self::netpop_settings(p), tr("app.settings"), true);
            }
            TrayPanel::Volume => {
                head(canvas, tr("settings.tab.sound"));
                let vs = if self.muted { alloc::string::String::from(tr("settings.muted")) } else { crate::i18n::fmt().percent(self.volume as i64) };
                let vw = canvas.measure_text_px(&vs, 15);
                canvas.draw_text_px(mirror_x(p.x + p.w as i32 - pad - vw, vw, p.x, p.w as i32), p.y + 23, &vs, SHELF_DIM(), 15);
                // Mute toggle: speaker in a round button; accent-tinted + slash when muted.
                let mb = Self::volpop_mute(p);
                let (mcx, mcy) = (mb.x + mb.w as i32 / 2, mb.y + mb.h as i32 / 2);
                let mbg = if self.muted { design::mix(POP_BG(), accent(), 40) } else { BTN_SECONDARY() };
                canvas.fill_circle_aa(mcx, mcy, mb.w / 2, mbg);
                let mcol = if self.muted { accent() } else { SHELF_TEXT() };
                glyph_or(canvas, ic.map(|set| &set.volume), mcx - 9, mcy - 9, 18, mcol, |_| {});
                if self.muted {
                    canvas.line_aa(mcx - 9, mcy - 9, mcx + 9, mcy + 9, mcol);
                    canvas.line_aa(mcx - 8, mcy - 9, mcx + 10, mcy + 9, mcol);
                }
                // Level slider (greyed while muted).
                let fcol = if self.muted { 0xB4B7C6 } else { accent() };
                Self::draw_slider(canvas, Self::volpop_slider(p), self.volume, fcol);
                Self::popup_button(canvas, Self::volpop_test(p), tr("shell.test_sound"), false);
                Self::popup_button(canvas, Self::volpop_settings(p), tr("app.settings"), true);
            }
            TrayPanel::Battery => {
                // This popup only exists at all when `battery_present` gated the
                // icon into `tray_items` (see layout.rs) — a real battery was
                // detected. There's still no live charge level to show (reading
                // one needs an AML interpreter this kernel doesn't have — see
                // `drivers::battery`'s doc comment), so this says so honestly
                // instead of drawing a fabricated percentage.
                head(canvas, tr("tray.battery"));
                let (bx, by) = (mirror_x(p.x + pad, 40, p.x, p.w as i32) + 20, p.y + 78);
                canvas.fill_circle_aa(bx, by, 20, design::mix(POP_BG(), accent(), 40));
                glyph_or(canvas, ic.map(|s| &s.battery), bx - 11, by - 11, 22, accent(), |c| draw_battery(c, bx - 11, by, accent()));
                text_px_at(canvas, p, p.x + pad + 52, by - 18, tr("shell.battery_detected"), SHELF_TEXT(), 15);
                text_px_at(canvas, p, p.x + pad + 52, by + 3, tr("shell.battery_level_unavailable"), SHELF_DIM(), 13);
            }
            TrayPanel::Notifications => self.draw_notif_center(canvas, p),
            TrayPanel::Quick => self.draw_quick(canvas, p),
            _ => {}
        }
    }

}

