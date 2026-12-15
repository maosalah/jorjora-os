//! Host tests for the reduced-scale JPEG decode (`jpeg::decode_scaled`) and
//! `decode_thumbnail`: output sizes, closeness to a full decode + resample,
//! progressive/baseline agreement, EXIF orientation, hostile input.

use mikro_image::{decode, decode_thumbnail, jpeg, png, scale, Image, ImageError};

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

/// A real photo from the GUI's bundled pictures (1000×750, 4:2:0 baseline).
fn photo() -> Vec<u8> {
    std::fs::read(format!("{}/../../apps/gui/assets/pictures/mountains.jpg", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

fn mean_abs_diff(a: &Image, b: &Image) -> f64 {
    assert_eq!((a.w, a.h), (b.w, b.h));
    let mut sum = 0u64;
    for (&p, &q) in a.px.iter().zip(b.px.iter()) {
        for s in [0, 8, 16] {
            sum += (((p >> s) & 0xff) as i32 - ((q >> s) & 0xff) as i32).unsigned_abs() as u64;
        }
    }
    sum as f64 / (a.px.len() * 3) as f64
}

/// What a 1/k DCT-scaled decode approximates: each output pixel is the mean
/// of the k×k full-resolution pixels it covers (clipped at the right/bottom
/// edge, like the partial last block row/column).
fn block_mean(full: &Image, k: u32) -> Image {
    let (w, h) = ((full.w + k - 1) / k, (full.h + k - 1) / k);
    let mut out = Image::new(w, h);
    for oy in 0..h {
        for ox in 0..w {
            let mut acc = [0u32; 3];
            let mut n = 0;
            for y in oy * k..((oy + 1) * k).min(full.h) {
                for x in ox * k..((ox + 1) * k).min(full.w) {
                    let p = full.px[(y * full.w + x) as usize];
                    acc[0] += (p >> 16) & 0xff;
                    acc[1] += (p >> 8) & 0xff;
                    acc[2] += p & 0xff;
                    n += 1;
                }
            }
            out.px[(oy * w + ox) as usize] = 0xff00_0000 | (acc[0] + n / 2) / n << 16 | (acc[1] + n / 2) / n << 8 | (acc[2] + n / 2) / n;
        }
    }
    out
}

/// Photo-like synthetic picture (smooth gradients + a soft ripple).
fn smooth(w: u32, h: u32) -> Image {
    let mut img = Image::new(w, h);
    for (i, p) in img.px.iter_mut().enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        let ripple = ((x / 3 + y / 5) % 16) * 4;
        *p = 0xff00_0000 | (20 + x * 200 / w) << 16 | (30 + y * 180 / h) << 8 | (60 + ripple);
    }
    img
}

#[test]
fn scaled_output_dimensions() {
    let p = photo();
    let size = |mw, mh| {
        let i = jpeg::decode_scaled(&p, mw, mh).unwrap();
        (i.w, i.h)
    };
    assert_eq!(size(0, 0), (125, 94)); // 1/8
    assert_eq!(size(100, 80), (125, 94));
    assert_eq!(size(125, 94), (125, 94));
    assert_eq!(size(126, 94), (250, 188)); // 1/4
    assert_eq!(size(256, 160), (500, 375)); // 1/2
    assert_eq!(size(256, 256), (500, 375));
    assert_eq!(size(501, 10), (1000, 750)); // full
    assert_eq!(size(4000, 4000), (1000, 750)); // larger than the source: full
    assert_eq!(size(u32::MAX, u32::MAX), (1000, 750));

    // Odd sizes round up like libjpeg (ceil(w·n/8)).
    let f = fixture("base420.jpg"); // 45×27
    for (m, want) in [(1, (6, 4)), (7, (12, 7)), (13, (23, 14)), (24, (45, 27))] {
        let i = jpeg::decode_scaled(&f, m, 1).unwrap();
        assert_eq!((i.w, i.h), want, "min_w {m}");
        assert_eq!(i.px.len(), (i.w * i.h) as usize);
    }
}

#[test]
fn full_scale_is_identical_to_decode() {
    for f in ["base420.jpg", "base422.jpg", "prog420.jpg", "gray.jpg", "rst420.jpg"] {
        let b = fixture(f);
        assert_eq!(jpeg::decode_scaled(&b, 45, 27).unwrap().px, jpeg::decode(&b).unwrap().px, "{f}");
    }
    let p = photo();
    assert_eq!(jpeg::decode_scaled(&p, 1000, 750).unwrap().px, jpeg::decode(&p).unwrap().px);
}

#[test]
fn scaled_is_close_to_resampled_full_decode() {
    let p = photo();
    let full = jpeg::decode(&p).unwrap();
    // A detailed photo. Against the exact k×k block means the reduced decode
    // is within ~1 level; against `scale` (whose 1000→250 / 750→188 grid
    // doesn't line up with the 8×8 blocks) it is a little further off — as is
    // libjpeg-turbo's own `djpeg -scale` (2.2 / 3.4 / 0.35 there).
    for (m, tol_blocks, tol_scale) in [(1u32, 1.0, 3.0), (200, 1.5, 4.5), (400, 1.5, 1.5)] {
        let s = jpeg::decode_scaled(&p, m, m * 3 / 4).unwrap();
        let d = mean_abs_diff(&s, &block_mean(&full, 1000 / s.w));
        assert!(d < tol_blocks, "photo at {}x{}: mean diff {d} vs block means", s.w, s.h);
        let d = mean_abs_diff(&s, &scale(&full, s.w, s.h));
        assert!(d < tol_scale, "photo at {}x{}: mean diff {d} vs scale()", s.w, s.h);
    }
    // Synthetic content through every subsampling the encoder makes, plus
    // libjpeg-made fixtures (4:2:0, 4:2:2, grayscale; a tiny high-contrast
    // pattern, so chroma edges dominate).
    for (w, h) in [(160u32, 120u32), (97, 61)] {
        let img = smooth(w, h);
        for q in [75u8, 95] {
            let enc = jpeg::encode(&img, q);
            let full = jpeg::decode(&enc).unwrap();
            for m in [1u32, w / 4 + 1, w / 2 + 1] {
                let s = jpeg::decode_scaled(&enc, m, 1).unwrap();
                let d = mean_abs_diff(&s, &block_mean(&full, full.w.div_ceil(s.w)));
                assert!(d < 1.5, "{w}x{h} q{q} -> {}x{}: {d}", s.w, s.h);
            }
        }
    }
    for f in ["base420.jpg", "base422.jpg", "gray.jpg"] {
        let b = fixture(f);
        let full = jpeg::decode(&b).unwrap();
        for m in [1u32, 12, 23] {
            let s = jpeg::decode_scaled(&b, m, 1).unwrap();
            let d = mean_abs_diff(&s, &block_mean(&full, full.w.div_ceil(s.w)));
            let tol = if f == "gray.jpg" { 2.5 } else { 7.0 };
            assert!(d < tol, "{f} -> {}x{}: {d}", s.w, s.h);
        }
    }
}

fn ppm(bytes: &[u8]) -> Image {
    let head: Vec<&[u8]> = bytes.splitn(4, |c| c.is_ascii_whitespace()).collect();
    let num = |b: &[u8]| std::str::from_utf8(b).unwrap().parse::<u32>().unwrap();
    let (w, h) = (num(head[1]), num(head[2]));
    let raw = &bytes[bytes.len() - (w * h * 3) as usize..];
    let mut img = Image::new(w, h);
    for (i, p) in img.px.iter_mut().enumerate() {
        *p = 0xff00_0000 | (raw[i * 3] as u32) << 16 | (raw[i * 3 + 1] as u32) << 8 | raw[i * 3 + 2] as u32;
    }
    img
}

#[test]
fn scaled_is_close_to_libjpeg_scaled_decode() {
    // `djpeg -scale 1/N -ppm base420.jpg` (libjpeg-turbo 3.1).
    let b = fixture("base420.jpg");
    for (n, min_w, tol) in [(8, 1u32, 4.0), (4, 7, 6.0), (2, 13, 3.0)] {
        let reference = ppm(&fixture(&format!("base420-djpeg-s{n}.ppm")));
        let s = jpeg::decode_scaled(&b, min_w, 1).unwrap();
        let d = mean_abs_diff(&s, &reference);
        assert!(d < tol, "1/{n}: mean diff {d} vs djpeg");
    }
}

#[test]
fn progressive_scaled_matches_baseline_scaled() {
    // Same coefficients (jpegtran), so even with AC bands skipped the
    // reduced decodes must agree exactly.
    for (base, prog) in [("base420.jpg", "prog420.jpg"), ("base422.jpg", "prog422.jpg"), ("gray.jpg", "grayprog.jpg"), ("base420.jpg", "rst420.jpg")] {
        let (b, p) = (fixture(base), fixture(prog));
        for m in [1u32, 7, 13, 30] {
            let x = jpeg::decode_scaled(&b, m, 1).unwrap();
            let y = jpeg::decode_scaled(&p, m, 1).unwrap();
            assert_eq!((x.w, x.h), (y.w, y.h));
            assert_eq!(x.px, y.px, "{prog} min {m}");
        }
    }
}

/// Insert an EXIF APP1 with the given orientation right after SOI.
fn with_orientation(jpg: &[u8], o: u16) -> Vec<u8> {
    let mut tiff = b"MM\0\x2a\0\0\0\x08".to_vec();
    tiff.extend_from_slice(&1u16.to_be_bytes());
    tiff.extend_from_slice(&0x0112u16.to_be_bytes());
    tiff.extend_from_slice(&3u16.to_be_bytes());
    tiff.extend_from_slice(&1u32.to_be_bytes());
    tiff.extend_from_slice(&o.to_be_bytes());
    tiff.extend_from_slice(&[0, 0, 0, 0, 0, 0]);
    let mut app1 = b"Exif\0\0".to_vec();
    app1.extend_from_slice(&tiff);
    let mut out = jpg[..2].to_vec();
    out.extend_from_slice(&[0xFF, 0xE1]);
    out.extend_from_slice(&((app1.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(&app1);
    out.extend_from_slice(&jpg[2..]);
    out
}

#[test]
fn scaled_applies_exif_orientation() {
    // 64×32: left half black, right half white.
    let mut img = Image::new(64, 32);
    for (i, p) in img.px.iter_mut().enumerate() {
        *p = if i % 64 < 32 { 0xff00_0000 } else { 0xffff_ffff };
    }
    let enc = jpeg::encode(&img, 95);
    let bright = |p: u32| p & 0xff > 128;
    let d1 = jpeg::decode_scaled(&with_orientation(&enc, 1), 16, 8).unwrap();
    assert_eq!((d1.w, d1.h), (16, 8));
    assert!(!bright(d1.px[0]) && bright(d1.px[15]));
    let d3 = jpeg::decode_scaled(&with_orientation(&enc, 3), 16, 8).unwrap();
    assert!(bright(d3.px[0]) && !bright(d3.px[15]));
    // Rotated: the minimum applies to the displayed (portrait) size.
    let d6 = jpeg::decode_scaled(&with_orientation(&enc, 6), 8, 16).unwrap();
    assert_eq!((d6.w, d6.h), (8, 16));
    assert!(!bright(d6.px[0]) && bright(d6.px[15 * 8]));
    let d6b = jpeg::decode_scaled(&with_orientation(&enc, 6), 16, 8).unwrap();
    assert_eq!((d6b.w, d6b.h), (16, 32)); // 1/2: 32×16 stored → 16×32 shown
    let d8 = jpeg::decode_scaled(&with_orientation(&enc, 8), 4, 8).unwrap();
    assert_eq!((d8.w, d8.h), (4, 8));
    assert!(bright(d8.px[0]) && !bright(d8.px[7 * 4]));
}

#[test]
fn decode_thumbnail_dispatches() {
    let p = photo();
    let t = decode_thumbnail(&p, 200, 150).unwrap();
    assert_eq!((t.w, t.h), (250, 188));
    // Other formats: the normal decoder, untouched.
    let img = smooth(40, 30);
    let pngb = png::encode(&img);
    let t = decode_thumbnail(&pngb, 4, 4).unwrap();
    assert_eq!((t.w, t.h), (40, 30));
    assert_eq!(t.px, decode(&pngb).unwrap().px);
    assert_eq!(decode_thumbnail(b"nope", 1, 1).err(), Some(ImageError::BadSignature));
    assert_eq!(decode_thumbnail(&[0xFF, 0xD8, 0xFF], 1, 1).err(), decode(&[0xFF, 0xD8, 0xFF]).err());
}

fn rng(seed: u32) -> impl FnMut() -> u32 {
    let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(0x9E37);
    move || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    }
}

/// Every prefix of `bytes` and many corrupted copies, at every scale: decode
/// or fail cleanly, never panic, and any image has a consistent buffer.
fn assert_robust_scaled(bytes: &[u8]) {
    let check = |b: &[u8]| {
        for m in [1u32, 9, 20, 100_000] {
            if let Ok(i) = jpeg::decode_scaled(b, m, m) {
                assert_eq!(i.px.len(), (i.w * i.h) as usize);
            }
        }
    };
    let step = (bytes.len() / 300).max(1);
    let mut cut = 0;
    while cut < bytes.len() {
        check(&bytes[..cut]);
        cut += step;
    }
    let mut r = rng(bytes.len() as u32);
    for _ in 0..200 {
        let mut c = bytes.to_vec();
        for _ in 0..1 + r() % 6 {
            let i = r() as usize % c.len();
            c[i] = r() as u8;
        }
        check(&c);
    }
}

#[test]
fn scaled_truncation_and_corruption_fuzz() {
    for f in ["base420.jpg", "base422.jpg", "prog420.jpg", "prog422.jpg", "rst420.jpg", "gray.jpg", "grayprog.jpg"] {
        assert_robust_scaled(&fixture(f));
    }
    assert_robust_scaled(&jpeg::encode(&smooth(70, 50), 80));
    assert_eq!(jpeg::decode_scaled(&[0xFF, 0xD8], 8, 8).err(), Some(ImageError::BadSignature));
    assert!(jpeg::decode_scaled(&[0xFF, 0xD8, 0xFF, 0xD9], 8, 8).is_err());
    // A truncated photo still yields a (partially drawn) reduced image.
    let p = photo();
    let t = jpeg::decode_scaled(&p[..p.len() / 2], 100, 80).unwrap();
    assert_eq!((t.w, t.h), (125, 94));
}

/// Host speed comparison (run with `--release -- --ignored --nocapture`).
#[test]
#[ignore]
fn bench_scaled_vs_full() {
    let dir = format!("{}/../../apps/gui/assets/pictures", env!("CARGO_MANIFEST_DIR"));
    for name in ["mountains.jpg", "scenery.jpg", "dawn.jpg"] {
        let b = std::fs::read(format!("{dir}/{name}")).unwrap();
        let time = |f: &dyn Fn() -> Image| {
            let n = 20;
            let t = std::time::Instant::now();
            let mut img = f();
            for _ in 1..n {
                img = f();
            }
            (t.elapsed().as_secs_f64() * 1000.0 / n as f64, img.w, img.h)
        };
        let (tf, fw, fh) = time(&|| jpeg::decode(&b).unwrap());
        let (tfs, ..) = time(&|| {
            let i = jpeg::decode(&b).unwrap();
            scale(&i, 256, 256 * i.h / i.w)
        });
        println!("{name}: full {fw}x{fh} {tf:.2} ms (+scale to 256: {tfs:.2} ms)");
        for m in [256u32, 128, 64] {
            let (ts, w, h) = time(&|| jpeg::decode_scaled(&b, m, m).unwrap());
            println!("  decode_scaled({m},{m}) -> {w}x{h}: {ts:.2} ms ({:.1}x faster)", tf / ts);
        }
    }
}

#[test]
fn dimensions_from_headers() {
    let p = photo();
    assert_eq!(jpeg::dimensions(&p), Some((1000, 750)));
    let enc = jpeg::encode(&smooth(64, 32), 90);
    assert_eq!(jpeg::dimensions(&with_orientation(&enc, 3)), Some((64, 32)));
    assert_eq!(jpeg::dimensions(&with_orientation(&enc, 6)), Some((32, 64)));
    for f in ["prog420.jpg", "gray.jpg"] {
        let i = jpeg::decode(&fixture(f)).unwrap();
        assert_eq!(jpeg::dimensions(&fixture(f)), Some((i.w, i.h)));
    }
    assert_eq!(jpeg::dimensions(b"\xFF\xD8\xFF"), None);
    let sof = enc.windows(2).position(|w| w == [0xFF, 0xC0]).unwrap();
    assert_eq!(jpeg::dimensions(&enc[..sof + 4]), None);
    let b = fixture("base420.jpg");
    for cut in 0..b.len() {
        let _ = jpeg::dimensions(&b[..cut]);
    }
}
