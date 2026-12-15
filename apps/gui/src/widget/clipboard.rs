//! Clipboard manager: a clickable list of the current clip plus recent history,
//! read live from the global (kernel) clipboard. Clicking a past entry promotes
//! it to the current clip (so the next Ctrl+V in any app pastes it).
//!
//! The current clip may be an image (screenshots, image editors): it is listed
//! first as a thumbnail + "Image W×H" row. The history holds text only.

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use crate::design;
use crate::image::Image;

use super::*;

const ROW_H: i32 = 30;
const GAP: i32 = 5;
const MAX_ROWS: usize = 12;
/// Image clips above this size are listed without a thumbnail (decoding a
/// huge PNG in the compositor would stall the desktop).
const THUMB_MAX_BYTES: u64 = 6 * 1024 * 1024;

/// One row of the list.
struct Entry {
    text: String,
    current: bool,
    image: bool,
}

pub struct ClipboardList {
    bounds: Rect,
    hover: i32,
    rows: usize,       // cached row count (for hit-testing between draws)
    has_current: bool, // row 0 is the current clip (vs. history starting at row 0)
    /// Thumbnail of the current image clip, keyed by the clipboard serial.
    thumb: Option<(u64, Image)>,
}

impl ClipboardList {
    pub fn new() -> Box<ClipboardList> {
        Box::new(ClipboardList { bounds: Rect::new(0, 0, 0, 0), hover: -1, rows: 0, has_current: false, thumb: None })
    }

    /// A one-line printable preview of a clip (control bytes → spaces, truncated).
    fn preview(bytes: &[u8]) -> String {
        let mut s = String::new();
        for &b in bytes {
            if s.chars().count() >= 52 {
                s.push('…');
                break;
            }
            s.push(if (0x20..0x7f).contains(&b) { b as char } else { ' ' });
        }
        s
    }

    /// The thumbnail for the current image clip (decoded once per clip).
    fn image_thumb(&mut self, info: &crate::sys::ClipInfo) -> Option<&Image> {
        if self.thumb.as_ref().map_or(true, |(s, _)| *s != info.serial) {
            self.thumb = None;
            if info.bytes <= THUMB_MAX_BYTES {
                if let Some(img) = clip_read_image() {
                    let th = (ROW_H - 6).max(1) as u32;
                    let tw = ((img.w as u64 * th as u64) / img.h.max(1) as u64).clamp(1, 3 * th as u64) as u32;
                    self.thumb = Some((info.serial, crate::image::scale(&img, tw, th)));
                }
            }
        }
        self.thumb.as_ref().map(|(_, i)| i)
    }

    /// Read the current clip + history into display rows.
    fn entries(&mut self) -> Vec<Entry> {
        let mut v: Vec<Entry> = Vec::new();
        let mut info = crate::sys::ClipInfo::zeroed();
        let fmt = crate::sys::clip_info(&mut info);
        if fmt == crate::sys::CLIP_FMT_IMAGE as i64 {
            self.has_current = true;
            v.push(Entry { text: image_label(info.width, info.height), current: true, image: true });
        } else {
            self.thumb = None;
            let mut cur = [0u8; 256];
            let n = crate::sys::clip_get(&mut cur);
            self.has_current = n > 0;
            if n > 0 {
                v.push(Entry { text: Self::preview(&cur[..(n as usize).min(256)]), current: true, image: false });
            }
        }
        let hc = crate::sys::clip_hist_count().max(0) as usize;
        for i in 0..hc {
            if v.len() >= MAX_ROWS {
                break;
            }
            let mut hb = [0u8; 256];
            let hn = crate::sys::clip_hist_get(i, &mut hb);
            if hn > 0 {
                v.push(Entry { text: Self::preview(&hb[..(hn as usize).min(256)]), current: false, image: false });
            }
        }
        v
    }

    fn row_at(&self, mx: i32, my: i32) -> i32 {
        if !self.bounds.contains(mx, my) {
            return -1;
        }
        let rel = my - (self.bounds.y + GAP);
        if rel < 0 {
            return -1;
        }
        let i = rel / (ROW_H + GAP);
        if (i as usize) < self.rows {
            i
        } else {
            -1
        }
    }
}

/// "Image 1920×1080" (locale digits).
pub fn image_label(w: u32, h: u32) -> String {
    let f = crate::i18n::fmt();
    let dims = f.digits(&alloc::format!("{}×{}", w, h));
    crate::i18n::trf("clip.image", &dims)
}

impl Widget for ClipboardList {
    fn bounds(&self) -> Rect { self.bounds }
    fn set_bounds(&mut self, r: Rect) { self.bounds = r; }

    fn draw(&mut self, ctx: &mut DrawCtx) {
        let b = self.bounds;
        let entries = self.entries();
        self.rows = entries.len();
        if entries.is_empty() {
            ctx.canvas.draw_text_px(b.x + 12, b.y + 12, crate::i18n::tr("clip.empty"), ctx.theme.muted, ctx.theme.px(16));
            return;
        }
        let rw = (b.w as i32 - 2 * GAP).max(2) as u32;
        let mut y = b.y + GAP;
        for (i, e) in entries.iter().enumerate() {
            let hovered = self.hover == i as i32;
            let bg = if hovered { design::mix(FIELD_BG, ctx.theme.accent, 46) } else { FIELD_BG };
            ctx.canvas.fill_round_rect_blend(b.x + GAP, y, rw, ROW_H as u32, 8, glass(bg, GLASS_A));
            let mut tx = b.x + GAP + 12;
            if e.current {
                // Accent dot marks the active clip.
                ctx.canvas.fill_round_rect_aa(b.x + GAP + 8, y + ROW_H / 2 - 4, 8, 8, 4, ctx.theme.accent);
                tx += 14;
            }
            if e.image {
                let mut info = crate::sys::ClipInfo::zeroed();
                crate::sys::clip_info(&mut info);
                if let Some(t) = self.image_thumb(&info) {
                    let (tw, th) = (t.w, t.h);
                    let ty = y + (ROW_H - th as i32) / 2;
                    ctx.canvas.fill_rect(tx - 1, ty - 1, tw + 2, th + 2, design::mix(FIELD_BG, ctx.theme.fg, 40));
                    ctx.canvas.blit_image(tx, ty, tw, th, &t.px);
                    tx += tw as i32 + 10;
                }
            }
            ctx.canvas.draw_text_px(tx, y + (ROW_H - ctx.theme.px(16) as i32) / 2, &e.text, ctx.theme.fg, ctx.theme.px(16));
            y += ROW_H + GAP;
        }
    }

    fn on_event(&mut self, ev: &EventCtx) -> WidgetEvent {
        let r = self.row_at(ev.mx, ev.my);
        self.hover = r;
        if ev.pressed && r >= 0 {
            let i = r as usize;
            // Row 0 is the current clip when present → clicking it is a no-op.
            let hist_idx = if self.has_current {
                if i == 0 { return WidgetEvent::Clicked; }
                i - 1
            } else {
                i
            };
            let mut hb = [0u8; 1024];
            let hn = crate::sys::clip_hist_get(hist_idx, &mut hb);
            if hn > 0 {
                let n = (hn as usize).min(hb.len());
                crate::sys::clip_set(&hb[..n]); // promote to current
            }
            return WidgetEvent::Clicked;
        }
        WidgetEvent::None
    }

    fn cursor_hint(&self, mx: i32, my: i32) -> CursorKind {
        if self.row_at(mx, my) >= 0 {
            CursorKind::Pointer
        } else {
            CursorKind::Default
        }
    }
}

// ── Shared text clipboard helpers (TextInput, TextArea, terminal, apps) ──────

/// Kernel clipboard capacity (`crates/kernel/src/kernel/clipboard.rs`
/// `MAX_CLIP`): a clip longer than this is truncated by the kernel.
pub const CLIP_MAX: usize = 8 * 1024;

/// Length of the longest prefix of `v` that does not end inside a truncated
/// UTF-8 sequence (never splits a character).
pub fn utf8_complete_len(v: &[u8]) -> usize {
    let n = v.len();
    for back in 1..=n.min(4) {
        let b = v[n - back];
        if b & 0xC0 == 0x80 {
            continue;
        }
        let need = if b >= 0xF0 { 4 } else if b >= 0xE0 { 3 } else if b >= 0xC0 { 2 } else { 1 };
        return if need > back { n - back } else { n };
    }
    n
}

/// The whole current clip as text (size-probed, up to [`CLIP_MAX`] bytes;
/// invalid bytes become U+FFFD, a truncated trailing character is dropped).
/// `None` when the clipboard is empty.
pub fn clip_read_text() -> Option<String> {
    let mut want = crate::sys::clip_get(&mut []);
    if want <= 0 {
        return None;
    }
    let mut buf: Vec<u8> = Vec::new();
    for _ in 0..4 {
        buf = alloc::vec![0u8; (want as usize).min(CLIP_MAX)];
        let n = crate::sys::clip_get(&mut buf);
        if n <= 0 {
            return None;
        }
        if n as usize <= buf.len() || buf.len() >= CLIP_MAX {
            buf.truncate((n as usize).min(buf.len()));
            break;
        }
        want = n; // the clip grew between the probe and the read
    }
    let end = utf8_complete_len(&buf);
    let s = String::from_utf8_lossy(&buf[..end]).into_owned();
    if s.is_empty() { None } else { Some(s) }
}

/// Put `text` on the clipboard, trimmed to [`CLIP_MAX`] bytes at a char
/// boundary. Returns true if it had to be truncated.
pub fn clip_write_text(text: &str) -> bool {
    if text.len() > CLIP_MAX {
        let mut end = CLIP_MAX;
        while end > 0 && !text.is_char_boundary(end) {
            end -= 1;
        }
        crate::sys::clip_set(text[..end].as_bytes());
        true
    } else {
        crate::sys::clip_set(text.as_bytes());
        false
    }
}

// ── Typed clipboard: format query + image clips ──────────────────────────────

/// What the current clip holds.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ClipFormat {
    Empty,
    Text,
    /// A PNG image of this pixel size.
    Image { w: u32, h: u32 },
}

/// The current clip's format (one syscall; cheap enough per menu open).
pub fn clip_format() -> ClipFormat {
    let mut info = crate::sys::ClipInfo::zeroed();
    let f = crate::sys::clip_info(&mut info);
    format_of(f, &info)
}

/// Pure mapping of a `clip_info` result to [`ClipFormat`] (host-tested).
pub fn format_of(ret: i64, info: &crate::sys::ClipInfo) -> ClipFormat {
    if ret == crate::sys::CLIP_FMT_IMAGE as i64 && info.width > 0 && info.height > 0 {
        ClipFormat::Image { w: info.width, h: info.height }
    } else if ret == crate::sys::CLIP_FMT_TEXT as i64 {
        ClipFormat::Text
    } else {
        ClipFormat::Empty
    }
}

/// Put already-encoded PNG bytes on the clipboard (replacing any text clip).
pub fn clip_write_png(png: &[u8]) -> bool {
    !png.is_empty() && crate::sys::clip_set_image(png) > 0
}

/// Encode `img` as PNG and make it the current clip (replacing any text
/// clip). False if it is empty or too large for the clipboard.
pub fn clip_write_image(img: &Image) -> bool {
    if img.w == 0 || img.h == 0 {
        return false;
    }
    let png = crate::image::png::encode(img);
    png.len() <= crate::sys::CLIP_IMAGE_MAX && clip_write_png(&png)
}

/// The current image clip's PNG bytes (`None` if the clip is not an image).
pub fn clip_read_png() -> Option<Vec<u8>> {
    for _ in 0..3 {
        let n = crate::sys::clip_get_image(&mut []);
        if n <= 0 || n as usize > crate::sys::CLIP_IMAGE_MAX {
            return None;
        }
        let mut buf = alloc::vec![0u8; n as usize];
        let m = crate::sys::clip_get_image(&mut buf);
        if m == n {
            return Some(buf);
        }
        if m <= 0 {
            return None;
        }
        // The clip changed between the probe and the read: try again.
    }
    None
}

/// The current image clip, decoded (`None` if the clip is not an image or
/// does not decode).
pub fn clip_read_image() -> Option<Image> {
    let png = clip_read_png()?;
    crate::image::decode(&png).ok()
}
