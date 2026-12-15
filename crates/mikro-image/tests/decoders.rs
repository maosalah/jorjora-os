//! Host unit tests for the image decoders (`cargo test -p mikro-image`, run
//! from outside the repo root — see .github/workflows/ci.yml).

use mikro_image::{bmp, decode, inflate, png, ImageError};

// ── BMP ─────────────────────────────────────────────────────────────────────

fn bmp_file(w: i32, h: i32, bpp: u16, pixels: &[u8]) -> Vec<u8> {
    let mut f = vec![0u8; 54];
    f[0] = b'B';
    f[1] = b'M';
    f[2..6].copy_from_slice(&((54 + pixels.len()) as u32).to_le_bytes());
    f[10..14].copy_from_slice(&54u32.to_le_bytes());
    f[14..18].copy_from_slice(&40u32.to_le_bytes());
    f[18..22].copy_from_slice(&w.to_le_bytes());
    f[22..26].copy_from_slice(&h.to_le_bytes());
    f[26..28].copy_from_slice(&1u16.to_le_bytes());
    f[28..30].copy_from_slice(&bpp.to_le_bytes());
    f.extend_from_slice(pixels);
    f
}

#[test]
fn bmp_24bit_bottom_up_with_row_padding() {
    // 1x2 image, rows padded from 3 to 4 bytes. File row 0 = bottom (blue).
    let px = [0xff, 0x00, 0x00, 0, /* bottom: B */ 0x00, 0x00, 0xff, 0 /* top: R */];
    let img = decode(&bmp_file(1, 2, 24, &px)).expect("valid bmp");
    assert_eq!((img.w, img.h), (1, 2));
    assert_eq!(img.px, vec![0xffff_0000, 0xff00_00ff]);
}

#[test]
fn bmp_32bit_zero_alpha_means_opaque_and_top_down() {
    let px = [1, 2, 3, 0, 4, 5, 6, 0];
    let img = bmp::decode(&bmp_file(2, -1, 32, &px)).expect("valid bmp");
    assert_eq!(img.px, vec![0xff03_0201, 0xff06_0504]);
}

#[test]
fn bmp_rejects_bad_inputs() {
    assert_eq!(bmp::decode(b"BM").err(), Some(ImageError::BadSignature));
    assert_eq!(bmp::decode(&bmp_file(1, 1, 2, &[0; 4])).err(), Some(ImageError::Unsupported));
    assert_eq!(bmp::decode(&bmp_file(0, 1, 24, &[0; 4])).err(), Some(ImageError::Corrupt));
    assert_eq!(bmp::decode(&bmp_file(100_000, 1, 24, &[0; 4])).err(), Some(ImageError::Corrupt));
    assert_eq!(bmp::decode(&bmp_file(4, 4, 24, &[0; 8])).err(), Some(ImageError::Truncated));
}

// ── inflate ─────────────────────────────────────────────────────────────────

#[test]
fn inflate_stored_block() {
    let raw = [0x01, 5, 0, !5u8, 0xff, b'h', b'e', b'l', b'l', b'o'];
    assert_eq!(inflate::inflate(&raw).unwrap(), b"hello");
}

#[test]
fn zlib_inflate_fixed_huffman() {
    // zlib.compress(b"MikroOS MikroOS MikroOS MikroOS!", 9) — fixed Huffman + back-refs.
    let z = [120, 218, 243, 205, 204, 46, 202, 247, 15, 86, 240, 197, 78, 43, 2, 0, 186, 169, 11, 18];
    assert_eq!(inflate::zlib_inflate(&z).unwrap(), b"MikroOS MikroOS MikroOS MikroOS!");
}

#[test]
fn inflate_dynamic_huffman() {
    // Raw DEFLATE (wbits=-15) of 300 random bytes over a skewed alphabet; the
    // encoder picked a dynamic-Huffman block (BTYPE=2).
    let d: [u8; 117] = [
        53, 79, 9, 18, 0, 33, 8, 122, 43, 136, 255, 255, 194, 2, 182, 53, 83, 137, 28, 134, 1, 64, 114, 232,
        203, 143, 129, 136, 69, 80, 192, 32, 5, 110, 59, 38, 192, 5, 74, 194, 44, 76, 91, 25, 87, 153, 65, 173,
        108, 73, 105, 115, 150, 124, 122, 104, 102, 34, 36, 14, 36, 194, 23, 109, 196, 109, 157, 61, 151, 116,
        41, 38, 36, 9, 79, 150, 28, 222, 92, 184, 101, 61, 70, 157, 177, 182, 215, 222, 218, 148, 187, 25, 66,
        201, 202, 145, 9, 229, 15, 78, 126, 248, 175, 173, 125, 162, 163, 74, 175, 38, 22, 220, 124, 181, 174,
        31, 62,
    ];
    let out = inflate::inflate(&d).unwrap();
    assert_eq!(out.len(), 300);
    assert_eq!(&out[..40], b"acaaabbbcbaababbcadbaeacaaaaacbabdabeaba");
    assert_eq!(out.iter().map(|&b| b as u32).sum::<u32>(), 29383);
}

#[test]
fn inflate_garbage_does_not_panic() {
    for seed in 0u32..200 {
        let mut x = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        let buf: Vec<u8> = (0..64)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect();
        let _ = inflate::inflate(&buf);
        let _ = inflate::zlib_inflate(&buf);
    }
}

// ── PNG ─────────────────────────────────────────────────────────────────────

fn chunk(out: &mut Vec<u8>, typ: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(typ);
    out.extend_from_slice(data);
    out.extend_from_slice(&[0, 0, 0, 0]); // CRC (not verified by the decoder)
}

/// A PNG whose IDAT is a zlib stream with one stored DEFLATE block.
fn png_file(w: u32, h: u32, color: u8, raw_scanlines: &[u8]) -> Vec<u8> {
    let mut f = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, color, 0, 0, 0]);
    chunk(&mut f, b"IHDR", &ihdr);
    let n = raw_scanlines.len() as u16;
    let mut z = vec![0x78, 0x01, 0x01];
    z.extend_from_slice(&n.to_le_bytes());
    z.extend_from_slice(&(!n).to_le_bytes());
    z.extend_from_slice(raw_scanlines);
    z.extend_from_slice(&[0, 0, 0, 0]); // Adler-32 (not verified)
    chunk(&mut f, b"IDAT", &z);
    chunk(&mut f, b"IEND", &[]);
    f
}

#[test]
fn png_rgba_unfiltered() {
    let raw = [
        0, 255, 0, 0, 255, 0, 255, 0, 128, // row 0: filter None, red, half-alpha green
        0, 0, 0, 255, 255, 1, 2, 3, 4, // row 1
    ];
    let img = png::decode(&png_file(2, 2, 6, &raw)).expect("valid png");
    assert_eq!((img.w, img.h), (2, 2));
    assert_eq!(img.px, vec![0xffff_0000, 0x8000_ff00, 0xff00_00ff, 0x0401_0203]);
}

#[test]
fn png_rgb_sub_and_up_filters() {
    // Row 0 uses Sub (1): second pixel = first + delta. Row 1 uses Up (2).
    let raw = [
        1, 10, 20, 30, 1, 1, 1, // -> (10,20,30) (11,21,31)
        2, 5, 5, 5, 0, 0, 0, //    -> (15,25,35) (11,21,31)
    ];
    let img = decode(&png_file(2, 2, 2, &raw)).expect("valid png");
    assert_eq!(img.px, vec![0xff0a_141e, 0xff0b_151f, 0xff0f_1923, 0xff0b_151f]);
}

#[test]
fn png_rejects_bad_inputs() {
    assert_eq!(png::decode(b"\x89PNG").err(), Some(ImageError::BadSignature));
    // Zero width.
    assert_eq!(png::decode(&png_file(0, 1, 6, &[0])).err(), Some(ImageError::Corrupt));
    // Bad filter type 9.
    assert_eq!(png::decode(&png_file(1, 1, 0, &[9, 0])).err(), Some(ImageError::Corrupt));
    // Too little image data for the declared size.
    assert_eq!(png::decode(&png_file(4, 4, 6, &[0, 1, 2])).err(), Some(ImageError::Truncated));
    // Truncated mid-chunk.
    let f = png_file(1, 1, 0, &[0, 7]);
    assert_eq!(png::decode(&f[..20]).err(), Some(ImageError::Truncated));
}

#[test]
fn sniffing_rejects_unknown_formats() {
    assert_eq!(decode(b"GIF90a....").err(), Some(ImageError::BadSignature));
    assert_eq!(decode(b"").err(), Some(ImageError::BadSignature));
}
