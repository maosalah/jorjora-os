//! Drag and drop between windows, within a window, and with the desktop.
//!
//! A client starts a drag while its button is held (`wsproto::DND_START` +
//! `DND_DATA`: newline-separated absolute paths). From then on the compositor
//! owns the pointer: it draws a drag ghost above everything, tells the window
//! under the pointer (`DND_OVER` / `DND_LEAVE`) so it can highlight a target,
//! and on release hands that window the payload (`DND_PAYLOAD` chunks +
//! `DND_DROP`, Ctrl = copy). Released over the desktop, the files are moved
//! (or copied) into `~/Desktop` or the desktop folder under the pointer by the
//! desktop agent. The source finally gets `DND_DONE` so it can refresh.
//! Desktop icons dragged onto a window are delivered the same way.

use alloc::string::String;
use alloc::vec::Vec;

use crate::canvas::Canvas;
use crate::design::color as dc;
use crate::widget::{EventCtx, Rect};
use crate::sys::KMOD_CTRL;
use crate::wsproto as ws;

use super::desktop::DeskDrag;
use super::*;

pub(super) struct Dnd {
    /// Source client (pid, window); the drag ends with DND_DONE to it.
    pub src_pid: u64,
    pub src_wid: u32,
    pub label: String,
    pub count: u16,
    pub data: Vec<u8>,
    /// External window currently under the pointer (0 = none).
    pub over: u32,
    pub pos: (i32, i32),
}

impl WindowManager {
    /// DND_START / DND_DATA from a client.
    pub(super) fn dnd_ipc(&mut self, sender: u64, m: &[u8]) {
        match ws::tag(m) {
            ws::DND_START => {
                let (wid, count, label) = ws::parse_dnd_start(m);
                if !self.sender_owns(wid, sender) || !self.logged_in {
                    return;
                }
                self.grab = None;
                self.drag_drop = Some(Dnd { src_pid: sender, src_wid: wid, label, count, data: Vec::new(), over: 0, pos: self.hover_probe });
                self.full_redraw = true;
            }
            ws::DND_DATA => {
                if let Some(d) = self.drag_drop.as_mut() {
                    if d.src_pid == sender && d.data.len() < ws::DND_MAX {
                        d.data.extend_from_slice(ws::parse_dnd_chunk(m));
                    }
                }
            }
            _ => {}
        }
    }

    /// Content coordinates of (x, y) inside external window `i`.
    fn content_xy(&self, i: usize, x: i32, y: i32) -> (i16, i16) {
        let r = self.windows[i].rect;
        if self.windows[i].borderless {
            ((x - r.x) as i16, (y - r.y) as i16)
        } else {
            ((x - r.x - BORDER_W) as i16, (y - r.y - title_h() as i32) as i16)
        }
    }

    /// The external window under (x, y), if any: (index, id, pid).
    fn dnd_target(&self, x: i32, y: i32) -> Option<(usize, u32, u64)> {
        let i = self.window_at(x, y)?;
        let id = self.windows[i].id;
        let pid = self.external_pid(id)?;
        Some((i, id, pid))
    }

    /// Pointer input while a drag is active. Returns true (repaint).
    pub(super) fn dnd_mouse(&mut self, ev: &EventCtx) -> bool {
        let (x, y) = (ev.mx, ev.my);
        let target = self.dnd_target(x, y);
        let new_over = target.map_or(0, |t| t.1);
        let old_over = self.drag_drop.as_ref().map_or(0, |d| d.over);
        if old_over != new_over && old_over != 0 {
            if let Some(pid) = self.external_pid(old_over) {
                let _ = sys::msgsend(pid, ws::dnd_leave(old_over).as_slice());
            }
        }
        if let Some((i, id, pid)) = target {
            let (cx, cy) = self.content_xy(i, x, y);
            let _ = sys::msgsend(pid, ws::dnd_over(id, cx, cy).as_slice());
        }
        // Over the desktop: highlight the folder / Home / Trash icon under it.
        self.desk.drop_target = if target.is_none() { self.desk_drop_item(x, y) } else { None };
        if let Some(d) = self.drag_drop.as_mut() {
            d.over = new_over;
            d.pos = (x, y);
        }
        if ev.released || !ev.left_down {
            self.dnd_finish(x, y);
        }
        self.full_redraw = true;
        true
    }

    /// Desktop item that accepts drops at (x, y): a folder, Home or Trash.
    fn desk_drop_item(&self, x: i32, y: i32) -> Option<usize> {
        let i = self.desk_item_at(x, y)?;
        (self.desk.items[i].kind != ws::DK_FILE).then_some(i)
    }

    /// Release: deliver the payload to the window / desktop under (x, y).
    fn dnd_finish(&mut self, x: i32, y: i32) {
        let Some(d) = self.drag_drop.take() else { return };
        self.desk.drop_target = None;
        let copy = self.kmods & KMOD_CTRL != 0;
        let paths = ws::dnd_paths(&d.data);
        if !paths.is_empty() {
            if let Some((i, id, pid)) = self.dnd_target(x, y) {
                let (cx, cy) = self.content_xy(i, x, y);
                self.deliver_drop(pid, id, cx, cy, copy, &d.data, paths.len() as u16);
            } else if (y as u32) < self.screen_h.saturating_sub(dock_band()) && self.desk.agent != 0 {
                // The desktop: into the folder under the pointer, else ~/Desktop.
                let folder = self.desk_drop_item(x, y).map(|i| self.desk.items[i].name.clone()).unwrap_or_default();
                for p in &paths {
                    self.desk_import(p, &folder, copy);
                }
                self.play_click();
            }
        }
        if d.src_pid != 0 {
            let _ = sys::msgsend(d.src_pid, ws::dnd_done(d.src_wid).as_slice());
        }
        self.full_redraw = true;
    }

    fn deliver_drop(&self, pid: u64, id: u32, cx: i16, cy: i16, copy: bool, payload: &[u8], count: u16) {
        for m in ws::dnd_payload(payload) {
            let _ = sys::msgsend(pid, m.as_slice());
        }
        let _ = sys::msgsend(pid, ws::dnd_drop(id, cx, cy, copy, count).as_slice());
    }

    /// Esc during a drag: cancel it.
    pub(super) fn dnd_cancel(&mut self) {
        if let Some(d) = self.drag_drop.take() {
            if d.over != 0 {
                if let Some(pid) = self.external_pid(d.over) {
                    let _ = sys::msgsend(pid, ws::dnd_leave(d.over).as_slice());
                }
            }
            if d.src_pid != 0 {
                let _ = sys::msgsend(d.src_pid, ws::dnd_done(d.src_wid).as_slice());
            }
            self.desk.drop_target = None;
            self.full_redraw = true;
        }
    }

    /// Desktop icons released over an app window: drop their paths there.
    /// Returns true if a window took them.
    pub(super) fn desk_drop_on_window(&mut self, x: i32, y: i32, names: &[String]) -> bool {
        let Some((i, id, pid)) = self.dnd_target(x, y) else { return false };
        let desk = alloc::format!("{}/Desktop", super::shell_ext::session_home());
        let mut payload = String::new();
        for n in names {
            if n.starts_with('\u{1}') {
                continue; // pinned Home / Trash aren't files
            }
            payload.push_str(&desk);
            payload.push('/');
            payload.push_str(n);
            payload.push('\n');
        }
        if payload.is_empty() {
            return false;
        }
        let (cx, cy) = self.content_xy(i, x, y);
        let copy = self.kmods & KMOD_CTRL != 0;
        self.deliver_drop(pid, id, cx, cy, copy, payload.as_bytes(), names.len() as u16);
        true
    }

    /// The drag ghost: a pill with an icon, the label and a count badge, just
    /// below-right of the pointer — drawn above everything else.
    pub(super) fn draw_dnd_ghost(&mut self, canvas: &mut Canvas) {
        let (label, count, (x, y)) = if let Some(d) = &self.drag_drop {
            (d.label.clone(), d.count, d.pos)
        } else if let Some(DeskDrag::Icons { .. }) = self.desk.drag {
            // Desktop icons dragged over a window (over the desktop they are
            // drawn as icons by the desktop layer).
            let (mx, my) = self.hover_probe;
            if self.window_at(mx, my).is_none() {
                return;
            }
            let n = self.desk.sel.len();
            let first = self.desk.sel.first().cloned().unwrap_or_default();
            (if n == 1 { first } else { trf("desk.n_items", &crate::i18n::fmt().int(n as i64)) }, n as u16, (mx, my))
        } else {
            return;
        };
        let u = ui() as i32;
        let px = (13 * u) as u32;
        let label = if label.chars().count() > 28 { label.chars().take(27).collect::<String>() + "…" } else { label };
        let tw = canvas.measure_text_px(&label, px);
        let (gw, gh) = (tw + 46 * u, 32 * u);
        // Below-right of the pointer (below-left in RTL); icon on the leading side.
        let rtl = is_rtl();
        let (gx, gy) = (if rtl { x - 14 * u - gw } else { x + 14 * u }, y + 16 * u);
        let g = Rect::new(gx, gy, gw as u32, gh as u32);
        canvas.soft_shadow_round(gx, gy, gw as u32, gh as u32, (10 * u) as u32, 4 * u, 12 * u, 60);
        let bg = if palette::is_dark() { 0xF0_2A2E3A } else { 0xF0_FFFFFF };
        canvas.fill_round_rect_blend(gx, gy, gw as u32, gh as u32, (10 * u) as u32, bg);
        // A small document glyph.
        let (ix, iy) = (mirror_x(gx + 10 * u, 14 * u, gx, gw), gy + 7 * u);
        canvas.fill_round_rect(ix, iy, (14 * u) as u32, (18 * u) as u32, (3 * u) as u32, dc::accent());
        canvas.fill_rect(ix + 3 * u, iy + 6 * u, (8 * u) as u32, u.max(1) as u32, 0xFFFFFF);
        canvas.fill_rect(ix + 3 * u, iy + 10 * u, (8 * u) as u32, u.max(1) as u32, 0xFFFFFF);
        canvas.draw_text_px(mirror_x(gx + 32 * u, tw, gx, gw), gy + 8 * u, &label, palette::SHELF_TEXT(), px);
        if count > 1 {
            let s = super::render::num(count as i64);
            let bw = canvas.measure_text_px(&s, (11 * u) as u32) + 10 * u;
            let (bx, by) = (if rtl { gx - bw / 2 } else { gx + gw - bw / 2 }, gy - 8 * u);
            canvas.fill_round_rect(bx, by, bw as u32, (18 * u) as u32, (9 * u) as u32, 0xE5484D);
            canvas.draw_text_px(bx + 5 * u, by + 2 * u, &s, 0xFFFFFF, (11 * u) as u32);
        }
        let _ = g;
    }
}
