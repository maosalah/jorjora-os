//! PDF backend for Preview on the vendored no_std `hayro` (third_party/hayro):
//! open a document, page sizes, rasterize a page (or a horizontal band of
//! it, so a big page can render in chunks between input events), extract
//! the page text as a [`TextLayer`], and read the document info.
//!
//! Coordinates: "page space" is the page at 1 px per PDF point with its
//! `/Rotate` applied and the origin top-left (hayro's render dimensions).
//! Preview's own quarter-turn rotation is applied on top by [`view_transform`].

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;

use hayro::hayro_interpret::font::GlyphRun;
use hayro::hayro_interpret::hayro_syntax::object::DateTime;
use hayro::hayro_interpret::hayro_syntax::page::Page;
use hayro::hayro_interpret::hayro_syntax::{LoadPdfError, Pdf};
use hayro::hayro_interpret::{
    interpret_page, BlendMode, ClipPath, Context, Device, DrawMode, DrawProps, Image, ImageDrawProps,
    InterpreterSettings, SoftMask, TransformExt,
};
use hayro::kurbo::{Affine, BezPath, Point, Rect as KRect};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::vello_cpu::{Pixmap, RasterizerSettings, RenderContext, Resources, TargetInit};
use hayro::{render_into, RenderCache, RenderSettings};

use crate::textlayer::{Rect, TextBuilder, TextLayer};

/// Why a document couldn't be opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// Password-protected (or an unsupported encryption).
    Encrypted,
    /// Not a PDF, or damaged beyond repair.
    Invalid,
    /// A valid PDF without pages.
    Empty,
}

/// The document information dictionary, decoded.
#[derive(Clone, Debug, Default)]
pub struct DocInfo {
    pub title: String,
    pub author: String,
    pub subject: String,
    pub keywords: String,
    pub creator: String,
    pub producer: String,
    /// `YYYY-MM-DD HH:MM` (empty when absent).
    pub created: String,
    pub modified: String,
    /// "1.7" etc.
    pub version: String,
}

/// An open PDF. Owns the parsed file; pages and the render cache borrow it.
pub struct Doc {
    // Field order is drop order: the cache (which borrows `pdf`) goes first.
    cache: RenderCache<'static>,
    pdf: Box<Pdf>,
    /// Render dimensions (points) per page.
    sizes: Vec<(f32, f32)>,
    pub info: DocInfo,
}

/// A rendered page band: `w`×`h` pixels `0x00RRGGBB`, rows `y0..y0+h` of the
/// whole `full_h`-row page image.
pub struct Band {
    pub w: u32,
    pub h: u32,
    pub px: Vec<u32>,
}

impl Doc {
    pub fn open(bytes: Vec<u8>) -> Result<Doc, OpenError> {
        let pdf = match Pdf::new(bytes) {
            Ok(p) => Box::new(p),
            Err(LoadPdfError::Decryption(_)) => return Err(OpenError::Encrypted),
            Err(_) => return Err(OpenError::Invalid),
        };
        let sizes: Vec<(f32, f32)> = pdf.pages().iter().map(|p| clamp_dims(p.render_dimensions())).collect();
        if sizes.is_empty() {
            return Err(OpenError::Empty);
        }
        let info = doc_info(&pdf);
        Ok(Doc { cache: RenderCache::new(), pdf, sizes, info })
    }

    fn pdf(&self) -> &'static Pdf {
        // SAFETY: `pdf` is boxed (stable address), never replaced, and outlives
        // every borrow handed out: the only long-lived one is `cache`, which is
        // declared first and so dropped first.
        unsafe { &*(&*self.pdf as *const Pdf) }
    }

    fn page(&self, i: usize) -> Option<&'static Page<'static>> {
        self.pdf().pages().get(i)
    }

    pub fn page_count(&self) -> usize {
        self.sizes.len()
    }

    /// Page `i`'s size in points (its `/Rotate` applied).
    pub fn page_size(&self, i: usize) -> (f32, f32) {
        self.sizes.get(i).copied().unwrap_or((612.0, 792.0))
    }

    /// Rasterize rows `y0..y0+h` of page `i` drawn at `scale` px/pt with the
    /// view rotation `rot` (quarter turns clockwise). The full image is
    /// `image_size(i, scale, rot)`; `h` is clamped to it.
    pub fn render_band(&self, i: usize, scale: f32, rot: u8, y0: u32, h: u32) -> Option<Band> {
        let page = self.page(i)?;
        let (fw, fh) = image_size(self.page_size(i), scale, rot);
        if y0 >= fh || fw == 0 {
            return None;
        }
        let h = h.min(fh - y0).max(1);
        let base = Affine::scale(scale as f64) * page.initial_transform(true).to_kurbo();
        let (pw, ph) = self.page_size(i);
        let t = Affine::translate((0.0, -(y0 as f64))) * view_transform(pw as f64 * scale as f64, ph as f64 * scale as f64, rot) * base;

        let mut ctx = RenderContext::new(fw as u16, h as u16);
        let settings = InterpreterSettings::default();
        render_into(page, &self.cache, &settings, &RenderSettings::default(), &mut ctx, t);
        ctx.flush();
        let mut px: Vec<u32> = alloc::vec![0u32; (fw * h) as usize];
        {
            // SAFETY: a u32 buffer viewed as its bytes (same allocation, 4×len).
            let bytes = unsafe { core::slice::from_raw_parts_mut(px.as_mut_ptr() as *mut u8, px.len() * 4) };
            let target = hayro::vello_cpu::PixmapMut::new(fw as u16, h as u16, bytes)?;
            ctx.render_with(
                target,
                &mut Resources::default(),
                RasterizerSettings { target_init: TargetInit::Clear(WHITE), ..Default::default() },
            );
        }
        // Premultiplied RGBA over opaque white is opaque: RGBA bytes → 0x00RRGGBB.
        for p in px.iter_mut() {
            let v = *p;
            *p = ((v & 0xff) << 16) | (v & 0xff00) | ((v >> 16) & 0xff);
        }
        Some(Band { w: fw, h, px })
    }

    /// The text of page `i` as positioned glyphs in page space.
    pub fn extract_text(&self, i: usize) -> TextLayer {
        let Some(page) = self.page(i) else { return TextLayer::default() };
        let (w, h) = self.page_size(i);
        let mut ctx = Context::new(
            page.initial_transform(true).to_kurbo(),
            KRect::new(0.0, 0.0, w as f64, h as f64),
            self.cache.interpreter_cache(),
            page.xref(),
            InterpreterSettings::default(),
        );
        let mut dev = TextDevice { b: TextBuilder::new() };
        interpret_page(page, &mut ctx, &mut dev);
        dev.b.finish()
    }

    /// A tiny render for `Pixmap` sanity checks (host tests).
    #[allow(dead_code)]
    pub fn render_pixmap(&self, i: usize, scale: f32) -> Option<Pixmap> {
        let b = self.render_band(i, scale, 0, 0, u32::MAX)?;
        let mut pm = Pixmap::new(b.w as u16, b.h as u16);
        for (d, s) in pm.data_as_u8_slice_mut().chunks_exact_mut(4).zip(b.px.iter()) {
            d.copy_from_slice(&[(s >> 16) as u8, (s >> 8) as u8, *s as u8, 0xff]);
        }
        Some(pm)
    }
}

/// Clamp absurd page sizes (0 or > 14400 pt, the PDF limit).
fn clamp_dims((w, h): (f32, f32)) -> (f32, f32) {
    let c = |v: f32| if v.is_finite() && v >= 1.0 { v.min(14400.0) } else { 612.0 };
    (c(w), c(h))
}

/// Pixel size of page `size` (points) at `scale` with `rot` quarter turns.
pub fn image_size(size: (f32, f32), scale: f32, rot: u8) -> (u32, u32) {
    let w = ((size.0 * scale) as u32).clamp(1, 16000);
    let h = ((size.1 * scale) as u32).clamp(1, 16000);
    if rot & 1 == 1 { (h, w) } else { (w, h) }
}

/// The view rotation for a `w`×`h` image: maps unrotated pixel coordinates
/// to the rotated image (clockwise quarter turns, y down).
pub fn view_transform(w: f64, h: f64, rot: u8) -> Affine {
    match rot & 3 {
        1 => Affine::new([0.0, 1.0, -1.0, 0.0, h, 0.0]),
        2 => Affine::new([-1.0, 0.0, 0.0, -1.0, w, h]),
        3 => Affine::new([0.0, -1.0, 1.0, 0.0, 0.0, w]),
        _ => Affine::IDENTITY,
    }
}

/// Collects glyph boxes + Unicode text (ToUnicode / glyph names) in page space.
struct TextDevice {
    b: TextBuilder,
}

impl<'a> Device<'a> for TextDevice {
    fn draw_path(&mut self, _: &BezPath, _: DrawProps<'a>, _: &DrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_glyph_run(&mut self, run: &GlyphRun<'_, 'a>, props: DrawProps<'a>, _: &DrawMode) {
        let glyphs = run.glyphs();
        for (k, g) in glyphs.iter().enumerate() {
            let Some(u) = g.as_unicode() else { continue };
            let mut buf = [0u8; 4];
            let text: &str;
            let owned: String;
            match u {
                hayro::hayro_interpret::hayro_cmap::BfString::Char(c) => text = c.encode_utf8(&mut buf),
                hayro::hayro_interpret::hayro_cmap::BfString::String(s) => {
                    owned = s;
                    text = &owned;
                }
            }
            // Advance in glyph space (1000 units/em); for Type3 glyphs or a
            // missing width, measure to the next glyph.
            let adv = match &**g {
                hayro::hayro_interpret::font::Glyph::Outline(o) => o.advance_width().unwrap_or(0.0) as f64,
                _ => 0.0,
            };
            let t = props.transform * g.transform();
            let adv = if adv > 1.0 {
                adv
            } else if let Some(n) = glyphs.get(k + 1) {
                let p0 = g.transform() * Point::ZERO;
                let p1 = n.transform() * Point::ZERO;
                let inv = g.transform().inverse();
                let d = inv * p1 - inv * p0;
                if d.x > 1.0 { d.x } else { 500.0 }
            } else {
                500.0
            };
            let corners = [
                t * Point::new(0.0, -200.0),
                t * Point::new(adv, -200.0),
                t * Point::new(adv, 800.0),
                t * Point::new(0.0, 800.0),
            ];
            let (mut x0, mut y0, mut x1, mut y1) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
            for c in corners {
                x0 = x0.min(c.x);
                y0 = y0.min(c.y);
                x1 = x1.max(c.x);
                y1 = y1.max(c.y);
            }
            self.b.push(Rect::new(x0 as f32, y0 as f32, x1 as f32, y1 as f32), text);
        }
    }
    fn draw_image(&mut self, _: Image<'a, '_>, _: ImageDrawProps<'a>) {}
    fn pop_clip(&mut self) {}
    fn pop_transparency_group(&mut self) {}
}

fn doc_info(pdf: &Pdf) -> DocInfo {
    let m = pdf.metadata();
    let s = |v: &Option<Vec<u8>>| v.as_deref().map(decode_text).unwrap_or_default();
    let d = |v: &Option<DateTime>| v.as_ref().map(fmt_date).unwrap_or_default();
    let version = match alloc::format!("{:?}", pdf.version()) {
        v if v.starts_with("Pdf") => {
            let n = &v[3..];
            if n.len() == 2 { alloc::format!("{}.{}", &n[..1], &n[1..]) } else { String::from(n) }
        }
        v => v,
    };
    DocInfo {
        title: s(&m.title),
        author: s(&m.author),
        subject: s(&m.subject),
        keywords: s(&m.keywords),
        creator: s(&m.creator),
        producer: s(&m.producer),
        created: d(&m.creation_date),
        modified: d(&m.modification_date),
        version,
    }
}

fn fmt_date(d: &DateTime) -> String {
    alloc::format!("{:04}-{:02}-{:02} {:02}:{:02}", d.year, d.month, d.day, d.hour, d.minute)
}

/// A PDF text string: UTF-16BE with a BOM, UTF-8 with a BOM, else
/// PDFDocEncoding (≈ Latin-1 for the printable range).
pub fn decode_text(b: &[u8]) -> String {
    if b.len() >= 2 && b[0] == 0xFE && b[1] == 0xFF {
        let units = b[2..].chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]]));
        return char::decode_utf16(units).map(|r| r.unwrap_or('\u{FFFD}')).collect();
    }
    if b.len() >= 3 && b[..3] == [0xEF, 0xBB, 0xBF] {
        return String::from_utf8_lossy(&b[3..]).into_owned();
    }
    b.iter().map(|&c| c as char).collect::<String>().trim().into()
}
