//! Shared host-test helpers: load the shipped model assets and render known
//! text into an image with the OS's own font stack (mikro-font).
#![allow(dead_code)]

use mikro_font::bidi::BaseDirection;
use mikro_font::ttf::Ttf;
use mikro_ocr::{Image, Ocr};
use std::path::PathBuf;
use std::sync::OnceLock;

pub fn repo() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

pub fn asset(name: &str) -> Vec<u8> {
    let p = repo().join("apps/gui/assets/ocr").join(name);
    std::fs::read(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

pub fn font(name: &str) -> Ttf {
    let p = repo().join("apps/gui/assets/fonts").join(name);
    Ttf::load_owned(std::fs::read(&p).unwrap()).expect("font")
}

pub fn en() -> &'static Ocr {
    static O: OnceLock<Ocr> = OnceLock::new();
    O.get_or_init(|| {
        let dict = String::from_utf8(asset("en_dict.txt")).unwrap();
        Ocr::from_vecs(asset("en_det.bpk"), asset("en_rec.bpk"), &dict).expect("load en")
    })
}

pub fn ar() -> &'static Ocr {
    static O: OnceLock<Ocr> = OnceLock::new();
    O.get_or_init(|| {
        let dict = String::from_utf8(asset("ar_dict.txt")).unwrap();
        Ocr::from_vecs(asset("en_det.bpk"), asset("ar_rec.bpk"), &dict).expect("load ar")
    })
}

/// A white canvas.
pub fn canvas(w: u32, h: u32) -> Image {
    let mut img = Image::new(w, h);
    img.px.iter_mut().for_each(|p| *p = 0xFFFF_FFFF);
    img
}

/// Draw `text` (shaped, bidi-aware) at `(x, top)` with pixel size `px` in
/// black. Returns the drawn width.
pub fn draw(img: &mut Image, face: &mut Ttf, text: &str, x: i32, top: i32, px: u32, dir: BaseDirection) -> i32 {
    let shaped = {
        let f: &Ttf = face;
        mikro_font::shape::shape(&[f], text, dir)
    };
    let base = top + face.baseline_offset(px);
    for g in &shaped.glyphs {
        let gx = x as f32 + g.x * px as f32;
        let gy = base as f32 - g.y * px as f32;
        let Some(r) = face.raster_glyph(g.gid, px) else { continue };
        let ox = libm_round(gx) as i32 + r.left;
        let oy = libm_round(gy) as i32 - r.top;
        for yy in 0..r.h as i32 {
            for xx in 0..r.w as i32 {
                let c = r.cov[(yy * r.w as i32 + xx) as usize] as u32;
                let (px_, py_) = (ox + xx, oy + yy);
                if c == 0 || px_ < 0 || py_ < 0 || px_ >= img.w as i32 || py_ >= img.h as i32 {
                    continue;
                }
                let i = (py_ as u32 * img.w + px_ as u32) as usize;
                let old = img.px[i] & 0xFF;
                let v = old * (255 - c) / 255;
                img.px[i] = 0xFF00_0000 | (v << 16) | (v << 8) | v;
            }
        }
    }
    (shaped.width * px as f32) as i32
}

fn libm_round(v: f32) -> f32 {
    v.round()
}

/// Normalise for comparisons: collapse whitespace.
pub fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Levenshtein distance over chars.
pub fn edit_distance(a: &str, b: &str) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        for j in 1..=b.len() {
            let sub = prev[j - 1] + (a[i - 1] != b[j - 1]) as usize;
            cur[j] = sub.min(prev[j] + 1).min(cur[j - 1] + 1);
        }
        prev = cur;
    }
    prev[b.len()]
}

/// Character error rate of `got` against `want`.
pub fn cer(got: &str, want: &str) -> f32 {
    edit_distance(got, want) as f32 / want.chars().count().max(1) as f32
}

/// Write an image as binary PPM (debugging aid: OCR_DUMP=dir).
pub fn dump(img: &Image, name: &str) {
    if let Ok(dir) = std::env::var("OCR_DUMP") {
        let mut v = format!("P6\n{} {}\n255\n", img.w, img.h).into_bytes();
        for p in &img.px {
            v.extend_from_slice(&[(p >> 16) as u8, (p >> 8) as u8, *p as u8]);
        }
        std::fs::write(PathBuf::from(dir).join(format!("{name}.ppm")), v).unwrap();
    }
}
