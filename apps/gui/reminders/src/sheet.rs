//! The detail sheet: a modal card over the window to edit one reminder —
//! title, notes, due date + time (toolkit DatePicker / TimePicker),
//! priority, list — with Delete / Cancel / Done. Clicking outside the card
//! or closing the window keeps the edits (like Done); Esc / Cancel drops
//! them.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::canvas::Canvas;
use mikro_gui::i18n::tr;
use mikro_gui::pim::reminders::{self as store, Reminder};
use mikro_gui::sys;
use mikro_gui::widget::{self, DatePicker, DrawCtx, Dropdown, EventCtx, Rect, TextArea, TextAreaStyle, TextInput, TimePicker, Widget};
use mikro_gui::wsproto;

use crate::view::{self, th, Pen, ACCENT, CARD, DANGER, FG, HOVER, MUTED};
use crate::{ds, Clock, State};

pub enum Out {
    /// Stay open (`true` = repaint).
    Keep(bool),
    /// Close without saving.
    Close,
    /// Save and close.
    Save,
    /// Delete the reminder and close.
    Delete,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SHit {
    None,
    Due,
    Prio(u8),
    Delete,
    Cancel,
    Done,
}

struct Geo {
    card: Rect,
    title: Rect,
    notes: Rect,
    due_y: i32,
    switch: Rect,
    date: Rect,
    time: Rect,
    prio_y: i32,
    prio: [Rect; 4],
    list_y: i32,
    list: Rect,
    del: Rect,
    cancel: Rect,
    done: Rect,
    row_h: i32,
    ix: i32,
}

pub struct Sheet {
    base: Reminder,
    title: Box<TextInput>,
    notes: Box<TextArea>,
    has_due: bool,
    date: Box<DatePicker>,
    time: Box<TimePicker>,
    priority: u8,
    list: Box<Dropdown>,
    /// List names behind the dropdown ("" = the default list first).
    names: Vec<String>,
    hover: SHit,
}

const PRIO_KEYS: [&str; 4] = ["rem.prio_none", "rem.prio_low", "rem.prio_medium", "rem.prio_high"];

fn list_options(names: &[String]) -> Vec<String> {
    names.iter().map(|n| crate::list_title(n)).collect()
}

impl Sheet {
    pub fn new(r: &Reminder, lists: &[String], clock: &Clock) -> Sheet {
        let mut title = TextInput::new(tr("rem.title"));
        title.set_text(&r.title);
        title.set_focus(true);
        let mut notes = TextArea::new();
        notes.wrap = true;
        notes.placeholder = String::from(tr("rem.notes"));
        notes.set_text(&r.notes);
        let due = if r.due != 0 { r.due } else { clock.now() + 3600 };
        let d = clock.local(due);
        let (h, m) = if r.due != 0 { (d.hour as i32, d.minute as i32) } else { (d.hour as i32, 0) };
        let mut names: Vec<String> = alloc::vec![String::new()];
        names.extend(lists.iter().cloned());
        if !names.iter().any(|n| *n == r.list) {
            names.push(r.list.clone());
        }
        let sel = names.iter().position(|n| *n == r.list).unwrap_or(0);
        let opts = list_options(&names);
        let refs: Vec<&str> = opts.iter().map(|s| s.as_str()).collect();
        Sheet {
            base: r.clone(),
            title,
            notes,
            has_due: r.due != 0,
            date: DatePicker::new(d.year, d.month as u32, d.day as u32),
            time: TimePicker::new(h, m),
            priority: r.priority.min(3),
            list: Dropdown::new(&refs, sel),
            names,
            hover: SHit::None,
        }
    }

    pub fn id(&self) -> u32 {
        self.base.id
    }

    /// The UI language changed: re-translate the dropdown / placeholders.
    pub fn relabel(&mut self, _lists: &[String]) {
        let sel = self.list.selected;
        let opts = list_options(&self.names);
        let refs: Vec<&str> = opts.iter().map(|s| s.as_str()).collect();
        self.list = Dropdown::new(&refs, sel);
        self.notes.placeholder = String::from(tr("rem.notes"));
        self.title.set_placeholder(tr("rem.title"));
    }

    /// Is (mx, my) over the title field or the notes text (I-beam pointer)?
    pub fn text_at(&self, mx: i32, my: i32) -> bool {
        if self.list.overlay_active() || (self.has_due && self.date.overlay_active()) {
            return false;
        }
        self.title.bounds.contains(mx, my) || self.notes.cursor_hint(mx, my) == widget::CursorKind::Text
    }

    fn geo(&self, st: &State) -> Geo {
        let cw = 500.min(st.vw - 32).max(320);
        let field_h = 36.max(th(16) + 16);
        let notes_h = 92.max(th(15) * 3 + 30);
        let row_h = 34.max(th(14) + 16);
        let btn_h = 34.max(th(14) + 16);
        let h = 22 + field_h + 10 + notes_h + 16 + row_h + if self.has_due { 8 + field_h } else { 0 } + 14 + row_h + 14 + field_h + 24 + btn_h + 20;
        let x = (st.vw - cw) / 2;
        let y = ((st.vh - h) / 2).max(8);
        let (ix, iw) = (x + 22, cw - 44);
        let label_w = 116.min(iw / 3);
        let cx = ix + label_w;
        let cwid = iw - label_w;
        let mut yy = y + 22;
        let title = Rect::new(ix, yy, iw as u32, field_h as u32);
        yy += field_h + 10;
        let notes = Rect::new(ix, yy, iw as u32, notes_h as u32);
        yy += notes_h + 16;
        let due_y = yy;
        let switch = Rect::new(ix + iw - 46, yy + (row_h - 26) / 2, 46, 26);
        yy += row_h;
        let (mut date, mut time) = (Rect::new(0, 0, 0, 0), Rect::new(0, 0, 0, 0));
        if self.has_due {
            yy += 8;
            let dw = 170.min(cwid / 2 - 6);
            date = Rect::new(cx, yy, dw.max(60) as u32, field_h as u32);
            time = Rect::new(cx + dw + 12, yy, (cwid - dw - 12).clamp(60, 170) as u32, field_h as u32);
            yy += field_h;
        }
        yy += 14;
        let prio_y = yy;
        let sw = cwid / 4;
        let prio = core::array::from_fn(|i| Rect::new(cx + i as i32 * sw, yy, sw as u32, row_h as u32));
        yy += row_h + 14;
        let list_y = yy;
        let list = Rect::new(cx, yy, cwid.min(260) as u32, field_h as u32);
        yy += field_h + 24;
        let bw = 104.min(iw / 3 - 8);
        let del = Rect::new(ix, yy, bw as u32, btn_h as u32);
        let done = Rect::new(ix + iw - bw, yy, bw as u32, btn_h as u32);
        let cancel = Rect::new(ix + iw - 2 * bw - 10, yy, bw as u32, btn_h as u32);
        Geo { card: Rect::new(x, y, cw as u32, h as u32), title, notes, due_y, switch, date, time, prio_y, prio, list_y, list, del, cancel, done, row_h, ix }
    }

    /// Give the toolkit widgets their (mirrored) bounds.
    fn place(&mut self, st: &State, g: &Geo) {
        self.title.set_bounds(view::mirror(st, g.title));
        self.notes.set_bounds(view::mirror(st, g.notes));
        self.date.set_bounds(view::mirror(st, g.date));
        self.time.set_bounds(view::mirror(st, g.time));
        self.list.set_bounds(view::mirror(st, g.list));
    }

    fn hit(&self, g: &Geo, x: i32, y: i32) -> SHit {
        let row = Rect::new(g.ix, g.due_y, (g.switch.x + g.switch.w as i32 - g.ix) as u32, g.row_h as u32);
        if row.contains(x, y) {
            return SHit::Due;
        }
        for (i, r) in g.prio.iter().enumerate() {
            if r.contains(x, y) {
                return SHit::Prio(i as u8);
            }
        }
        if self.base.id != 0 && g.del.contains(x, y) {
            return SHit::Delete;
        }
        if g.cancel.contains(x, y) {
            return SHit::Cancel;
        }
        if g.done.contains(x, y) {
            return SHit::Done;
        }
        SHit::None
    }

    fn toggle_due(&mut self, st: &State) {
        self.has_due = !self.has_due;
        if self.has_due && self.base.due == 0 {
            let d = st.clock.local(st.clock.now() + 3600);
            self.date.year = d.year;
            self.date.month = d.month as u32;
            self.date.day = d.day as u32;
            self.time.hour = d.hour as i32;
            self.time.minute = 0;
        }
    }

    /// Close any open popup (dropdown list / calendar) by a click far away.
    fn close_popups(&mut self) -> bool {
        let far = EventCtx::from_ws_mouse(wsproto::MOUSE_PRESS, -10_000, -10_000, wsproto::MOUSE_LEFT);
        let mut any = false;
        if self.list.overlay_active() {
            self.list.on_event(&far);
            any = true;
        }
        if self.date.overlay_active() {
            self.date.on_event(&far);
            any = true;
        }
        any
    }

    pub fn on_mouse(&mut self, st: &State, kind: u8, mx: i32, my: i32, btn: u8) -> Out {
        let g = self.geo(st);
        self.place(st, &g);
        let ev = EventCtx::from_ws_mouse(kind, mx, my, btn);
        // An open popup takes the pointer.
        if self.list.overlay_active() {
            self.list.on_event(&ev);
            return Out::Keep(true);
        }
        if self.has_due && self.date.overlay_active() {
            self.date.on_event(&ev);
            return Out::Keep(true);
        }
        let x = st.rtl_x(mx);
        match kind {
            wsproto::MOUSE_MOVE => {
                let h = self.hit(&g, x, my);
                let mut d = h != self.hover;
                self.hover = h;
                if ev.left_down {
                    self.title.on_event(&ev);
                    self.notes.on_event(&ev);
                    d = true;
                }
                Out::Keep(d)
            }
            wsproto::MOUSE_PRESS => {
                if !g.card.contains(x, my) {
                    return Out::Save;
                }
                // Click places the caret (double = word, triple = all);
                // Shift+click extends the selection.
                self.title.press_at(mx, my, st.mods & sys::KMOD_SHIFT != 0);
                self.notes.on_event(&ev);
                if self.title.has_focus() {
                    self.notes.set_focus(false);
                }
                if self.has_due {
                    self.date.on_event(&ev);
                    self.time.on_event(&ev);
                }
                self.list.on_event(&ev);
                match self.hit(&g, x, my) {
                    SHit::Due => self.toggle_due(st),
                    SHit::Prio(p) => self.priority = p,
                    SHit::Delete => return Out::Delete,
                    SHit::Cancel => return Out::Close,
                    SHit::Done => return Out::Save,
                    SHit::None => {}
                }
                Out::Keep(true)
            }
            _ => {
                self.title.on_event(&ev);
                self.notes.on_event(&ev);
                Out::Keep(true)
            }
        }
    }

    pub fn on_scroll(&mut self, x: i32, y: i32, delta: i32) -> bool {
        if self.notes.bounds.contains(x, y) {
            let ev = EventCtx::wheel_at(x, y, delta);
            self.notes.on_event(&ev);
            return true;
        }
        false
    }

    pub fn on_key(&mut self, _st: &State, k: &sys::KeyEvent) -> Out {
        let ctrl = k.mods & sys::KMOD_CTRL != 0;
        match k.code {
            sys::KEY_ESC => {
                if self.close_popups() {
                    return Out::Keep(true);
                }
                return Out::Close;
            }
            sys::KEY_ENTER if ctrl || !self.notes.has_focus() => {
                self.close_popups();
                return Out::Save;
            }
            sys::KEY_TAB => {
                let to_notes = !self.notes.has_focus();
                self.notes.set_focus(to_notes);
                self.title.set_focus(!to_notes);
                return Out::Keep(true);
            }
            _ => {}
        }
        let mut d = false;
        if self.notes.has_focus() {
            for &b in k.text() {
                d |= self.notes.on_key(b);
            }
        } else {
            if !self.title.has_focus() {
                self.title.set_focus(true);
            }
            // The shared line editor's key path (caret and selection keys,
            // word jumps, Home/End, clipboard, undo, typing).
            d |= self.title.key_event(k) != widget::EditResult::Ignored;
        }
        Out::Keep(d || !k.text().is_empty())
    }

    /// Write the edits (when anything changed) and refresh the app.
    pub fn commit(self, st: &mut State) {
        let mut r = self.base.clone();
        let t = self.title.value().trim();
        if !t.is_empty() {
            r.title = String::from(t);
        }
        r.notes = String::from(self.notes.text().trim_end());
        r.due = if self.has_due {
            st.clock.to_utc(self.date.year, self.date.month, self.date.day, self.time.hour, self.time.minute)
        } else {
            0
        };
        r.priority = self.priority;
        r.list = self.names.get(self.list.selected).cloned().unwrap_or_default();
        if r != self.base {
            if store::save(&mut r) {
                st.reload();
                st.sel = Some(r.id);
                view::reveal(st);
            } else {
                st.save_failed();
            }
        }
    }

    pub fn render(&mut self, canvas: &mut Canvas, st: &State) {
        let g = self.geo(st);
        self.place(st, &g);
        let s = ds();
        // Dim the window: the sheet is modal.
        canvas.fill_rect_alpha(0, 0, (st.vw * s) as u32, (st.vh * s) as u32, 0x5A_10_14_22);
        let c = g.card;
        {
            let dark = mikro_gui::apptheme::dark();
            let mut p = Pen::new(canvas, st.vw);
            p.c.soft_shadow_round(c.x * s, c.y * s, c.w * s as u32, c.h * s as u32, (14 * s) as u32, 6 * s, 14 * s, 60);
            p.rr(c, 14, if dark { 0x3A3E4B } else { 0xE3E5EC });
            p.rr(Rect::new(c.x + 1, c.y + 1, c.w - 2, c.h - 2), 13, CARD());
            let rh = g.row_h;
            // "Remind me on a day" + switch.
            let lab = p.elide(tr("rem.has_due"), 15, g.switch.x - g.ix - 12);
            p.text(g.ix, g.due_y + (rh - th(15)) / 2, &lab, FG(), 15);
            let sw = g.switch;
            let on = self.has_due;
            p.rr(sw, 13, if on { ACCENT() } else { mikro_gui::apptheme::pick(0xD5D9E2, 0x3A3E4B) });
            let kx = if on { sw.x + sw.w as i32 - 13 } else { sw.x + 13 };
            p.circle(kx, sw.y + 13, 10, 0xFFFFFF);
            // Priority: a segmented control.
            let lab = p.elide(tr("rem.priority"), 14, g.prio[0].x - g.ix - 8);
            p.text(g.ix, g.prio_y + (rh - th(14)) / 2, &lab, MUTED(), 14);
            let first = g.prio[0];
            let last = g.prio[3];
            let all = Rect::new(first.x, first.y, (last.x + last.w as i32 - first.x) as u32, first.h);
            p.rr(all, 9, HOVER());
            for (i, r) in g.prio.iter().enumerate() {
                let sel = self.priority as usize == i;
                if sel {
                    p.rr(r.inset(2, 2), 7, ACCENT());
                } else if self.hover == SHit::Prio(i as u8) {
                    p.rr(r.inset(2, 2), 7, mikro_gui::design::mix(HOVER(), FG(), 18));
                }
                let t = p.elide(tr(PRIO_KEYS[i]), 13, r.w as i32 - 8);
                p.text_c(r.x + r.w as i32 / 2, r.y + (r.h as i32 - th(13)) / 2, &t, if sel { 0xFFFFFF } else { FG() }, 13);
            }
            // List.
            let lab = p.elide(tr("rem.list"), 14, g.list.x - g.ix - 8);
            p.text(g.ix, g.list_y + (g.list.h as i32 - th(14)) / 2, &lab, MUTED(), 14);
            // Buttons.
            let btn = |p: &mut Pen, r: Rect, key: &'static str, bg: u32, fg: u32| {
                p.rr(r, 10, bg);
                let t = p.elide(tr(key), 14, r.w as i32 - 12);
                p.text_c(r.x + r.w as i32 / 2, r.y + (r.h as i32 - th(14)) / 2, &t, fg, 14);
            };
            let hov = |h: SHit, base: u32| if self.hover == h { mikro_gui::design::mix(base, FG(), 22) } else { base };
            if self.base.id != 0 {
                btn(&mut p, g.del, "rem.delete", hov(SHit::Delete, HOVER()), DANGER());
            }
            btn(&mut p, g.cancel, "rem.cancel", hov(SHit::Cancel, HOVER()), FG());
            let done_bg = if self.hover == SHit::Done { mikro_gui::design::mix(ACCENT(), 0xFFFFFF, 24) } else { ACCENT() };
            btn(&mut p, g.done, "rem.done", done_bg, 0xFFFFFF);
        }
        let theme = mikro_gui::apptheme::theme();
        let style = TextAreaStyle::from_theme(&theme);
        self.notes.style = style;
        widget::with_scale(canvas, s, |cv| {
            let mut ctx = DrawCtx { canvas: cv, theme: &theme };
            self.title.draw(&mut ctx);
            self.notes.draw(&mut ctx);
            if self.has_due {
                self.date.draw(&mut ctx);
                self.time.draw(&mut ctx);
            }
            self.list.draw(&mut ctx);
            // Popups last, over everything.
            if self.has_due {
                self.date.draw_overlay(&mut ctx);
            }
            self.list.draw_overlay(&mut ctx);
        });
    }
}
