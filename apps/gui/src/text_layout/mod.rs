//! Text layout for the GUI: the fallback face chain, the shaping cache, and
//! the glue between [`mikro_font::shape`] (bidi + Arabic joining + GSUB/GPOS)
//! and the canvas.
//!
//! `Canvas::draw_text*` / `measure_text*` route every non-ASCII string through
//! [`shape`]; pure-ASCII strings keep the fast per-char path (no shaping, no
//! allocation). Shaping results are em-relative, so one cache entry serves
//! every pixel size; the cache is keyed by (text, primary face, direction).
//!
//! Fallback faces are PROCESS-WIDE (not per-`Canvas`): the window manager
//! moves the primary TTF between canvases with `take_ttf`/`set_ttf`, and every
//! canvas in the process should get the same per-glyph fallback without each
//! holding its own copy. They are loaded lazily the first time a string needs
//! a glyph the primary lacks. GUI processes are single-threaded, so plain
//! cells suffice.

pub mod fonts;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};

pub use mikro_font::bidi::{self, BaseDirection};
pub use mikro_font::shape::{ShapedGlyph, ShapedText};

use crate::ttf::{RasterGlyph, Ttf};

// ── Fallback faces ───────────────────────────────────────────────────────────

struct Cell<T>(UnsafeCell<T>);
// SAFETY: MikroOS GUI processes are single-threaded; each cell is only touched
// from the text paths, never re-entrantly across a live borrow.
unsafe impl<T> Sync for Cell<T> {}

static FALLBACKS: Cell<Vec<Ttf>> = Cell(UnsafeCell::new(Vec::new()));
static FALLBACKS_LOADED: AtomicBool = AtomicBool::new(false);

/// Fallback font files, tried in order for glyphs the primary face lacks.
/// Missing files are silently skipped.
pub const FALLBACK_FONT_PATHS: &[&[u8]] = &[b"/etc/system/assets/fonts/NotoSansArabic-Regular.ttf\0"];

#[inline]
pub(crate) fn fallbacks() -> &'static mut Vec<Ttf> {
    // SAFETY: see `Cell` — single-threaded, borrows never overlap.
    unsafe { &mut *FALLBACKS.0.get() }
}

/// Load every known fallback font into the process-wide chain. Idempotent;
/// tolerates absent files. Returns the number of fallback faces installed.
pub fn load_fallback_fonts() -> usize {
    if !FALLBACKS_LOADED.swap(true, Ordering::Relaxed) {
        for path in FALLBACK_FONT_PATHS {
            if let Some(f) = crate::sys::read_file_all(path).and_then(Ttf::load_owned) {
                fallbacks().push(f);
            }
        }
        invalidate();
    }
    fallbacks().len()
}

/// Append a face to the fallback chain.
pub fn add_fallback(ttf: Ttf) {
    fallbacks().push(ttf);
    invalidate();
}

/// Rasterize glyph `gid` of face `face` (0 = `primary`, k = fallback k-1).
pub fn raster<'a>(primary: &'a mut Ttf, face: u8, gid: u32, px: u32) -> Option<&'a RasterGlyph> {
    if face == 0 {
        primary.raster_glyph(gid, px)
    } else {
        fallbacks().get_mut(face as usize - 1)?.raster_glyph(gid, px)
    }
}

/// Rasterize codepoint `ch` from the primary face, or — for a non-ASCII char
/// the primary has no glyph for — from the first fallback face that has one
/// (per-char path, used by monospace/terminal text).
pub fn raster_char<'a>(primary: &'a mut Ttf, ch: u32, px: u32) -> Option<&'a RasterGlyph> {
    if ch >= 0x80 && !primary.has_glyph(ch) {
        ensure_fallbacks();
        let fb = fallbacks();
        if let Some(i) = fb.iter().position(|f| f.has_glyph(ch)) {
            return fb[i].raster(ch, px);
        }
    }
    primary.raster(ch, px)
}

#[inline]
fn ensure_fallbacks() {
    if !FALLBACKS_LOADED.load(Ordering::Relaxed) {
        load_fallback_fonts();
    }
}

// ── Shaping cache ────────────────────────────────────────────────────────────

const CACHE_CAP: usize = 192;

struct Cache {
    map: BTreeMap<(u64, usize, bool), Vec<(String, Rc<ShapedText>)>>,
    order: VecDeque<(u64, usize, bool)>,
}

static CACHE: Cell<Option<Cache>> = Cell(UnsafeCell::new(None));

fn cache() -> &'static mut Cache {
    // SAFETY: see `Cell`.
    let c = unsafe { &mut *CACHE.0.get() };
    c.get_or_insert_with(|| Cache { map: BTreeMap::new(), order: VecDeque::new() })
}

/// Drop every cached layout (fonts or locale changed).
pub fn invalidate() {
    let c = cache();
    c.map.clear();
    c.order.clear();
}

fn hash(s: &str) -> u64 {
    // FNV-1a.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in s.as_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01B3);
    }
    h
}

/// Default paragraph direction: from the text's first strong character,
/// falling back to the UI locale's direction for neutral-only strings.
pub fn base_direction() -> BaseDirection {
    BaseDirection::Auto(crate::i18n::is_rtl())
}

/// Does `text` need the shaping path (anything beyond plain ASCII)?
#[inline]
pub fn needs_shaping(text: &str) -> bool {
    !text.is_ascii()
}

/// Shape `text` with `primary` + the fallback chain (cached).
pub fn shape(primary: &Ttf, text: &str) -> Rc<ShapedText> {
    shape_dir(primary, text, base_direction())
}

/// [`shape`] with an explicit paragraph direction.
pub fn shape_dir(primary: &Ttf, text: &str, dir: BaseDirection) -> Rc<ShapedText> {
    // Make sure the fallback chain is present before deciding faces.
    if text.chars().any(|c| (c as u32) >= 0x80 && !primary.has_glyph(c as u32)) {
        ensure_fallbacks();
    }
    let rtl_key = matches!(dir, BaseDirection::Rtl | BaseDirection::Auto(true));
    let forced = matches!(dir, BaseDirection::Ltr | BaseDirection::Rtl);
    let key = (hash(text) ^ ((forced as u64) << 63), primary.id(), rtl_key);
    let c = cache();
    if let Some(bucket) = c.map.get(&key) {
        if let Some((_, s)) = bucket.iter().find(|(t, _)| t == text) {
            return s.clone();
        }
    }
    let mut faces: Vec<&Ttf> = Vec::with_capacity(1 + fallbacks().len());
    faces.push(primary);
    faces.extend(fallbacks().iter());
    let shaped = Rc::new(mikro_font::shape::shape(&faces, text, dir));
    if c.order.len() >= CACHE_CAP {
        if let Some(old) = c.order.pop_front() {
            c.map.remove(&old);
        }
    }
    let bucket = c.map.entry(key).or_default();
    if bucket.is_empty() {
        c.order.push_back(key);
    }
    bucket.push((String::from(text), shaped.clone()));
    shaped
}

/// Visual-order string for simple consumers that draw char-by-char (no
/// glyph substitution): bidi reordering + mirroring only.
pub fn visual_string(text: &str) -> String {
    if !bidi::needs_bidi(text) {
        return String::from(text);
    }
    bidi::reorder_line(text, base_direction())
}

// ── Caret geometry ───────────────────────────────────────────────────────────

/// Caret geometry from `Canvas::text_carets`.
#[derive(Clone, Debug, Default)]
pub struct TextCarets {
    /// Caret x before char `i` (len = chars + 1).
    pub x: alloc::vec::Vec<i32>,
    /// Per-char (left, right) extents.
    pub boxes: alloc::vec::Vec<(i32, i32)>,
    /// Paragraph direction is right-to-left.
    pub rtl: bool,
    /// Total advance.
    pub width: i32,
}

impl TextCarets {
    /// Char index (0..=n) whose caret is closest to `x`.
    pub fn hit(&self, x: i32) -> usize {
        let mut best = 0;
        let mut bd = i32::MAX;
        for (i, &cx) in self.x.iter().enumerate() {
            let d = (cx - x).abs();
            if d < bd {
                bd = d;
                best = i;
            }
        }
        best
    }
}

