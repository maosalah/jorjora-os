//! The full-window photo viewer: decoding (animated GIFs stream one frame
//! at a time), fit / zoom / pan geometry, a view rotation (applied while
//! drawing, so rotating never copies a large photo), and a cached
//! fit-size display image so the common "whole photo" frame is a memcpy.

use alloc::vec::Vec;

use mikro_gui::image::{self, gif::Animation, Image};
use mikro_gui::sys;

use crate::library;
use crate::model::{self, Format};
use crate::thumbs::{self, DecodeErr};

/// Shortest GIF frame time we play (TCG repaint budget).
const MIN_FRAME_MS: i64 = 40;
/// Largest device-pixel magnification.
const MAX_PX_SCALE: f32 = 8.0;
/// Largest photo whose rotation can be saved (a second full buffer).
pub const MAX_ROTATE_SAVE_PX: u64 = 8_000_000;

pub struct Disp {
    pub w: u32,
    pub h: u32,
    rot: u8,
    pub px: Vec<u32>,
}

pub struct Viewer {
    /// Index into the grid's view list.
    pub idx: usize,
    pub path: alloc::string::String,
    pub img: Option<Image>,
    pub anim: Option<Animation>,
    pub frames: usize,
    pub playing: bool,
    next_at: i64,
    loops_done: u16,
    /// Quarter turns clockwise, applied when drawing (and when saving).
    pub rot: u8,
    /// 1.0 = fit; larger zooms in.
    pub zoom: f32,
    /// Offset of the image centre from the view centre (device px).
    pub pan: (f32, f32),
    pub err: Option<DecodeErr>,
    /// Decode on the next loop pass (after "Loading…" is on screen).
    pub need_load: bool,
    /// Stored dimensions (from the decoded image, else the header).
    pub dims: (u32, u32),
    pub format: Format,
    pub has_alpha: bool,
    pub disp: Option<Disp>,
    /// Pan drag in progress: (pointer x, y at press, pan at press).
    pub drag: Option<(i32, i32, f32, f32)>,
}

impl Viewer {
    pub fn new(idx: usize, path: &str) -> Viewer {
        Viewer {
            idx,
            path: alloc::string::String::from(path),
            img: None,
            anim: None,
            frames: 0,
            playing: false,
            next_at: 0,
            loops_done: 0,
            rot: 0,
            zoom: 1.0,
            pan: (0.0, 0.0),
            err: None,
            need_load: true,
            dims: (0, 0),
            format: Format::from_name(path),
            has_alpha: false,
            disp: None,
            drag: None,
        }
    }

    /// Switch to another photo (decoded on the next pass).
    pub fn reset(&mut self, idx: usize, path: &str) {
        // Free the old photo first: two large decodes don't fit at once.
        *self = Viewer::new(idx, path);
    }

    pub fn load(&mut self) {
        self.need_load = false;
        let Some(bytes) = library::read_limited(&self.path, thumbs::MAX_FILE_BYTES) else {
            self.err = Some(if library::stat(&self.path).map_or(false, |s| s.size > thumbs::MAX_FILE_BYTES) { DecodeErr::TooLarge } else { DecodeErr::Unreadable });
            return;
        };
        if let Some((f, w, h)) = model::sniff(&bytes) {
            self.format = f;
            self.dims = (w, h);
            if w as u64 * h as u64 > thumbs::MAX_DECODE_PX {
                self.err = Some(DecodeErr::TooLarge);
                return;
            }
        }
        if image::gif::frame_count(&bytes) > 1 {
            let frames = image::gif::frame_count(&bytes);
            if let Ok(mut a) = Animation::new(bytes) {
                if let Some(d) = a.next_frame() {
                    self.dims = a.size();
                    self.frames = frames;
                    self.playing = true;
                    self.next_at = sys::vdso_uptime_ms() + (d as i64).max(MIN_FRAME_MS);
                    self.anim = Some(a);
                    self.show_frame();
                    return;
                }
            }
            self.err = Some(DecodeErr::Corrupt);
            return;
        }
        match image::decode(&bytes) {
            Ok(img) => {
                drop(bytes);
                self.dims = (img.w, img.h);
                self.has_alpha = matches!(self.format, Format::Png | Format::Gif | Format::Bmp) && img.px.iter().any(|&p| p >> 24 != 0xFF);
                self.img = Some(img);
            }
            Err(_) => self.err = Some(DecodeErr::Corrupt),
        }
    }

    fn show_frame(&mut self) {
        if let Some(f) = self.anim.as_ref().and_then(|a| a.frame()) {
            self.has_alpha = true;
            self.img = Some(f.clone());
            self.disp = None;
        }
    }

    /// Advance the animation when a frame is due. True when it changed.
    pub fn advance(&mut self, now: i64) -> bool {
        if !self.playing || now < self.next_at {
            return false;
        }
        let Some(a) = self.anim.as_mut() else { return false };
        let d = match a.next_frame() {
            Some(d) => d,
            None => {
                self.loops_done = self.loops_done.saturating_add(1);
                let limit = a.loops();
                if limit != 0 && self.loops_done > limit {
                    self.playing = false;
                    return true;
                }
                a.rewind();
                match a.next_frame() {
                    Some(d) => d,
                    None => {
                        self.playing = false;
                        return true;
                    }
                }
            }
        };
        let d = (d as i64).max(MIN_FRAME_MS);
        self.next_at = if now - self.next_at > 250 { now + d } else { self.next_at + d };
        self.show_frame();
        true
    }

    pub fn toggle_play(&mut self) {
        if self.anim.is_none() {
            return;
        }
        self.playing = !self.playing;
        if self.playing {
            self.loops_done = 0;
            self.next_at = sys::vdso_uptime_ms();
        }
    }

    pub fn is_animated(&self) -> bool {
        self.anim.is_some()
    }

    /// Rotated size of the current image.
    pub fn rot_size(&self) -> (u32, u32) {
        let (w, h) = self.img.as_ref().map_or(self.dims, |i| (i.w, i.h));
        if self.rot & 1 == 1 { (h, w) } else { (w, h) }
    }

    pub fn rotate(&mut self, cw: bool) {
        self.rot = (self.rot + if cw { 1 } else { 3 }) & 3;
        self.zoom = 1.0;
        self.pan = (0.0, 0.0);
        self.disp = None;
    }

    /// Fit scale (device px per image px) in a `vw`×`vh` device view: the
    /// whole photo, never enlarged beyond the UI scale.
    pub fn fit(&self, vw: i32, vh: i32, ui: i32) -> f32 {
        let (w, h) = self.rot_size();
        if w == 0 || h == 0 || vw <= 0 || vh <= 0 {
            return 1.0;
        }
        let f = fmin(vw as f32 / w as f32, vh as f32 / h as f32);
        fmin(f, ui as f32)
    }

    pub fn max_zoom(&self, vw: i32, vh: i32, ui: i32) -> f32 {
        let f = self.fit(vw, vh, ui);
        fmax(1.0, MAX_PX_SCALE / f)
    }

    /// Device-space placement in a view `(vx, vy, vw, vh)`: the image's
    /// top-left and size, and the scale.
    pub fn place(&self, vx: i32, vy: i32, vw: i32, vh: i32, ui: i32) -> (f32, f32, f32, f32, f32) {
        let (w, h) = self.rot_size();
        let s = self.fit(vw, vh, ui) * self.zoom;
        let (dw, dh) = (w as f32 * s, h as f32 * s);
        let cx = vx as f32 + vw as f32 / 2.0 + self.pan.0;
        let cy = vy as f32 + vh as f32 / 2.0 + self.pan.1;
        (cx - dw / 2.0, cy - dh / 2.0, dw, dh, s)
    }

    /// Keep the photo covering the view when it is larger than it.
    pub fn clamp_pan(&mut self, vw: i32, vh: i32, ui: i32) {
        let (w, h) = self.rot_size();
        let s = self.fit(vw, vh, ui) * self.zoom;
        let (dw, dh) = (w as f32 * s, h as f32 * s);
        let mx = fmax(0.0, (dw - vw as f32) / 2.0);
        let my = fmax(0.0, (dh - vh as f32) / 2.0);
        self.pan.0 = self.pan.0.clamp(-mx, mx);
        self.pan.1 = self.pan.1.clamp(-my, my);
    }

    /// Zoom by `factor`, keeping the device point (px, py) of a view
    /// `(vx, vy, vw, vh)` fixed.
    pub fn zoom_at(&mut self, factor: f32, px: i32, py: i32, view: (i32, i32, i32, i32), ui: i32) {
        let (vx, vy, vw, vh) = view;
        let old = self.zoom;
        let new = (old * factor).clamp(1.0, self.max_zoom(vw, vh, ui));
        if new == old {
            return;
        }
        let f = new / old;
        let cx = vx as f32 + vw as f32 / 2.0 + self.pan.0;
        let cy = vy as f32 + vh as f32 / 2.0 + self.pan.1;
        let ncx = px as f32 - (px as f32 - cx) * f;
        let ncy = py as f32 - (py as f32 - cy) * f;
        self.zoom = new;
        self.pan = (ncx - vx as f32 - vw as f32 / 2.0, ncy - vy as f32 - vh as f32 / 2.0);
        if self.zoom <= 1.0 {
            self.pan = (0.0, 0.0);
        }
        self.clamp_pan(vw, vh, ui);
    }

    /// The fit-size display image (rotated), rebuilt when the size changes.
    pub fn display(&mut self, dw: u32, dh: u32) -> Option<&Disp> {
        let img = self.img.as_ref()?;
        if dw == 0 || dh == 0 {
            return None;
        }
        let ok = self.disp.as_ref().map_or(false, |d| d.w == dw && d.h == dh && d.rot == self.rot);
        if !ok {
            self.disp = None;
            // Scale in the stored orientation, then rotate the small result.
            let (sw, sh) = if self.rot & 1 == 1 { (dh, dw) } else { (dw, dh) };
            let small = image::scale(img, sw, sh);
            let px = match self.rot {
                1 => model::rotate90(&small.px, sw, sh, true),
                2 => {
                    let mut v = small.px;
                    v.reverse();
                    v
                }
                3 => model::rotate90(&small.px, sw, sh, false),
                _ => small.px,
            };
            self.disp = Some(Disp { w: dw, h: dh, rot: self.rot, px });
        }
        self.disp.as_ref()
    }

    /// Source pixel for rotated-image coordinates (u, v).
    #[inline]
    pub fn sample(&self, u: u32, v: u32) -> u32 {
        let Some(img) = self.img.as_ref() else { return 0 };
        let (w, h) = (img.w, img.h);
        let (x, y) = match self.rot {
            1 => (v, h - 1 - u.min(h - 1)),
            2 => (w - 1 - u.min(w - 1), h - 1 - v.min(h - 1)),
            3 => (w - 1 - v.min(w - 1), u),
            _ => (u, v),
        };
        img.px[(y.min(h - 1) * w + x.min(w - 1)) as usize]
    }

    /// The image with the rotation applied (for saving), or `None` when it
    /// would not fit in memory.
    pub fn rotated_image(&self) -> Option<Image> {
        let img = self.img.as_ref()?;
        if img.w as u64 * img.h as u64 > MAX_ROTATE_SAVE_PX {
            return None;
        }
        Some(match self.rot {
            1 => Image { w: img.h, h: img.w, px: model::rotate90(&img.px, img.w, img.h, true) },
            2 => {
                let mut px = img.px.clone();
                px.reverse();
                Image { w: img.w, h: img.h, px }
            }
            3 => Image { w: img.h, h: img.w, px: model::rotate90(&img.px, img.w, img.h, false) },
            _ => img.clone(),
        })
    }
}

pub fn fmin(a: f32, b: f32) -> f32 {
    if a < b { a } else { b }
}
pub fn fmax(a: f32, b: f32) -> f32 {
    if a > b { a } else { b }
}
