//! MikroOS Preview — a windowed image + PDF viewer (window-server client).
//!
//! PDF documents (`.pdf`) open in the PDF viewer (`pdfview.rs`): continuous
//! scrolling, thumbnails, zoom, rotation, text selection + copy, Find and
//! document info, rendered by the vendored no_std `hayro` (`pdf.rs`). This
//! app is built for the hard-float target (see Cargo.toml). Selectable text
//! over pages AND images is a [`textlayer::TextLayer`] overlay — see
//! [`State::set_text_overlay`] (the hook OCR plugs into).
//!
//! Browses the raster images in a directory, decodes the current one with the
//! shared `mikro-image` decoders (PNG/JPEG/GIF/BMP/ICO/SVG), and shows it fit-to-window
//! with zoom (fit / 100% / +/-), 90° rotation, and prev/next — plus a bottom
//! filmstrip of the images in the folder. Mac-Preview-style toolbar. The chrome
//! renders at 2× supersampling; the photo itself is blitted at 1× device pixels
//! (bilinear-fit) so large images stay fast.
//!
//! Open (toolbar button, Ctrl+O or O) picks any image through the shared file
//! dialog and switches the filmstrip to that image's folder. Toolbar buttons
//! show hover tooltips; all strings are localized and follow the text size.
//!
//! Animated GIFs play in place, streamed one frame at a time (memory stays at
//! one frame). A pill at the bottom of the view shows the frame number and
//! toggles play/pause; only the view is repainted per frame, and nothing is
//! repainted between frames.
//!
//! Keys: ← / P / , previous · → / N / . / Space next · + / − zoom ·
//! F fit · 1 actual size · R rotate · K play/pause · ] next frame · Ctrl+O open.
//! With a text overlay on an image: drag to select, Ctrl+A, Ctrl+C.
//!
//! Right-to-left locales mirror the chrome (toolbar groups, the prev/next
//! chevrons and arrow keys, the filmstrip order); the image is never mirrored.

#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

// Image mode: the decoded photo + backbuffers. PDF mode: rendered pages
// (48 MiB cache budget, 32 MiB max per page) + thumbnails (10 MiB) + hayro caches.
pub const GUI_HEAP_SIZE: usize = 112 * 1024 * 1024;

use mikro_gui::sys;
#[path = "../../src/rt.rs"]
mod rt;
mod pdf;
mod pdfview;
mod textlayer;
use mikro_gui::canvas;
use mikro_gui::filedialog::{FileDialog, Outcome};
use mikro_gui::i18n::{self, is_rtl, tr, trf};
use mikro_gui::image;
use mikro_gui::widget::tpx;
use mikro_gui::ttf;
use mikro_gui::wsproto;

use alloc::string::String;
use alloc::vec::Vec;
use canvas::Canvas;
use image::Image;
use pdfview::{PdfView, Place};
use textlayer::TextLayer;

const W: u32 = 1000;
const H: u32 = 680;

// Palette
#[allow(non_snake_case)]
fn BG() -> u32 { mikro_gui::apptheme::pick(0xEEF0F4, 0x14161E) }
#[allow(non_snake_case)]
fn TOOLBAR_BG() -> u32 { mikro_gui::apptheme::pick(0xF8F9FB, 0x1B1E28) }
#[allow(non_snake_case)]
fn STRIP_BG() -> u32 { mikro_gui::apptheme::pick(0xF1F2F6, 0x10121A) }
#[allow(non_snake_case)]
fn FG() -> u32 { mikro_gui::apptheme::pick(0x1B2230, 0xE8E9F0) }
#[allow(non_snake_case)]
fn MUTED() -> u32 { mikro_gui::apptheme::pick(0x6A7286, 0x9498A8) }
#[allow(non_snake_case)]
fn FAINT() -> u32 { mikro_gui::apptheme::pick(0x9AA1B2, 0x686C7C) }
#[allow(non_snake_case)]
fn ACCENT() -> u32 { mikro_gui::design::color::accent() }
#[allow(non_snake_case)]
fn BTN_BG() -> u32 { mikro_gui::apptheme::pick(0xE6E8EF, 0x262A36) }
#[allow(non_snake_case)]
fn BTN_HOVER() -> u32 { mikro_gui::apptheme::pick(0xDADDE6, 0x323748) }
#[allow(non_snake_case)]
fn DIVIDER() -> u32 { mikro_gui::apptheme::pick(0xE1E4EB, 0x262A36) }
#[allow(non_snake_case)]
fn CHECKER_A() -> u32 { mikro_gui::apptheme::pick(0xE6E8EE, 0x1A1D26) }
#[allow(non_snake_case)]
fn CHECKER_B() -> u32 { mikro_gui::apptheme::pick(0xF3F4F7, 0x222632) }
#[allow(non_snake_case)]
fn TIP_BG() -> u32 { mikro_gui::apptheme::pick(0x2B2D3A, 0x2B2D3A) }
/// Pointer rest time before a tooltip appears.
const TIP_DELAY_MS: i64 = 500;
/// File types the Open dialog lists (images and PDF documents).
const OPEN_EXTS: &[&str] = &["bmp", "png", "jpg", "jpeg", "gif", "ico", "svg", "pdf"];
/// Shortest frame time we play: GIFs ask for as little as 20 ms, which under
/// emulation would spend the CPU on repaints.
const MIN_FRAME_MS: i64 = 30;
/// Hover index of the play/pause pill (after the toolbar buttons).
const PILL_HOVER: i32 = BUTTONS.len() as i32;

const TOOLBAR_H: i32 = 52;
const STRIP_H: i32 = 84;

fn view_top() -> i32 { TOOLBAR_H }
fn view_bottom(wh: i32) -> i32 { wh - STRIP_H }
fn view_h(wh: i32) -> i32 { (view_bottom(wh) - view_top()).max(0) }

/// Supersample factor for a window of `w`×`h`: 2× while the 2× backbuffer stays
/// under ~24 MiB, else 1× (a maximized 1080p window would need 33 MiB at 2×,
/// on top of the decoded photo). PDF mode always draws at 1× (pages are
/// rendered at device resolution; the chrome draws at the UI scale).
fn ss_for(w: u32, h: u32, pdf: bool) -> i32 {
    if !pdf && (w as u64) * (h as u64) * 16 <= 24 * 1024 * 1024 { 2 } else { 1 }
}

// ── Image directory scan ─────────────────────────────────────────────────────
fn is_raster(name: &str) -> bool {
    let e = match name.rfind('.') { Some(i) => &name[i + 1..], None => return false };
    matches!(e, "bmp" | "png" | "jpg" | "jpeg" | "ico" | "gif" | "BMP" | "PNG" | "JPG" | "JPEG" | "GIF" | "pdf" | "PDF")
}

fn is_pdf(path: &str) -> bool {
    path.len() > 4 && path[path.len() - 4..].eq_ignore_ascii_case(".pdf")
}

fn scan_dir(dir: &str, out: &mut Vec<String>) {
    let mut cpath = Vec::with_capacity(dir.len() + 1);
    cpath.extend_from_slice(dir.as_bytes());
    cpath.push(0);
    let mut idx = 0u64;
    loop {
        let mut de = sys::DirEntry::zeroed();
        if sys::readdir(&cpath, idx, &mut de) <= 0 { break; }
        idx += 1;
        if de.is_dir() { continue; }
        let name = de.name_str();
        if is_raster(name) {
            let mut p = String::from(dir);
            if !p.ends_with('/') { p.push('/'); }
            p.push_str(name);
            out.push(p);
        }
        if idx > 2048 { break; }
    }
}

/// System UI scale (1 or 2): logical px = window px ÷ scale.
fn us() -> i32 {
    mikro_gui::apptheme::ui_scale()
}

/// Startup "open this file" hook: the image to show comes from argv[1] when
/// the launcher passed one, else from the Files handoff file
/// `/tmp/.open-preview` (an absolute path; read once, then unlinked so a later
/// plain launch doesn't reopen it).
fn startup_open_path(argc: usize, argv: *const *const u8) -> Option<String> {
    if argc > 1 && !argv.is_null() {
        // SAFETY: the kernel's ELF loader lays out argc C-string pointers.
        let arg = unsafe {
            let p = *argv.add(1);
            if p.is_null() { None } else {
                let mut n = 0;
                while n < 1024 && *p.add(n) != 0 { n += 1; }
                core::str::from_utf8(core::slice::from_raw_parts(p, n)).ok().map(String::from)
            }
        };
        if let Some(a) = arg { if !a.is_empty() { return Some(a); } }
    }
    let bytes = sys::read_file(b"/tmp/.open-preview\0")?;
    let _ = sys::unlink(b"/tmp/.open-preview\0");
    let s = core::str::from_utf8(&bytes).ok()?.trim();
    if s.is_empty() { None } else { Some(String::from(s)) }
}

fn parent_dir(path: &str) -> &str {
    match path.rfind('/') { Some(0) => "/", Some(i) => &path[..i], None => "." }
}

fn base_name(path: &str) -> &str {
    match path.rfind('/') { Some(i) => &path[i + 1..], None => path }
}

fn num(n: u64) -> String {
    i18n::fmt().int(n as i64)
}

/// Rotate an image 90° clockwise into a new buffer.
fn rotate90(img: &Image) -> Image {
    let (w, h) = (img.w as usize, img.h as usize);
    let mut out = Image::new(img.h, img.w);
    for y in 0..h {
        for x in 0..w {
            // dst (x',y') = (h-1-y, x); dst is h wide.
            let nx = h - 1 - y;
            let ny = x;
            out.px[ny * h + nx] = img.px[y * w + x];
        }
    }
    out
}

// ── Supersampled drawing pen (chrome only) ───────────────────────────────────
struct Pen<'a> {
    c: &'a mut Canvas,
    s: i32,
}
impl<'a> Pen<'a> {
    fn rect(&mut self, x: i32, y: i32, w: i32, h: i32, col: u32) {
        self.c.fill_rect(x * self.s, y * self.s, (w * self.s).max(0) as u32, (h * self.s).max(0) as u32, col);
    }
    fn rrect(&mut self, x: i32, y: i32, w: i32, h: i32, r: i32, col: u32) {
        self.c.fill_round_rect_aa(x * self.s, y * self.s, (w * self.s).max(0) as u32, (h * self.s).max(0) as u32, (r * self.s).max(0) as u32, col);
    }
    /// Text sizes are base px, scaled by the system text size.
    fn measure(&mut self, t: &str, px: i32) -> i32 {
        self.c.measure_text_px(t, (th(px) * self.s).max(1) as u32) / self.s
    }
    fn text(&mut self, x: i32, y: i32, t: &str, col: u32, px: i32) {
        self.c.draw_text_px(x * self.s, y * self.s, t, col, (th(px) * self.s).max(1) as u32);
    }
    fn text_c(&mut self, cx: i32, y: i32, t: &str, col: u32, px: i32) {
        let w = self.measure(t, px);
        self.text(cx - w / 2, y, t, col, px);
    }
    fn elide(&mut self, t: &str, px: i32, max_w: i32) -> String {
        if self.measure(t, px) <= max_w { return String::from(t); }
        let mut s = String::from(t);
        while !s.is_empty() && self.measure(&(s.clone() + "…"), px) > max_w { s.pop(); }
        s + "…"
    }
}

/// Scaled text height for base size `px`.
fn th(px: i32) -> i32 { tpx(px as u32) as i32 }

// ── Toolbar buttons ──────────────────────────────────────────────────────────
#[derive(Clone, Copy, PartialEq, Eq)]
enum Btn { Prev, Next, Open, ZoomOut, ZoomIn, Fit, Actual, Rotate }
/// (button, label — a glyph, or an i18n key when `localized`, tooltip key,
/// shortcut). In RTL the ‹ › glyphs are flipped by the text engine's bidi
/// mirroring (a neutral-only label takes the UI direction); the arrow
/// shortcuts are swapped by [`btn_shortcut`].
const BUTTONS: [(Btn, &str, bool, &str, &str); 8] = [
    (Btn::Prev, "‹", false, "preview.prev", "←"),
    (Btn::Next, "›", false, "preview.next", "→"),
    (Btn::Open, "common.open", true, "preview.open_tip", "Ctrl+O"),
    (Btn::ZoomOut, "−", false, "preview.zoom_out", "−"),
    (Btn::ZoomIn, "+", false, "preview.zoom_in", "+"),
    (Btn::Fit, "preview.fit", true, "preview.fit_tip", "F"),
    (Btn::Actual, "100%", false, "preview.actual", "1"),
    (Btn::Rotate, "⟳", false, "preview.rotate", "R"),
];
fn btn_label(i: usize) -> String {
    let (b, l, loc, _, _) = BUTTONS[i];
    match b {
        Btn::Actual => i18n::fmt().percent(100),
        _ => String::from(if loc { tr(l) } else { l }),
    }
}
fn btn_shortcut(i: usize) -> &'static str {
    match (BUTTONS[i].0, is_rtl()) {
        (Btn::Prev, true) => "→",
        (Btn::Next, true) => "←",
        _ => BUTTONS[i].4,
    }
}

struct State {
    paths: Vec<String>,
    idx: usize,
    img: Option<Image>,  // decoded current (after rotation)
    /// Animated GIF being played (owns the file bytes; decodes frame by frame).
    anim: Option<image::gif::Animation>,
    frames: usize,       // frame count of `anim`
    playing: bool,
    next_at: i64,        // uptime (ms) when the next frame is due
    loops_done: u16,
    /// Play/pause pill rect, measured at the last draw.
    pill: Option<(i32, i32, i32, i32)>,
    rot: u8,             // 0..3 (×90°)
    zoom: f32,           // 1.0 = fit
    hover: i32,          // hovered button index, -1 none
    err: bool,
    ww: i32,             // current window size (starts W×H; RESIZE changes it)
    wh: i32,
    /// Button rects measured at the last draw (labels are localized).
    rects: [(i32, i32, i32, i32); 8],
    /// Open dialog, when showing.
    dialog: Option<FileDialog>,
    // Tooltip
    tip_since: i64,
    tip_shown: bool,
    mouse: (i32, i32),
    /// Modifier keys held (from KEYEV).
    mods: u8,
    /// The open PDF (PDF mode), else None (image mode).
    pdf: Option<PdfView>,
    /// i18n key of the reason the current file couldn't be shown.
    err_key: &'static str,
    /// Selectable text over the current image (OCR), in ORIGINAL image
    /// pixels (before the view rotation), its selection (anchor, caret) and
    /// whether a selection drag is in progress.
    img_text: Option<TextLayer>,
    img_sel: Option<(usize, usize)>,
    img_drag: bool,
    /// Where the image was drawn at the last paint (canvas px).
    img_place: Option<Place>,
}

impl State {
    fn load_current(&mut self) {
        self.img = None;
        self.anim = None;
        self.frames = 0;
        self.pill = None;
        self.rot = 0;
        self.zoom = 1.0;
        self.err = false;
        self.err_key = "preview.decode_failed";
        self.pdf = None;
        self.img_text = None;
        self.img_sel = None;
        self.img_drag = false;
        self.img_place = None;
        if self.paths.is_empty() { return; }
        let path = &self.paths[self.idx];
        let mut cpath = Vec::with_capacity(path.len() + 1);
        cpath.extend_from_slice(path.as_bytes());
        cpath.push(0);
        let svg = path.ends_with(".svg");
        let Some(bytes) = sys::read_file_all(&cpath) else { self.err = true; return; };
        if is_pdf(path) || bytes.starts_with(b"%PDF-") {
            let size = bytes.len();
            match pdf::Doc::open(bytes) {
                Ok(doc) => {
                    let path = path.clone();
                    self.pdf = Some(PdfView::new(doc, &path, size));
                }
                Err(e) => {
                    self.err = true;
                    self.err_key = match e {
                        pdf::OpenError::Encrypted => "pv.encrypted",
                        pdf::OpenError::Empty => "pv.pdf_empty",
                        pdf::OpenError::Invalid => "pv.pdf_bad",
                    };
                }
            }
            return;
        }
        let frames = image::gif::frame_count(&bytes);
        if frames > 1 {
            // Animated: keep a streaming decoder instead of every frame.
            if let Ok(mut a) = image::gif::Animation::new(bytes) {
                if let Some(d) = a.next_frame() {
                    self.anim = Some(a);
                    self.frames = frames;
                    self.playing = true;
                    self.loops_done = 0;
                    self.next_at = sys::vdso_uptime_ms() + (d as i64).max(MIN_FRAME_MS);
                    self.show_frame();
                    return;
                }
            }
            self.err = true;
            return;
        }
        let img = if svg { image::svg::decode_size(&bytes, 1024).ok() } else { image::decode(&bytes).ok() };
        match img {
            Some(im) => self.img = Some(im),
            None => self.err = true,
        }
    }
    /// Show the animation's current frame (with the view rotation applied).
    fn show_frame(&mut self) {
        if let Some(f) = self.anim.as_ref().and_then(|a| a.frame()) {
            let mut img = f.clone();
            for _ in 0..self.rot { img = rotate90(&img); }
            self.img = Some(img);
        }
    }
    /// Advance the animation if a frame is due (or `force`). Returns whether
    /// the view changed.
    fn advance(&mut self, now: i64, force: bool) -> bool {
        if !force && (!self.playing || self.dialog.is_some() || now < self.next_at) { return false; }
        let Some(a) = self.anim.as_mut() else { return false };
        let d = match a.next_frame() {
            Some(d) => d,
            None => {
                // End of a pass: loop (the NETSCAPE count, 0 = forever).
                self.loops_done = self.loops_done.saturating_add(1);
                let limit = a.loops();
                if !force && limit != 0 && self.loops_done > limit {
                    self.playing = false;
                    return true; // the pill flips to "play"
                }
                a.rewind();
                match a.next_frame() {
                    Some(d) => d,
                    None => { self.playing = false; return true; }
                }
            }
        };
        let d = (d as i64).max(MIN_FRAME_MS);
        // Keep a steady cadence, but don't try to catch up after a stall.
        self.next_at = if now - self.next_at > 250 { now + d } else { self.next_at + d };
        self.show_frame();
        true
    }
    fn toggle_play(&mut self) {
        if self.anim.is_none() { return; }
        self.playing = !self.playing;
        if self.playing {
            self.loops_done = 0;
            self.next_at = sys::vdso_uptime_ms();
        }
    }
    fn step(&mut self, d: i32) {
        if self.paths.is_empty() { return; }
        let n = self.paths.len() as i32;
        self.idx = (((self.idx as i32 + d) % n + n) % n) as usize;
        self.load_current();
    }
    /// Show `path`, with the filmstrip switched to its folder.
    fn open_path(&mut self, path: &str) {
        let mut paths = Vec::new();
        scan_dir(parent_dir(path), &mut paths);
        paths.sort();
        self.idx = match paths.iter().position(|p| p == path) {
            Some(i) => i,
            None => { paths.insert(0, String::from(path)); 0 }
        };
        self.paths = paths;
        self.load_current();
    }
    fn open_dialog(&mut self) {
        let dir = if self.paths.is_empty() { "/Users/user" } else { parent_dir(&self.paths[self.idx]) };
        self.dialog = Some(FileDialog::open(dir, OPEN_EXTS));
        self.tip_shown = false;
    }
    /// Plug selectable text into the viewer (the OCR hook): `page` of the
    /// open PDF (coordinates in PDF points, top-left origin), or — in image
    /// mode — the current image (`page` must be 0; coordinates in original
    /// image pixels). Selection, Ctrl+A / Ctrl+C (and Find, for PDF pages)
    /// then work on it exactly as on a PDF's own text. See `textlayer.rs`.
    #[allow(dead_code)]
    pub fn set_text_overlay(&mut self, page: usize, layer: TextLayer) {
        if let Some(p) = self.pdf.as_mut() {
            p.set_text_overlay(page, layer);
        } else if page == 0 && self.img.is_some() {
            self.img_text = Some(layer);
            self.img_sel = None;
        }
    }

    /// Image-mode overlay: page-space point under the window point (logical).
    fn img_point(&self, mx: i32, my: i32, s: i32) -> Option<(f32, f32)> {
        let pl = self.img_place?;
        let p = pl.to_page((mx * s) as f64 + 0.5, (my * s) as f64 + 0.5);
        Some(p)
    }

    fn over_img_text(&self, mx: i32, my: i32, s: i32) -> bool {
        match (self.img_text.as_ref(), self.img_point(mx, my, s)) {
            (Some(t), Some((x, y))) => t.over_text(x, y),
            _ => false,
        }
    }

    fn copy_img_selection(&self) -> bool {
        match (self.img_text.as_ref(), self.img_sel) {
            (Some(t), Some((a, b))) if a != b => mikro_gui::widget::clip_write_text(&t.text_range(a.min(b), a.max(b))),
            _ => false,
        }
    }

    fn rotate(&mut self) {
        if self.anim.is_some() {
            self.rot = (self.rot + 1) & 3;
            self.show_frame();
        } else if let Some(img) = &self.img {
            let r = rotate90(img);
            self.img = Some(r);
            self.rot = (self.rot + 1) & 3;
        }
    }
}

/// Lay out the toolbar buttons: [Prev Next Open] on the left, [ZoomOut
/// ZoomIn Fit Actual Rotate] on the right; text buttons size to their label.
fn layout_buttons(p: &mut Pen, st: &mut State) {
    let bh = 32; let by = (TOOLBAR_H - bh) / 2;
    let w_of = |p: &mut Pen, i: usize| -> i32 {
        match BUTTONS[i].0 {
            Btn::Prev | Btn::Next => 34,
            Btn::ZoomOut | Btn::ZoomIn | Btn::Rotate => 40,
            _ => (p.measure(&btn_label(i), 14) + 20).max(48),
        }
    };
    // Laid out left-to-right, mirrored for RTL (navigation leads on the right).
    let ww = st.ww;
    let mut x = 16;
    for i in 0..3 {
        let w = w_of(p, i);
        st.rects[i] = (i18n::mirror_x(x, w, 0, ww), by, w, bh);
        x += w + 4;
    }
    let mut x = ww - 16;
    for i in (3..BUTTONS.len()).rev() {
        let w = w_of(p, i);
        x -= w;
        st.rects[i] = (i18n::mirror_x(x, w, 0, ww), by, w, bh);
        x -= 4;
    }
}

fn render(p: &mut Pen, st: &mut State) {
    layout_buttons(p, st);
    let ww = st.ww;
    p.rect(0, 0, ww, st.wh, BG());

    // Image view with a checkerboard backdrop (so transparency reads).
    render_view(p, st);

    // Toolbar
    p.rect(0, 0, ww, TOOLBAR_H, TOOLBAR_BG());
    p.rect(0, TOOLBAR_H - 1, ww, 1, DIVIDER());
    for i in 0..BUTTONS.len() {
        let (x, y, w, h) = st.rects[i];
        let hov = st.hover == i as i32;
        p.rrect(x, y, w, h, 8, if hov { BTN_HOVER() } else { BTN_BG() });
        let label = btn_label(i);
        let px = if label.chars().count() > 1 { 14 } else { 18 };
        p.text_c(x + w / 2, y + (h - th(px)) / 2 - 1, &label, FG(), px);
    }
    // Title (filename + index) centered.
    let title = if st.paths.is_empty() {
        String::from(tr("preview.no_images"))
    } else {
        let name = base_name(&st.paths[st.idx]);
        String::from(name) + "   " + &num(st.idx as u64 + 1) + " / " + &num(st.paths.len() as u64)
    };
    // Room between the left group and the zoom group, so a wider window
    // shows more of the name.
    // (Both groups' extents from the window edges; symmetric under mirroring.)
    let (r2, r3) = (st.rects[2], st.rects[3]);
    let (left, right) = if is_rtl() { (ww - r2.0, r3.0 + r3.2) } else { (r2.0 + r2.2, ww - r3.0) };
    let title_w = (ww - 2 * (left.max(right) + 8)).clamp(40, 720);
    let title = p.elide(&title, 14, title_w);
    p.text_c(ww / 2, (TOOLBAR_H - th(14)) / 2, &title, MUTED(), 14);

    // Filmstrip
    render_strip(p, st);

    if st.tip_shown && st.dialog.is_none() && st.hover >= 0 {
        let text = if st.hover == PILL_HOVER {
            alloc::format!("{} (K)", tr(if st.playing { "pv.pause" } else { "pv.play" }))
        } else {
            let (_, _, _, key, _) = BUTTONS[st.hover as usize];
            alloc::format!("{} ({})", tr(key), btn_shortcut(st.hover as usize))
        };
        render_tip(p, st, &text);
    }
}

/// A dark pill below the pointer, kept inside the window (toolkit `Tooltip` look).
fn render_tip(p: &mut Pen, st: &State, text: &str) {
    let w = p.measure(text, 13) + 20;
    let h = th(13) + 14;
    let (mx, my) = st.mouse;
    let x = if is_rtl() { mx - 12 - w } else { mx + 12 };
    let x = x.min(st.ww - w - 4).max(4);
    let y = (my + 22).min(st.wh - h - 4);
    p.rrect(x, y, w, h, 8, TIP_BG());
    p.text(x + 10, y + (h - th(13)) / 2, text, 0xFFFFFF, 13);
}

fn render_view(p: &mut Pen, st: &mut State) {
    let (vx, vy, vw, vh) = (0, view_top(), st.ww.max(1), view_h(st.wh));
    // Checkerboard.
    let cs = 16;
    let mut yy = vy;
    let mut row = 0;
    while yy < vy + vh {
        let mut xx = vx;
        let mut col = row & 1;
        while xx < vx + vw {
            p.rect(xx, yy, cs, cs, if col == 0 { CHECKER_A() } else { CHECKER_B() });
            col ^= 1; xx += cs;
        }
        row ^= 1; yy += cs;
    }

    match &st.img {
        None => {
            let msg = if st.err { tr(st.err_key) } else if st.paths.is_empty() { tr("preview.no_images_folder") } else { tr("preview.loading") };
            p.text_c(vw / 2, vy + vh / 2 - th(15) / 2, msg, FAINT(), 15);
            if st.err && st.err_key == "pv.encrypted" {
                p.text_c(vw / 2, vy + vh / 2 + th(15), tr("pv.encrypted_hint"), FAINT(), 13);
            }
            if st.err && !st.paths.is_empty() {
                let name = trf("preview.file", base_name(&st.paths[st.idx]));
                let dy = if st.err_key == "pv.encrypted" { 2 * th(15) + 6 } else { th(15) };
                p.text_c(vw / 2, vy + vh / 2 + dy, &name, FAINT(), 12);
            }
        }
        Some(img) if vh > 0 && img.w > 0 && img.h > 0 => {
            // Fit scale (never upscale past the view), times the user zoom.
            let fit = fmin(vw as f32 / img.w as f32, vh as f32 / img.h as f32);
            let scale = fit * st.zoom;
            let dw = (img.w as f32 * scale) as i32;
            let dh = (img.h as f32 * scale) as i32;
            let dx = vx + (vw - dw) / 2;
            let dy = vy + (vh - dh) / 2;
            // Blit at DEVICE pixels (1×) so we don't pay 2× memory for the photo.
            let s = p.s;
            p.c.set_clip(vx * s, vy * s, (vw * s) as u32, (vh * s) as u32);
            p.c.blit_image_fit(dx * s, dy * s, (dw * s).max(1) as u32, (dh * s).max(1) as u32, &img.px, img.w, img.h, None);
            // The text overlay's frame: original image pixels → the rotated,
            // scaled image on the canvas.
            let (ow, oh) = if st.rot & 1 == 1 { (img.h, img.w) } else { (img.w, img.h) };
            let place = Place { x: (dx * s) as f64, y: (dy * s) as f64, scale: (dw * s) as f64 / img.w.max(1) as f64, rot: st.rot, w: ow as f64, h: oh as f64 };
            st.img_place = Some(place);
            if let (Some(t), Some((a, b))) = (st.img_text.as_ref(), st.img_sel) {
                for r in t.range_rects(a.min(b), a.max(b)) {
                    let (rx, ry, rw, rh) = place.rect_to_screen(&r);
                    p.c.fill_rect_alpha(rx, ry, rw as u32, rh as u32, 0x5000_0000 | (ACCENT() & 0xFF_FFFF));
                }
            }
            p.c.clear_clip();
        }
        Some(_) => {}
    }
    render_pill(p, st);
}

/// Play/pause pill for animations, centred at the bottom of the view:
/// [icon] "Frame 3 of 12" (icon on the trailing side in RTL).
fn render_pill(p: &mut Pen, st: &mut State) {
    st.pill = None;
    if st.anim.is_none() || st.img.is_none() { return; }
    let cur = st.anim.as_ref().map_or(0, |a| a.index()) + 1;
    let text = tr("pv.frame_of").replacen("{}", &num(cur as u64), 1).replacen("{}", &num(st.frames as u64), 1);
    // Width from the widest frame number so the pill doesn't jitter.
    let widest = tr("pv.frame_of").replacen("{}", &num(st.frames as u64), 2);
    let tw = p.measure(&widest, 13);
    let (icon, pad, h) = (12, 14, th(13) + 16);
    let w = pad + icon + 8 + tw + pad;
    let x = (st.ww - w) / 2;
    let y = view_bottom(st.wh) - h - 12;
    if y < view_top() + 8 { return; }
    let hov = st.hover == PILL_HOVER;
    p.rrect(x, y, w, h, h / 2, if hov { 0x3A3D4C } else { TIP_BG() });
    let ix = i18n::mirror_x(x + pad, icon, x, w);
    let iy = y + (h - icon) / 2;
    if st.playing {
        // Pause: two bars.
        p.rect(ix + 1, iy, 4, icon, 0xFFFFFF);
        p.rect(ix + icon - 5, iy, 4, icon, 0xFFFFFF);
    } else {
        // Play: a right-pointing triangle, row by row at device resolution.
        let s = p.s;
        let (dx, dy, dh) = ((ix + 1) * s, iy * s, icon * s);
        for r in 0..dh {
            let half = dh / 2;
            let len = (if r <= half { r } else { dh - r }) * 2 * (icon - 2) * s / dh;
            p.c.fill_rect(dx, dy + r, len.max(1) as u32, 1, 0xFFFFFF);
        }
    }
    let tx = i18n::mirror_x(x + pad + icon + 8, tw, x, w);
    let tlen = p.measure(&text, 13);
    let tx = if is_rtl() { tx + tw - tlen } else { tx };
    p.text(tx, y + (h - th(13)) / 2, &text, 0xFFFFFF, 13);
    st.pill = Some((x, y, w, h));
}

fn pill_at(st: &State, mx: i32, my: i32) -> bool {
    st.pill.map_or(false, |(x, y, w, h)| mx >= x && mx < x + w && my >= y && my < y + h)
}

fn fmin(a: f32, b: f32) -> f32 { if a < b { a } else { b } }

/// The visible filmstrip chips as (image index, rect): a window of chips
/// centred on the current image, in reading order (right to left in RTL).
fn strip_chips(st: &State) -> Vec<(usize, (i32, i32, i32, i32))> {
    let (ww, sy) = (st.ww, st.wh - STRIP_H);
    let chip_w = 120; let chip_h = 52; let gap = 10;
    let cy = sy + (STRIP_H - chip_h) / 2;
    let total = st.paths.len() as i32;
    let per = ww.max(0) / (chip_w + gap);
    let start = (st.idx as i32 - per / 2).max(0).min((total - per).max(0));
    let mut cx = (ww - (per.min(total)) * (chip_w + gap) + gap) / 2;
    let mut out = Vec::new();
    let mut i = start;
    while i < total && i < start + per {
        out.push((i as usize, (i18n::mirror_x(cx, chip_w, 0, ww), cy, chip_w, chip_h)));
        cx += chip_w + gap;
        i += 1;
    }
    out
}

fn render_strip(p: &mut Pen, st: &State) {
    let (ww, sy) = (st.ww, st.wh - STRIP_H);
    p.rect(0, sy, ww, STRIP_H, STRIP_BG());
    p.rect(0, sy, ww, 1, DIVIDER());
    // Chips of filenames; current highlighted.
    for (i, (cx, cy, chip_w, chip_h)) in strip_chips(st) {
        let cur = i == st.idx;
        p.rrect(cx, cy, chip_w, chip_h, 8, if cur { ACCENT() } else { BTN_BG() });
        let name = p.elide(base_name(&st.paths[i]), 12, chip_w - 14);
        p.text_c(cx + chip_w / 2, cy + (chip_h - th(12)) / 2, &name, if cur { 0xFFFFFF } else { MUTED() }, 12);
    }
}

fn strip_chip_at(st: &State, mx: i32, my: i32) -> Option<usize> {
    strip_chips(st).into_iter()
        .find(|&(_, (x, y, w, h))| mx >= x && mx < x + w && my >= y && my < y + h)
        .map(|(i, _)| i)
}

fn button_at(st: &State, mx: i32, my: i32) -> Option<usize> {
    if my >= TOOLBAR_H { return None; }
    st.rects.iter().position(|&(x, y, w, h)| mx >= x && mx < x + w && my >= y && my < y + h)
}

/// Apply a file-dialog outcome. Returns whether a repaint is needed.
fn apply_outcome(st: &mut State, out: Outcome) -> bool {
    match out {
        Outcome::Pending(r) => r,
        Outcome::Cancel => { st.dialog = None; true }
        Outcome::Accept(path) => {
            st.dialog = None;
            st.open_path(&path);
            true
        }
    }
}

fn do_button(st: &mut State, b: Btn) {
    match b {
        Btn::Prev => st.step(-1),
        Btn::Next => st.step(1),
        Btn::Open => st.open_dialog(),
        Btn::ZoomOut => st.zoom = (st.zoom / 1.25).max(0.1),
        Btn::ZoomIn => st.zoom = (st.zoom * 1.25).min(8.0),
        Btn::Fit => st.zoom = 1.0,
        Btn::Actual => {
            // 100% = device pixels; express as zoom relative to fit.
            if let Some(img) = &st.img {
                let fit = fmin(st.ww as f32 / img.w.max(1) as f32, view_h(st.wh) as f32 / img.h.max(1) as f32);
                st.zoom = if fit > 0.0 { 1.0 / fit } else { 1.0 };
            }
        }
        Btn::Rotate => st.rotate(),
    }
}

#[no_mangle]
pub extern "C" fn rust_main(argc: usize, argv: *const *const u8) -> i32 {
    mikro_gui::apptheme::init();
    // Window size: the logical default × the system UI scale.
    let (pw, ph) = match sys::fb_info() {
        Some(i) => ((W * us() as u32).min(i.width), (H * us() as u32).min(i.height)),
        None => (W, H),
    };
    sys::debug(b"[preview] starting (image viewer)");

    // Shared-memory surface sized to the whole SCREEN once (the stride), so a
    // maximize/resize just renders into a bigger top-left sub-region — no new
    // allocation. Rows land at y*sw.
    let (sw, sh) = match sys::fb_info() {
        Some(i) => (i.width.max(W), i.height.max(H)),
        None => (1024u32, 768u32),
    };
    let shm = sys::shm_create((sw * sh * 4) as usize);
    if shm <= 0 { return 1; }
    let map = match sys::shm_attach(shm as u64) { Some(m) => m, None => return 1 };
    let shm_px = unsafe { core::slice::from_raw_parts_mut(map.ptr as *mut u32, (sw * sh) as usize) };

    let mut server = 0u64;
    for _ in 0..3000 {
        server = sys::display_server_pid();
        if server != 0 { break; }
        sys::sleep(1);
    }
    if server == 0 { return 1; }
    // REG_KEY_EVENTS: full key events (codes + modifiers) for Ctrl+F / Ctrl+C,
    // PgUp / PgDn and the text fields.
    let reg = wsproto::register_ex(pw as u16, ph as u16, sw as u16, shm as u64, b"Preview", wsproto::REG_KEY_EVENTS, 0);
    sys::display_send_to(server, reg.as_slice());

    let mut window_id = 0u32;
    let mut buf = [0u8; 512]; // room for drag-and-drop payload chunks
    let mut dropped: Vec<u8> = Vec::new();
    for _ in 0..3000 {
        let (n, _from) = sys::msgrecv_from_server(&mut buf);
        if n > 0 && wsproto::tag(&buf[..n]) == wsproto::REGISTERED {
            window_id = wsproto::parse_window_id(&buf[..n]);
            break;
        }
        sys::sleep(1);
    }

    let mut ss: i32 = ss_for(pw, ph, false);
    let mut canvas = Canvas::new(pw * ss as u32, ph * ss as u32);
    if let Some(f) = sys::read_file_all(b"/etc/system/assets/fonts/NotoSans-Regular.ttf\0").and_then(|b| ttf::Ttf::load(&b)) {
        canvas.set_ttf(f);
    }
    // Per-glyph fallback faces (Arabic, …) — process-wide, survive canvas swaps.
    canvas.load_fallback_fonts();

    // Build the image list: the requested file's folder when opened with a
    // file (Files → Open), else the standard picture locations.
    let mut paths: Vec<String> = Vec::new();
    let mut idx = 0usize;
    if let Some(open) = startup_open_path(argc, argv) {
        scan_dir(parent_dir(&open), &mut paths);
        paths.sort();
        idx = match paths.iter().position(|p| *p == open) {
            Some(i) => i,
            None => { paths.insert(0, open); 0 }
        };
    } else {
        scan_dir("/etc/system/assets/pictures", &mut paths);
        scan_dir("/etc/system/assets", &mut paths);
        paths.sort();
    }

    let mut st = State {
        paths, idx, img: None, anim: None, frames: 0, playing: false, next_at: 0, loops_done: 0, pill: None,
        rot: 0, zoom: 1.0, hover: -1, err: false, ww: pw as i32 / us(), wh: ph as i32 / us(),
        rects: [(0, 0, 0, 0); 8], dialog: None, tip_since: 0, tip_shown: false, mouse: (0, 0),
        mods: 0, pdf: None, err_key: "preview.decode_failed", img_text: None, img_sel: None, img_drag: false, img_place: None,
    };
    st.load_current();

    // Swap the backbuffer when the supersample factor must change (PDF mode
    // draws at 1×, images at 2× when it fits). Returns whether it changed.
    let fit_canvas = |canvas: &mut Canvas, ss: &mut i32, st: &State| -> bool {
        let (w, h) = ((st.ww * us()) as u32, (st.wh * us()) as u32);
        let nss = ss_for(w, h, st.pdf.is_some());
        let (cw, ch) = (w * nss as u32, h * nss as u32);
        if nss == *ss && cw == canvas.w && ch == canvas.h {
            return false;
        }
        // Free the old backbuffer BEFORE allocating the new one.
        let font = canvas.take_ttf();
        *canvas = Canvas::new(1, 1);
        canvas.resize(cw, ch);
        if let Some(f) = font { canvas.set_ttf(f); }
        *ss = nss;
        true
    };
    fit_canvas(&mut canvas, &mut ss, &st);

    // `view_only`: just the image view changed (an animation frame) — repaint
    // that region alone; the chrome already in the backbuffer stays valid.
    let mut redraw = |canvas: &mut Canvas, st: &mut State, ss: i32, full: bool, view_only: bool| {
        if let Some(pv) = st.pdf.as_mut() {
            pv.render(canvas, st.ww, st.wh, us());
        } else {
            let mut p = Pen { c: canvas, s: ss * us() };
            if view_only && !full && st.dialog.is_none() && !st.tip_shown {
                render_view(&mut p, st);
            } else {
                render(&mut p, st);
            }
        }
        if let Some(d) = st.dialog.as_mut() {
            d.render(canvas, ss * us(), st.ww, st.wh);
        }
        // Diff-resolve: write + COMMIT only the row span that actually changed
        // (the compositor recomposes just that region); identical frames skip
        // the commit entirely. After a RESIZE (`full`) the whole new area is
        // committed regardless.
        let (cw, ch) = ((st.ww * us()) as u32, (st.wh * us()) as u32);
        let diff = canvas.resolve_downsample_diff(ss as u32, shm_px, sw);
        if full {
            sys::display_send_to(server, wsproto::commit(window_id, 0, 0, cw as u16, ch as u16).as_slice());
        } else if let Some((y0, y1)) = diff {
            sys::display_send_to(server, wsproto::commit(window_id, 0, y0 as u16, cw as u16, (y1 - y0) as u16).as_slice());
        }
    };
    redraw(&mut canvas, &mut st, ss, true, false);

    let mut pointer = sys::PointerShape::new();
    loop {
        let mut dirty = false;
        let mut full = false;
        let was_pdf = st.pdf.is_some();
        loop {
            let (n, _from) = sys::msgrecv_from_server(&mut buf);
            if n == 0 { break; }
            match wsproto::tag(&buf[..n]) {
                wsproto::KEYEV => {
                    let (_wid, k) = wsproto::parse_keyev(&buf[..n]);
                    st.mods = k.mods;
                    if !k.down() { continue; }
                    if let Some(o) = st.dialog.as_mut().map(|d| d.key_event(&k)) {
                        if apply_outcome(&mut st, o) { dirty = true; }
                        continue;
                    }
                    if let Some(pv) = st.pdf.as_mut() {
                        match pv.key(&k) {
                            pdfview::Act::Redraw => dirty = true,
                            pdfview::Act::OpenDialog => { st.open_dialog(); dirty = true; }
                            pdfview::Act::None => {}
                        }
                        continue;
                    }
                    if st.tip_shown { st.tip_shown = false; dirty = true; }
                    if image_key(&mut st, &k) { dirty = true; }
                }
                wsproto::KEY => {
                    // Not sent to KEYEV clients; kept for the file dialog.
                    let (_wid, bytes) = wsproto::parse_key(&buf[..n]);
                    for &b in bytes {
                        if let Some(o) = st.dialog.as_mut().map(|d| d.on_key(b)) {
                            if apply_outcome(&mut st, o) { dirty = true; }
                        }
                    }
                }
                wsproto::MOUSE => {
                    let (kind, _wid, mx, my, _btn) = wsproto::parse_mouse(&buf[..n]);
                    let (mxi, myi) = (mx as i32 / us(), my as i32 / us());
                    if st.dialog.is_some() {
                        // I-beam over the file dialog's name fields.
                        let over_text = st.dialog.as_ref().map_or(false, |d| d.is_text_at(mxi, myi, st.ww, st.wh));
                        pointer.text_if(server, window_id, over_text);
                        let (ww, wh) = (st.ww, st.wh);
                        let out = st.dialog.as_mut().map(|d| d.on_mouse(kind, mxi, myi, ww, wh));
                        if let Some(o) = out { if apply_outcome(&mut st, o) { dirty = true; } }
                        continue;
                    }
                    if let Some(pv) = st.pdf.as_mut() {
                        match pv.mouse(kind, mxi, myi, st.mods) {
                            pdfview::Act::Redraw => dirty = true,
                            pdfview::Act::OpenDialog => { st.open_dialog(); dirty = true; }
                            pdfview::Act::None => {}
                        }
                        if let Some(pv) = st.pdf.as_ref() {
                            pointer.set(server, window_id, pv.cursor_at(mxi, myi));
                        }
                        continue;
                    }
                    if image_mouse(&mut st, kind, mxi, myi, ss * us()) { dirty = true; }
                    let over = st.img_drag || (button_at(&st, mxi, myi).is_none() && st.over_img_text(mxi, myi, ss * us()));
                    pointer.text_if(server, window_id, over);
                }
                // A file dropped onto the window opens in it.
                wsproto::DND_PAYLOAD => {
                    if dropped.len() < wsproto::DND_MAX { dropped.extend_from_slice(wsproto::parse_dnd_chunk(&buf[..n])); }
                }
                wsproto::DND_DROP => {
                    if let Some(p) = wsproto::dnd_paths(&core::mem::take(&mut dropped)).into_iter().next() {
                        st.open_path(&p);
                        dirty = true;
                        full = true;
                    }
                }
                wsproto::SCROLL => {
                    let (_wid, x, y, delta) = wsproto::parse_scroll(&buf[..n]);
                    if let Some(d) = st.dialog.as_mut() {
                        if d.on_scroll(delta) { dirty = true; }
                    } else if let Some(pv) = st.pdf.as_mut() {
                        if pv.scroll(x as i32 / us(), y as i32 / us(), delta, st.mods) == pdfview::Act::Redraw { dirty = true; }
                    } else if st.mods & sys::KMOD_CTRL != 0 && st.img.is_some() {
                        do_button(&mut st, if delta > 0 { Btn::ZoomIn } else { Btn::ZoomOut });
                        dirty = true;
                    }
                }
                wsproto::RESIZE => {
                    // Maximize / resize-drag end: re-lay out at the new size; the
                    // image re-fits the new viewport (zoom is relative to fit).
                    let (_wid, w, h) = wsproto::parse_resize(&buf[..n]);
                    let (nw, nh) = wsproto::clamp_resize(w, h, sw, sh);
                    st.ww = nw as i32 / us();
                    st.wh = nh as i32 / us();
                    fit_canvas(&mut canvas, &mut ss, &st);
                    dirty = true;
                    full = true;
                }
                wsproto::CLOSEREQ => {
                    sys::display_send_to(server, wsproto::close(window_id).as_slice());
                    let _ = sys::shm_detach(shm as u64);
                    sys::exit(0);
                }
                _ => {}
            }
        }
        // A lone Esc in the file dialog resolves after a short delay.
        if let Some(o) = st.dialog.as_mut().map(|d| d.tick()) {
            if apply_outcome(&mut st, o) { dirty = true; }
        }
        // Tooltip: show once the pointer has rested on a button.
        let now = sys::vdso_uptime_ms();
        if let Some(pv) = st.pdf.as_mut() {
            if st.dialog.is_none() && pv.tick(now) { dirty = true; }
        } else if st.hover >= 0 && !st.tip_shown && st.dialog.is_none() && now - st.tip_since >= TIP_DELAY_MS {
            st.tip_shown = true;
            dirty = true;
        }
        if mikro_gui::apptheme::poll() {
            // Theme, UI scale, text size or language changed.
            st.ww = (canvas.w as i32 / ss) / us();
            st.wh = (canvas.h as i32 / ss) / us();
            if let Some(pv) = st.pdf.as_mut() { pv.dirty_layout(); }
            dirty = true;
            full = true;
        }
        // Switching between image and PDF mode changes the supersampling.
        if st.pdf.is_some() != was_pdf && fit_canvas(&mut canvas, &mut ss, &st) {
            dirty = true;
            full = true;
        }
        // Animation: repaint only when a frame is due.
        let frame = st.advance(sys::vdso_uptime_ms(), false);
        if dirty {
            redraw(&mut canvas, &mut st, ss, full, false);
        } else if frame {
            redraw(&mut canvas, &mut st, ss, false, true);
        }
        // PDF: one unit of background rendering per pass (input stays live
        // between units); sleep only when there is nothing left to do.
        let busy = st.dialog.is_none() && st.pdf.as_mut().map_or(false, |pv| pv.pump());
        if busy {
            redraw(&mut canvas, &mut st, ss, false, false);
        } else if !dirty {
            sys::sleep(1);
        }
    }
}

/// Image-mode keys. Returns whether a repaint is needed.
fn image_key(st: &mut State, k: &sys::KeyEvent) -> bool {
    let ctrl = k.mods & sys::KMOD_CTRL != 0;
    let letter = |c: u8| k.code == sys::KEY_A + (c - b'a');
    if ctrl {
        if letter(b'o') {
            do_button(st, Btn::Open);
        } else if letter(b'c') {
            st.copy_img_selection();
            return false;
        } else if letter(b'a') {
            match st.img_text.as_ref() {
                Some(t) if !t.is_empty() => st.img_sel = Some((0, t.len())),
                _ => return false,
            }
        } else if k.ch == '=' as u32 || k.ch == '+' as u32 {
            do_button(st, Btn::ZoomIn);
        } else if k.ch == '-' as u32 || k.ch == 0x1f {
            do_button(st, Btn::ZoomOut);
        } else {
            return false;
        }
        return true;
    }
    // → moves toward the trailing edge: next in LTR, previous in RTL
    // (matching the mirrored chevrons).
    let fwd = if is_rtl() { -1 } else { 1 };
    match k.code {
        sys::KEY_RIGHT => { st.step(fwd); return true; }
        sys::KEY_LEFT => { st.step(-fwd); return true; }
        sys::KEY_SPACE => { st.step(1); return true; }
        sys::KEY_ESC => {
            if st.img_sel.take().is_some() { return true; }
            return false;
        }
        _ => {}
    }
    match char::from_u32(k.ch).unwrap_or('\0') {
        'o' | 'O' => do_button(st, Btn::Open),
        '+' | '=' => do_button(st, Btn::ZoomIn),
        '-' | '_' => do_button(st, Btn::ZoomOut),
        'f' | 'F' => do_button(st, Btn::Fit),
        '1' => do_button(st, Btn::Actual),
        'r' | 'R' => do_button(st, Btn::Rotate),
        'k' | 'K' => st.toggle_play(),
        ']' if st.anim.is_some() => {
            st.playing = false;
            st.advance(sys::vdso_uptime_ms(), true);
        }
        'n' | '.' => st.step(1),
        'p' | ',' => st.step(-1),
        _ => return false,
    }
    true
}

/// Image-mode pointer input (`s` = canvas px per logical px). Returns
/// whether a repaint is needed.
fn image_mouse(st: &mut State, kind: u8, mxi: i32, myi: i32, s: i32) -> bool {
    match kind {
        wsproto::MOUSE_MOVE => {
            st.mouse = (mxi, myi);
            let mut dirty = false;
            if st.img_drag {
                if let (Some(t), Some((x, y)), Some((a, _))) = (st.img_text.as_ref(), st.img_point(mxi, myi, s), st.img_sel) {
                    let c = t.caret_at(x, y);
                    if st.img_sel != Some((a, c)) {
                        st.img_sel = Some((a, c));
                        dirty = true;
                    }
                }
            }
            let h = button_at(st, mxi, myi).map(|i| i as i32)
                .unwrap_or(if pill_at(st, mxi, myi) { PILL_HOVER } else { -1 });
            if h != st.hover {
                st.hover = h;
                st.tip_since = sys::vdso_uptime_ms();
                st.tip_shown = false;
                dirty = true;
            }
            dirty
        }
        wsproto::MOUSE_PRESS => {
            // A press hides the tooltip until the pointer moves on.
            let mut dirty = st.tip_shown;
            st.tip_shown = false;
            st.tip_since = i64::MAX / 2;
            if let Some(i) = button_at(st, mxi, myi) {
                do_button(st, BUTTONS[i].0);
                dirty = true;
            } else if pill_at(st, mxi, myi) {
                st.toggle_play();
                dirty = true;
            } else if let Some(i) = strip_chip_at(st, mxi, myi) {
                if i != st.idx { st.idx = i; st.load_current(); dirty = true; }
            } else if st.over_img_text(mxi, myi, s) {
                if let (Some(t), Some((x, y))) = (st.img_text.as_ref(), st.img_point(mxi, myi, s)) {
                    let c = t.caret_at(x, y);
                    st.img_sel = Some((c, c));
                    st.img_drag = true;
                    dirty = true;
                }
            } else if st.img_sel.take().is_some() {
                dirty = true;
            }
            dirty
        }
        wsproto::MOUSE_RELEASE => {
            if st.img_drag {
                st.img_drag = false;
                if let Some((a, b)) = st.img_sel {
                    if a == b { st.img_sel = None; }
                }
                return true;
            }
            false
        }
        _ => false,
    }
}
