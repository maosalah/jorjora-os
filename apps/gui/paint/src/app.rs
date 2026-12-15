//! Editor state and behaviour: the document (one ARGB raster + undo history),
//! gestures (tools on the canvas), selections and the floating selection,
//! the text session, commands (menus / shortcuts), files, and damage
//! bookkeeping.
//!
//! Gestures are "sessions": the first edit snapshots the image into `snap`,
//! every frame recomposites from that snapshot over the changed rect, and the
//! end of the gesture records one undo patch covering everything it touched.
//! A floating selection and a text block are sessions too, which is why a
//! move / text edit is a single undo step however long it lasted.
//!
//! Damage is tracked in device pixels: `Damage::view` rects take the fast
//! path (compose straight into the shared surface), `Damage::rects` repaint
//! chrome + overlays clipped to the rect, `Damage::full` repaints everything.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::filters;
use crate::form::{Form, FormEv, FormKind};
use crate::history::{History, Patch};
use crate::io::{self, Fmt};
use crate::menu::Cmd;
use crate::picker::{Part, Picker};
use crate::raster::{self, IRect, Kernel, ShapeKind, ShapeStyle};
use crate::texttool::{TextRaster, TextSess};
use crate::tools::{self, Opts, Sl, Tool};
use crate::ui::{self, Hit, Section};
use crate::view::{self, Ring, View, Q};
use mikro_gui::filedialog::{FileDialog, Outcome};
use mikro_gui::i18n::{is_rtl, tr, trf};
use mikro_gui::sys;
use mikro_gui::image;
use mikro_gui::widget::{self, Dialog, Widget};
use mikro_gui::wsproto as ws;

/// Undo memory budget (undo + redo stacks).
const UNDO_BUDGET: usize = 32 * 1024 * 1024;
const DEFAULT_W: i32 = 800;
const DEFAULT_H: i32 = 600;

/// A lifted / pasted block of pixels being moved over the image.
pub struct Float {
    /// Current position and size (image px; may hang off the image).
    pub r: IRect,
    pub px: Vec<u32>,
    /// Where it was lifted from (cleared to transparent), or empty for a
    /// paste / copy-move.
    pub hole: IRect,
}

/// What to do once the unsaved-changes prompt (and any save) resolves.
#[derive(Clone, PartialEq, Eq)]
pub enum After {
    New,
    Open,
    OpenPath(String),
    Exit,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Drag {
    None,
    Paint { last: (i32, i32), color: u32, erase: bool, opacity: u32 },
    Line { a: (i32, i32), b: (i32, i32), color: u32, bbox: IRect },
    Shape { a: (i32, i32), b: (i32, i32), stroke: u32, fill: u32, bbox: IRect },
    Pick { primary: bool },
    Select { a: (i32, i32), moved: bool },
    MoveFloat { grab: (i32, i32) },
    Pan { start: (i32, i32), org: (i32, i32) },
    Slider(Sl),
    Picker(Part),
    /// Selecting text in the text block.
    TextSel,
}

#[derive(Default)]
pub struct Damage {
    pub full: bool,
    /// Device rects repainted with chrome + overlays (clipped).
    pub rects: Vec<IRect>,
    /// Device rects of the viewport only (fast path).
    pub view: Vec<IRect>,
}

impl Damage {
    pub fn any(&self) -> bool {
        self.full || !self.rects.is_empty() || !self.view.is_empty()
    }
}

pub struct App {
    // ── document ──
    pub w: i32,
    pub h: i32,
    pub px: Vec<u32>,
    pub snap: Vec<u32>,
    pub mask: Vec<u8>,
    pub hist: History,
    /// Touched rect of the gesture in progress (Some = a session is open).
    pub sess: Option<IRect>,
    pub sel: Option<IRect>,
    pub float: Option<Float>,
    pub text: Option<TextSess>,
    /// Paint's own copy of the last Copy / Cut (exact pixels; the fallback
    /// when the system clipboard holds text or nothing).
    pub clip: Option<(i32, i32, Vec<u32>)>,
    /// System clipboard serial right after our last copy: while it still
    /// matches, the image clipboard holds exactly `clip` (no PNG decode).
    clip_serial: u64,
    pub modified: bool,
    pub path: Option<String>,
    pub suggest: String,
    pub jpeg_q: u8,
    jpeg_asked: bool,
    pending_save: Option<String>,
    // ── tools ──
    pub tool: Tool,
    pub prim: u32,
    pub sec: u32,
    pub recent: Vec<u32>,
    pub o: Opts,
    kernel: Option<Kernel>,
    rows: (Vec<i32>, Vec<i32>),
    pub text_raster: TextRaster,
    // ── gesture ──
    pub drag: Drag,
    pub slider_drag: Option<Sl>,
    /// The current drag was started with the left button.
    drag_left: bool,
    pub space: bool,
    pub shift: bool,
    pub ctrl: bool,
    // ── view ──
    pub view: View,
    pub mouse: (i32, i32),
    pub mouse_dev: (i32, i32),
    pub cursor_img: Option<(i32, i32)>,
    pub ring: Option<Ring>,
    pub cursor_shape: u8,
    // ── chrome / modals ──
    pub hits: [Vec<(IRect, Hit)>; 4],
    pub hover: Option<Hit>,
    pub menu: Option<usize>,
    pub menu_hover: Option<usize>,
    pub menu_card: IRect,
    pub menu_items: Vec<Option<IRect>>,
    pub picker: Option<Picker>,
    pub form: Option<Form>,
    form_rect: IRect,
    pub dialog: Option<FileDialog>,
    pub confirm: Box<Dialog>,
    pub after: Option<After>,
    pub want_exit: bool,
    pub tip_since: i64,
    pub tip_shown: bool,
    pub overlay_dirty: bool,
    pub dnd_over: bool,
    pub status: (&'static str, Option<String>),
    // ── window ──
    pub ww: i32,
    pub wh: i32,
    pub u: i32,
    pub dmg: Damage,
}

fn div_round(a: i64, b: i64) -> i64 {
    (a + b / 2) / b
}

impl App {
    pub fn new(ww: i32, wh: i32, u: i32) -> App {
        let mut app = App {
            w: DEFAULT_W,
            h: DEFAULT_H,
            px: alloc::vec![0xFFFF_FFFFu32; (DEFAULT_W * DEFAULT_H) as usize],
            snap: Vec::new(),
            mask: Vec::new(),
            hist: History::new(UNDO_BUDGET),
            sess: None,
            sel: None,
            float: None,
            text: None,
            clip: None,
            clip_serial: u64::MAX,
            modified: false,
            path: None,
            suggest: String::from("untitled.png"),
            jpeg_q: 90,
            jpeg_asked: false,
            pending_save: None,
            tool: Tool::Brush,
            prim: 0xFF00_0000,
            sec: 0xFFFF_FFFF,
            recent: Vec::new(),
            o: Opts::new(),
            kernel: None,
            rows: (Vec::new(), Vec::new()),
            text_raster: TextRaster::new(),
            drag: Drag::None,
            slider_drag: None,
            drag_left: false,
            space: false,
            shift: false,
            ctrl: false,
            view: View::new(),
            mouse: (0, 0),
            mouse_dev: (0, 0),
            cursor_img: None,
            ring: None,
            cursor_shape: ws::CURSOR_ARROW,
            hits: [Vec::new(), Vec::new(), Vec::new(), Vec::new()],
            hover: None,
            menu: None,
            menu_hover: None,
            menu_card: IRect::EMPTY,
            menu_items: Vec::new(),
            picker: None,
            form: None,
            form_rect: IRect::EMPTY,
            dialog: None,
            confirm: Dialog::new("", "", &[tr("common.ok")]),
            after: None,
            want_exit: false,
            tip_since: 0,
            tip_shown: false,
            overlay_dirty: false,
            dnd_over: false,
            status: ("paint.ready", None),
            ww,
            wh,
            u,
            dmg: Damage::default(),
        };
        app.relayout(ww, wh, u);
        app.fit_initial();
        app
    }

    // ── Damage ───────────────────────────────────────────────────────────────

    pub fn full(&mut self) {
        self.dmg.full = true;
    }
    pub fn dirty_section(&mut self, s: Section) {
        let r = ui::section_rect(s, self.ww, self.wh);
        let u = self.u;
        self.dmg.rects.push(IRect::new(r.x * u, r.y * u, r.w * u, r.h * u));
    }
    /// Repaint the device rect of image rect `r` (unclipped to the image, so
    /// selection ants hanging off it are covered too).
    pub fn dirty_img(&mut self, r: IRect) {
        let d = self.view.dev_rect(r.inflate(1));
        if !d.is_empty() {
            self.dmg.view.push(d);
        }
    }
    pub fn dirty_view(&mut self) {
        let vr = self.view.vr;
        self.dmg.view.push(vr);
    }
    fn dirty_ants(&mut self, r: Option<IRect>) {
        if let Some(r) = r {
            let mut v = Vec::new();
            view::ants_damage(&self.view, r, &mut v);
            self.dmg.view.extend(v);
        }
    }
    fn dirty_hit(&mut self, h: Option<Hit>) {
        let Some(h) = h else { return };
        if let Hit::Menu(_) = h {
            self.dirty_section(Section::Top);
            return;
        }
        for s in [Section::Top, Section::Rail, Section::Palette, Section::Status] {
            if self.hits[s as usize].iter().any(|(_, x)| *x == h) {
                self.dirty_section(s);
            }
        }
    }

    pub fn set_status(&mut self, key: &'static str, arg: Option<&str>) {
        self.status = (key, arg.map(String::from));
        self.dirty_section(Section::Status);
    }
    pub fn status_text(&self) -> String {
        match &self.status.1 {
            Some(a) => trf(self.status.0, a),
            None => String::from(tr(self.status.0)),
        }
    }
    fn set_modified(&mut self) {
        if !self.modified {
            self.modified = true;
            self.dirty_section(Section::Top);
        }
    }

    // ── Layout / view ────────────────────────────────────────────────────────

    pub fn relayout(&mut self, ww: i32, wh: i32, u: i32) {
        self.ww = ww;
        self.wh = wh;
        self.u = u.max(1);
        let v = ui::view_rect(ww, wh);
        let old_u = self.view.u;
        // Keep the image's device position proportional across a scale change.
        if old_u != self.u && old_u > 0 {
            self.view.ox = self.view.ox * self.u / old_u;
            self.view.oy = self.view.oy * self.u / old_u;
        }
        self.view.u = self.u;
        self.view.vr = IRect::new(v.x * self.u, v.y * self.u, v.w * self.u, v.h * self.u);
        self.view.clamp_pan(self.w, self.h);
        if let Some(p) = self.picker.as_mut() {
            p.relayout(ww, wh);
        }
        self.ring = None;
        self.overlay_dirty = true;
        self.full();
    }

    /// Zoom to fit (never above 100 %) and centre.
    pub fn fit_initial(&mut self) {
        self.view.zoom = self.view.fit_zoom(self.w, self.h).min(Q);
        self.view.clamp_pan(self.w, self.h);
    }

    fn zoom_to(&mut self, z: u32, anchor: Option<(i32, i32)>) {
        let (ax, ay) = anchor.unwrap_or((self.view.vr.x + self.view.vr.w / 2, self.view.vr.y + self.view.vr.h / 2));
        self.view.zoom_at(z, ax, ay, self.w, self.h);
        self.ring = None;
        self.dirty_view();
        self.dirty_section(Section::Status);
    }

    pub fn img_rect(&self) -> IRect {
        IRect::new(0, 0, self.w, self.h)
    }

    /// Where painting may happen: the selection, else the whole image.
    fn paint_clip(&self) -> IRect {
        match self.sel {
            Some(s) => s.intersect(self.img_rect()),
            None => self.img_rect(),
        }
    }

    pub fn shown_name(&self) -> String {
        if self.path.is_none() && self.suggest == "untitled.png" {
            String::from(tr("fd.untitled"))
        } else {
            self.doc_name()
        }
    }
    pub fn doc_name(&self) -> String {
        match self.path.as_deref() {
            Some(p) => String::from(io::base(p)),
            None => self.suggest.clone(),
        }
    }

    pub fn modal(&self) -> bool {
        self.dialog.is_some() || self.confirm.is_open() || self.form.is_some()
    }
    /// A non-modal overlay (menu / picker / tooltip) is showing.
    pub fn overlay_open(&self) -> bool {
        self.menu.is_some() || self.picker.is_some() || self.tip_shown
    }

    // ── Sessions ─────────────────────────────────────────────────────────────

    fn begin(&mut self) {
        if self.sess.is_some() {
            return;
        }
        let n = (self.w * self.h) as usize;
        if self.snap.len() != n {
            self.snap = Vec::new();
            self.snap.resize(n, 0);
        }
        self.snap.copy_from_slice(&self.px);
        self.sess = Some(IRect::EMPTY);
    }
    fn touch(&mut self, r: IRect) {
        let r = r.intersect(self.img_rect());
        if let Some(t) = self.sess.as_mut() {
            *t = t.union(r);
        }
    }
    fn end(&mut self) {
        if let Some(t) = self.sess.take() {
            if !t.is_empty() {
                self.hist.push(Patch::region(&self.snap, self.w, t));
                self.set_modified();
            }
        }
    }
    /// Abandon the session, restoring the snapshot.
    fn cancel(&mut self) {
        if let Some(t) = self.sess.take() {
            raster::copy_rect(&mut self.px, &self.snap, self.w, t);
            self.dirty_img(t);
        }
    }
    fn ensure_mask(&mut self) {
        let n = (self.w * self.h) as usize;
        if self.mask.len() != n {
            self.mask = alloc::vec![0u8; n];
        }
    }
    /// The brush dab for (size, hardness), taken out of the cache (put it back
    /// with `self.kernel = Some(k)` — no per-move copies).
    fn take_kernel(&mut self, size: i32, hard: i32) -> Kernel {
        match self.kernel.take() {
            Some(k) if k.size == size && k.hardness == hard as u32 => k,
            _ => raster::make_kernel(size, hard as u32),
        }
    }

    /// Finish any floating selection / text block / gesture.
    pub fn commit_all(&mut self) {
        self.text_commit();
        self.commit_float();
        match self.drag {
            Drag::Paint { .. } | Drag::Line { .. } | Drag::Shape { .. } => self.finish_gesture(),
            _ => {}
        }
        self.drag = Drag::None;
    }

    // ── Floating selection ───────────────────────────────────────────────────

    /// Lift the selection into a floating block (`copy`: leave the original).
    fn lift(&mut self, copy: bool) -> bool {
        let Some(s) = self.sel.map(|s| s.intersect(self.img_rect())) else { return false };
        if s.is_empty() {
            return false;
        }
        self.text_commit();
        self.begin();
        let px = filters::crop(&self.px, self.w, s);
        let hole = if copy { IRect::EMPTY } else { s };
        if !copy {
            raster::fill_rect(&mut self.px, self.w, s, 0);
            self.touch(s);
        }
        self.float = Some(Float { r: s, px, hole });
        self.place(s);
        true
    }

    /// Move the floating block to `nr` (restoring what it covered).
    fn place(&mut self, nr: IRect) {
        let img = self.img_rect();
        let w = self.w;
        let Some(f) = self.float.as_mut() else { return };
        let old_r = f.r;
        let old = old_r.intersect(img);
        raster::copy_rect(&mut self.px, &self.snap, w, old);
        raster::fill_rect(&mut self.px, w, f.hole.intersect(old), 0);
        f.r = nr;
        let new = nr.intersect(img);
        for y in new.y..new.y1() {
            let srow = ((y - nr.y) * nr.w) as usize;
            let drow = (y * w) as usize;
            for x in new.x..new.x1() {
                let i = drow + x as usize;
                self.px[i] = raster::over(self.px[i], f.px[srow + (x - nr.x) as usize], 255);
            }
        }
        self.touch(new);
        self.dirty_img(old_r.union(nr));
        self.dirty_section(Section::Status);
    }

    pub fn commit_float(&mut self) {
        if let Some(f) = self.float.take() {
            self.end();
            let s = f.r.intersect(self.img_rect());
            self.sel = if s.is_empty() { None } else { Some(s) };
            self.dirty_img(f.r);
            self.dirty_section(Section::Status);
        }
    }

    /// Make sure the selection is floating (for transforms). False if there is no selection.
    fn ensure_float(&mut self) -> bool {
        self.float.is_some() || self.lift(false)
    }

    // ── Text ─────────────────────────────────────────────────────────────────

    fn text_start(&mut self, x: i32, y: i32) {
        self.commit_all();
        self.begin();
        self.text = Some(TextSess { x, y, ed: crate::texttool::text_editor(), mask: None, drawn: IRect::EMPTY });
        self.text_render();
    }

    /// Re-render the text block (after typing or an option / colour change).
    pub fn text_render(&mut self) {
        let img = self.img_rect();
        let Some(t) = self.text.as_mut() else { return };
        let old_bounds = t.bounds();
        let drawn = t.drawn;
        raster::copy_rect(&mut self.px, &self.snap, self.w, drawn);
        let m = self.text_raster.render(t.ed.value(), self.o.text_size, self.o.text_mono, self.o.text_bold, self.o.text_italic);
        self.text_raster.layout(&mut t.ed, t.x, t.y, self.o.text_size, self.o.text_mono, self.o.text_bold, self.o.text_italic);
        let at = IRect::new(t.x - m.pad, t.y, m.w, m.h);
        let r = if t.ed.is_empty() { IRect::EMPTY } else { at.intersect(img) };
        let color = self.prim;
        for y in r.y..r.y1() {
            let mrow = ((y - at.y) * m.w) as usize;
            let row = (y * self.w) as usize;
            for x in r.x..r.x1() {
                let c = m.cov[mrow + (x - at.x) as usize] as u32;
                if c > 0 {
                    let i = row + x as usize;
                    self.px[i] = raster::over(self.snap[i], color, c);
                }
            }
        }
        t.drawn = r;
        t.mask = Some(m);
        let nb = t.bounds();
        self.touch(r);
        self.dirty_img(old_bounds.union(nb).union(drawn).inflate(2));
    }

    pub fn text_commit(&mut self) {
        if let Some(t) = self.text.take() {
            self.dirty_img(t.bounds().inflate(2));
            if t.ed.is_empty() {
                self.cancel();
            } else {
                self.end();
            }
        }
    }

    /// A key while a text block is open: the editor takes it (caret,
    /// selection, word keys, clipboard, undo); Esc / Ctrl+Enter finish.
    /// False when it isn't an editing key (the app's shortcuts get it).
    fn text_key(&mut self, ev: &mikro_gui::sys::KeyEvent) -> bool {
        use mikro_gui::widget::EditResult;
        let Some(t) = self.text.as_mut() else { return false };
        match t.ed.key_event(ev) {
            EditResult::Cancel | EditResult::Submit => {
                self.text_commit();
                true
            }
            EditResult::Changed => {
                self.text_render();
                true
            }
            EditResult::Handled => {
                self.text_caret_dirty();
                true
            }
            EditResult::Ignored => false,
        }
    }

    /// Repaint the text block's caret / selection.
    fn text_caret_dirty(&mut self) {
        if let Some(b) = self.text.as_ref().map(|t| t.bounds()) {
            self.dirty_img(b.inflate(2));
        }
    }

    // ── Colours ──────────────────────────────────────────────────────────────

    pub fn set_color(&mut self, primary: bool, c: u32) {
        if primary {
            self.prim = c;
        } else {
            self.sec = c;
        }
        self.dirty_section(Section::Palette);
        if primary && self.text.is_some() {
            self.text_render();
        }
    }
    pub fn add_recent(&mut self, c: u32) {
        if ui::PALETTE.iter().any(|&p| p | 0xFF00_0000 == c) {
            return;
        }
        self.recent.retain(|&r| r != c);
        self.recent.insert(0, c);
        self.recent.truncate(ui::RECENT_MAX);
        self.dirty_section(Section::Palette);
    }

    pub fn set_tool(&mut self, t: Tool) {
        if t == self.tool {
            return;
        }
        if self.text.is_some() {
            self.text_commit();
        }
        if t != Tool::Select {
            self.commit_float();
        }
        self.tool = t;
        self.ring = None;
        self.dirty_section(Section::Top);
        self.dirty_section(Section::Rail);
        self.dirty_view_ring();
    }
    fn dirty_view_ring(&mut self) {
        // The ring may need to appear / vanish at the pointer.
        let (dx, dy) = self.mouse_dev;
        self.update_ring(dx, dy);
    }

    // ── Canvas gestures ──────────────────────────────────────────────────────

    fn in_view(&self, dx: i32, dy: i32) -> bool {
        self.view.vr.contains(dx, dy)
    }

    /// The brush ring for the pointer at device (dx, dy).
    fn update_ring(&mut self, dx: i32, dy: i32) {
        let size = match self.tool {
            Tool::Brush => self.o.brush_size,
            Tool::Eraser => self.o.eraser_size,
            _ => 0,
        };
        let r = (size as i64 * self.view.zd() / (2 * Q as i64)) as i32;
        let new = if size > 0 && (3..=160).contains(&r) && self.in_view(dx, dy) && !self.space && !self.modal() {
            // Centre on the pixel under the pointer, like the dab.
            let (ix, iy) = self.view.to_image(dx, dy);
            let half = self.view.zd() / (2 * Q as i64);
            let (cx, cy) = (self.view.dev_x(ix) + half as i32, self.view.dev_y(iy) + half as i32);
            Some(Ring { cx, cy, r })
        } else {
            None
        };
        if new != self.ring {
            if let Some(o) = self.ring {
                self.dmg.view.push(o.bounds().intersect(self.view.vr));
            }
            if let Some(n) = new {
                self.dmg.view.push(n.bounds().intersect(self.view.vr));
            }
            self.ring = new;
        }
    }

    fn want_cursor(&self) -> u8 {
        let (dx, dy) = self.mouse_dev;
        let (lx, ly) = self.mouse;
        let text = |t: bool| if t { ws::CURSOR_TEXT } else { ws::CURSOR_ARROW };
        // Modals / the colour picker: the I-beam over their text fields only.
        if let Some(d) = self.dialog.as_ref() {
            return text(d.is_text_at(lx, ly, self.ww, self.wh));
        }
        if let Some(f) = self.form.as_ref() {
            return text(f.is_text_at(lx, ly));
        }
        if let Some(p) = self.picker.as_ref().filter(|p| p.card.contains(lx, ly)) {
            return text(p.part_at(lx, ly) == Some(Part::Hex));
        }
        // An open menu: its dropdown may cover the canvas (a click there
        // only closes / picks), so no tool cursor.
        if self.modal() || self.menu.is_some() || !self.in_view(dx, dy) {
            return ws::CURSOR_ARROW;
        }
        if self.space || matches!(self.drag, Drag::Pan { .. }) || self.tool == Tool::Hand {
            return ws::CURSOR_POINTER;
        }
        match self.tool {
            Tool::Text => ws::CURSOR_TEXT,
            Tool::Select => {
                let (ix, iy) = self.view.to_image(dx, dy);
                let over = self.float.as_ref().map(|f| f.r).or(self.sel).map_or(false, |r| r.contains(ix, iy));
                if over { ws::CURSOR_POINTER } else { ws::CURSOR_ARROW }
            }
            _ => ws::CURSOR_ARROW,
        }
    }
    /// The cursor shape to send, if it changed.
    pub fn cursor_update(&mut self) -> Option<u8> {
        let c = self.want_cursor();
        if c != self.cursor_shape {
            self.cursor_shape = c;
            Some(c)
        } else {
            None
        }
    }

    /// A press on the viewport (`button` 0 = left, 1 = right, 2 = middle).
    fn canvas_press(&mut self, button: u8, dx: i32, dy: i32) {
        let (ix, iy) = self.view.to_image(dx, dy);
        if button == 2 || self.space || self.tool == Tool::Hand {
            self.drag = Drag::Pan { start: (dx, dy), org: (self.view.ox, self.view.oy) };
            return;
        }
        let primary = button == 0;
        let (fg, bg) = if primary { (self.prim, self.sec) } else { (self.sec, self.prim) };
        match self.tool {
            Tool::Zoom => {
                let z = self.view.step(if primary { 1 } else { -1 });
                self.zoom_to(z, Some((dx, dy)));
            }
            Tool::Brush | Tool::Pencil | Tool::Eraser => {
                self.commit_all();
                self.begin();
                self.ensure_mask();
                let (size, hard, opacity, color, erase) = match self.tool {
                    Tool::Brush => (self.o.brush_size, self.o.brush_hard, self.o.brush_opacity, fg, false),
                    Tool::Pencil => (1, 100, 100, fg, false),
                    _ => (self.o.eraser_size, self.o.eraser_hard, self.o.eraser_opacity, if self.o.eraser_bg { bg } else { 0 }, !self.o.eraser_bg),
                };
                let k = self.take_kernel(size, hard);
                let op = (opacity * 255 / 100) as u32;
                let clip = self.paint_clip();
                let r = raster::stamp(&mut self.mask, self.w, clip, &k, ix, iy);
                self.kernel = Some(k);
                self.composite(r, color, erase, op);
                self.drag = Drag::Paint { last: (ix, iy), color, erase, opacity: op };
            }
            Tool::Line => {
                self.commit_all();
                self.begin();
                self.ensure_mask();
                self.drag = Drag::Line { a: (ix, iy), b: (ix, iy), color: fg, bbox: IRect::EMPTY };
                self.update_line((ix, iy));
            }
            Tool::Rect | Tool::Ellipse | Tool::RoundRect => {
                self.commit_all();
                self.begin();
                let fill = if self.o.shape_style == 1 { fg } else { bg };
                self.drag = Drag::Shape { a: (ix, iy), b: (ix, iy), stroke: fg, fill, bbox: IRect::EMPTY };
                self.update_shape((ix, iy));
            }
            Tool::Fill => {
                self.commit_all();
                if !self.img_rect().contains(ix, iy) {
                    return;
                }
                self.begin();
                self.ensure_mask();
                let tol = (self.o.fill_tol * 255 / 100) as u32;
                let clip = self.paint_clip();
                let r = raster::flood_fill(&mut self.px, self.w, self.h, clip, ix, iy, fg, tol, self.o.fill_contig, &mut self.mask);
                self.touch(r);
                self.end();
                self.dirty_img(r);
            }
            Tool::Picker => {
                self.drag = Drag::Pick { primary };
                self.pick_at(ix, iy, primary);
            }
            Tool::Text => {
                let inside = self.text.as_ref().map_or(false, |t| t.bounds().contains(ix, iy));
                if !inside {
                    self.text_start(ix, iy);
                } else {
                    // Caret / selection inside the block being typed.
                    let shift = self.shift;
                    if let Some(t) = self.text.as_mut() {
                        t.ed.press(ix, iy, shift, mikro_gui::sys::vdso_uptime_ms());
                    }
                    self.drag = Drag::TextSel;
                    self.text_caret_dirty();
                }
            }
            Tool::Select => {
                if let Some(f) = &self.float {
                    if f.r.contains(ix, iy) {
                        self.drag = Drag::MoveFloat { grab: (ix - f.r.x, iy - f.r.y) };
                        return;
                    }
                    self.commit_float();
                }
                if let Some(s) = self.sel {
                    if s.contains(ix, iy) && self.lift(self.ctrl) {
                        self.drag = Drag::MoveFloat { grab: (ix - s.x, iy - s.y) };
                        return;
                    }
                }
                self.text_commit();
                let old = self.sel.take();
                self.dirty_ants(old);
                self.dirty_section(Section::Status);
                self.drag = Drag::Select { a: (ix, iy), moved: false };
            }
            Tool::Hand => {}
        }
    }

    fn composite(&mut self, r: IRect, color: u32, erase: bool, op: u32) {
        if r.is_empty() {
            return;
        }
        if erase {
            raster::composite_erase(&mut self.px, &self.snap, &self.mask, self.w, r, op);
        } else {
            raster::composite_paint(&mut self.px, &self.snap, &self.mask, self.w, r, color, op);
        }
        self.touch(r);
        self.dirty_img(r);
    }

    fn pick_at(&mut self, ix: i32, iy: i32, primary: bool) {
        if self.img_rect().contains(ix, iy) {
            let c = self.px[(iy * self.w + ix) as usize];
            let cur = if primary { self.prim } else { self.sec };
            if c != cur {
                self.set_color(primary, c);
            }
        }
    }

    fn update_line(&mut self, b: (i32, i32)) {
        let Drag::Line { a, color, bbox, .. } = self.drag else { return };
        let b = if self.shift { raster::constrain_45(a, b) } else { b };
        raster::copy_rect(&mut self.px, &self.snap, self.w, bbox);
        raster::clear_mask(&mut self.mask, self.w, bbox);
        let k = self.take_kernel(self.o.line_width, 100);
        let clip = self.paint_clip();
        let r0 = raster::stamp(&mut self.mask, self.w, clip, &k, a.0, a.1);
        let r = r0.union(raster::stamp_line(&mut self.mask, self.w, clip, &k, a, b, raster::spacing_for(k.size)));
        self.kernel = Some(k);
        raster::composite_paint(&mut self.px, &self.snap, &self.mask, self.w, r, color, 255);
        self.touch(r);
        self.dirty_img(bbox.union(r));
        self.drag = Drag::Line { a, b, color, bbox: r };
    }

    fn update_shape(&mut self, b: (i32, i32)) {
        let Drag::Shape { a, stroke, fill, bbox, .. } = self.drag else { return };
        let b = if self.shift { raster::constrain_square(a, b) } else { b };
        raster::copy_rect(&mut self.px, &self.snap, self.w, bbox);
        let kind = match self.tool {
            Tool::Ellipse => ShapeKind::Ellipse,
            Tool::RoundRect => ShapeKind::Round(self.o.shape_radius),
            _ => ShapeKind::Rect,
        };
        let st = ShapeStyle { kind, outline: self.o.shape_style != 1, filled: self.o.shape_style != 0, width: self.o.shape_width, stroke, fill };
        let clip = self.paint_clip();
        let (ra, rb) = (&mut self.rows.0, &mut self.rows.1);
        let r = raster::draw_shape(&mut self.px, &self.snap, self.w, clip, a, b, &st, ra, rb);
        self.touch(r);
        self.dirty_img(bbox.union(r));
        self.drag = Drag::Shape { a, b, stroke, fill, bbox: r };
    }

    fn canvas_motion(&mut self, dx: i32, dy: i32) {
        let (ix, iy) = self.view.to_image(dx, dy);
        match self.drag {
            Drag::Paint { last, color, erase, opacity } => {
                if (ix, iy) == last {
                    return;
                }
                let Some(k) = self.kernel.take() else { return };
                let clip = self.paint_clip();
                let r = raster::stamp_line(&mut self.mask, self.w, clip, &k, last, (ix, iy), raster::spacing_for(k.size));
                self.kernel = Some(k);
                self.composite(r, color, erase, opacity);
                self.drag = Drag::Paint { last: (ix, iy), color, erase, opacity };
            }
            Drag::Line { b, .. } => {
                if b != (ix, iy) {
                    self.update_line((ix, iy));
                }
            }
            Drag::Shape { b, .. } => {
                if b != (ix, iy) {
                    self.update_shape((ix, iy));
                }
            }
            Drag::Pick { primary } => self.pick_at(ix, iy, primary),
            Drag::TextSel => {
                if self.text.as_mut().map_or(false, |t| t.ed.drag(ix, iy)) {
                    self.text_caret_dirty();
                }
            }
            Drag::Select { a, .. } => {
                let mut b = (ix, iy);
                if self.shift {
                    b = raster::constrain_square(a, b);
                }
                let s = IRect::from_corners(a, b).intersect(self.img_rect());
                let old = self.sel;
                let new = if s.is_empty() { None } else { Some(s) };
                if new != old {
                    self.dirty_ants(old);
                    self.dirty_ants(new);
                    self.sel = new;
                    self.dirty_section(Section::Status);
                }
                self.drag = Drag::Select { a, moved: true };
            }
            Drag::MoveFloat { grab } => {
                if let Some(f) = &self.float {
                    let nr = IRect::new(ix - grab.0, iy - grab.1, f.r.w, f.r.h);
                    if nr != f.r {
                        self.place(nr);
                    }
                }
            }
            Drag::Pan { start, org } => {
                self.view.ox = org.0 + (dx - start.0);
                self.view.oy = org.1 + (dy - start.1);
                self.view.clamp_pan(self.w, self.h);
                self.dirty_view();
            }
            _ => {}
        }
    }

    fn finish_gesture(&mut self) {
        match self.drag {
            Drag::Paint { .. } | Drag::Line { .. } => {
                if let Some(t) = self.sess {
                    raster::clear_mask(&mut self.mask, self.w, t);
                }
                self.end();
            }
            Drag::Shape { .. } => self.end(),
            Drag::Pick { primary } => {
                let c = if primary { self.prim } else { self.sec };
                self.add_recent(c);
            }
            Drag::TextSel => {
                if let Some(t) = self.text.as_mut() {
                    t.ed.release();
                }
                self.text_caret_dirty();
            }
            Drag::Select { moved, .. } => {
                if !moved {
                    let old = self.sel.take();
                    self.dirty_ants(old);
                }
                self.dirty_section(Section::Status);
            }
            _ => {}
        }
        self.drag = Drag::None;
    }

    // ── Mouse dispatch ───────────────────────────────────────────────────────

    /// A MOUSE message in device coordinates.
    pub fn on_mouse(&mut self, kind: u8, dx: i32, dy: i32, buttons: u8) {
        let u = self.u;
        let (lx, ly) = (dx / u, dy / u);
        self.mouse = (lx, ly);
        self.mouse_dev = (dx, dy);
        // Modals first.
        if self.confirm.is_open() {
            let ev = mikro_gui::widget::EventCtx::from_ws_mouse(kind, lx, ly, buttons);
            match self.confirm.on_event(&ev) {
                mikro_gui::widget::WidgetEvent::Selected(i) => {
                    self.on_confirm(i);
                    self.full();
                }
                mikro_gui::widget::WidgetEvent::None => {}
                _ => self.full(),
            }
            return;
        }
        if self.dialog.is_some() {
            let (ww, wh) = (self.ww, self.wh);
            let shift = self.shift;
            if let Some(o) = self.dialog.as_mut().map(|d| d.on_mouse_mods(kind, lx, ly, ww, wh, shift)) {
                self.apply_outcome(o);
            }
            return;
        }
        if self.form.is_some() {
            let shift = self.shift;
            let ev = self.form.as_mut().map(|f| f.on_mouse(kind, lx, ly, shift)).unwrap_or(FormEv::None);
            self.on_form_ev(ev);
            return;
        }
        if self.menu.is_some() && self.menu_mouse(kind, lx, ly) {
            return;
        }
        if self.picker.is_some() && self.picker_mouse(kind, lx, ly) {
            return;
        }
        match kind {
            ws::MOUSE_MOVE => self.on_move(dx, dy, lx, ly, buttons),
            ws::MOUSE_PRESS => self.on_press(0, dx, dy, lx, ly),
            ws::MOUSE_RELEASE => self.on_release(),
            ws::MOUSE_AUX_PRESS => {
                let b = if buttons & ws::MOUSE_MIDDLE != 0 { 2 } else { 1 };
                self.on_press(b, dx, dy, lx, ly);
            }
            ws::MOUSE_AUX_RELEASE => self.on_release(),
            _ => {}
        }
    }

    fn on_move(&mut self, dx: i32, dy: i32, lx: i32, ly: i32, buttons: u8) {
        // A release we never saw (e.g. it happened outside the window): end
        // the gesture instead of leaving it stuck.
        // (Only for left drags: the compositor forwards right / middle drags
        // as button-less hover moves.)
        if self.drag_left && buttons & ws::MOUSE_LEFT == 0 && !matches!(self.drag, Drag::None) {
            self.on_release();
        }
        if let Drag::Slider(sl) = self.drag {
            if let Some(r) = ui::hit_rect(self, Hit::Slider(sl)) {
                if let Some((_, lo, hi, _)) = self.o.slider_value(self.tool, sl) {
                    let v = ui::slider_value_at(r, lx, lo, hi);
                    self.slider_changed(sl, v);
                }
            }
            return;
        }
        let dragging = !matches!(self.drag, Drag::None);
        let h = if dragging || self.in_view(dx, dy) { None } else { ui::hit_at(self, lx, ly) };
        if h != self.hover {
            let old = self.hover;
            self.dirty_hit(old);
            self.dirty_hit(h);
            self.hover = h;
            self.tip_since = sys::vdso_uptime_ms();
            if self.tip_shown {
                self.tip_shown = false;
                self.overlay_dirty = true;
            }
        }
        if dragging {
            self.canvas_motion(dx, dy);
        }
        // Pointer position in the status bar.
        let ci = if self.in_view(dx, dy) {
            let (ix, iy) = self.view.to_image(dx, dy);
            if self.img_rect().contains(ix, iy) { Some((ix, iy)) } else { None }
        } else {
            None
        };
        if ci != self.cursor_img {
            self.cursor_img = ci;
            self.dirty_section(Section::Status);
        }
        self.update_ring(dx, dy);
    }

    fn on_press(&mut self, button: u8, dx: i32, dy: i32, lx: i32, ly: i32) {
        if self.tip_shown {
            self.tip_shown = false;
            self.overlay_dirty = true;
        }
        self.tip_since = i64::MAX / 2;
        if !matches!(self.drag, Drag::None) {
            self.on_release();
        }
        self.drag_left = button == 0;
        if self.in_view(dx, dy) {
            self.canvas_press(button, dx, dy);
            return;
        }
        let Some(h) = ui::hit_at(self, lx, ly) else { return };
        let primary = button != 1;
        match h {
            Hit::Menu(i) => self.open_menu(Some(i)),
            Hit::Tool(i) => self.set_tool(tools::TOOLS[i].0),
            Hit::Slider(sl) => {
                if let (Some(r), Some((_, lo, hi, _))) = (ui::hit_rect(self, h), self.o.slider_value(self.tool, sl)) {
                    self.drag = Drag::Slider(sl);
                    self.slider_drag = Some(sl);
                    let v = ui::slider_value_at(r, lx, lo, hi);
                    self.slider_changed(sl, v);
                    self.dirty_section(Section::Top);
                }
            }
            Hit::Toggle(t) => {
                let b = self.o.toggle(t);
                *b = !*b;
                self.dirty_section(Section::Top);
                if self.text.is_some() {
                    self.text_render();
                }
            }
            Hit::Seg(sg, v) => {
                self.o.set_seg(sg, v);
                self.dirty_section(Section::Top);
                if self.text.is_some() {
                    self.text_render();
                }
            }
            Hit::Btn(c) => {
                if self.cmd_enabled(c) {
                    self.run(c);
                }
            }
            Hit::Primary => self.open_picker(true),
            Hit::Secondary => self.open_picker(false),
            Hit::Swap => self.swap_colors(),
            Hit::Reset => {
                self.set_color(true, 0xFF00_0000);
                self.set_color(false, 0xFFFF_FFFF);
            }
            Hit::Swatch(i) => self.set_color(primary, 0xFF00_0000 | ui::PALETTE[i]),
            Hit::Recent(i) => {
                if let Some(&c) = self.recent.get(i) {
                    self.set_color(primary, c);
                }
            }
            Hit::ZoomOut => self.run(Cmd::ZoomOut),
            Hit::ZoomIn => self.run(Cmd::ZoomIn),
            Hit::ZoomPct => self.run(Cmd::Zoom100),
            Hit::ZoomFit => self.run(Cmd::ZoomFit),
        }
    }

    fn on_release(&mut self) {
        match self.drag {
            Drag::Slider(_) => {
                self.drag = Drag::None;
                self.slider_drag = None;
                self.dirty_section(Section::Top);
            }
            Drag::None => {}
            _ => self.finish_gesture(),
        }
    }

    fn slider_changed(&mut self, sl: Sl, v: i32) {
        if self.o.set_slider(self.tool, sl, v) {
            self.dirty_section(Section::Top);
            if self.text.is_some() && sl == Sl::TextSize {
                self.text_render();
            }
        }
    }

    pub fn on_wheel(&mut self, dx: i32, dy: i32, delta: i32) {
        let (lx, ly) = (dx / self.u, dy / self.u);
        if let Some(d) = self.dialog.as_mut() {
            if d.on_scroll(delta as i16) {
                self.full();
            }
            return;
        }
        if let Some(f) = self.form.as_mut() {
            let ev = f.on_wheel(lx, ly, delta);
            self.on_form_ev(ev);
            return;
        }
        if self.modal() || self.menu.is_some() {
            return;
        }
        // Wheel over an option slider nudges it.
        if let Some(Hit::Slider(sl)) = ui::hit_at(self, lx, ly) {
            if let Some((v, _, _, _)) = self.o.slider_value(self.tool, sl) {
                self.slider_changed(sl, v + delta.signum());
            }
            return;
        }
        if !self.in_view(dx, dy) {
            return;
        }
        if self.ctrl {
            let z = self.view.step(delta.signum());
            self.zoom_to(z, Some((dx, dy)));
        } else {
            let step = 48 * self.u * delta.signum();
            if self.shift {
                self.view.ox += step;
            } else {
                self.view.oy += step;
            }
            self.view.clamp_pan(self.w, self.h);
            self.ring = None;
            self.dirty_view();
        }
    }

    // ── Menus ────────────────────────────────────────────────────────────────

    fn open_menu(&mut self, m: Option<usize>) {
        if self.menu == m {
            return;
        }
        // Finish typing first so Edit ▸ Undo etc. reflect the text block.
        self.menu = m;
        self.menu_hover = None;
        self.overlay_dirty = true;
        self.dirty_section(Section::Top);
    }

    /// Mouse while a menu is open. True if consumed.
    fn menu_mouse(&mut self, kind: u8, lx: i32, ly: i32) -> bool {
        let Some(open) = self.menu else { return false };
        let item = self.menu_items.iter().position(|r| r.map_or(false, |r| r.contains(lx, ly)));
        let title = match ui::hit_at(self, lx, ly) {
            Some(Hit::Menu(i)) if ly < ui::MENU_H => Some(i),
            _ => None,
        };
        match kind {
            ws::MOUSE_MOVE => {
                if let Some(i) = title {
                    if i != open {
                        self.open_menu(Some(i));
                    }
                } else if item != self.menu_hover {
                    self.menu_hover = item;
                    self.overlay_dirty = true;
                }
                true
            }
            ws::MOUSE_PRESS | ws::MOUSE_AUX_PRESS => {
                if let Some(i) = title {
                    if i == open {
                        self.open_menu(None);
                    }
                    return true;
                }
                if let Some(k) = item {
                    if let Some(c) = crate::menu::cmd_of(open, k) {
                        if self.cmd_enabled(c) {
                            self.open_menu(None);
                            self.run(c);
                        }
                    }
                    return true;
                }
                if self.menu_card.contains(lx, ly) {
                    return true;
                }
                self.open_menu(None);
                true
            }
            _ => true,
        }
    }

    fn menu_key(&mut self, code: u8) -> bool {
        use mikro_gui::sys as k;
        let Some(open) = self.menu else { return false };
        let items = crate::menu::MENUS[open].items;
        let n = items.len();
        let enabled_at = |s: &App, i: usize| crate::menu::cmd_of(open, i).map_or(false, |c| s.cmd_enabled(c));
        match code {
            k::KEY_ESC => self.open_menu(None),
            k::KEY_DOWN | k::KEY_UP => {
                let mut i = self.menu_hover.unwrap_or(if code == k::KEY_DOWN { n - 1 } else { 0 });
                for _ in 0..n {
                    i = if code == k::KEY_DOWN { (i + 1) % n } else { (i + n - 1) % n };
                    if enabled_at(self, i) {
                        break;
                    }
                }
                self.menu_hover = Some(i);
                self.overlay_dirty = true;
            }
            k::KEY_LEFT | k::KEY_RIGHT => {
                let fwd = (code == k::KEY_RIGHT) != is_rtl();
                let m = crate::menu::MENUS.len();
                self.open_menu(Some(if fwd { (open + 1) % m } else { (open + m - 1) % m }));
            }
            k::KEY_ENTER => {
                if let Some(c) = self.menu_hover.and_then(|i| crate::menu::cmd_of(open, i)) {
                    if self.cmd_enabled(c) {
                        self.open_menu(None);
                        self.run(c);
                    }
                }
            }
            _ => return true,
        }
        true
    }

    // ── Colour picker ────────────────────────────────────────────────────────

    fn open_picker(&mut self, primary: bool) {
        let c = if primary { self.prim } else { self.sec };
        self.picker = Some(Picker::new(primary, c, self.ww, self.wh));
        self.overlay_dirty = true;
    }

    fn close_picker(&mut self, keep: bool) {
        if let Some(mut p) = self.picker.take() {
            if p.hex_focus {
                p.apply_hex();
            }
            if keep {
                let c = p.color();
                self.set_color(p.primary, c);
                if c != p.orig {
                    self.add_recent(c);
                }
            } else {
                self.set_color(p.primary, p.orig);
            }
            self.overlay_dirty = true;
        }
    }

    fn picker_live(&mut self) {
        if let Some(p) = &self.picker {
            let (primary, c) = (p.primary, p.color());
            self.set_color(primary, c);
        }
        self.overlay_dirty = true;
    }

    fn picker_mouse(&mut self, kind: u8, lx: i32, ly: i32) -> bool {
        let Some(p) = self.picker.as_mut() else { return false };
        match kind {
            ws::MOUSE_MOVE => {
                if let Drag::Picker(part) = self.drag {
                    if part == Part::Hex {
                        if p.hex.drag(lx, ly) {
                            self.overlay_dirty = true;
                        }
                    } else if p.drag_to(part, lx, ly) {
                        self.picker_live();
                    }
                }
                true
            }
            ws::MOUSE_PRESS => {
                if !p.card.contains(lx, ly) {
                    self.close_picker(true);
                    return true;
                }
                let part = p.part_at(lx, ly);
                let was_focus = p.hex_focus;
                p.hex_focus = part == Some(Part::Hex);
                if was_focus && !p.hex_focus {
                    p.apply_hex();
                }
                match part {
                    Some(Part::Hex) => {
                        // Caret / selection in the hex field.
                        p.hex.press(lx, ly, self.shift, mikro_gui::sys::vdso_uptime_ms());
                        self.drag = Drag::Picker(Part::Hex);
                        self.picker_live();
                    }
                    None => {
                        self.picker_live();
                    }
                    Some(pt) => {
                        p.drag_to(pt, lx, ly);
                        self.drag = Drag::Picker(pt);
                        self.picker_live();
                    }
                }
                true
            }
            ws::MOUSE_RELEASE => {
                if let Drag::Picker(part) = self.drag {
                    if part == Part::Hex {
                        p.hex.release();
                        self.overlay_dirty = true;
                    }
                    self.drag = Drag::None;
                }
                true
            }
            _ => true,
        }
    }

    fn picker_key(&mut self, ev: &mikro_gui::sys::KeyEvent) -> bool {
        use mikro_gui::sys as k;
        let Some(p) = self.picker.as_mut() else { return false };
        match ev.code {
            k::KEY_ESC => self.close_picker(false),
            k::KEY_ENTER => {
                if p.hex_focus {
                    p.apply_hex();
                    p.hex_focus = false;
                    self.picker_live();
                } else {
                    self.close_picker(true);
                }
            }
            _ => {
                if p.hex_key(ev) {
                    self.overlay_dirty = true;
                }
            }
        }
        true
    }

    fn swap_colors(&mut self) {
        let (a, b) = (self.prim, self.sec);
        self.set_color(true, b);
        self.set_color(false, a);
    }

    // ── Keyboard ─────────────────────────────────────────────────────────────

    pub fn on_key(&mut self, ev: &sys::KeyEvent) {
        use mikro_gui::sys as k;
        self.ctrl = ev.mods & k::KMOD_CTRL != 0;
        self.shift = ev.mods & k::KMOD_SHIFT != 0;
        if !ev.down() {
            if ev.code == k::KEY_SPACE && self.space {
                self.space = false;
                let d = self.mouse_dev;
                self.update_ring(d.0, d.1);
            }
            return;
        }
        if self.tip_shown {
            self.tip_shown = false;
            self.overlay_dirty = true;
        }
        // Modals take the full key event (field editing with Shift / Ctrl /
        // Alt, word deletes, undo / redo).
        if self.dialog.is_some() {
            if let Some(o) = self.dialog.as_mut().map(|d| d.key_event(ev)) {
                self.apply_outcome(o);
            }
            return;
        }
        if self.confirm.is_open() {
            self.confirm.key_event(ev);
            if let Some(i) = self.confirm.take_choice() {
                self.on_confirm(i);
            }
            self.full();
            return;
        }
        let ch = char::from_u32(ev.ch).filter(|c| !c.is_control());
        if self.form.is_some() {
            let e = self.form.as_mut().map(|f| f.on_key(ev)).unwrap_or(FormEv::None);
            self.on_form_ev(e);
            return;
        }
        if self.picker.is_some() && self.picker_key(ev) {
            return;
        }
        if self.menu.is_some() && self.menu_key(ev.code) {
            return;
        }
        if matches!(ev.code, k::KEY_SHIFT | k::KEY_CTRL | k::KEY_ALT | k::KEY_SUPER | k::KEY_ALTGR) {
            return;
        }
        if self.text_key(ev) {
            return;
        }
        if self.ctrl {
            self.ctrl_key(ev.code, char::from_u32(ev.ch));
            return;
        }
        match ev.code {
            k::KEY_ESC => {
                if !matches!(self.drag, Drag::None) {
                    // Abandon the gesture.
                    if matches!(self.drag, Drag::Paint { .. } | Drag::Line { .. } | Drag::Shape { .. }) {
                        if let Some(t) = self.sess {
                            raster::clear_mask(&mut self.mask, self.w, t);
                        }
                        self.cancel();
                    }
                    self.drag = Drag::None;
                } else if self.float.is_some() {
                    self.commit_float();
                } else {
                    self.run(Cmd::Deselect);
                }
            }
            k::KEY_ENTER => self.commit_all(),
            k::KEY_DELETE | k::KEY_BACKSPACE => self.run(Cmd::Delete),
            k::KEY_SPACE => {
                if !self.space {
                    self.space = true;
                    self.ring = None;
                    self.dirty_view_ring();
                }
            }
            k::KEY_LEFT | k::KEY_RIGHT | k::KEY_UP | k::KEY_DOWN => {
                let d = if self.shift { 10 } else { 1 };
                let (mx_, my) = match ev.code {
                    k::KEY_LEFT => (-d, 0),
                    k::KEY_RIGHT => (d, 0),
                    k::KEY_UP => (0, -d),
                    _ => (0, d),
                };
                if self.ensure_float() {
                    if let Some(f) = &self.float {
                        let nr = IRect::new(f.r.x + mx_, f.r.y + my, f.r.w, f.r.h);
                        self.place(nr);
                    }
                }
            }
            _ => match ch {
                Some('[') => self.nudge_size(-1),
                Some(']') => self.nudge_size(1),
                Some('x') | Some('X') => self.swap_colors(),
                Some('d') | Some('D') => {
                    self.set_color(true, 0xFF00_0000);
                    self.set_color(false, 0xFFFF_FFFF);
                }
                Some(c) => {
                    if let Some(t) = tools::tool_for_key(c) {
                        self.set_tool(t);
                    }
                }
                None => {}
            },
        }
    }

    fn nudge_size(&mut self, dir: i32) {
        let sl = match self.tool {
            Tool::Brush | Tool::Eraser => Sl::Size,
            Tool::Line | Tool::Rect | Tool::Ellipse | Tool::RoundRect => Sl::Width,
            Tool::Text => Sl::TextSize,
            _ => return,
        };
        if let Some((v, _, _, _)) = self.o.slider_value(self.tool, sl) {
            let step = (v / 10).max(1);
            self.slider_changed(sl, v + dir * step);
            let d = self.mouse_dev;
            self.update_ring(d.0, d.1);
        }
    }

    fn ctrl_key(&mut self, code: u8, ch: Option<char>) {
        use mikro_gui::sys as k;
        let sh = self.shift;
        let letter = if (k::KEY_A..k::KEY_A + 26).contains(&code) { Some((b'a' + (code - k::KEY_A)) as char) } else { None };
        let cmd = match (letter, sh) {
            (Some('n'), _) => Some(Cmd::New),
            (Some('o'), _) => Some(Cmd::Open),
            (Some('s'), false) => Some(Cmd::Save),
            (Some('s'), true) => Some(Cmd::SaveAs),
            (Some('q'), _) => Some(Cmd::Quit),
            (Some('z'), false) => Some(Cmd::Undo),
            (Some('z'), true) | (Some('y'), _) => Some(Cmd::Redo),
            (Some('x'), false) => Some(Cmd::Cut),
            (Some('x'), true) => Some(Cmd::Crop),
            (Some('c'), _) => Some(Cmd::Copy),
            (Some('v'), false) => Some(Cmd::Paste),
            (Some('v'), true) => Some(Cmd::FlipV),
            (Some('h'), true) => Some(Cmd::FlipH),
            (Some('a'), _) => Some(Cmd::SelectAll),
            (Some('d'), _) => Some(Cmd::Deselect),
            (Some('r'), false) => Some(Cmd::ResizeImage),
            (Some('r'), true) => Some(Cmd::CanvasSize),
            (Some('i'), _) => Some(Cmd::Invert),
            (Some('u'), true) => Some(Cmd::Grayscale),
            (Some('b'), _) => Some(Cmd::BrightCon),
            (Some('g'), _) => Some(Cmd::Grid),
            _ => None,
        };
        let cmd = cmd.or_else(|| match code {
            c if c == k::KEY_0 => Some(Cmd::ZoomFit),
            c if c == k::KEY_1 => Some(Cmd::Zoom100),
            _ => match ch {
                Some('=') | Some('+') => Some(Cmd::ZoomIn),
                Some('-') | Some('_') => Some(Cmd::ZoomOut),
                Some(']') | Some('\u{1d}') => Some(Cmd::RotCw),
                Some('[') | Some('\u{1b}') => Some(Cmd::RotCcw),
                _ => None,
            },
        });
        if let Some(c) = cmd {
            if self.cmd_enabled(c) {
                self.run(c);
            }
        }
    }

    // ── Commands ─────────────────────────────────────────────────────────────

    pub fn has_sel(&self) -> bool {
        self.sel.is_some() || self.float.is_some()
    }

    pub fn cmd_enabled(&self, c: Cmd) -> bool {
        match c {
            Cmd::Undo => self.hist.can_undo() || self.sess.is_some(),
            Cmd::Redo => self.hist.can_redo(),
            Cmd::Cut | Cmd::Delete | Cmd::Deselect | Cmd::Crop => self.has_sel(),
            Cmd::Paste => self.clip.is_some() || matches!(widget::clip_format(), widget::ClipFormat::Image { .. }),
            _ => true,
        }
    }
    pub fn cmd_checked(&self, c: Cmd) -> bool {
        c == Cmd::Grid && self.view.grid
    }

    pub fn run(&mut self, c: Cmd) {
        match c {
            Cmd::New => self.guard(After::New),
            Cmd::Open => self.guard(After::Open),
            Cmd::Save => self.save(),
            Cmd::SaveAs => {
                self.commit_all();
                self.open_save_dialog();
            }
            Cmd::Quit => self.guard(After::Exit),
            Cmd::Undo => self.undo(),
            Cmd::Redo => self.redo(),
            Cmd::Copy => self.copy(),
            Cmd::Cut => {
                self.copy();
                self.delete_sel();
            }
            Cmd::Paste => self.paste(),
            Cmd::Delete => self.delete_sel(),
            Cmd::SelectAll => {
                self.commit_all();
                let old = self.sel;
                self.dirty_ants(old);
                self.sel = Some(self.img_rect());
                self.dirty_ants(self.sel);
                self.dirty_section(Section::Status);
                self.set_tool(Tool::Select);
            }
            Cmd::Deselect => {
                self.commit_all();
                let old = self.sel.take();
                self.dirty_ants(old);
                self.dirty_section(Section::Status);
            }
            Cmd::Crop => self.crop(),
            Cmd::ResizeImage => self.open_form(FormKind::Resize),
            Cmd::CanvasSize => self.open_form(FormKind::CanvasSize),
            Cmd::RotCw | Cmd::RotCcw => self.rotate90(c == Cmd::RotCw),
            Cmd::Rot180 | Cmd::FlipH | Cmd::FlipV => self.flip(c),
            Cmd::Invert | Cmd::Grayscale | Cmd::Sepia | Cmd::Sharpen => self.adjust(c),
            Cmd::BrightCon => self.open_form(FormKind::BrightCon),
            Cmd::Blur => self.open_form(FormKind::Blur),
            Cmd::ZoomIn => {
                let z = self.view.step(1);
                self.zoom_to(z, None);
            }
            Cmd::ZoomOut => {
                let z = self.view.step(-1);
                self.zoom_to(z, None);
            }
            Cmd::ZoomFit => {
                self.view.zoom = self.view.fit_zoom(self.w, self.h);
                self.view.clamp_pan(self.w, self.h);
                self.ring = None;
                self.dirty_view();
                self.dirty_section(Section::Status);
            }
            Cmd::Zoom100 => self.zoom_to(Q, None),
            Cmd::Grid => {
                self.view.grid = !self.view.grid;
                self.dirty_view();
            }
        }
    }

    fn undo(&mut self) {
        // An open session (moving block / text) is undone as a whole.
        self.commit_all();
        match self.hist.undo(&mut self.px, &mut self.w, &mut self.h) {
            Some((r, whole)) => self.after_history(r, whole, "paint2.undone"),
            None => self.set_status("paint2.nothing_undo", None),
        }
    }
    fn redo(&mut self) {
        self.commit_all();
        match self.hist.redo(&mut self.px, &mut self.w, &mut self.h) {
            Some((r, whole)) => self.after_history(r, whole, "paint2.redone"),
            None => self.set_status("paint2.nothing_redo", None),
        }
    }
    fn after_history(&mut self, r: IRect, whole: bool, msg: &'static str) {
        if whole {
            let old = self.sel.take();
            self.dirty_ants(old);
            self.view.clamp_pan(self.w, self.h);
            self.full();
        } else {
            self.dirty_img(r);
        }
        self.set_modified();
        self.set_status(msg, None);
    }

    fn copy(&mut self) {
        self.text_commit();
        let data = if let Some(f) = &self.float {
            Some((f.r.w, f.r.h, f.px.clone()))
        } else if let Some(s) = self.sel.map(|s| s.intersect(self.img_rect())).filter(|s| !s.is_empty()) {
            Some((s.w, s.h, filters::crop(&self.px, self.w, s)))
        } else {
            None
        };
        if let Some((w, h, px)) = data {
            // Also on the system (image) clipboard, so other apps can paste it.
            let img = image::Image { w: w as u32, h: h as u32, px: px.clone() };
            let shared = widget::clip_write_image(&img);
            self.clip_serial = if shared { clip_serial() } else { u64::MAX };
            self.clip = Some((w, h, px));
            self.set_status(if shared { "paint2.copied" } else { "paint2.copied_local" }, None);
        }
    }

    /// What Paste inserts: an image on the system clipboard (put there by
    /// another app — a screenshot, an image viewer), else Paint's own copy.
    fn paste_source(&mut self) -> Option<(i32, i32, Vec<u32>)> {
        if let widget::ClipFormat::Image { .. } = widget::clip_format() {
            let ours = self.clip.is_some() && clip_serial() == self.clip_serial;
            if !ours {
                if let Some(img) = widget::clip_read_image() {
                    let (w, h) = (img.w as i32, img.h as i32);
                    if w > 0 && h > 0 && img.px.len() >= (w as usize) * (h as usize) {
                        let (nw, nh) = io::fit_limits(w, h);
                        let px = if (nw, nh) == (w, h) { img.px } else { filters::resize(&img.px, w, h, nw, nh) };
                        return Some((nw, nh, px));
                    }
                }
            }
        }
        self.clip.clone()
    }

    fn paste(&mut self) {
        let Some((cw, ch, px)) = self.paste_source() else { return };
        self.commit_all();
        // At the selection, else the top-left of what is visible.
        let (x, y) = match self.sel {
            Some(s) => (s.x, s.y),
            None => {
                let (ix, iy) = self.view.to_image(self.view.vr.x, self.view.vr.y);
                (ix.clamp(0, (self.w - 1).max(0)), iy.clamp(0, (self.h - 1).max(0)))
            }
        };
        let old = self.sel.take();
        self.dirty_ants(old);
        self.begin();
        let r = IRect::new(x, y, cw, ch);
        self.float = Some(Float { r, px, hole: IRect::EMPTY });
        self.place(r);
        self.set_tool(Tool::Select);
        self.set_status("paint2.pasted", None);
    }

    fn delete_sel(&mut self) {
        self.text_commit();
        if let Some(f) = self.float.take() {
            let old = f.r.intersect(self.img_rect());
            raster::copy_rect(&mut self.px, &self.snap, self.w, old);
            raster::fill_rect(&mut self.px, self.w, f.hole.intersect(old), 0);
            self.end();
            self.dirty_img(f.r);
            self.sel = None;
        } else if let Some(s) = self.sel.map(|s| s.intersect(self.img_rect())).filter(|s| !s.is_empty()) {
            self.begin();
            raster::fill_rect(&mut self.px, self.w, s, 0);
            self.touch(s);
            self.end();
            self.dirty_img(s);
        }
        self.dirty_section(Section::Status);
    }

    /// Replace the whole image (crop / resize / rotate 90° / canvas size),
    /// recording the old one for undo.
    fn replace_image(&mut self, px: Vec<u32>, w: i32, h: i32) {
        let old = core::mem::replace(&mut self.px, px);
        self.hist.push(Patch::Whole { w: self.w, h: self.h, px: old });
        self.w = w;
        self.h = h;
        self.sel = None;
        self.snap = Vec::new();
        self.mask = Vec::new();
        self.view.clamp_pan(w, h);
        self.set_modified();
        self.full();
    }

    fn crop(&mut self) {
        self.commit_all();
        let Some(s) = self.sel.map(|s| s.intersect(self.img_rect())).filter(|s| !s.is_empty()) else { return };
        let px = filters::crop(&self.px, self.w, s);
        self.replace_image(px, s.w, s.h);
        self.set_status("paint2.cropped", None);
    }

    fn rotate90(&mut self, cw: bool) {
        self.text_commit();
        if self.has_sel() {
            if !self.ensure_float() {
                return;
            }
            let Some(f) = self.float.as_mut() else { return };
            let (w, h) = (f.r.w, f.r.h);
            let npx = if cw { filters::rotate90_cw(&f.px, w, h) } else { filters::rotate90_ccw(&f.px, w, h) };
            f.px = npx;
            let (cx, cy) = (f.r.x + w / 2, f.r.y + h / 2);
            let nr = IRect::new(cx - h / 2, cy - w / 2, h, w);
            // `place` restores the old rect (f.r) before stamping the new one.
            let old = f.r;
            self.place(nr);
            self.dirty_img(old);
            self.dirty_section(Section::Status);
            return;
        }
        self.commit_all();
        let px = if cw { filters::rotate90_cw(&self.px, self.w, self.h) } else { filters::rotate90_ccw(&self.px, self.w, self.h) };
        let (w, h) = (self.h, self.w);
        self.replace_image(px, w, h);
    }

    fn flip(&mut self, c: Cmd) {
        self.text_commit();
        let apply = |px: &mut [u32], w: i32, r: IRect| match c {
            Cmd::FlipH => filters::flip_h(px, w, r),
            Cmd::FlipV => filters::flip_v(px, w, r),
            _ => filters::rotate180(px, w, r),
        };
        if self.has_sel() {
            if !self.ensure_float() {
                return;
            }
            let Some(f) = self.float.as_mut() else { return };
            let r = f.r;
            apply(&mut f.px, r.w, IRect::new(0, 0, r.w, r.h));
            self.place(r);
            return;
        }
        self.commit_all();
        let r = self.img_rect();
        self.hist.push(Patch::region(&self.px, self.w, r));
        apply(&mut self.px, self.w, r);
        self.set_modified();
        self.dirty_img(r);
    }

    /// The rect an adjustment applies to: the selection, else the image.
    fn target_rect(&mut self) -> IRect {
        self.commit_all();
        self.paint_clip()
    }

    fn adjust(&mut self, c: Cmd) {
        let r = self.target_rect();
        if r.is_empty() {
            return;
        }
        self.hist.push(Patch::region(&self.px, self.w, r));
        match c {
            Cmd::Invert => filters::invert(&mut self.px, self.w, r),
            Cmd::Grayscale => filters::grayscale(&mut self.px, self.w, r),
            Cmd::Sepia => filters::sepia(&mut self.px, self.w, r),
            _ => filters::sharpen(&mut self.px, self.w, r),
        }
        self.set_modified();
        self.dirty_img(r);
    }

    // ── Forms ────────────────────────────────────────────────────────────────

    fn open_form(&mut self, k: FormKind) {
        self.commit_all();
        let (w, h) = (self.w, self.h);
        let f = match k {
            FormKind::New => Form::new(
                k,
                "paint.new_image",
                alloc::vec![
                    Form::num("paint2.f_width", w, 1, io::MAX_SIDE, "paint2.unit_px"),
                    Form::num("paint2.f_height", h, 1, io::MAX_SIDE, "paint2.unit_px"),
                    Form::choice("paint2.f_background", &["paint2.bg_white", "paint2.bg_transparent", "paint2.secondary"], 0),
                ],
            ),
            FormKind::Resize => Form::new(
                k,
                "paint2.m_resize",
                alloc::vec![
                    Form::num("paint2.f_width", w, 1, io::MAX_SIDE, "paint2.unit_px"),
                    Form::num("paint2.f_height", h, 1, io::MAX_SIDE, "paint2.unit_px"),
                    Form::check("paint2.f_keep_ratio", true),
                ],
            ),
            FormKind::CanvasSize => Form::new(
                k,
                "paint2.m_canvas",
                alloc::vec![
                    Form::num("paint2.f_width", w, 1, io::MAX_SIDE, "paint2.unit_px"),
                    Form::num("paint2.f_height", h, 1, io::MAX_SIDE, "paint2.unit_px"),
                    Form::anchor("paint2.f_anchor", 4),
                ],
            ),
            FormKind::BrightCon => Form::new(
                k,
                "paint2.m_bc",
                alloc::vec![Form::slider("paint2.f_brightness", 0, -100, 100), Form::slider("paint2.f_contrast", 0, -100, 100)],
            ),
            FormKind::Blur => Form::new(k, "paint2.m_blur", alloc::vec![Form::slider("paint2.f_radius", 3, 1, 40)]),
            FormKind::JpegQuality => Form::new(k, "paint2.jpeg_title", alloc::vec![Form::slider("paint2.f_quality", self.jpeg_q as i32, 1, 100)]),
        };
        if matches!(k, FormKind::BrightCon | FormKind::Blur) {
            self.form_rect = self.paint_clip();
            self.begin();
        }
        self.form = Some(f);
        if k == FormKind::Blur {
            self.form_preview();
        }
        self.full();
    }

    /// Re-run the live preview of an adjustment form from the snapshot.
    fn form_preview(&mut self) {
        let Some(f) = &self.form else { return };
        let r = self.form_rect;
        if r.is_empty() || self.sess.is_none() {
            return;
        }
        let (a, b) = (f.value(0), if f.fields.len() > 1 { f.value(1) } else { 0 });
        let kind = f.kind;
        raster::copy_rect(&mut self.px, &self.snap, self.w, r);
        match kind {
            FormKind::BrightCon => filters::brightness_contrast(&mut self.px, self.w, r, a, b),
            FormKind::Blur => filters::blur(&mut self.px, self.w, r, a),
            _ => {}
        }
        self.touch(r);
        self.full();
    }

    fn on_form_ev(&mut self, ev: FormEv) {
        match ev {
            FormEv::None => {}
            FormEv::Redraw => self.full(),
            FormEv::Changed(i) => {
                self.form_linked(i);
                self.full();
            }
            FormEv::Settled(_) => self.form_preview(),
            FormEv::Ok => self.form_ok(),
            FormEv::Cancel => {
                let f = self.form.take();
                if let Some(f) = f {
                    match f.kind {
                        FormKind::BrightCon | FormKind::Blur => self.cancel(),
                        FormKind::JpegQuality => {
                            self.pending_save = None;
                            self.after = None;
                        }
                        _ => {}
                    }
                }
                self.full();
            }
        }
    }

    /// Keep-proportions linkage in the Resize form.
    fn form_linked(&mut self, i: usize) {
        let (w, h) = (self.w as i64, self.h as i64);
        let Some(f) = self.form.as_mut() else { return };
        if f.kind != FormKind::Resize || f.value(2) == 0 {
            return;
        }
        match i {
            0 => {
                if let Some(v) = f.raw(0) {
                    let nh = div_round(v as i64 * h, w).clamp(1, io::MAX_SIDE as i64) as i32;
                    f.set_num(1, nh);
                }
            }
            1 => {
                if let Some(v) = f.raw(1) {
                    let nw = div_round(v as i64 * w, h).clamp(1, io::MAX_SIDE as i64) as i32;
                    f.set_num(0, nw);
                }
            }
            _ => {}
        }
    }

    fn form_ok(&mut self) {
        let Some(f) = self.form.take() else { return };
        self.full();
        match f.kind {
            FormKind::New => {
                let (w, h) = io::fit_limits(f.value(0), f.value(1));
                let fill = match f.value(2) {
                    0 => 0xFFFF_FFFF,
                    1 => 0,
                    _ => self.sec,
                };
                self.new_doc(w, h, fill);
            }
            FormKind::Resize => {
                let (w, h) = io::fit_limits(f.value(0), f.value(1));
                if (w, h) != (self.w, self.h) {
                    let px = filters::resize(&self.px, self.w, self.h, w, h);
                    self.replace_image(px, w, h);
                    self.set_status("paint2.resized", None);
                }
            }
            FormKind::CanvasSize => {
                let (w, h) = io::fit_limits(f.value(0), f.value(1));
                let a = f.value(2);
                let (col, row) = (a % 3, a / 3);
                let ox = col * (w - self.w) / 2;
                let oy = row * (h - self.h) / 2;
                if (w, h) != (self.w, self.h) {
                    let px = filters::canvas_resize(&self.px, self.w, self.h, w, h, ox, oy, self.sec);
                    self.replace_image(px, w, h);
                }
            }
            FormKind::BrightCon | FormKind::Blur => {
                // Make sure the preview matches the final values, then record it.
                self.form = Some(f);
                self.form_preview();
                let neutral = self.form.as_ref().map_or(false, |f| f.kind == FormKind::BrightCon && f.value(0) == 0 && f.value(1) == 0);
                self.form = None;
                if neutral {
                    self.cancel();
                } else {
                    self.end();
                }
            }
            FormKind::JpegQuality => {
                self.jpeg_q = f.value(0).clamp(1, 100) as u8;
                self.jpeg_asked = true;
                if let Some(p) = self.pending_save.take() {
                    if self.write(&p) {
                        if let Some(a) = self.after.clone() {
                            self.perform(a);
                        }
                    } else {
                        self.after = None;
                    }
                }
            }
        }
    }

    // ── Files ────────────────────────────────────────────────────────────────

    fn new_doc(&mut self, w: i32, h: i32, fill: u32) {
        self.reset_doc(w, h, alloc::vec![fill; (w * h) as usize]);
        self.path = None;
        self.suggest = String::from("untitled.png");
        self.set_status("paint.new_image", None);
    }

    fn reset_doc(&mut self, w: i32, h: i32, px: Vec<u32>) {
        self.text = None;
        self.float = None;
        self.sess = None;
        self.drag = Drag::None;
        self.sel = None;
        self.w = w;
        self.h = h;
        self.px = px;
        self.snap = Vec::new();
        self.mask = Vec::new();
        self.hist.clear();
        self.modified = false;
        self.jpeg_asked = false;
        self.fit_initial();
        self.full();
    }

    pub fn load(&mut self, path: &str) -> bool {
        let name = io::base(path);
        let Some(l) = io::load(path) else {
            self.set_status("paint.open_failed", Some(name));
            return false;
        };
        self.reset_doc(l.w, l.h, l.px);
        if io::fmt_of(name).is_some() {
            self.path = Some(String::from(path));
            self.suggest = String::from(name);
        } else {
            self.path = None;
            self.suggest = String::from(io::stem(name)) + ".png";
        }
        let key = if l.scaled { "paint2.opened_scaled" } else { "paint.opened" };
        self.set_status(key, Some(name));
        true
    }

    fn open_save_dialog(&mut self) {
        let dir = io::dir_of(self.path.as_deref());
        let name = self.doc_name();
        self.dialog = Some(FileDialog::save(&dir, &name, io::SAVE_EXTS));
        self.full();
    }

    fn save(&mut self) {
        self.commit_all();
        match self.path.clone() {
            Some(p) if io::fmt_of(&p).is_some() => {
                self.save_to(&p);
            }
            _ => self.open_save_dialog(),
        }
    }

    /// Save to `path` (asking for the JPEG quality first, once per document).
    /// False if it failed or is waiting for the quality form.
    fn save_to(&mut self, path: &str) -> bool {
        let mut p = String::from(path);
        if io::fmt_of(&p).is_none() {
            p.push_str(".png");
        }
        if io::fmt_of(&p) == Some(Fmt::Jpeg) && !self.jpeg_asked {
            self.pending_save = Some(p);
            self.open_form(FormKind::JpegQuality);
            return false;
        }
        self.write(&p)
    }

    fn write(&mut self, p: &str) -> bool {
        let fmt = io::fmt_of(p).unwrap_or(Fmt::Png);
        let Some(bytes) = io::encode(&self.px, self.w, self.h, fmt, self.jpeg_q) else {
            self.set_status("paint2.encode_failed", Some(io::base(p)));
            return false;
        };
        if sys::write_file(&io::cstr(p), &bytes) {
            self.set_status("paint.saved", Some(io::base(p)));
            self.suggest = String::from(io::base(p));
            self.path = Some(String::from(p));
            self.modified = false;
            self.dirty_section(Section::Top);
            true
        } else {
            self.set_status("paint.save_failed", Some(p));
            false
        }
    }

    fn guard(&mut self, a: After) {
        self.commit_all();
        if self.modified {
            let title = trf("fd.save_changes", &self.doc_name());
            self.confirm.open_tagged(0, &title, tr("fd.unsaved_body"), &[tr("common.save"), tr("fd.dont_save"), tr("common.cancel")]);
            self.after = Some(a);
            self.full();
        } else {
            self.perform(a);
        }
    }

    pub fn perform(&mut self, a: After) {
        self.after = None;
        match a {
            After::New => self.open_form(FormKind::New),
            After::Open => {
                let dir = io::dir_of(self.path.as_deref());
                self.dialog = Some(FileDialog::open(&dir, io::OPEN_EXTS));
                self.full();
            }
            After::OpenPath(p) => {
                self.load(&p);
            }
            After::Exit => self.want_exit = true,
        }
    }

    fn on_confirm(&mut self, i: usize) {
        let Some(a) = self.after.clone() else { return };
        match i {
            0 => match self.path.clone() {
                Some(p) if io::fmt_of(&p).is_some() => {
                    if self.save_to(&p) {
                        self.perform(a);
                    } else if self.pending_save.is_none() {
                        self.after = None;
                    }
                }
                _ => self.open_save_dialog(),
            },
            1 => self.perform(a),
            _ => self.after = None,
        }
    }

    pub fn apply_outcome(&mut self, out: Outcome) {
        match out {
            Outcome::Pending(r) => {
                if r {
                    self.full();
                }
            }
            Outcome::Cancel => {
                self.dialog = None;
                self.after = None;
                self.full();
            }
            Outcome::Accept(path) => {
                let save = self.dialog.as_ref().map_or(false, |d| d.is_save());
                self.dialog = None;
                self.full();
                if save {
                    if self.save_to(&path) {
                        if let Some(a) = self.after.clone() {
                            self.perform(a);
                        }
                    } else if self.pending_save.is_none() {
                        self.after = None;
                    }
                } else {
                    self.load(&path);
                }
            }
        }
    }

    /// Per-loop tick: the file dialog's lone-Esc timer and tooltips.
    pub fn tick(&mut self, now: i64) {
        if let Some(o) = self.dialog.as_mut().map(|d| d.tick()) {
            self.apply_outcome(o);
        }
        if self.hover.is_some() && !self.tip_shown && !self.modal() && self.menu.is_none() && now - self.tip_since >= 500 {
            if ui::tip_text(self, self.hover.unwrap_or(Hit::Swap)).is_some() {
                self.tip_shown = true;
                self.overlay_dirty = true;
            } else {
                self.tip_since = i64::MAX / 2;
            }
        }
    }

    /// A file dropped on the window.
    pub fn on_drop(&mut self, paths: Vec<String>) {
        self.dnd_over = false;
        self.full();
        let Some(p) = paths.into_iter().find(|p| io::is_image_name(p)) else {
            self.set_status("paint2.drop_not_image", None);
            return;
        };
        if self.modal() {
            return;
        }
        self.guard(After::OpenPath(p));
    }

    pub fn set_dnd_over(&mut self, on: bool) {
        if self.dnd_over != on {
            self.dnd_over = on;
            let v = self.view.vr;
            self.dmg.rects.push(v);
        }
    }

    /// Close request from the window manager.
    pub fn on_close_request(&mut self) {
        if !self.modal() {
            self.drag = Drag::None;
            self.menu = None;
            self.picker = None;
            self.guard(After::Exit);
        }
    }

    /// Focus lost: forget held keys.
    pub fn on_blur(&mut self) {
        self.space = false;
        self.shift = false;
        self.ctrl = false;
    }

}

/// The system clipboard's change serial.
fn clip_serial() -> u64 {
    let mut info = sys::ClipInfo::zeroed();
    sys::clip_info(&mut info);
    info.serial
}
