//! The startup-rasterized SVG icon set + a tinted-glyph blit helper.

use crate::canvas::Canvas;
use crate::icon::Icon;
use crate::image::Image;

/// SVG icon glyphs (from `assets/icons`), rasterized once at startup. The
/// monochrome line-art glyphs are recoloured per use via `blit_image_fit`'s
/// tint, so one decode serves every accent colour / size.
pub struct IconSet {
    pub folder: Image,
    pub terminal: Image,
    pub settings: Image,
    pub wifi: Image,
    pub volume: Image,
    pub bell: Image,
    pub battery: Image,
    pub document: Image,
    pub paint: Image,
    pub picture: Image,
    pub globe: Image,
    pub activity: Image,
    pub grid: Image,
    /// Pinned desktop items (Home, Trash).
    pub home: Image,
    pub trash: Image,
}

impl IconSet {
    /// The glyph for a dock/app `Icon`, if the set has one.
    pub(super) fn app(&self, icon: Icon) -> Option<&Image> {
        match icon {
            Icon::Folder => Some(&self.folder),
            Icon::Terminal => Some(&self.terminal),
            Icon::Settings => Some(&self.settings),
            Icon::Document => Some(&self.document),
            Icon::Paint => Some(&self.paint),
            Icon::Image => Some(&self.picture),
            Icon::Globe => Some(&self.globe),
            Icon::Activity => Some(&self.activity),
            Icon::Grid => Some(&self.grid),
            _ => None,
        }
    }
}

/// Blit a (tinted) icon glyph into a `size`×`size` box, or run `fallback` (the
/// hand-drawn vector) when no glyph is loaded yet.
pub(super) fn glyph_or(canvas: &mut Canvas, img: Option<&Image>, x: i32, y: i32, size: u32, tint: u32, fallback: impl FnOnce(&mut Canvas)) {
    match img {
        Some(im) => canvas.blit_image_fit(x, y, size, size, &im.px, im.w, im.h, Some(tint)),
        None => fallback(canvas),
    }
}
