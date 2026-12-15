//! Host tests for the encoders, the GIF/PNG/JPEG decoder feature matrix, the
//! scaler, and malformed-input robustness. Fixtures are built in code.

use std::collections::HashMap;

use mikro_image::{bmp, decode, deflate, gif, inflate, jpeg, png, scale, Image, ImageError};

/// Deterministic test picture: gradients + a hard edge + varying alpha.
fn picture(w: u32, h: u32, alpha: bool) -> Image {
    let mut img = Image::new(w, h);
    for y in 0..h {
        for x in 0..w {
            let r = x * 255 / w.max(1);
            let g = y * 255 / h.max(1);
            let b = if (x / 7 + y / 5) % 2 == 0 { 40 } else { 220 };
            let a = if alpha { (x * 7 + y * 3) % 256 } else { 255 };
            img.px[(y * w + x) as usize] = a << 24 | r << 16 | g << 8 | b;
        }
    }
    img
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

/// Every prefix of `bytes` (plus some corrupted copies) must decode or fail
/// cleanly — never panic.
fn assert_robust(bytes: &[u8], f: fn(&[u8]) -> Result<Image, ImageError>) {
    let step = (bytes.len() / 300).max(1);
    let mut cut = 0;
    while cut < bytes.len() {
        let _ = f(&bytes[..cut]);
        cut += step;
    }
    let mut r = rng(bytes.len() as u32);
    for _ in 0..200 {
        let mut c = bytes.to_vec();
        for _ in 0..1 + r() % 6 {
            let i = r() as usize % c.len();
            c[i] = r() as u8;
        }
        let _ = f(&c);
    }
}

// ── zlib / deflate ──────────────────────────────────────────────────────────

#[test]
fn deflate_round_trips() {
    let mut r = rng(7);
    let cases: Vec<Vec<u8>> = vec![
        vec![],
        vec![42],
        b"abcabcabcabcabcabcabcabcabcabc".to_vec(),
        vec![0; 100_000],
        (0..70_000).map(|_| r() as u8).collect(),
        (0..200_000).map(|i| ((i / 3) % 7) as u8 * 17 + (r() % 2) as u8).collect(),
    ];
    for c in &cases {
        let z = deflate::zlib_compress(c);
        assert_eq!(&inflate::zlib_inflate(&z).unwrap(), c, "len {}", c.len());
    }
    assert!(deflate::zlib_compress(&cases[3]).len() < 1000);
    assert_eq!(deflate::adler32(b"Wikipedia"), 0x11E6_0398);
    assert_eq!(deflate::crc32(b"123456789"), 0xCBF4_3926);
}

#[test]
fn inflate_respects_limit() {
    let z = deflate::zlib_compress(&[7u8; 50_000]);
    assert!(inflate::zlib_inflate_limited(&z, 49_999).is_err());
    assert_eq!(inflate::zlib_inflate_limited(&z, 50_000).unwrap().len(), 50_000);
    let (part, ok) = inflate::zlib_inflate_partial(&z[..z.len() / 2], usize::MAX);
    assert!(!ok);
    assert!(part.iter().all(|&b| b == 7));
}

// ── PNG ─────────────────────────────────────────────────────────────────────

#[test]
fn png_encode_round_trip() {
    for (w, h, alpha) in [(1, 1, false), (37, 23, true), (64, 48, false), (3, 200, true)] {
        let img = picture(w, h, alpha);
        let enc = png::encode(&img);
        assert_eq!(&enc[..8], b"\x89PNG\r\n\x1a\n");
        let dec = decode(&enc).expect("decodes");
        assert_eq!((dec.w, dec.h), (w, h));
        assert_eq!(dec.px, img.px);
    }
}

fn chunk(out: &mut Vec<u8>, typ: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(typ);
    out.extend_from_slice(data);
    let crc = deflate::crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Pack samples (each `depth` bits) MSB-first into bytes.
fn pack(samples: &[u16], depth: u8) -> Vec<u8> {
    if depth == 8 {
        return samples.iter().map(|&s| s as u8).collect();
    }
    if depth == 16 {
        return samples.iter().flat_map(|&s| s.to_be_bytes()).collect();
    }
    let mut out = vec![0u8; (samples.len() * depth as usize + 7) / 8];
    for (i, &s) in samples.iter().enumerate() {
        let bit = i * depth as usize;
        out[bit / 8] |= (s as u8) << (8 - depth as usize - bit % 8);
    }
    out
}

/// Apply PNG filter `f` to `row` given the previous raw row.
fn filter_row(f: u8, row: &[u8], prev: &[u8], bpp: usize) -> Vec<u8> {
    let mut out = vec![f];
    for i in 0..row.len() {
        let a = if i >= bpp { row[i - bpp] as i32 } else { 0 };
        let b = prev[i] as i32;
        let c = if i >= bpp { prev[i - bpp] as i32 } else { 0 };
        let p = match f {
            0 => 0,
            1 => a,
            2 => b,
            3 => (a + b) / 2,
            _ => {
                let p = a + b - c;
                let (pa, pb, pc) = ((p - a).abs(), (p - b).abs(), (p - c).abs());
                if pa <= pb && pa <= pc {
                    a
                } else if pb <= pc {
                    b
                } else {
                    c
                }
            }
        };
        out.push((row[i] as i32 - p) as u8);
    }
    out
}

/// Build a PNG from per-pixel sample tuples (`ch` samples each), optionally
/// Adam7-interlaced, cycling through all five filters.
fn build_png(w: u32, h: u32, color: u8, depth: u8, ch: usize, samples: &[u16], interlace: bool, extra: &[(&[u8; 4], Vec<u8>)]) -> Vec<u8> {
    let passes: Vec<(u32, u32, u32, u32)> = if interlace {
        vec![(0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)]
    } else {
        vec![(0, 0, 1, 1)]
    };
    let bpp = ((ch * depth as usize) / 8).max(1);
    let mut raw = Vec::new();
    let mut fcount = 0u8;
    for (x0, y0, dx, dy) in passes {
        let mut prev: Option<Vec<u8>> = None;
        let mut y = y0;
        while y < h {
            let mut row_samples = Vec::new();
            let mut x = x0;
            while x < w {
                let i = (y * w + x) as usize * ch;
                row_samples.extend_from_slice(&samples[i..i + ch]);
                x += dx;
            }
            if row_samples.is_empty() {
                break;
            }
            let row = pack(&row_samples, depth);
            let p = prev.clone().unwrap_or_else(|| vec![0; row.len()]);
            raw.extend(filter_row(fcount % 5, &row, &p, bpp));
            fcount += 1;
            prev = Some(row);
            y += dy;
        }
    }
    let mut f = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[depth, color, 0, 0, interlace as u8]);
    chunk(&mut f, b"IHDR", &ihdr);
    for (t, d) in extra {
        chunk(&mut f, t, d);
    }
    let z = deflate::zlib_compress(&raw);
    // Split IDAT in two to exercise concatenation.
    chunk(&mut f, b"IDAT", &z[..z.len() / 2]);
    chunk(&mut f, b"IDAT", &z[z.len() / 2..]);
    chunk(&mut f, b"IEND", &[]);
    f
}

#[test]
fn png_all_color_types_and_depths() {
    let (w, h) = (13u32, 11u32);
    let n = (w * h) as usize;
    let mut r = rng(3);
    for interlace in [false, true] {
        // Grayscale, every depth; tRNS key on one gray value.
        for depth in [1u8, 2, 4, 8, 16] {
            let max = ((1u32 << depth) - 1) as u16;
            let s: Vec<u16> = (0..n).map(|_| (r() % (max as u32 + 1)) as u16).collect();
            let key = s[5];
            let f = build_png(w, h, 0, depth, 1, &s, interlace, &[(b"tRNS", key.to_be_bytes().to_vec())]);
            let img = png::decode(&f).unwrap_or_else(|e| panic!("gray{depth} il={interlace}: {e:?}"));
            for i in 0..n {
                let g = if depth == 16 { (s[i] as u32 * 255 + 32767) / 65535 } else { s[i] as u32 * 255 / max as u32 };
                let a = if s[i] == key { 0 } else { 255 };
                assert_eq!(img.px[i], a << 24 | g << 16 | g << 8 | g, "gray{depth} il={interlace} px {i}");
            }
        }
        // Palette, depths 1..8, with partial tRNS.
        for depth in [1u8, 2, 4, 8] {
            let entries = 1usize << depth.min(4);
            let pal: Vec<u8> = (0..entries * 3).map(|i| (i * 37 % 256) as u8).collect();
            let trns = vec![0u8, 128];
            let s: Vec<u16> = (0..n).map(|_| (r() % entries as u32) as u16).collect();
            let f = build_png(w, h, 3, depth, 1, &s, interlace, &[(b"PLTE", pal.clone()), (b"tRNS", trns.clone())]);
            let img = png::decode(&f).unwrap();
            for i in 0..n {
                let k = s[i] as usize;
                let a = trns.get(k).copied().unwrap_or(255) as u32;
                let want = a << 24 | (pal[k * 3] as u32) << 16 | (pal[k * 3 + 1] as u32) << 8 | pal[k * 3 + 2] as u32;
                assert_eq!(img.px[i], want, "pal{depth} px {i}");
            }
        }
        // RGB / GA / RGBA at 8 and 16 bits.
        for (color, ch) in [(2u8, 3usize), (4, 2), (6, 4)] {
            for depth in [8u8, 16] {
                let s: Vec<u16> = (0..n * ch).map(|_| if depth == 8 { (r() & 0xff) as u16 } else { r() as u16 }).collect();
                let f = build_png(w, h, color, depth, ch, &s, interlace, &[]);
                let img = png::decode(&f).unwrap();
                let to8 = |v: u16| if depth == 8 { v as u32 } else { (v as u32 * 255 + 32767) / 65535 };
                for i in 0..n {
                    let p = &s[i * ch..i * ch + ch];
                    let want = match color {
                        2 => 0xff00_0000 | to8(p[0]) << 16 | to8(p[1]) << 8 | to8(p[2]),
                        4 => to8(p[1]) << 24 | to8(p[0]) * 0x01_0101,
                        _ => to8(p[3]) << 24 | to8(p[0]) << 16 | to8(p[1]) << 8 | to8(p[2]),
                    };
                    assert_eq!(img.px[i], want, "color{color} d{depth} il={interlace} px {i}");
                }
            }
        }
    }
}

#[test]
fn png_rgb_trns_key() {
    let s: Vec<u16> = vec![1, 2, 3, 4, 5, 6];
    let key: Vec<u8> = [1u16, 2, 3].iter().flat_map(|v| v.to_be_bytes()).collect();
    let f = build_png(2, 1, 2, 8, 3, &s, false, &[(b"tRNS", key)]);
    assert_eq!(png::decode(&f).unwrap().px, vec![0x0001_0203, 0xff04_0506]);
}

#[test]
fn png_truncated_keeps_rows() {
    let img = picture(40, 40, false);
    let enc = png::encode(&img);
    // Drop IEND and most of the data: still an image (top rows filled) or a
    // clean error — and never a panic.
    let cut = &enc[..enc.len() * 2 / 3];
    if let Ok(d) = png::decode(cut) {
        assert_eq!(d.px[0], img.px[0]);
    }
    assert_robust(&enc, png::decode);
    // Interlaced 16-bit RGBA and 2-bit palette files too.
    let s: Vec<u16> = (0..9 * 7 * 4).map(|i| (i * 2731) as u16).collect();
    assert_robust(&build_png(9, 7, 6, 16, 4, &s, true, &[]), png::decode);
    let s: Vec<u16> = (0..9 * 7).map(|i| (i % 4) as u16).collect();
    let pal = (0..12).collect::<Vec<u8>>();
    assert_robust(&build_png(9, 7, 3, 2, 1, &s, true, &[(b"PLTE", pal)]), png::decode);
}

#[test]
fn png_rejects_oversized_and_bad_headers() {
    let s = vec![0u16; 4];
    let mut f = build_png(2, 2, 0, 8, 1, &s, false, &[]);
    f[16..20].copy_from_slice(&100_000u32.to_be_bytes()); // width
    assert_eq!(png::decode(&f).err(), Some(ImageError::Corrupt));
    let mut f = build_png(2, 2, 0, 8, 1, &s, false, &[]);
    f[24] = 3; // depth 3: invalid
    assert_eq!(png::decode(&f).err(), Some(ImageError::Unsupported));
}

// ── BMP ─────────────────────────────────────────────────────────────────────

#[test]
fn bmp_encode_round_trip() {
    for (w, h, alpha) in [(1, 1, false), (5, 3, false), (5, 3, true), (31, 17, true)] {
        let img = picture(w, h, alpha);
        let enc = bmp::encode(&img);
        assert_eq!(&enc[..2], b"BM");
        let dec = decode(&enc).unwrap();
        assert_eq!((dec.w, dec.h), (w, h));
        assert_eq!(dec.px, img.px);
    }
    assert_robust(&bmp::encode(&picture(9, 9, true)), bmp::decode);
}

#[test]
fn bmp_8bit_palette_and_rle8() {
    // 2x2 8-bit, palette of 2, bottom-up.
    let mut f = vec![0u8; 54];
    f[0..2].copy_from_slice(b"BM");
    f[10..14].copy_from_slice(&(54u32 + 8).to_le_bytes());
    f[14..18].copy_from_slice(&40u32.to_le_bytes());
    f[18..22].copy_from_slice(&2i32.to_le_bytes());
    f[22..26].copy_from_slice(&2i32.to_le_bytes());
    f[26..28].copy_from_slice(&1u16.to_le_bytes());
    f[28..30].copy_from_slice(&8u16.to_le_bytes());
    f[46..50].copy_from_slice(&2u32.to_le_bytes());
    f.extend_from_slice(&[0, 0, 255, 0, /* red */ 255, 0, 0, 0 /* blue */]);
    let mut plain = f.clone();
    plain.extend_from_slice(&[0, 1, 0, 0, /* bottom */ 1, 1, 0, 0 /* top */]);
    let img = bmp::decode(&plain).unwrap();
    assert_eq!(img.px, vec![0xff00_00ff, 0xff00_00ff, 0xffff_0000, 0xff00_00ff]);
    // Same picture as RLE8: run(1,idx0) run(1,idx1) EOL, run(2,idx1) EOB.
    let mut rle = f;
    rle[30..34].copy_from_slice(&1u32.to_le_bytes());
    rle.extend_from_slice(&[1, 0, 1, 1, 0, 0, 2, 1, 0, 1]);
    assert_eq!(bmp::decode(&rle).unwrap().px, img.px);
}

// ── JPEG ────────────────────────────────────────────────────────────────────

fn mean_abs_diff(a: &Image, b: &Image) -> f64 {
    let mut sum = 0u64;
    for (&p, &q) in a.px.iter().zip(b.px.iter()) {
        for s in [0, 8, 16] {
            sum += (((p >> s) & 0xff) as i32 - ((q >> s) & 0xff) as i32).unsigned_abs() as u64;
        }
    }
    sum as f64 / (a.px.len() * 3) as f64
}

#[test]
fn jpeg_encode_round_trip() {
    for (w, h) in [(1, 1), (8, 8), (17, 9), (64, 40), (33, 65)] {
        // Photo-like content: gentle gradients and a soft diagonal ripple.
        let mut img = Image::new(w, h);
        for (i, p) in img.px.iter_mut().enumerate() {
            let (x, y) = (i as u32 % w, i as u32 / w);
            let ripple = [0, 6, 12, 18, 24, 18, 12, 6][((x + y) % 8) as usize];
            *p = 0xff00_0000 | (40 + x * 3) << 16 | (60 + y * 2) << 8 | (100 + ripple);
        }
        for q in [50u8, 85, 95] {
            let enc = jpeg::encode(&img, q);
            assert_eq!(&enc[..3], &[0xFF, 0xD8, 0xFF]);
            let dec = decode(&enc).unwrap();
            assert_eq!((dec.w, dec.h), (w, h));
            let d = mean_abs_diff(&img, &dec);
            let tol = match q { 50 => 5.0, 85 => 3.0, _ => 2.0 };
            assert!(d < tol, "{w}x{h} q{q}: mean diff {d}");
        }
    }
    // Smooth content at high quality is near-lossless.
    let mut smooth = Image::new(48, 48);
    for (i, p) in smooth.px.iter_mut().enumerate() {
        let (x, y) = ((i % 48) as u32, (i / 48) as u32);
        *p = 0xff00_0000 | (x * 4) << 16 | (y * 4) << 8 | 128;
    }
    let d = mean_abs_diff(&smooth, &decode(&jpeg::encode(&smooth, 95)).unwrap());
    assert!(d < 1.5, "smooth mean diff {d}");
}

#[test]
fn jpeg_alpha_composites_over_white() {
    let img = Image { w: 8, h: 8, px: vec![0; 64] };
    let dec = decode(&jpeg::encode(&img, 90)).unwrap();
    assert!(dec.px.iter().all(|&p| p & 0xff_ffff >= 0xfa_fafa));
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
fn jpeg_exif_orientation() {
    // 16x8: left half black, right half white.
    let mut img = Image::new(16, 8);
    for (i, p) in img.px.iter_mut().enumerate() {
        *p = if i % 16 < 8 { 0xff00_0000 } else { 0xffff_ffff };
    }
    let enc = jpeg::encode(&img, 95);
    let bright = |p: u32| p & 0xff > 128;
    let d1 = decode(&with_orientation(&enc, 1)).unwrap();
    assert_eq!((d1.w, d1.h), (16, 8));
    assert!(!bright(d1.px[0]) && bright(d1.px[15]));
    let d3 = decode(&with_orientation(&enc, 3)).unwrap(); // 180°
    assert!(bright(d3.px[0]) && !bright(d3.px[15]));
    let d6 = decode(&with_orientation(&enc, 6)).unwrap(); // rotate 90° CW
    assert_eq!((d6.w, d6.h), (8, 16));
    assert!(!bright(d6.px[0]) && bright(d6.px[15 * 8]));
    let d8 = decode(&with_orientation(&enc, 8)).unwrap(); // rotate 90° CCW
    assert!(bright(d8.px[0]) && !bright(d8.px[15 * 8]));
}

#[test]
fn jpeg_malformed_never_panics() {
    let enc = jpeg::encode(&picture(40, 24, false), 80);
    assert_robust(&enc, jpeg::decode);
    assert_eq!(jpeg::decode(&[0xFF, 0xD8]).err(), Some(ImageError::BadSignature));
    assert!(jpeg::decode(&[0xFF, 0xD8, 0xFF, 0xD9]).is_err());
    // A header-only file: SOF but no scan.
    let sos = enc.windows(2).position(|w| w == [0xFF, 0xDA]).unwrap();
    assert!(jpeg::decode(&enc[..sos]).is_err());
}

// ── GIF ─────────────────────────────────────────────────────────────────────

/// Reference LZW encoder (GIF flavour) for building fixtures.
fn lzw_encode(min: u8, idx: &[u8]) -> Vec<u8> {
    let clear = 1u32 << min;
    let mut out = Vec::new();
    let (mut acc, mut nbits) = (0u64, 0u32);
    let mut size = min as u32 + 1;
    let mut emit = |code: u32, size: u32, out: &mut Vec<u8>| {
        acc |= (code as u64) << nbits;
        nbits += size;
        while nbits >= 8 {
            out.push(acc as u8);
            acc >>= 8;
            nbits -= 8;
        }
    };
    emit(clear, size, &mut out);
    let mut dict: HashMap<(u32, u8), u32> = HashMap::new();
    let mut next = clear + 2;
    let mut w = idx[0] as u32;
    for &k in &idx[1..] {
        if let Some(&c) = dict.get(&(w, k)) {
            w = c;
            continue;
        }
        emit(w, size, &mut out);
        if next < 4096 {
            dict.insert((w, k), next);
            next += 1;
            if next > (1 << size) && size < 12 {
                size += 1;
            }
        }
        w = k as u32;
    }
    emit(w, size, &mut out);
    emit(clear + 1, size, &mut out);
    if nbits > 0 {
        out.push(acc as u8);
    }
    out
}

struct GifFrame {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    idx: Vec<u8>,
    delay: u16,
    disposal: u8,
    transparent: Option<u8>,
    interlace: bool,
    local: Option<Vec<[u8; 3]>>,
}

fn build_gif(sw: u16, sh: u16, global: &[[u8; 3]], frames: &[GifFrame]) -> Vec<u8> {
    let mut f = b"GIF89a".to_vec();
    f.extend_from_slice(&sw.to_le_bytes());
    f.extend_from_slice(&sh.to_le_bytes());
    let bits = |n: usize| (0..8).find(|&b| (2usize << b) >= n).unwrap() as u8;
    f.extend_from_slice(&[0x80 | bits(global.len()), 0, 0]);
    let pal = |f: &mut Vec<u8>, p: &[[u8; 3]]| {
        let n = 2usize << bits(p.len());
        for i in 0..n {
            f.extend_from_slice(&p.get(i).copied().unwrap_or([0; 3]));
        }
    };
    pal(&mut f, global);
    f.extend_from_slice(b"\x21\xFF\x0BNETSCAPE2.0\x03\x01\x00\x00\x00");
    for fr in frames {
        f.extend_from_slice(&[0x21, 0xF9, 4, fr.disposal << 2 | fr.transparent.is_some() as u8]);
        f.extend_from_slice(&fr.delay.to_le_bytes());
        f.extend_from_slice(&[fr.transparent.unwrap_or(0), 0]);
        f.push(0x2C);
        for v in [fr.x, fr.y, fr.w, fr.h] {
            f.extend_from_slice(&v.to_le_bytes());
        }
        let mut flags = if fr.interlace { 0x40 } else { 0 };
        if let Some(l) = &fr.local {
            flags |= 0x80 | bits(l.len());
        }
        f.push(flags);
        if let Some(l) = &fr.local {
            pal(&mut f, l);
        }
        // Storage order for interlaced frames: rows 0,8,..; 4,12,..; 2,6,..; 1,3,..
        let data: Vec<u8> = if fr.interlace {
            let mut rows = Vec::new();
            for (s, st) in [(0, 8), (4, 8), (2, 4), (1, 2)] {
                let mut y = s;
                while y < fr.h as usize {
                    rows.push(y);
                    y += st;
                }
            }
            rows.iter().flat_map(|&y| fr.idx[y * fr.w as usize..(y + 1) * fr.w as usize].to_vec()).collect()
        } else {
            fr.idx.clone()
        };
        let min = 2u8.max(bits(fr.local.as_ref().map_or(global.len(), |l| l.len())) + 1);
        f.push(min);
        for c in lzw_encode(min, &data).chunks(255) {
            f.push(c.len() as u8);
            f.extend_from_slice(c);
        }
        f.push(0);
    }
    f.push(0x3B);
    f
}

const PAL: [[u8; 3]; 4] = [[0, 0, 0], [255, 0, 0], [0, 255, 0], [0, 0, 255]];
fn argb(c: [u8; 3]) -> u32 {
    0xff00_0000 | (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32
}

#[test]
fn gif_single_frame_and_lzw_table_growth() {
    // Big random image: the LZW table fills up (4096 codes) without a clear.
    let (w, h) = (150u16, 120u16);
    let mut r = rng(11);
    let idx: Vec<u8> = (0..w as usize * h as usize).map(|i| if i % 13 < 6 { (r() % 4) as u8 } else { 1 }).collect();
    let g = build_gif(w, h, &PAL, &[GifFrame { x: 0, y: 0, w, h, idx: idx.clone(), delay: 0, disposal: 0, transparent: None, interlace: false, local: None }]);
    let img = decode(&g).expect("gif decodes");
    assert_eq!((img.w, img.h), (w as u32, h as u32));
    for i in 0..idx.len() {
        assert_eq!(img.px[i], argb(PAL[idx[i] as usize]), "px {i}");
    }
    assert!(!gif::is_animated(&g));
}

#[test]
fn gif_interlaced_local_palette_and_transparency() {
    let (w, h) = (11u16, 19u16);
    let idx: Vec<u8> = (0..w as usize * h as usize).map(|i| ((i / w as usize) % 4) as u8).collect();
    let local = vec![[9, 9, 9], [10, 20, 30], [40, 50, 60], [70, 80, 90]];
    let g = build_gif(w, h, &PAL, &[GifFrame { x: 0, y: 0, w, h, idx: idx.clone(), delay: 5, disposal: 0, transparent: Some(0), interlace: true, local: Some(local.clone()) }]);
    let frames = gif::decode_frames(&g).unwrap();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].1, 50);
    for i in 0..idx.len() {
        let want = if idx[i] == 0 { 0 } else { argb(local[idx[i] as usize]) };
        assert_eq!(frames[0].0.px[i], want, "px {i}");
    }
}

#[test]
fn gif_animation_disposal_modes() {
    // 4x4 screen. Frame 1: full red. Frame 2: 2x2 blue at (1,1), disposal 2
    // (clear to transparent). Frame 3: 1x1 green at (0,0), disposal 3 (restore
    // previous). Frame 4: 1x1 transparent-index pixel at (3,3) — no change.
    let full = |c: u8| vec![c; 16];
    let frames = [
        GifFrame { x: 0, y: 0, w: 4, h: 4, idx: full(1), delay: 10, disposal: 1, transparent: None, interlace: false, local: None },
        GifFrame { x: 1, y: 1, w: 2, h: 2, idx: vec![3; 4], delay: 0, disposal: 2, transparent: None, interlace: false, local: None },
        GifFrame { x: 0, y: 0, w: 1, h: 1, idx: vec![2], delay: 3, disposal: 3, transparent: None, interlace: false, local: None },
        GifFrame { x: 3, y: 3, w: 1, h: 1, idx: vec![0], delay: 7, disposal: 0, transparent: Some(0), interlace: false, local: None },
    ];
    let g = build_gif(4, 4, &PAL, &frames);
    assert!(gif::is_animated(&g));
    let out = gif::decode_frames(&g).unwrap();
    assert_eq!(out.len(), 4);
    assert_eq!(out.iter().map(|f| f.1).collect::<Vec<_>>(), vec![100, 100, 30, 70]);
    let red = argb(PAL[1]);
    let blue = argb(PAL[3]);
    let green = argb(PAL[2]);
    let at = |f: usize, x: usize, y: usize| out[f].0.px[y * 4 + x];
    assert!(out[0].0.px.iter().all(|&p| p == red));
    assert_eq!((at(1, 0, 0), at(1, 1, 1), at(1, 2, 2), at(1, 3, 3)), (red, blue, blue, red));
    // Frame 2 disposed to transparent; frame 3 draws green at (0,0).
    assert_eq!((at(2, 0, 0), at(2, 1, 1), at(2, 3, 3)), (green, 0, red));
    // Frame 3 restored to "previous" (= after frame 2's disposal): green gone.
    assert_eq!((at(3, 0, 0), at(3, 1, 1), at(3, 3, 3)), (red, 0, red));
    // First-frame decode.
    assert!(gif::decode(&g).unwrap().px.iter().all(|&p| p == red));
}

#[test]
fn gif_malformed_never_panics() {
    let mut r = rng(5);
    let idx: Vec<u8> = (0..30 * 20).map(|_| (r() % 4) as u8).collect();
    let fr = |d| GifFrame { x: 2, y: 1, w: 30, h: 20, idx: idx.clone(), delay: d, disposal: 2, transparent: Some(1), interlace: d % 2 == 0, local: None };
    let g = build_gif(40, 30, &PAL, &[fr(1), fr(2), fr(3)]);
    assert_robust(&g, gif::decode);
    assert_robust(&g, |b| gif::decode_frames(b).map(|mut f| f.remove(0).0));
    // A cut-off animation still yields its complete leading frames.
    let second_frame_start = g.windows(3).enumerate().filter(|(_, w)| w == &[0x21, 0xF9, 4]).nth(1).unwrap().0;
    let partial = gif::decode_frames(&g[..second_frame_start + 40]).unwrap();
    assert!(!partial.is_empty() && partial.len() <= 2);
    assert_eq!(gif::decode(b"GIF89a").err(), Some(ImageError::Truncated));
    // Frame far bigger than the screen, empty data: must not allocate wildly.
    let mut huge = b"GIF89a\x04\x00\x04\x00\x00\x00\x00".to_vec();
    huge.extend_from_slice(b"\x2C\x00\x00\x00\x00\xff\xff\xff\xff\x00\x02\x00\x3B");
    let _ = gif::decode_frames(&huge);
}

// ── scaler ──────────────────────────────────────────────────────────────────

#[test]
fn scale_box_average_and_bilinear() {
    // 4x1 → 2x1 averages pairs.
    let img = Image { w: 4, h: 1, px: vec![0xff00_0000, 0xffff_ffff, 0xff10_2030, 0xff30_4050] };
    let s = scale(&img, 2, 1);
    assert_eq!(s.px, vec![0xff80_8080, 0xff20_3040]);
    // Downscale a solid image: unchanged colour, any ratio.
    let solid = Image { w: 7, h: 5, px: vec![0xff12_3456; 35] };
    for (w, h) in [(3, 2), (1, 1), (7, 5), (14, 11), (5, 3)] {
        let s = scale(&solid, w, h);
        assert_eq!((s.w, s.h), (w, h));
        assert!(s.px.iter().all(|&p| p == 0xff12_3456), "{w}x{h}");
    }
    // Upscale 2x1 → 4x1 interpolates between the endpoints, monotonically.
    let two = Image { w: 2, h: 1, px: vec![0xff00_0000, 0xffc8_c8c8] };
    let s = scale(&two, 4, 1);
    let v: Vec<u32> = s.px.iter().map(|p| p & 0xff).collect();
    assert_eq!(v[0], 0);
    assert_eq!(v[3], 200);
    assert!(v[1] > 0 && v[1] < v[2] && v[2] < 200, "{v:?}");
    // Transparent pixels don't darken: averaging opaque white with fully
    // transparent black gives half-alpha WHITE.
    let t = Image { w: 2, h: 1, px: vec![0xffff_ffff, 0x0000_0000] };
    let s = scale(&t, 1, 1);
    assert_eq!(s.px[0] & 0xff_ffff, 0xff_ffff);
    assert_eq!(s.px[0] >> 24, 128);
    // Degenerate sizes.
    assert_eq!(scale(&img, 0, 3).px.len(), 0);
}

#[test]
fn gif_streaming_animation_matches_decode_frames() {
    let mut r = rng(9);
    let frames: Vec<GifFrame> = (0..5u16)
        .map(|i| GifFrame {
            x: i,
            y: i / 2,
            w: 6,
            h: 5,
            idx: (0..30).map(|_| (r() % 4) as u8).collect(),
            delay: 4 + i,
            disposal: (i % 4) as u8,
            transparent: if i % 2 == 0 { Some(2) } else { None },
            interlace: i == 3,
            local: None,
        })
        .collect();
    let g = build_gif(12, 9, &PAL, &frames);
    let all = gif::decode_frames(&g).unwrap();
    assert_eq!(all.len(), 5);
    assert_eq!(gif::frame_count(&g), 5);
    assert_eq!(gif::frame_count(&g[..g.len() / 2]), 2);
    let mut anim = gif::Animation::new(g.clone()).unwrap();
    assert_eq!(anim.size(), (12, 9));
    for pass in 0..2 {
        for (i, (img, delay)) in all.iter().enumerate() {
            assert_eq!(anim.next_frame(), Some(*delay), "pass {pass} frame {i}");
            assert_eq!(anim.index(), i);
            assert_eq!(anim.frame().unwrap().px, img.px, "pass {pass} frame {i}");
        }
        assert_eq!(anim.next_frame(), None);
        assert_eq!(anim.loops(), 0);
        anim.rewind();
    }
    // Tiny budget: just the first frame.
    assert_eq!(gif::decode_frames_limited(&g, 1).unwrap().len(), 1);
}

// ── JPEG fixtures (libjpeg's cjpeg/jpegtran; see tests/fixtures) ────────────

fn fixture(name: &str) -> Vec<u8> {
    std::fs::read(format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
}

#[test]
fn jpeg_progressive_and_restart_match_baseline() {
    // jpegtran transcodes losslessly, so every variant carries the same
    // coefficients and must decode to identical pixels.
    let base = jpeg::decode(&fixture("base420.jpg")).unwrap();
    assert_eq!((base.w, base.h), (45, 27));
    for f in ["prog420.jpg", "rst420.jpg"] {
        assert_eq!(jpeg::decode(&fixture(f)).unwrap().px, base.px, "{f}");
    }
    let b422 = jpeg::decode(&fixture("base422.jpg")).unwrap();
    assert_eq!(jpeg::decode(&fixture("prog422.jpg")).unwrap().px, b422.px);
    let gray = jpeg::decode(&fixture("gray.jpg")).unwrap();
    assert_eq!(jpeg::decode(&fixture("grayprog.jpg")).unwrap().px, gray.px);
    assert!(gray.px.iter().all(|&p| (p >> 16) & 0xff == p & 0xff));

    // And match libjpeg's own decode (djpeg, binary PPM) to within rounding.
    let reference = fixture("base420-djpeg.ppm");
    let raw = &reference[reference.len() - 45 * 27 * 3..];
    for (i, &p) in base.px.iter().enumerate() {
        for (k, sh) in [16, 8, 0].into_iter().enumerate() {
            let d = ((p >> sh) & 0xff) as i32 - raw[i * 3 + k] as i32;
            assert!(d.abs() <= 3, "px {i} channel {k}: off by {d}");
        }
    }
    for f in ["prog420.jpg", "rst420.jpg", "prog422.jpg", "grayprog.jpg"] {
        assert_robust(&fixture(f), jpeg::decode);
    }
}

// ── ICO ─────────────────────────────────────────────────────────────────────

fn ico_with(entry_w: u8, payload: &[u8]) -> Vec<u8> {
    let mut f = vec![0, 0, 1, 0, 1, 0];
    f.extend_from_slice(&[entry_w, entry_w, 0, 0, 1, 0, 8, 0]);
    f.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    f.extend_from_slice(&22u32.to_le_bytes());
    f.extend_from_slice(payload);
    f
}

#[test]
fn ico_palette_dib_with_mask_and_embedded_png() {
    // 2x2, 8-bit palette (2 colours), AND mask hides the top-left pixel.
    let mut dib = vec![0u8; 40];
    dib[0..4].copy_from_slice(&40u32.to_le_bytes());
    dib[4..8].copy_from_slice(&2i32.to_le_bytes());
    dib[8..12].copy_from_slice(&4i32.to_le_bytes());
    dib[12..14].copy_from_slice(&1u16.to_le_bytes());
    dib[14..16].copy_from_slice(&8u16.to_le_bytes());
    dib[32..36].copy_from_slice(&2u32.to_le_bytes());
    dib.extend_from_slice(&[0, 0, 255, 0, 0, 255, 0, 0]); // red, green
    dib.extend_from_slice(&[1, 0, 0, 0, /* bottom row */ 0, 1, 0, 0 /* top row */]);
    dib.extend_from_slice(&[0, 0, 0, 0, /* bottom mask */ 0x80, 0, 0, 0 /* top mask */]);
    let img = decode(&ico_with(2, &dib)).unwrap();
    assert_eq!(img.px, vec![0x00ff_0000, 0xff00_ff00, 0xff00_ff00, 0xffff_0000]);
    assert_robust(&ico_with(2, &dib), mikro_image::ico::decode);

    let png = png::encode(&picture(5, 4, true));
    let ico = ico_with(5, &png);
    assert_eq!(decode(&ico).unwrap().px, picture(5, 4, true).px);
    assert_robust(&ico, mikro_image::ico::decode);
}
