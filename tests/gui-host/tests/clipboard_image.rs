//! Typed clipboard: the kernel's pure clipboard state machine (compiled
//! verbatim from `crates/kernel/src/kernel/clipboard/state.rs`), the GUI's
//! image-clip helpers (`widget::clipboard`) over the host shim, and the
//! streaming PNG encoder the compositor uses for screenshots.

extern crate alloc;

#[path = "../../../crates/kernel/src/kernel/clipboard/state.rs"]
mod state;

use mikro_gui_host_tests::image::{self, Image};
use mikro_gui_host_tests::widget::{clip_format, clip_read_image, clip_read_text, clip_write_image, clip_write_text, format_of, ClipFormat};
use mikro_gui_host_tests::{serial, sys};
use state::*;

fn png(w: u32, h: u32) -> Vec<u8> {
    let mut img = Image::new(w, h);
    for (i, p) in img.px.iter_mut().enumerate() {
        *p = 0xFF00_0000 | ((i as u32).wrapping_mul(2654435761) >> 8);
    }
    image::png::encode(&img)
}

// ── Kernel state machine ─────────────────────────────────────────────────────

#[test]
fn png_dims_validates() {
    assert_eq!(png_dims(&png(7, 3)), Some((7, 3)));
    assert_eq!(png_dims(b"hello"), None);
    let mut bad = png(4, 4);
    bad[1] = b'X';
    assert_eq!(png_dims(&bad), None);
    let mut zero = png(4, 4);
    zero[16..20].copy_from_slice(&0u32.to_be_bytes());
    assert_eq!(png_dims(&zero), None);
}

#[test]
fn text_then_image_then_text() {
    let mut c = ClipState::new();
    assert_eq!(c.format(), FMT_NONE);
    c.set_text(b"one");
    assert_eq!(c.format(), FMT_TEXT);
    let s0 = c.serial();

    // Image replaces the text; the text goes to the history.
    assert_eq!(c.set_image(png(5, 6)), Ok((5, 6)));
    assert_eq!(c.format(), FMT_IMAGE);
    assert!(c.serial() > s0);
    assert!(c.text().is_empty(), "no current text while an image is current");
    assert_eq!(c.hist_count(), 1);
    assert_eq!(c.hist_get(0).map(|v| v.as_slice()), Some(&b"one"[..]));
    let img = c.image().expect("image clip");
    assert_eq!((img.w, img.h), (5, 6));
    assert_eq!(c.len(), img.png.len());

    // Text replaces the image; the image is dropped (history is text only).
    c.set_text(b"two");
    assert_eq!(c.format(), FMT_TEXT);
    assert!(c.image().is_none());
    assert_eq!(c.text(), b"two");
    assert_eq!(c.hist_count(), 1, "the image is not archived");
}

#[test]
fn recopy_same_text_is_noop_but_not_over_an_image() {
    let mut c = ClipState::new();
    c.set_text(b"x");
    let s = c.serial();
    c.set_text(b"x");
    assert_eq!(c.serial(), s);
    c.set_image(png(2, 2)).unwrap();
    // Same bytes as the (archived) text: must still replace the image.
    c.set_text(b"x");
    assert_eq!(c.format(), FMT_TEXT);
    assert_eq!(c.hist_count(), 0, "promoted out of the history, not duplicated");
}

#[test]
fn empty_text_clears_everything() {
    let mut c = ClipState::new();
    c.set_image(png(3, 3)).unwrap();
    c.set_text(b"");
    assert_eq!(c.format(), FMT_NONE);
    assert!(c.image().is_none());
}

#[test]
fn image_errors_and_limits() {
    let mut c = ClipState::new();
    c.set_text(b"keep");
    assert_eq!(c.set_image(b"not a png at all, really not".to_vec()), Err(ImageError::NotPng));
    assert_eq!(c.set_image(vec![0u8; MAX_IMAGE + 1]), Err(ImageError::TooBig));
    assert_eq!(c.format(), FMT_TEXT, "a refused image leaves the clip alone");
    assert_eq!(c.text(), b"keep");
}

#[test]
fn history_stays_distinct_and_capped() {
    let mut c = ClipState::new();
    for i in 0..(MAX_HISTORY + 5) {
        c.set_text(format!("t{i}").as_bytes());
        c.set_image(png(1, 1)).unwrap();
    }
    assert_eq!(c.hist_count(), MAX_HISTORY);
    let mut seen: Vec<&Vec<u8>> = (0..c.hist_count()).filter_map(|i| c.hist_get(i)).collect();
    let n = seen.len();
    seen.dedup();
    assert_eq!(seen.len(), n);
}

#[test]
fn text_is_truncated() {
    let mut c = ClipState::new();
    c.set_text(&vec![b'a'; MAX_CLIP + 100]);
    assert_eq!(c.text().len(), MAX_CLIP);
}

// ── GUI helpers over the host shim ───────────────────────────────────────────

#[test]
fn gui_image_roundtrip_and_format() {
    let _g = serial();
    sys::clip_reset();
    assert_eq!(clip_format(), ClipFormat::Empty);
    clip_write_text("hello");
    assert_eq!(clip_format(), ClipFormat::Text);

    let mut img = Image::new(9, 4);
    for (i, p) in img.px.iter_mut().enumerate() {
        *p = 0xFF00_0000 | (i as u32 * 0x010203);
    }
    assert!(clip_write_image(&img));
    assert_eq!(clip_format(), ClipFormat::Image { w: 9, h: 4 });
    assert_eq!(clip_read_text(), None, "text paste sees nothing while an image is current");
    let back = clip_read_image().expect("decoded image");
    assert_eq!((back.w, back.h), (9, 4));
    assert_eq!(back.px, img.px);
    // The replaced text is in the history.
    assert_eq!(sys::clip_hist_count(), 1);

    clip_write_text("again");
    assert_eq!(clip_format(), ClipFormat::Text);
    assert!(clip_read_image().is_none());
    assert!(!clip_write_image(&Image::new(0, 0)), "empty images are refused");
    sys::clip_reset();
}

#[test]
fn format_mapping() {
    let mut info = sys::ClipInfo::zeroed();
    assert_eq!(format_of(0, &info), ClipFormat::Empty);
    assert_eq!(format_of(sys::CLIP_FMT_TEXT as i64, &info), ClipFormat::Text);
    // An image without dimensions is treated as nothing usable.
    assert_eq!(format_of(sys::CLIP_FMT_IMAGE as i64, &info), ClipFormat::Empty);
    info.width = 3;
    info.height = 2;
    assert_eq!(format_of(sys::CLIP_FMT_IMAGE as i64, &info), ClipFormat::Image { w: 3, h: 2 });
    assert_eq!(format_of(-22, &info), ClipFormat::Empty);
}

// ── Streaming PNG encoder ────────────────────────────────────────────────────

fn pattern(w: u32, h: u32, alpha: bool) -> Vec<u32> {
    (0..w * h)
        .map(|i| {
            let (x, y) = (i % w, i / w);
            let a = if alpha { (x * 255 / w.max(1)) << 24 } else { 0xFF00_0000 };
            a | ((x * 7 + y) & 255) << 16 | ((y * 3) & 255) << 8 | ((x ^ y) & 255)
        })
        .collect()
}

#[test]
fn streaming_encoder_roundtrips() {
    for &(w, h, alpha, band) in &[(37u32, 29u32, false, 5usize), (64, 64, true, 1), (1, 1, false, 8), (300, 17, true, 100)] {
        let px = pattern(w, h, alpha);
        let mut enc = image::png::Encoder::new(w, h, !alpha);
        let mut steps = 0;
        while !enc.step(&px, band) {
            steps += 1;
            assert!(steps < 10_000);
        }
        assert_eq!(enc.rows_done(), h as usize);
        let bytes = enc.finish(&px);
        let img = image::png::decode(&bytes).expect("decodes");
        assert_eq!((img.w, img.h), (w, h));
        assert_eq!(img.px, px, "{w}x{h} alpha={alpha}");
    }
}

#[test]
fn deflate_segments_concatenate() {
    use image::deflate::*;
    let a = b"hello hello hello hello".to_vec();
    let b: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
    let mut z = vec![0x78, 0x9C];
    z.extend(deflate_segment(&a));
    z.extend(deflate_segment(&[]));
    z.extend(deflate_segment(&b));
    z.extend_from_slice(&DEFLATE_END);
    let mut all = a.clone();
    all.extend_from_slice(&b);
    let ad = adler32_update(adler32_update(1, &a), &b);
    assert_eq!(ad, adler32(&all));
    z.extend_from_slice(&ad.to_be_bytes());
    let out = image::inflate::zlib_inflate(&z).expect("inflates");
    assert_eq!(out, all);
}
