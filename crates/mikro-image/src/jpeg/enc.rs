//! Baseline JPEG encoder: JFIF, YCbCr, 4:2:0 (quality < 90) or 4:4:4, the
//! Annex K quantisation tables scaled by quality (IJG formula), and the Annex K
//! standard Huffman tables. Integer-only DCT (the GUI target has no SSE).
//! Transparent pixels are composited over white.

use alloc::vec::Vec;

use super::{IDCT_M, IDCT_FRAC, ZIGZAG};
use crate::Image;

const LUMA_Q: [u8; 64] = [
    16, 11, 10, 16, 24, 40, 51, 61, 12, 12, 14, 19, 26, 58, 60, 55, 14, 13, 16, 24, 40, 57, 69, 56, 14, 17, 22,
    29, 51, 87, 80, 62, 18, 22, 37, 56, 68, 109, 103, 77, 24, 35, 55, 64, 81, 104, 113, 92, 49, 64, 78, 87, 103,
    121, 120, 101, 72, 92, 95, 98, 112, 100, 103, 99,
];
const CHROMA_Q: [u8; 64] = [
    17, 18, 24, 47, 99, 99, 99, 99, 18, 21, 26, 66, 99, 99, 99, 99, 24, 26, 56, 99, 99, 99, 99, 99, 47, 66, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
    99, 99, 99, 99, 99, 99, 99, 99, 99, 99,
];

const DC_LUMA_BITS: [u8; 16] = [0, 1, 5, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, 0];
const DC_CHROMA_BITS: [u8; 16] = [0, 3, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0];
const DC_VALS: [u8; 12] = [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11];
const AC_LUMA_BITS: [u8; 16] = [0, 2, 1, 3, 3, 2, 4, 3, 5, 5, 4, 4, 0, 0, 1, 0x7d];
const AC_LUMA_VALS: [u8; 162] = [
    0x01, 0x02, 0x03, 0x00, 0x04, 0x11, 0x05, 0x12, 0x21, 0x31, 0x41, 0x06, 0x13, 0x51, 0x61, 0x07, 0x22, 0x71,
    0x14, 0x32, 0x81, 0x91, 0xa1, 0x08, 0x23, 0x42, 0xb1, 0xc1, 0x15, 0x52, 0xd1, 0xf0, 0x24, 0x33, 0x62, 0x72,
    0x82, 0x09, 0x0a, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x25, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x34, 0x35, 0x36, 0x37,
    0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58, 0x59,
    0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a, 0x83,
    0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a, 0xa2, 0xa3,
    0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba, 0xc2, 0xc3,
    0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda, 0xe1, 0xe2,
    0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf1, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];
const AC_CHROMA_BITS: [u8; 16] = [0, 2, 1, 2, 4, 4, 3, 4, 7, 5, 4, 4, 0, 1, 2, 0x77];
const AC_CHROMA_VALS: [u8; 162] = [
    0x00, 0x01, 0x02, 0x03, 0x11, 0x04, 0x05, 0x21, 0x31, 0x06, 0x12, 0x41, 0x51, 0x07, 0x61, 0x71, 0x13, 0x22,
    0x32, 0x81, 0x08, 0x14, 0x42, 0x91, 0xa1, 0xb1, 0xc1, 0x09, 0x23, 0x33, 0x52, 0xf0, 0x15, 0x62, 0x72, 0xd1,
    0x0a, 0x16, 0x24, 0x34, 0xe1, 0x25, 0xf1, 0x17, 0x18, 0x19, 0x1a, 0x26, 0x27, 0x28, 0x29, 0x2a, 0x35, 0x36,
    0x37, 0x38, 0x39, 0x3a, 0x43, 0x44, 0x45, 0x46, 0x47, 0x48, 0x49, 0x4a, 0x53, 0x54, 0x55, 0x56, 0x57, 0x58,
    0x59, 0x5a, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6a, 0x73, 0x74, 0x75, 0x76, 0x77, 0x78, 0x79, 0x7a,
    0x82, 0x83, 0x84, 0x85, 0x86, 0x87, 0x88, 0x89, 0x8a, 0x92, 0x93, 0x94, 0x95, 0x96, 0x97, 0x98, 0x99, 0x9a,
    0xa2, 0xa3, 0xa4, 0xa5, 0xa6, 0xa7, 0xa8, 0xa9, 0xaa, 0xb2, 0xb3, 0xb4, 0xb5, 0xb6, 0xb7, 0xb8, 0xb9, 0xba,
    0xc2, 0xc3, 0xc4, 0xc5, 0xc6, 0xc7, 0xc8, 0xc9, 0xca, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6, 0xd7, 0xd8, 0xd9, 0xda,
    0xe2, 0xe3, 0xe4, 0xe5, 0xe6, 0xe7, 0xe8, 0xe9, 0xea, 0xf2, 0xf3, 0xf4, 0xf5, 0xf6, 0xf7, 0xf8, 0xf9, 0xfa,
];

/// Huffman code table indexed by symbol: (code, length).
struct Codes([(u16, u8); 256]);

impl Codes {
    fn new(bits: &[u8; 16], vals: &[u8]) -> Codes {
        let mut t = [(0u16, 0u8); 256];
        let mut code = 0u16;
        let mut k = 0;
        for len in 1..=16u8 {
            for _ in 0..bits[len as usize - 1] {
                t[vals[k] as usize] = (code, len);
                code += 1;
                k += 1;
            }
            code <<= 1;
        }
        Codes(t)
    }
}

struct BitWriter {
    out: Vec<u8>,
    acc: u32,
    n: u32,
}

impl BitWriter {
    #[inline]
    fn put(&mut self, v: u32, bits: u32) {
        if bits == 0 {
            return;
        }
        self.acc = (self.acc << bits) | (v & ((1 << bits) - 1));
        self.n += bits;
        while self.n >= 8 {
            let byte = (self.acc >> (self.n - 8)) as u8;
            self.out.push(byte);
            if byte == 0xFF {
                self.out.push(0); // byte stuffing
            }
            self.n -= 8;
        }
        self.acc &= (1 << self.n) - 1;
    }
    #[inline]
    fn sym(&mut self, c: &Codes, s: u8) {
        let (code, len) = c.0[s as usize];
        self.put(code as u32, len as u32);
    }
    fn flush(&mut self) {
        if self.n > 0 {
            let pad = 8 - self.n;
            self.put((1 << pad) - 1, pad); // pad with 1-bits
        }
    }
}

/// Magnitude category and the extra bits of a coefficient value.
#[inline]
fn category(v: i32) -> (u32, u32) {
    let a = v.unsigned_abs();
    let size = 32 - a.leading_zeros();
    let bits = if v < 0 { (v - 1) as u32 & ((1 << size) - 1) } else { v as u32 };
    (size, bits)
}

fn scaled_table(base: &[u8; 64], quality: u8) -> [u16; 64] {
    let q = quality.clamp(1, 100) as u32;
    let scale = if q < 50 { 5000 / q } else { 200 - 2 * q };
    let mut t = [0u16; 64];
    for i in 0..64 {
        t[i] = ((base[i] as u32 * scale + 50) / 100).clamp(1, 255) as u16;
    }
    t
}

/// Forward DCT of a level-shifted 8×8 block, then quantisation into zigzag
/// order. `IDCT_M[x][u]` is exactly the orthonormal basis `C(u)/2·cos(..)`.
fn fdct_quant(s: &[i32; 64], q: &[u16; 64], out: &mut [i32; 64]) {
    let mut tmp = [0i64; 64];
    for y in 0..8 {
        for u in 0..8 {
            let mut acc = 0i64;
            for x in 0..8 {
                acc += s[y * 8 + x] as i64 * IDCT_M[x][u] as i64;
            }
            tmp[y * 8 + u] = acc;
        }
    }
    let shift = 2 * IDCT_FRAC;
    for v in 0..8 {
        for u in 0..8 {
            let mut acc = 0i64;
            for y in 0..8 {
                acc += tmp[y * 8 + u] * IDCT_M[y][v] as i64;
            }
            let qv = q[v * 8 + u] as i64;
            // Round to nearest: coef / q, coef in 2^shift fixed point.
            let den = qv << shift;
            let r = if acc >= 0 { (acc + den / 2) / den } else { -((-acc + den / 2) / den) };
            out[v * 8 + u] = r as i32;
        }
    }
}

fn encode_block(bw: &mut BitWriter, coef: &[i32; 64], pred: &mut i32, dc: &Codes, ac: &Codes) {
    let diff = coef[0] - *pred;
    *pred = coef[0];
    let (size, bits) = category(diff);
    bw.sym(dc, size as u8);
    bw.put(bits, size);
    let mut run = 0u32;
    for k in 1..64 {
        // Clamp to the AC tables' 10-bit magnitude range (only reachable at q≈100).
        let v = coef[ZIGZAG[k]].clamp(-1023, 1023);
        if v == 0 {
            run += 1;
            continue;
        }
        while run >= 16 {
            bw.sym(ac, 0xF0);
            run -= 16;
        }
        let (size, bits) = category(v);
        bw.sym(ac, ((run << 4) | size) as u8);
        bw.put(bits, size);
        run = 0;
    }
    if run > 0 {
        bw.sym(ac, 0x00);
    }
}

fn segment(out: &mut Vec<u8>, marker: u8, body: &[u8]) {
    out.extend_from_slice(&[0xFF, marker]);
    out.extend_from_slice(&((body.len() + 2) as u16).to_be_bytes());
    out.extend_from_slice(body);
}

/// Encode `img` as a baseline JPEG at `quality` (1..=100; 75–90 is typical).
pub fn encode(img: &Image, quality: u8) -> Vec<u8> {
    let (w, h) = (img.w.max(1) as usize, img.h.max(1) as usize);
    let sub = quality < 90; // 4:2:0 chroma below q90, 4:4:4 above
    let qy = scaled_table(&LUMA_Q, quality);
    let qc = scaled_table(&CHROMA_Q, quality);

    // Planes (full resolution), alpha composited over white.
    let n = w * h;
    let mut yp = alloc::vec![0u8; n];
    let mut cbp = alloc::vec![0u8; n];
    let mut crp = alloc::vec![0u8; n];
    for i in 0..n {
        let p = if (i % w) < img.w as usize && (i / w) < img.h as usize {
            img.px.get((i / w) * img.w as usize + i % w).copied().unwrap_or(0)
        } else {
            0
        };
        let a = (p >> 24) as i32;
        let over = |c: i32| (c * a + 255 * (255 - a) + 127) / 255;
        let r = over(((p >> 16) & 0xff) as i32);
        let g = over(((p >> 8) & 0xff) as i32);
        let b = over((p & 0xff) as i32);
        // JFIF RGB → YCbCr, 16.16 fixed point.
        yp[i] = ((19_595 * r + 38_470 * g + 7_471 * b + 32_768) >> 16) as u8;
        cbp[i] = ((-11_059 * r - 21_709 * g + 32_768 * b + (128 << 16) + 32_768) >> 16).clamp(0, 255) as u8;
        crp[i] = ((32_768 * r - 27_439 * g - 5_329 * b + (128 << 16) + 32_768) >> 16).clamp(0, 255) as u8;
    }

    let mut out = Vec::with_capacity(n / 4 + 1024);
    out.extend_from_slice(&[0xFF, 0xD8]);
    segment(&mut out, 0xE0, b"JFIF\0\x01\x01\x00\x00\x01\x00\x01\x00\x00");
    for (id, t) in [(0u8, &qy), (1u8, &qc)] {
        let mut body = alloc::vec![id];
        for k in 0..64 {
            body.push(t[ZIGZAG[k]] as u8);
        }
        segment(&mut out, 0xDB, &body);
    }
    let hv = if sub { 0x22 } else { 0x11 };
    let mut sof = alloc::vec![8u8];
    sof.extend_from_slice(&(h as u16).to_be_bytes());
    sof.extend_from_slice(&(w as u16).to_be_bytes());
    sof.extend_from_slice(&[3, 1, hv, 0, 2, 0x11, 1, 3, 0x11, 1]);
    segment(&mut out, 0xC0, &sof);
    for (class_id, bits, vals) in [
        (0x00u8, &DC_LUMA_BITS, &DC_VALS[..]),
        (0x10, &AC_LUMA_BITS, &AC_LUMA_VALS[..]),
        (0x01, &DC_CHROMA_BITS, &DC_VALS[..]),
        (0x11, &AC_CHROMA_BITS, &AC_CHROMA_VALS[..]),
    ] {
        let mut body = alloc::vec![class_id];
        body.extend_from_slice(bits);
        body.extend_from_slice(vals);
        segment(&mut out, 0xC4, &body);
    }
    segment(&mut out, 0xDA, &[3, 1, 0x00, 2, 0x11, 3, 0x11, 0, 63, 0]);

    let dcy = Codes::new(&DC_LUMA_BITS, &DC_VALS);
    let acy = Codes::new(&AC_LUMA_BITS, &AC_LUMA_VALS);
    let dcc = Codes::new(&DC_CHROMA_BITS, &DC_VALS);
    let acc = Codes::new(&AC_CHROMA_BITS, &AC_CHROMA_VALS);
    let mut bw = BitWriter { out, acc: 0, n: 0 };
    let mut pred = [0i32; 3];
    let mcu = if sub { 16 } else { 8 };
    let mut blk = [0i32; 64];
    let mut coef = [0i32; 64];

    // Edge-replicating sample fetch (level-shifted).
    let at = |p: &[u8], x: usize, y: usize| p[y.min(h - 1) * w + x.min(w - 1)] as i32 - 128;
    for my in (0..h).step_by(mcu) {
        for mx in (0..w).step_by(mcu) {
            for by in (0..mcu).step_by(8) {
                for bx in (0..mcu).step_by(8) {
                    for k in 0..64 {
                        blk[k] = at(&yp, mx + bx + k % 8, my + by + k / 8);
                    }
                    fdct_quant(&blk, &qy, &mut coef);
                    encode_block(&mut bw, &coef, &mut pred[0], &dcy, &acy);
                }
            }
            for (ci, plane) in [(1usize, &cbp), (2, &crp)] {
                for k in 0..64 {
                    let (x, y) = (k % 8, k / 8);
                    blk[k] = if sub {
                        let (sx, sy) = (mx + 2 * x, my + 2 * y);
                        (at(plane, sx, sy) + at(plane, sx + 1, sy) + at(plane, sx, sy + 1) + at(plane, sx + 1, sy + 1) + 2)
                            >> 2
                    } else {
                        at(plane, mx + x, my + y)
                    };
                }
                fdct_quant(&blk, &qc, &mut coef);
                encode_block(&mut bw, &coef, &mut pred[ci], &dcc, &acc);
            }
        }
    }
    bw.flush();
    let mut out = bw.out;
    out.extend_from_slice(&[0xFF, 0xD9]);
    out
}
