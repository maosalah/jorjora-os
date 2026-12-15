//! Golden-image tests for the software `Canvas` (apps/gui/src/canvas/*).
//!
//! Regenerate with `UPDATE_GOLDENS=1 scripts/host-gui-tests.sh`.

use mikro_gui_host_tests::canvas::{self, Canvas};
use mikro_gui_host_tests::golden::{self, Tolerance};
use mikro_gui_host_tests::{assert_golden, pixels, serial, ui_font};

const BG: u32 = 0xF7F8FB;

fn px_at(c: &Canvas, x: i32, y: i32) -> u32 {
    pixels(c)[(y as u32 * c.w + x as u32) as usize]
}

#[test]
fn rects_and_rounded_rects() {
    let _g = serial();
    let mut c = Canvas::new(128, 64);
    c.clear(BG);
    c.fill_rect(4, 4, 24, 16, 0xE0568F);
    c.stroke_rect(32, 4, 24, 16, 0x2B2D3A);
    c.gradient_v(60, 4, 64, 16, (15, 19, 32), (91, 140, 255));
    c.fill_round_rect(4, 26, 36, 32, 8, 0x3FCB8E);
    c.fill_round_rect_aa(46, 26, 36, 32, 10, 0x6E56E8);
    c.stroke_round_rect_aa(88, 26, 36, 32, 12, 0x5B8CFF);
    // Opaque fills land exactly.
    assert_eq!(px_at(&c, 10, 10), 0xE0568F);
    assert_eq!(px_at(&c, 32, 4), 0x2B2D3A);
    assert_eq!(px_at(&c, 44, 23), BG, "between shapes stays background");
    assert_eq!(px_at(&c, 64, 42), 0x6E56E8, "AA rounded rect interior is solid");
    // AA corner: the extreme corner pixel is (nearly) background, not fill.
    assert_ne!(px_at(&c, 46, 26), 0x6E56E8);
    assert_golden!("rects", c);
}

#[test]
fn circles_and_lines() {
    let _g = serial();
    let mut c = Canvas::new(96, 64);
    c.clear(0xFFFFFF);
    c.fill_circle(16, 16, 12, 0x2B2D3A); // hard-edged
    c.fill_circle_aa(48, 16, 12, 0x2B2D3A); // anti-aliased
    c.fill_circle_aa(80, 16, 3, 0xE0568F);
    c.fill_circle_aa(80, 16, 9, 0x5B8CFF); // drawn over the small one
    c.line_aa(4, 60, 44, 34, 0x000000);
    c.stroke_line_aa(52, 36, 90, 58, 4, 0x3FCB8E);
    // Centre solid, edge partially covered (AA), outside untouched.
    assert_eq!(px_at(&c, 48, 16), 0x2B2D3A);
    // Coverage is sampled at pixel centres (+0.5), so the disc is symmetric
    // about the pixel boundary at cx: pixel cx+d mirrors pixel cx-1-d.
    let partial = (2..31)
        .flat_map(|y| (34..63).map(move |x| (x, y)))
        .filter(|&(x, y)| {
            let p = px_at(&c, x, y);
            p != 0x2B2D3A && p != 0xFFFFFF
        })
        .count();
    assert!(partial > 8, "AA disc should have partially covered edge pixels, got {partial}");
    assert_eq!(px_at(&c, 48 + 14, 16), 0xFFFFFF);
    for d in 0..=13 {
        assert_eq!(px_at(&c, 48 + d, 16), px_at(&c, 47 - d, 16), "x-symmetry at d={d}");
        assert_eq!(px_at(&c, 48, 16 + d), px_at(&c, 48, 15 - d), "y-symmetry at d={d}");
    }
    assert_golden!("circles", c);
}

#[test]
fn alpha_blending() {
    let _g = serial();
    // Pure blend math.
    assert_eq!(canvas::blend(0x123456, 0x00FF_FFFF), 0x123456, "alpha 0 keeps dst");
    assert_eq!(canvas::blend(0x123456, 0xFFAB_CDEF), 0xABCDEF, "alpha 255 replaces");
    assert_eq!(canvas::blend(0x000000, 0x80FF_FFFF), 0x808080);
    assert_eq!(canvas::blend(0xFFFFFF, 0x8000_0000), 0x7F7F7F);

    let mut c = Canvas::new(64, 64);
    c.clear(0xFFFFFF);
    c.fill_rect_alpha(4, 4, 36, 36, 0x80E0568F);
    c.fill_rect_alpha(24, 24, 36, 36, 0x805B8CFF);
    c.fill_round_rect_blend(8, 44, 48, 16, 6, 0xCC2B2D3A);
    // A 4-step alpha ramp of blend_px.
    for (i, a) in [0x20u32, 0x60, 0xA0, 0xE0].into_iter().enumerate() {
        for y in 0..4 {
            for x in 0..4 {
                c.blend_px(44 + x, 4 + i as i32 * 4 + y, (a << 24) | 0x000000);
            }
        }
    }
    assert_eq!(px_at(&c, 10, 10), canvas::blend(0xFFFFFF, 0x80E0568F));
    assert_eq!(px_at(&c, 30, 30), canvas::blend(canvas::blend(0xFFFFFF, 0x80E0568F), 0x805B8CFF));
    assert_eq!(px_at(&c, 44, 4), canvas::blend(0xFFFFFF, 0x20000000));
    assert_golden!("alpha", c);
}

#[test]
fn clipping() {
    let _g = serial();
    let mut c = Canvas::new(64, 64);
    c.clear(0xFFFFFF);
    c.set_clip(8, 8, 24, 24);
    c.fill_circle_aa(26, 26, 20, 0x6E56E8); // arc visible at the clip's top-left
    c.clear_clip();
    // Nested push_clip intersects; restore returns to the outer clip.
    let outer = c.push_clip(32, 32, 28, 28);
    let inner = c.push_clip(40, 24, 40, 20); // intersect → (40,32)-(60,44)
    c.fill_rect(0, 0, 64, 64, 0xE0568F);
    c.restore_clip(inner);
    c.fill_rect(30, 50, 40, 4, 0x3FCB8E); // clipped to the outer push
    c.restore_clip(outer);
    c.fill_rect(0, 60, 64, 1, 0x2B2D3A); // full canvas again

    assert_eq!(px_at(&c, 7, 20), 0xFFFFFF, "left of clip untouched");
    assert_eq!(px_at(&c, 20, 7), 0xFFFFFF, "above clip untouched");
    assert_eq!(px_at(&c, 32, 20), 0xFFFFFF, "right of clip untouched");
    assert_eq!(px_at(&c, 8, 20), 0x6E56E8, "inside clip drawn");
    assert_eq!(px_at(&c, 40, 32), 0xE0568F);
    assert_eq!(px_at(&c, 39, 40), 0xFFFFFF, "inner clip x0");
    assert_eq!(px_at(&c, 40, 44), 0xFFFFFF, "inner clip y1 exclusive");
    assert_eq!(px_at(&c, 31, 51), 0xFFFFFF, "outer clip x0");
    assert_eq!(px_at(&c, 32, 51), 0x3FCB8E);
    assert_eq!(px_at(&c, 0, 60), 0x2B2D3A, "clip restored to full canvas");
    assert!(c.clip_intersects(0, 0, 1, 1));
    assert_golden!("clip", c);
}

#[test]
fn soft_shadow() {
    let _g = serial();
    let mut c = Canvas::new(96, 72);
    c.clear(0xEDEFF5);
    c.soft_shadow_round(20, 14, 56, 36, 10, 6, 14, 0x40);
    c.fill_round_rect_aa(20, 14, 56, 36, 10, 0xFFFFFF);
    assert_eq!(px_at(&c, 48, 30), 0xFFFFFF);
    let below = px_at(&c, 48, 14 + 36 + 4);
    assert!(below & 0xFF < 0xF5, "shadow darkens below the card (got #{below:06X})");
    assert_eq!(px_at(&c, 1, 1), 0xEDEFF5, "far corner untouched");
    assert_golden!("shadow", c);
}

/// TrueType text through the real `Canvas::set_ttf` + text_layout path.
/// Rasterization uses f32 in mikro-font; IEEE ops are deterministic across
/// x86_64/aarch64, but allow a slightly looser budget for AA edge pixels.
const TEXT_TOL: Tolerance = Tolerance { chan_tol: 4, max_diff_frac: 0.01 };

#[test]
fn ttf_text() {
    let _g = serial();
    let mut c = Canvas::new(224, 72);
    c.clear(0xFFFFFF);
    c.set_ttf(ui_font());
    let adv = c.draw_text_px(6, 4, "MikroOS Hello", 0x1B2230, 22);
    assert!(adv > 100 && adv < 200, "advance of 'MikroOS Hello' at 22px = {adv}");
    assert_eq!(adv, c.measure_text_px("MikroOS Hello", 22), "draw/measure agree");
    c.draw_text(6, 32, "abc 0123456789", 0x6E56E8, None, 2); // scale 2 → 16px cell
    c.draw_text(6, 52, "Quick brown fox", 0x2B2D3A, Some(0xDFE4EF), 2);
    // Proportional: 'i' is narrower than 'W'.
    assert!(c.measure_text_px("iiii", 16) < c.measure_text_px("WWWW", 16));
    // Some ink landed, and nothing outside the text rows.
    let px = pixels(&c);
    let ink = px.iter().filter(|&&p| p != 0xFFFFFF).count();
    assert!(ink > 500, "expected visible glyph ink, got {ink} px");
    assert!(px[(70 * c.w + 220) as usize] == 0xFFFFFF);
    assert_golden!("text", c, TEXT_TOL);
}

#[test]
fn bitmap_text_without_ttf() {
    let _g = serial();
    let mut c = Canvas::new(96, 24);
    c.clear(0x141926);
    c.draw_text(4, 4, "8x8 ok!", 0xEAEFF8, None, 2);
    assert_eq!(c.measure_text("8x8 ok!", 2), 7 * 16, "built-in font is monospace 8*scale");
    assert_golden!("bitmap_text", c);
}

#[test]
fn present_to_mapped_buffer_and_syscall_path() {
    let _g = serial();
    let mut c = Canvas::new(16, 8);
    c.clear(0x102030);
    c.fill_rect(2, 2, 4, 4, 0xFF0000);

    // No mapping → fb_present "syscall" (captured by the shim).
    c.present();
    let (x, y, w, h, got) = mikro_gui_host_tests::sys::last_present().expect("fb_present captured");
    assert_eq!((x, y, w, h), (0, 0, 16, 8));
    assert_eq!(got, pixels(&c));

    // Mapped client surface with a wider stride: userspace memcpy, no flush.
    let stride = 20usize;
    let mut fb = vec![0xDEADBEEFu32; stride * 8];
    c.set_mapped_fb(fb.as_mut_ptr(), stride);
    mikro_gui_host_tests::sys::take_flushes();
    c.present();
    for row in 0..8 {
        assert_eq!(&fb[row * stride..row * stride + 16], &pixels(&c)[row * 16..row * 16 + 16]);
        assert!(fb[row * stride + 16..(row + 1) * stride].iter().all(|&p| p == 0xDEADBEEF), "stride padding untouched");
    }
    assert!(mikro_gui_host_tests::sys::take_flushes().is_empty(), "client surface must not fb_flush");
    // present_diff reports nothing changed, then the dirty row span.
    assert_eq!(c.present_diff(), None);
    c.put(3, 5, 0x00FF00);
    assert_eq!(c.present_diff(), Some((5, 6)));
    assert_eq!(fb[5 * stride + 3], 0x00FF00);
}

#[test]
fn golden_compare_detects_differences() {
    // Self-test of the comparator (no canvas state).
    let a = vec![0x000000u32; 100];
    let mut b = a.clone();
    b[0] = 0x020202; // within chan_tol
    let (s, _) = golden::compare(10, &a, &b, golden::DEFAULT);
    assert_eq!((s.differing, s.max_delta), (0, 2));
    b[1] = 0x000300;
    let (s, diff) = golden::compare(10, &a, &b, golden::DEFAULT);
    assert_eq!((s.differing, s.max_delta), (1, 3));
    assert_eq!(diff[1], 0xFF0000);
    // PPM round-trip.
    let enc = mikro_gui_host_tests::ppm::encode(10, 10, &b);
    let dec = mikro_gui_host_tests::ppm::decode(&enc).unwrap();
    assert_eq!((dec.w, dec.h), (10, 10));
    assert_eq!(dec.px, b);
}
