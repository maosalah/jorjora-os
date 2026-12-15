//! Keyboard, pointer, wheel and drag-and-drop handling, plus the per-pass
//! tick (animations, slideshow timer, smooth scrolling, tooltips). Every
//! handler returns whether a repaint is needed. Hit-testing uses the rects
//! the last paint measured (`State::titles`, `tools`, `side`, `film`, …)
//! and the shared grid geometry, so it always matches what is on screen.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::i18n::is_rtl;
use mikro_gui::sys;
use mikro_gui::widget::{menu_style, EventCtx, Widget, WidgetEvent};
use mikro_gui::wsproto;

use crate::app::*;

const DOUBLE_CLICK_MS: i64 = 450;
const TIP_DELAY_MS: i64 = 500;
const WHEEL_STEP: i32 = 56;

// ── Keyboard ─────────────────────────────────────────────────────────────────

pub fn on_keyev(st: &mut State, k: &sys::KeyEvent) -> bool {
    st.mods = k.mods;
    if !k.down() {
        return false;
    }
    if st.tip_shown {
        st.tip_shown = false;
    }
    st.tip_since = i64::MAX / 2;
    // Dialogs take the full key event (field editing with Shift / Ctrl /
    // Alt, word deletes, undo / redo; Enter / Esc resolve).
    if let Some(o) = st.dialog.as_mut().map(|d| d.key_event(k)) {
        return st.apply_outcome(o);
    }
    if st.confirm.is_open() {
        st.confirm.key_event(k);
        if let Some(i) = st.confirm.take_choice() {
            st.on_confirm(i);
        }
        return true;
    }
    let ctrl = k.mods & sys::KMOD_CTRL != 0;
    let shift = k.mods & sys::KMOD_SHIFT != 0;
    let ch = if k.ch != 0 { k.ch } else if k.len > 0 { k.bytes[0] as u32 } else { 0 };
    let letter = |c: u8| k.code == sys::KEY_A + (c - b'a');
    // Arrow direction along the reading order (mirrored in RTL).
    let fwd = |right: bool| if right != is_rtl() { 1 } else { -1 };

    if st.popup.is_some() {
        return menu_nav(st, k.code);
    }
    if st.slide.is_some() {
        if let Some(s) = st.slide.as_mut() {
            s.chrome_until = sys::vdso_uptime_ms() + SLIDE_CHROME_MS;
        }
        match k.code {
            sys::KEY_ESC => st.end_slideshow(),
            sys::KEY_SPACE => st.slide_toggle(),
            sys::KEY_LEFT => st.slide_step(fwd(false)),
            sys::KEY_RIGHT => st.slide_step(fwd(true)),
            _ if k.code == sys::KEY_F1 + 4 => st.end_slideshow(),
            _ => {}
        }
        return true;
    }
    // Chords common to the grid and the viewer.
    if k.code == sys::KEY_F1 + 9 {
        open_bar_menu(st, 0, true);
        return true;
    }
    if k.code == sys::KEY_F1 + 4 {
        st.do_act(Act::Slideshow);
        return true;
    }
    if ctrl {
        if letter(b'i') {
            st.do_act(Act::Import);
        } else if letter(b'n') && shift {
            st.do_act(Act::NewAlbum);
        } else if letter(b'a') {
            st.do_act(Act::SelectAll);
        } else if letter(b'r') {
            st.do_act(Act::Reload);
        } else if letter(b'w') || letter(b'q') {
            st.do_act(Act::Close);
        } else if ch == '=' as u32 || ch == '+' as u32 {
            st.zoom_step(true);
        } else if ch == '-' as u32 || ch == 0x1f {
            st.zoom_step(false);
        } else {
            return false;
        }
        return true;
    }
    if st.viewer.is_some() {
        return viewer_key(st, k.code, ch, shift, fwd(true));
    }
    grid_key(st, k.code, ch, shift)
}

fn viewer_key(st: &mut State, code: u8, ch: u32, shift: bool, right: i32) -> bool {
    match code {
        sys::KEY_ESC | sys::KEY_BACKSPACE => st.close_viewer(),
        sys::KEY_LEFT => st.step_viewer(-right),
        sys::KEY_RIGHT => st.step_viewer(right),
        sys::KEY_HOME => st.open_viewer(0),
        sys::KEY_END => {
            let n = st.view.len();
            if n > 0 {
                st.open_viewer(n - 1);
            }
        }
        sys::KEY_DELETE => {
            if st.source == Source::Trash {
                st.do_act(Act::DeleteForever)
            } else {
                st.do_act(Act::Trash)
            }
        }
        sys::KEY_SPACE => {
            if st.viewer.as_ref().map_or(false, |v| v.is_animated()) {
                if let Some(v) = st.viewer.as_mut() {
                    v.toggle_play();
                }
            } else {
                st.step_viewer(1);
            }
        }
        _ => match char::from_u32(ch).unwrap_or('\0') {
            '+' | '=' => st.zoom_step(true),
            '-' | '_' => st.zoom_step(false),
            '0' => {
                if let Some(v) = st.viewer.as_mut() {
                    v.zoom = 1.0;
                    v.pan = (0.0, 0.0);
                }
            }
            '1' => actual_size(st),
            'r' | 'R' => st.do_act(if shift { Act::RotL } else { Act::RotR }),
            'l' | 'L' => st.do_act(Act::RotL),
            'i' | 'I' => st.do_act(Act::ToggleInfo),
            'f' | 'F' | '.' => st.do_act(Act::ToggleFav),
            'k' | 'K' => {
                if let Some(v) = st.viewer.as_mut() {
                    v.toggle_play();
                }
            }
            _ => return false,
        },
    }
    true
}

/// Show the photo at one image pixel per device pixel (or toggle back to fit).
fn actual_size(st: &mut State) {
    let r = st.view_rect();
    let s = us();
    if let Some(v) = st.viewer.as_mut() {
        if v.zoom > 1.0 {
            v.zoom = 1.0;
            v.pan = (0.0, 0.0);
            return;
        }
        let fit = v.fit(r.w * s, r.h * s, s);
        v.zoom = (1.0 / fit).clamp(1.0, v.max_zoom(r.w * s, r.h * s, s));
        if v.zoom <= 1.0 {
            v.zoom = 2.0f32.min(v.max_zoom(r.w * s, r.h * s, s));
        }
        v.pan = (0.0, 0.0);
    }
}

fn grid_key(st: &mut State, code: u8, ch: u32, shift: bool) -> bool {
    let n = st.view.len();
    let nav = |st: &mut State, to: usize| {
        if shift {
            if st.anchor.is_none() {
                st.anchor = st.focus.or(Some(to));
            }
            st.select_range(to, false);
        } else {
            st.select_only(to);
        }
        st.reveal(to);
    };
    let cur = st.focus.filter(|&f| f < n);
    match code {
        sys::KEY_LEFT | sys::KEY_RIGHT | sys::KEY_UP | sys::KEY_DOWN if n > 0 => {
            let to = match cur {
                None => 0,
                Some(i) => match code {
                    sys::KEY_LEFT => st.grid.nav(i, if is_rtl() { 1 } else { -1 }, 0),
                    sys::KEY_RIGHT => st.grid.nav(i, if is_rtl() { -1 } else { 1 }, 0),
                    sys::KEY_UP => st.grid.nav(i, 0, -1),
                    _ => st.grid.nav(i, 0, 1),
                },
            };
            nav(st, to);
        }
        sys::KEY_HOME if n > 0 => nav(st, 0),
        sys::KEY_END if n > 0 => nav(st, n - 1),
        sys::KEY_PGUP | sys::KEY_PGDN => {
            let h = st.content().h - 40;
            st.scroll_to += if code == sys::KEY_PGUP { -h } else { h };
            st.clamp_scroll();
        }
        sys::KEY_ENTER | sys::KEY_SPACE => {
            if let Some(i) = cur.or(st.selected().first().copied()) {
                st.open_viewer(i);
            }
        }
        sys::KEY_ESC => st.select_none(),
        sys::KEY_DELETE | sys::KEY_BACKSPACE => {
            if st.source == Source::Trash {
                st.do_act(Act::DeleteForever)
            } else {
                st.do_act(Act::Trash)
            }
        }
        _ => match char::from_u32(ch).unwrap_or('\0') {
            '+' | '=' => st.zoom_step(true),
            '-' | '_' => st.zoom_step(false),
            'f' | 'F' | '.' => st.do_act(Act::ToggleFav),
            _ => return false,
        },
    }
    true
}

/// Keyboard navigation inside an open menu.
fn menu_nav(st: &mut State, code: u8) -> bool {
    let n = MENU_TITLES.len();
    let Some(pp) = st.popup.as_mut() else { return false };
    match code {
        sys::KEY_ESC => st.popup = None,
        sys::KEY_UP | sys::KEY_DOWN => {
            let flags: Vec<bool> = pp.items.iter().map(|r| r.as_ref().map_or(false, |m| m.enabled)).collect();
            pp.hover = menu_style::step(&flags, pp.hover, if code == sys::KEY_UP { -1 } else { 1 });
        }
        sys::KEY_LEFT | sys::KEY_RIGHT => {
            if let Some(b) = pp.bar {
                let fwd = (code == sys::KEY_RIGHT) != is_rtl();
                let nb = if fwd { (b + 1) % n } else { (b + n - 1) % n };
                open_bar_menu(st, nb, true);
            }
        }
        sys::KEY_ENTER | sys::KEY_SPACE => {
            let h = pp.hover;
            activate_row(st, h);
        }
        _ => return false,
    }
    true
}

pub fn open_bar_menu(st: &mut State, m: usize, keyboard: bool) {
    let items = st.menu_items(m);
    let mut hover = -1;
    if keyboard {
        let flags: Vec<bool> = items.iter().map(|r| r.as_ref().map_or(false, |m| m.enabled)).collect();
        hover = menu_style::step(&flags, -1, 1);
    }
    st.popup = Some(Popup { bar: Some(m), items, card: R::default(), hover, at: (0, 0) });
    st.tip_shown = false;
}

fn open_context(st: &mut State, mx: i32, my: i32) {
    let items = st.context_items();
    st.popup = Some(Popup { bar: None, items, card: R::default(), hover: -1, at: (mx, my) });
    st.tip_shown = false;
}

fn activate_row(st: &mut State, i: i32) {
    let act = st.popup.as_ref().and_then(|pp| usize::try_from(i).ok().and_then(|i| pp.items.get(i))).and_then(|r| r.as_ref()).filter(|m| m.enabled).map(|m| m.act);
    if let Some(a) = act {
        st.popup = None;
        st.do_act(a);
    }
}

// ── Pointer ──────────────────────────────────────────────────────────────────

/// The pointer shape at (`mx`, `my`): the I-beam over the file dialog's name
/// fields or the New Album name field, else the arrow (the pointer hand over
/// a dialog's buttons).
pub fn cursor_at(st: &State, mx: i32, my: i32) -> u8 {
    if let Some(d) = st.dialog.as_ref() {
        return if d.is_text_at(mx, my, st.ww, st.wh) { wsproto::CURSOR_TEXT } else { wsproto::CURSOR_ARROW };
    }
    if st.confirm.is_open() {
        return sys::cursor_wire(st.confirm.cursor_hint(mx, my));
    }
    wsproto::CURSOR_ARROW
}

pub fn on_mouse(st: &mut State, kind: u8, mx: i32, my: i32, btn: u8) -> bool {
    let moved = st.mouse != (mx, my);
    st.mouse = (mx, my);
    if let Some(d) = st.dialog.as_mut() {
        let (ww, wh) = (st.ww, st.wh);
        let o = d.on_mouse_mods(kind, mx, my, ww, wh, st.mods & sys::KMOD_SHIFT != 0);
        return st.apply_outcome(o);
    }
    if st.confirm.is_open() {
        let r = if kind == wsproto::MOUSE_PRESS {
            // Shift+click in the album-name field extends its selection.
            st.confirm.press_at(mx, my, st.mods & sys::KMOD_SHIFT != 0)
        } else {
            st.confirm.on_event(&EventCtx::from_ws_mouse(kind, mx, my, btn))
        };
        return match r {
            WidgetEvent::Selected(i) => {
                st.confirm.close();
                st.on_confirm(i);
                true
            }
            WidgetEvent::None => false,
            _ => true,
        };
    }
    if st.slide.is_some() {
        return slide_mouse(st, kind, mx, my);
    }
    if st.popup.is_some() {
        return popup_mouse(st, kind, mx, my);
    }
    match kind {
        wsproto::MOUSE_MOVE => {
            let left = btn & wsproto::MOUSE_LEFT != 0;
            if left && drag_move(st, mx, my) {
                return true;
            }
            moved && hover(st, mx, my)
        }
        wsproto::MOUSE_PRESS => {
            st.tip_shown = false;
            st.tip_since = i64::MAX / 2;
            press(st, mx, my)
        }
        wsproto::MOUSE_RELEASE => release(st),
        wsproto::MOUSE_AUX_PRESS if btn & wsproto::MOUSE_RIGHT != 0 || btn == 0 => right_press(st, mx, my),
        _ => false,
    }
}

fn slide_mouse(st: &mut State, kind: u8, mx: i32, my: i32) -> bool {
    let now = sys::vdso_uptime_ms();
    if let Some(s) = st.slide.as_mut() {
        s.chrome_until = now + SLIDE_CHROME_MS;
    }
    if kind != wsproto::MOUSE_PRESS {
        return kind == wsproto::MOUSE_MOVE;
    }
    let btns = st.slide.as_ref().map(|s| s.btns).unwrap_or_default();
    match btns.iter().position(|r| r.contains(mx, my)) {
        Some(0) => st.slide_step(-1),
        Some(1) => st.slide_toggle(),
        Some(2) => st.slide_step(1),
        Some(_) => st.end_slideshow(),
        None => {}
    }
    true
}

fn title_at(st: &State, mx: i32, my: i32) -> i32 {
    st.titles.iter().position(|r| r.contains(mx, my)).map_or(-1, |i| i as i32)
}

fn popup_mouse(st: &mut State, kind: u8, mx: i32, my: i32) -> bool {
    let Some(pp) = st.popup.as_ref() else { return false };
    let row = menu_style::row_at_of(pp.card.wr(), pp.items.iter().map(|r| r.is_none()), mx, my).map_or(-1, |i| i as i32);
    let bar = pp.bar;
    match kind {
        wsproto::MOUSE_MOVE => {
            // Sliding across the menu bar switches menus.
            if let Some(b) = bar {
                let t = title_at(st, mx, my);
                if t >= 0 && t as usize != b {
                    open_bar_menu(st, t as usize, false);
                    return true;
                }
            }
            let pp = st.popup.as_mut().unwrap();
            if pp.hover != row {
                pp.hover = row;
                return true;
            }
            false
        }
        wsproto::MOUSE_PRESS | wsproto::MOUSE_AUX_PRESS => {
            if row >= 0 {
                if kind == wsproto::MOUSE_PRESS {
                    activate_row(st, row);
                }
                return true;
            }
            let t = title_at(st, mx, my);
            if t >= 0 && kind == wsproto::MOUSE_PRESS {
                if bar == Some(t as usize) {
                    st.popup = None;
                } else {
                    open_bar_menu(st, t as usize, false);
                }
                return true;
            }
            if st.popup.as_ref().map_or(false, |p| p.card.contains(mx, my)) {
                return false;
            }
            st.popup = None;
            // A right-click elsewhere opens a new context menu there.
            if kind == wsproto::MOUSE_AUX_PRESS {
                right_press(st, mx, my);
            }
            true
        }
        _ => false,
    }
}

/// Update hover state. True when anything visible changed.
fn hover(st: &mut State, mx: i32, my: i32) -> bool {
    let mut dirty = false;
    let t = title_at(st, mx, my);
    if t != st.title_hover {
        st.title_hover = t;
        dirty = true;
    }
    let tool = st.tools.iter().find(|(_, r)| r.contains(mx, my)).map(|&(t, _)| t);
    if tool != st.tool_hover {
        st.tool_hover = tool;
        st.tip_since = sys::vdso_uptime_ms();
        st.tip_shown = false;
        dirty = true;
    }
    let side = st.side.iter().position(|(s, r)| !matches!(s, Side::Header(_)) && r.contains(mx, my));
    if side != st.side_hover {
        st.side_hover = side;
        dirty = true;
    }
    if st.viewer.is_some() {
        let b = st.banner.iter().find(|(_, r)| r.contains(mx, my)).map(|&(b, _)| b);
        st.banner_hover = b;
        // Nav arrows / filmstrip hover follow the pointer.
        let _ = dirty;
        return true;
    } else {
        let h = st.item_at(mx, my);
        if h != st.hover {
            st.hover = h;
            dirty = true;
        }
    }
    dirty
}

fn slider_set(st: &mut State, mx: i32) {
    let r = st.slider;
    let span = (r.w - 8 - 14).max(1);
    let off = if is_rtl() { r.x + r.w - 4 - 7 - mx } else { mx - (r.x + 4 + 7) };
    let f = off.clamp(0, span) as f32 / span as f32;
    let t = TILE_MIN + (f * (TILE_MAX - TILE_MIN) as f32) as i32;
    st.set_tile(t);
}

fn drag_move(st: &mut State, mx: i32, my: i32) -> bool {
    match st.drag {
        Drag::Slider => {
            slider_set(st, mx);
            return true;
        }
        Drag::Scrollbar(grab) => {
            if let Some((track, thumb)) = st.scrollbar() {
                let room = (track.h - thumb.h).max(1);
                let pos = (my - grab - track.y).clamp(0, room);
                let s = (pos as i64 * st.max_scroll() as i64 / room as i64) as i32;
                st.scroll_to = s;
                st.scroll = s as f32;
            }
            return true;
        }
        Drag::None => {}
    }
    let s = us();
    let vr = st.view_rect();
    if let Some(v) = st.viewer.as_mut() {
        if let Some((x0, y0, px, py)) = v.drag {
            v.pan = (px + ((mx - x0) * s) as f32, py + ((my - y0) * s) as f32);
            v.clamp_pan(vr.w * s, vr.h * s, s);
            return true;
        }
        return false;
    }
    if st.band.is_some() {
        let c = st.content();
        // Auto-scroll while the band reaches past the edges.
        if my < c.y + 8 {
            st.scroll_to -= 24;
        } else if my > c.y + c.h - 8 {
            st.scroll_to += 24;
        }
        st.clamp_scroll();
        st.scroll = st.scroll_to as f32;
        let p = st.to_content(mx, my.clamp(c.y, c.y + c.h));
        let b = st.band.as_mut().unwrap();
        b.b = p;
        let (a, bb) = (b.a, b.b);
        let base = b.base.clone();
        let hits = st.grid.items_in(a.0, a.1, bb.0, bb.1);
        st.sel = base;
        st.sel.resize(st.view.len(), false);
        for i in hits {
            if i < st.sel.len() {
                st.sel[i] = true;
            }
        }
        return true;
    }
    false
}

fn press(st: &mut State, mx: i32, my: i32) -> bool {
    let now = sys::vdso_uptime_ms();
    // Menu titles.
    let t = title_at(st, mx, my);
    if t >= 0 {
        open_bar_menu(st, t as usize, false);
        return true;
    }
    // Toolbar.
    if let Some(&(tool, _)) = st.tools.iter().find(|(_, r)| r.contains(mx, my)) {
        if !crate::ui::tool_enabled(st, tool) {
            return false;
        }
        match tool {
            Tool::Back => st.close_viewer(),
            Tool::Import => st.do_act(Act::Import),
            Tool::Slideshow => st.do_act(Act::Slideshow),
            Tool::ZoomOut => st.zoom_step(false),
            Tool::ZoomIn => st.zoom_step(true),
            Tool::Slider => {
                st.drag = Drag::Slider;
                slider_set(st, mx);
            }
            Tool::EmptyTrash => st.do_act(Act::EmptyTrash),
            Tool::Restore => st.do_act(Act::Restore),
            Tool::DeleteForever => st.do_act(Act::DeleteForever),
            Tool::Fav => st.do_act(Act::ToggleFav),
            Tool::RotL => st.do_act(Act::RotL),
            Tool::RotR => st.do_act(Act::RotR),
            Tool::Info => st.do_act(Act::ToggleInfo),
            Tool::Trash => st.do_act(Act::Trash),
        }
        return true;
    }
    if my < top_h() {
        return false;
    }
    if st.viewer.is_some() {
        return viewer_press(st, mx, my, now);
    }
    // Sidebar.
    if let Some((side, _)) = st.side.iter().find(|(s, r)| !matches!(s, Side::Header(_)) && r.contains(mx, my)).cloned() {
        match side {
            Side::Item(src) => st.set_source(src),
            Side::NewAlbum => st.do_act(Act::NewAlbum),
            Side::Header(_) => {}
        }
        return true;
    }
    let c = st.content();
    if !c.contains(mx, my) {
        return false;
    }
    // Scrollbar.
    if let Some((track, thumb)) = st.scrollbar() {
        if track.contains(mx, my) {
            if thumb.contains(mx, my) {
                st.drag = Drag::Scrollbar(my - thumb.y);
            } else {
                // Page toward the click.
                let h = c.h - 40;
                st.scroll_to += if my < thumb.y { -h } else { h };
                st.clamp_scroll();
            }
            return true;
        }
    }
    let ctrl = st.mods & sys::KMOD_CTRL != 0;
    let shift = st.mods & sys::KMOD_SHIFT != 0;
    match st.item_at(mx, my) {
        Some(i) => {
            if !ctrl && !shift && st.last_click.1 == i && now - st.last_click.0 <= DOUBLE_CLICK_MS {
                st.last_click = (0, usize::MAX);
                st.open_viewer(i);
                return true;
            }
            st.last_click = (now, i);
            if shift {
                st.select_range(i, ctrl);
            } else if ctrl {
                if let Some(s) = st.sel.get_mut(i) {
                    *s = !*s;
                }
                st.anchor = Some(i);
                st.focus = Some(i);
            } else {
                st.select_only(i);
            }
        }
        None => {
            // Empty space: start a rubber band.
            let base = if ctrl || shift { st.sel.clone() } else { alloc::vec![false; st.view.len()] };
            st.sel = base.clone();
            let p = st.to_content(mx, my);
            st.band = Some(Band { a: p, b: p, base });
            st.last_click = (0, usize::MAX);
        }
    }
    true
}

fn viewer_press(st: &mut State, mx: i32, my: i32, now: i64) -> bool {
    if st.nav_prev.w > 0 && st.nav_prev.contains(mx, my) {
        st.step_viewer(-1);
        return true;
    }
    if st.nav_next.w > 0 && st.nav_next.contains(mx, my) {
        st.step_viewer(1);
        return true;
    }
    if let Some(&(b, _)) = st.banner.iter().find(|(_, r)| r.contains(mx, my)) {
        match b {
            Ban::Revert => st.revert_rotation(),
            Ban::Copy => st.save_rotation(false),
            Ban::Replace => st.ask_replace(),
        }
        return true;
    }
    if st.gif_pill.w > 0 && st.gif_pill.contains(mx, my) {
        if let Some(v) = st.viewer.as_mut() {
            v.toggle_play();
        }
        return true;
    }
    if let Some(&(i, _)) = st.film.iter().find(|(_, r)| r.contains(mx, my)) {
        if st.viewer.as_ref().map_or(true, |v| v.idx != i) {
            st.open_viewer(i);
        }
        return true;
    }
    let vr = st.view_rect();
    if vr.contains(mx, my) {
        let idx = st.viewer.as_ref().map_or(usize::MAX, |v| v.idx);
        if st.last_click.1 == idx && now - st.last_click.0 <= DOUBLE_CLICK_MS {
            st.last_click = (0, usize::MAX);
            // Double-click: fit ↔ actual size, around the pointer.
            let s = us();
            if st.viewer.as_ref().map_or(false, |v| v.zoom > 1.0) {
                actual_size(st);
            } else if let Some(v) = st.viewer.as_mut() {
                let fit = v.fit(vr.w * s, vr.h * s, s);
                let target = (1.0 / fit).max(2.0);
                v.zoom_at(target, mx * s, my * s, (vr.x * s, vr.y * s, vr.w * s, vr.h * s), s);
            }
            return true;
        }
        st.last_click = (now, idx);
        if let Some(v) = st.viewer.as_mut() {
            if v.zoom > 1.0 {
                v.drag = Some((mx, my, v.pan.0, v.pan.1));
            }
        }
        return true;
    }
    false
}

fn release(st: &mut State) -> bool {
    let mut dirty = st.drag != Drag::None || st.band.is_some();
    st.drag = Drag::None;
    if st.band.take().is_some() {
        let sel = st.selected();
        st.focus = sel.first().copied().or(st.focus);
        st.anchor = st.focus;
    }
    if let Some(v) = st.viewer.as_mut() {
        if v.drag.take().is_some() {
            dirty = true;
        }
    }
    dirty
}

fn right_press(st: &mut State, mx: i32, my: i32) -> bool {
    if my < top_h() {
        return false;
    }
    if st.viewer.is_some() {
        if st.view_rect().contains(mx, my) {
            open_context(st, mx, my);
            return true;
        }
        return false;
    }
    if !st.content().contains(mx, my) {
        return false;
    }
    match st.item_at(mx, my) {
        Some(i) => {
            if st.sel.get(i) != Some(&true) {
                st.select_only(i);
            }
            st.focus = Some(i);
        }
        None => st.select_none(),
    }
    open_context(st, mx, my);
    true
}

// ── Wheel ────────────────────────────────────────────────────────────────────

pub fn on_scroll(st: &mut State, mx: i32, my: i32, delta: i16) -> bool {
    if let Some(d) = st.dialog.as_mut() {
        return d.on_scroll(delta);
    }
    if st.confirm.is_open() || st.popup.is_some() {
        return false;
    }
    if st.slide.is_some() {
        st.slide_step(if delta > 0 { -1 } else { 1 });
        return true;
    }
    let s = us();
    if st.viewer.is_some() {
        let vr = st.view_rect();
        if !vr.contains(mx, my) {
            // Over the filmstrip: browse.
            if st.film_rect().contains(mx, my) {
                st.step_viewer(if delta > 0 { -1 } else { 1 });
                return true;
            }
            return false;
        }
        let f = if delta > 0 { 1.2f32 } else { 1.0 / 1.2 };
        let mut f2 = 1.0f32;
        for _ in 0..delta.unsigned_abs().min(4) {
            f2 *= f;
        }
        if let Some(v) = st.viewer.as_mut() {
            v.zoom_at(f2, mx * s, my * s, (vr.x * s, vr.y * s, vr.w * s, vr.h * s), s);
        }
        return true;
    }
    if st.mods & sys::KMOD_CTRL != 0 {
        st.zoom_step(delta > 0);
        return true;
    }
    if st.side.iter().any(|(_, r)| r.contains(mx, my)) {
        return false;
    }
    st.scroll_to -= delta as i32 * WHEEL_STEP;
    st.clamp_scroll();
    true
}

// ── Drag and drop ────────────────────────────────────────────────────────────

fn drop_target(st: &State, x: i32, y: i32) -> Option<Option<usize>> {
    if st.slide.is_some() || st.source == Source::Trash {
        return None;
    }
    if let Some(i) = st.side.iter().position(|(s, r)| matches!(s, Side::Item(Source::Album(_))) && r.contains(x, y)) {
        return Some(Some(i));
    }
    if st.viewer.is_none() && st.content().contains(x, y) {
        return Some(None);
    }
    None
}

pub fn on_dnd_over(st: &mut State, x: i32, y: i32) -> bool {
    let t = drop_target(st, x, y);
    if t != st.dnd_over {
        st.dnd_over = t;
        return true;
    }
    false
}

pub fn on_dnd_leave(st: &mut State) -> bool {
    st.dnd_over.take().is_some()
}

pub fn on_dnd_drop(st: &mut State, x: i32, y: i32, paths: Vec<String>) -> bool {
    let target = drop_target(st, x, y).or(if st.viewer.is_some() && st.source != Source::Trash { Some(None) } else { None });
    st.dnd_over = None;
    if st.modal() || paths.is_empty() {
        return true;
    }
    let dir = match target {
        Some(Some(i)) => match st.side.get(i) {
            Some((Side::Item(Source::Album(p)), _)) => p.clone(),
            _ => st.import_target(),
        },
        Some(None) => st.import_target(),
        None => return true,
    };
    st.viewer = None;
    st.import_paths(&paths, &dir);
    true
}

// ── Tick ─────────────────────────────────────────────────────────────────────

pub fn tick(st: &mut State, now: i64) -> bool {
    let mut dirty = false;
    if let Some(o) = st.dialog.as_mut().map(|d| d.tick()) {
        if st.apply_outcome(o) {
            dirty = true;
        }
    }
    if let Some(v) = st.viewer.as_mut() {
        if !v.need_load && v.advance(now) {
            dirty = true;
        }
    }
    if st.tick_slideshow(now) {
        dirty = true;
    }
    if let Some(s) = st.slide.as_ref() {
        // Hide the controls once their time is up.
        let vis = now < s.chrome_until || !s.playing;
        let drawn = s.btns[0].w > 0;
        if vis != drawn {
            dirty = true;
        }
    }
    if let Some((_, until)) = st.toast.as_ref() {
        if now >= *until {
            st.toast = None;
            dirty = true;
        }
    }
    if st.tool_hover.is_some() && !st.tip_shown && st.popup.is_none() && !st.modal() && now - st.tip_since >= TIP_DELAY_MS {
        st.tip_shown = true;
        dirty = true;
    }
    if st.step_scroll() {
        // Keep the hovered tile under a still pointer.
        if st.viewer.is_none() {
            let (mx, my) = st.mouse;
            st.hover = st.item_at(mx, my);
        }
        dirty = true;
    }
    dirty
}
