//! JPEG decoder: baseline + extended (SOF0/SOF1) and progressive (SOF2) Huffman
//! JPEGs; grayscale, YCbCr, RGB, and Adobe CMYK/YCCK; any 1..4 sampling factors
//! (4:4:4, 4:2:2, 4:2:0, 4:1:1, ...); restart intervals; EXIF orientation.
//! Not supported: arithmetic coding, lossless, hierarchical, 12-bit samples.
//!
//! All scans decode into per-component coefficient buffers, then one pass
//! dequantises + IDCTs + colour-converts. Hostile input can't panic: every
//! header read is bounds-checked, Huffman tables are validated, and corrupt
//! entropy data only ends the scan early (a partially drawn image, like
//! browsers show).

use alloc::vec::Vec;

use super::{Image, ImageError};

mod enc;
pub use enc::encode;

const MAX_DIM: usize = 16384;
const MAX_PIXELS: usize = 50 << 20;

const ZIGZAG: [usize; 64] = [
    0, 1, 8, 16, 9, 2, 3, 10, 17, 24, 32, 25, 18, 11, 4, 5, 12, 19, 26, 33, 40, 48, 41, 34, 27, 20,
    13, 6, 7, 14, 21, 28, 35, 42, 49, 56, 57, 50, 43, 36, 29, 22, 15, 23, 30, 37, 44, 51, 58, 59,
    52, 45, 38, 31, 39, 46, 53, 60, 61, 54, 47, 55, 62, 63,
];

// COS[x][u] = cos((2x+1)uπ/16)
const COS: [[f32; 8]; 8] = [
    [1.00000000, 0.98078528, 0.92387953, 0.83146961, 0.70710678, 0.55557023, 0.38268343, 0.19509032],
    [1.00000000, 0.83146961, 0.38268343, -0.19509032, -0.70710678, -0.98078528, -0.92387953, -0.55557023],
    [1.00000000, 0.55557023, -0.38268343, -0.98078528, -0.70710678, 0.19509032, 0.92387953, 0.83146961],
    [1.00000000, 0.19509032, -0.92387953, -0.55557023, 0.70710678, 0.83146961, -0.38268343, -0.98078528],
    [1.00000000, -0.19509032, -0.92387953, 0.55557023, 0.70710678, -0.83146961, -0.38268343, 0.98078528],
    [1.00000000, -0.55557023, -0.38268343, 0.98078528, -0.70710678, -0.19509032, 0.92387953, -0.83146961],
    [1.00000000, -0.83146961, 0.38268343, 0.19509032, -0.70710678, 0.98078528, -0.92387953, 0.55557023],
    [1.00000000, -0.98078528, 0.92387953, -0.83146961, 0.70710678, -0.55557023, 0.38268343, -0.19509032],
];

/// Folded IDCT coefficient matrix: `IDCT_M[a][b] = cc(b) * COS[a][b] * 0.5`,
/// in 2^12 fixed point. The decoder targets `x86_64-unknown-none`, which has no
/// SSE: every `f32` operation is a soft-float library call, and the old float
/// IDCT + colour conversion made a 1024x768 photo take ~11 s under TCG. Integer
/// multiply-adds are native. Built at compile time (const fp + const loops).
const IDCT_FRAC: u32 = 12;
const fn build_idct_m() -> [[i32; 8]; 8] {
    let mut m = [[0i32; 8]; 8];
    let mut a = 0;
    while a < 8 {
        let mut b = 0;
        while b < 8 {
            let c = if b == 0 { 0.707_106_77_f32 } else { 1.0 };
            let v = COS[a][b] * c * 0.5 * (1 << IDCT_FRAC) as f32;
            m[a][b] = if v < 0.0 { (v - 0.5) as i32 } else { (v + 0.5) as i32 };
            b += 1;
        }
        a += 1;
    }
    m
}
const IDCT_M: [[i32; 8]; 8] = build_idct_m();

/// Reduced-size IDCT matrices (the libjpeg `jidctred` technique): an `n`-point
/// IDCT over the lowest `n` frequencies, sampling the block's continuous
/// cosine expansion at the centres of the `8/n`-wide output pixels. With
/// `k = 8/n`, `cos((2x+1)uπ/2n) = COS[x][k·u]`, so the entries come straight
/// from the 8-point table. Same normalisation as `IDCT_M` (DC → mean).
const fn build_idct_red(n: usize) -> [[i32; 8]; 8] {
    let k = 8 / n;
    let mut m = [[0i32; 8]; 8];
    let mut a = 0;
    while a < n {
        let mut b = 0;
        while b < n {
            let c = if b == 0 { 0.707_106_77_f32 } else { 1.0 };
            let v = COS[a][k * b] * c * 0.5 * (1 << IDCT_FRAC) as f32;
            m[a][b] = if v < 0.0 { (v - 0.5) as i32 } else { (v + 0.5) as i32 };
            b += 1;
        }
        a += 1;
    }
    m
}
const IDCT_M4: [[i32; 8]; 8] = build_idct_red(4);
const IDCT_M2: [[i32; 8]; 8] = build_idct_red(2);

/// Matrix for an `n`-point IDCT (n = 2, 4, 8).
fn idct_mat(n: usize) -> &'static [[i32; 8]; 8] {
    match n {
        2 => &IDCT_M2,
        4 => &IDCT_M4,
        _ => &IDCT_M,
    }
}

/// `nx`×`ny` reduced IDCT (each 2, 4 or 8) of the lowest `nx` horizontal ×
/// `ny` vertical dequantized frequencies; writes `nx*ny` samples (centred on
/// 0) row-major to `out`. Separable, like `idct8x8`.
fn idct_red(blk: &[i32; 64], nx: usize, ny: usize, out: &mut [i32; 64]) {
    let (mx, my) = (idct_mat(nx), idct_mat(ny));
    let mut tmp = [0i64; 64];
    for y in 0..ny {
        let row = &blk[y * 8..y * 8 + nx];
        for x in 0..nx {
            let mut acc = 0i64;
            for u in 0..nx {
                acc += row[u] as i64 * mx[x][u] as i64;
            }
            tmp[y * nx + x] = acc;
        }
    }
    const SHIFT: u32 = 2 * IDCT_FRAC;
    for x in 0..nx {
        for y in 0..ny {
            let mut acc = 0i64;
            for v in 0..ny {
                acc += tmp[v * nx + x] * my[y][v] as i64;
            }
            out[y * nx + x] = ((acc + (1 << (SHIFT - 1))) >> SHIFT) as i32;
        }
    }
}

/// Highest zig-zag index a reduced `nx`×`ny` IDCT reads.
fn max_zz(nx: usize, ny: usize) -> usize {
    (0..64).rev().find(|&k| ZIGZAG[k] % 8 < nx && ZIGZAG[k] / 8 < ny).unwrap_or(0)
}

/// 2-D IDCT of dequantized coefficients; writes samples (still centred on 0)
/// to `out`. i64 accumulators: a hostile file's coefficients can't overflow.
fn idct8x8(blk: &[i32; 64], out: &mut [i32; 64]) {
    let mut tmp = [0i64; 64];
    // Row pass: tmp[y][x] = Σ_u blk[y][u] · IDCT_M[x][u]   (scale 2^12).
    for y in 0..8 {
        let base = y * 8;
        let row = &blk[base..base + 8];
        for x in 0..8 {
            let m = &IDCT_M[x];
            let mut acc = 0i64;
            for u in 0..8 {
                acc += row[u] as i64 * m[u] as i64;
            }
            tmp[base + x] = acc;
        }
    }
    // Column pass: out[y][x] = Σ_v tmp[v][x] · IDCT_M[y][v]   (scale 2^24).
    const SHIFT: u32 = 2 * IDCT_FRAC;
    for x in 0..8 {
        for y in 0..8 {
            let m = &IDCT_M[y];
            let mut acc = 0i64;
            for v in 0..8 {
                acc += tmp[v * 8 + x] * m[v] as i64;
            }
            out[y * 8 + x] = ((acc + (1 << (SHIFT - 1))) >> SHIFT) as i32;
        }
    }
}

const FAST_BITS: u32 = 9;

/// Huffman table: a 9-bit lookahead table for short codes, canonical
/// min/max-code arrays for the rest.
struct Huff {
    /// `len << 8 | symbol`, or 0 when the code is longer than FAST_BITS.
    fast: [u16; 1 << FAST_BITS],
    mincode: [i32; 17],
    maxcode: [i32; 17],
    valptr: [i32; 17],
    vals: [u8; 256],
}

impl Huff {
    fn build(counts: &[u8; 16], symbols: &[u8]) -> Result<Huff, ImageError> {
        let mut h = Huff {
            fast: [0; 1 << FAST_BITS],
            mincode: [0; 17],
            maxcode: [-1; 17],
            valptr: [0; 17],
            vals: [0; 256],
        };
        h.vals[..symbols.len()].copy_from_slice(symbols);
        let mut code = 0i32;
        let mut k = 0i32;
        for l in 1..=16usize {
            let n = counts[l - 1] as i32;
            if n > 0 {
                h.valptr[l] = k;
                h.mincode[l] = code;
                code += n;
                if code > (1 << l) {
                    return Err(ImageError::Corrupt); // over-subscribed
                }
                h.maxcode[l] = code - 1;
                if l as u32 <= FAST_BITS {
                    for c in h.mincode[l]..code {
                        let sym = h.vals[(k + c - h.mincode[l]) as usize];
                        let shift = FAST_BITS - l as u32;
                        for fill in 0..(1 << shift) {
                            h.fast[((c << shift) | fill) as usize] = (l as u16) << 8 | sym as u16;
                        }
                    }
                }
                k += n;
            }
            code <<= 1;
        }
        Ok(h)
    }
}

/// MSB-first entropy-data reader with a 32-bit accumulator. `fill` never
/// reads past a marker (`0xFF` + non-zero): it stops with `pos` at the `0xFF`
/// and feeds zero bits, so a restart resync or the next marker search starts
/// exactly there.
struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    acc: u32, // unread bits, left-aligned (next bit = bit 31)
    cnt: u32,
    at_marker: bool,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8], pos: usize) -> Self {
        BitReader { data, pos, acc: 0, cnt: 0, at_marker: false }
    }

    #[inline]
    fn fill(&mut self) {
        while self.cnt <= 24 {
            if self.at_marker || self.pos >= self.data.len() {
                self.cnt += 8;
                continue;
            }
            let byte = self.data[self.pos];
            if byte == 0xFF {
                let mut nxt = self.pos + 1;
                // 0xFF fill bytes may precede a marker.
                while self.data.get(nxt) == Some(&0xFF) {
                    nxt += 1;
                }
                match self.data.get(nxt) {
                    Some(0) => self.pos = nxt + 1, // stuffed 0xFF00 → literal 0xFF
                    _ => {
                        self.pos = nxt - 1;
                        self.at_marker = true;
                        self.cnt += 8;
                        continue;
                    }
                }
            } else {
                self.pos += 1;
            }
            self.acc |= (byte as u32) << (24 - self.cnt);
            self.cnt += 8;
        }
    }

    #[inline]
    fn get_bits(&mut self, n: u32) -> i32 {
        if n == 0 {
            return 0;
        }
        if self.cnt < n {
            self.fill();
        }
        let v = (self.acc >> (32 - n)) as i32;
        self.acc <<= n;
        self.cnt -= n;
        v
    }

    #[inline]
    fn get_bit(&mut self) -> bool {
        self.get_bits(1) != 0
    }

    /// Decode one Huffman symbol; `None` for a code not in the table.
    #[inline]
    fn decode(&mut self, h: &Huff) -> Option<u8> {
        if self.cnt < 16 {
            self.fill();
        }
        let f = h.fast[(self.acc >> (32 - FAST_BITS)) as usize];
        if f != 0 {
            let len = (f >> 8) as u32;
            self.acc <<= len;
            self.cnt -= len;
            return Some(f as u8);
        }
        for l in (FAST_BITS as usize + 1)..=16 {
            let code = (self.acc >> (32 - l)) as i32;
            if h.maxcode[l] >= 0 && code <= h.maxcode[l] && code >= h.mincode[l] {
                self.acc <<= l;
                self.cnt -= l as u32;
                return h.vals.get((h.valptr[l] + code - h.mincode[l]) as usize).copied();
            }
        }
        None
    }

    /// Drop buffered bits and skip past the next RSTn marker (if any).
    fn restart(&mut self) {
        self.acc = 0;
        self.cnt = 0;
        self.at_marker = false;
        while self.pos + 1 < self.data.len() {
            if self.data[self.pos] == 0xFF && (0xD0..=0xD7).contains(&self.data[self.pos + 1]) {
                self.pos += 2;
                return;
            }
            if self.data[self.pos] == 0xFF && self.data[self.pos + 1] != 0 && self.data[self.pos + 1] != 0xFF {
                return; // some other marker: the scan is over
            }
            self.pos += 1;
        }
    }
}

#[inline]
fn extend(v: i32, size: u32) -> i32 {
    if size == 0 {
        0
    } else if v < (1 << (size - 1)) {
        v - (1 << size) + 1
    } else {
        v
    }
}

#[inline]
fn clamp8(v: i32) -> u8 {
    (v + 128).clamp(0, 255) as u8
}

struct Comp {
    id: u8,
    h: usize,
    v: usize,
    tq: usize,
    /// Blocks per row / column in the (MCU-padded) coefficient buffer.
    bw: usize,
    bh: usize,
    /// Blocks actually covering the component (non-interleaved scans).
    cbw: usize,
    cbh: usize,
    coefs: Vec<i16>,
    pred: i32,
    dc_tbl: usize,
    ac_tbl: usize,
}

struct Decoder<'a> {
    b: &'a [u8],
    qt: [[u16; 64]; 4],
    dc: [Option<Huff>; 4],
    ac: [Option<Huff>; 4],
    comps: Vec<Comp>,
    width: usize,
    height: usize,
    hmax: usize,
    vmax: usize,
    mcus_x: usize,
    mcus_y: usize,
    progressive: bool,
    restart: usize,
    eobrun: u32,
    adobe: Option<u8>,
    orientation: u8,
    /// Output block size: 8 = full resolution, 4/2/1 = 1/2, 1/4, 1/8 scale.
    bs: usize,
    /// Requested minimum displayed size for `decode_scaled` (0×0 = full).
    min_w: usize,
    min_h: usize,
    /// `bs` has been chosen (at the first scan, once SOF + EXIF are known).
    bs_fixed: bool,
    /// Per component: the highest zig-zag index any AC refinement scan that
    /// must be decoded (one starting at or below its `max_zz`) covers. Such a
    /// scan needs the true history of every coefficient in its band, so only
    /// progressive bands starting above this may be skipped.
    need_hi: [usize; 4],
}

fn be16(b: &[u8], o: usize) -> Result<usize, ImageError> {
    match (b.get(o), b.get(o + 1)) {
        (Some(&h), Some(&l)) => Ok((h as usize) << 8 | l as usize),
        _ => Err(ImageError::Truncated),
    }
}

impl<'a> Decoder<'a> {
    fn sof(&mut self, d: &[u8]) -> Result<(), ImageError> {
        if !self.comps.is_empty() {
            return Err(ImageError::Corrupt); // second frame header
        }
        if d.len() < 6 {
            return Err(ImageError::Truncated);
        }
        if d[0] != 8 {
            return Err(ImageError::Unsupported); // 12-bit precision
        }
        self.height = be16(d, 1)?;
        self.width = be16(d, 3)?;
        let nc = d[5] as usize;
        if self.width == 0 || self.height == 0 {
            return Err(ImageError::Unsupported); // height via DNL: not supported
        }
        if self.width > MAX_DIM || self.height > MAX_DIM || self.width * self.height > MAX_PIXELS {
            return Err(ImageError::Corrupt);
        }
        if !(nc == 1 || nc == 3 || nc == 4) || d.len() < 6 + nc * 3 {
            return Err(ImageError::Corrupt);
        }
        for i in 0..nc {
            let c = &d[6 + i * 3..9 + i * 3];
            let (h, v) = ((c[1] >> 4) as usize, (c[1] & 15) as usize);
            if !(1..=4).contains(&h) || !(1..=4).contains(&v) || c[2] > 3 {
                return Err(ImageError::Corrupt);
            }
            self.comps.push(Comp {
                id: c[0],
                h,
                v,
                tq: c[2] as usize,
                bw: 0,
                bh: 0,
                cbw: 0,
                cbh: 0,
                coefs: Vec::new(),
                pred: 0,
                dc_tbl: 0,
                ac_tbl: 0,
            });
        }
        if nc == 1 {
            // A lone component is never interleaved: its MCU is one block.
            self.comps[0].h = 1;
            self.comps[0].v = 1;
        }
        self.hmax = self.comps.iter().map(|c| c.h).max().unwrap_or(1);
        self.vmax = self.comps.iter().map(|c| c.v).max().unwrap_or(1);
        self.mcus_x = (self.width + 8 * self.hmax - 1) / (8 * self.hmax);
        self.mcus_y = (self.height + 8 * self.vmax - 1) / (8 * self.vmax);
        let (w, h, hmax, vmax) = (self.width, self.height, self.hmax, self.vmax);
        for c in self.comps.iter_mut() {
            c.bw = self.mcus_x * c.h;
            c.bh = self.mcus_y * c.v;
            c.cbw = ((w * c.h + hmax - 1) / hmax + 7) / 8;
            c.cbh = ((h * c.v + vmax - 1) / vmax + 7) / 8;
            c.coefs = alloc::vec![0i16; c.bw * c.bh * 64];
        }
        Ok(())
    }

    fn dqt(&mut self, mut d: &[u8]) -> Result<(), ImageError> {
        while !d.is_empty() {
            let (pq, tq) = (d[0] >> 4, (d[0] & 15) as usize);
            let n = if pq == 0 { 64 } else { 128 };
            if tq > 3 || d.len() < 1 + n {
                return Err(ImageError::Corrupt);
            }
            for i in 0..64 {
                let v = if pq == 0 { d[1 + i] as u16 } else { (d[1 + 2 * i] as u16) << 8 | d[2 + 2 * i] as u16 };
                self.qt[tq][ZIGZAG[i]] = v;
            }
            d = &d[1 + n..];
        }
        Ok(())
    }

    fn dht(&mut self, mut d: &[u8]) -> Result<(), ImageError> {
        while !d.is_empty() {
            if d.len() < 17 {
                return Err(ImageError::Corrupt);
            }
            let (tc, th) = (d[0] >> 4, (d[0] & 15) as usize);
            let mut counts = [0u8; 16];
            counts.copy_from_slice(&d[1..17]);
            let total: usize = counts.iter().map(|&c| c as usize).sum();
            if tc > 1 || th > 3 || total > 256 || d.len() < 17 + total {
                return Err(ImageError::Corrupt);
            }
            let h = Huff::build(&counts, &d[17..17 + total])?;
            if tc == 0 {
                self.dc[th] = Some(h);
            } else {
                self.ac[th] = Some(h);
            }
            d = &d[17 + total..];
        }
        Ok(())
    }

    /// APP1 EXIF: pull out the IFD0 orientation tag (0x0112).
    fn exif(&mut self, d: &[u8]) {
        if let Some(o) = exif_orientation(d) {
            self.orientation = o;
        }
    }

    /// Parse an SOS header and decode the scan's entropy data. Returns the
    /// position where the scan ended (at the next marker).
    fn sos(&mut self, d: &[u8], start: usize) -> Result<usize, ImageError> {
        if self.comps.is_empty() {
            return Err(ImageError::Corrupt);
        }
        let ns = *d.first().ok_or(ImageError::Truncated)? as usize;
        if ns == 0 || ns > 4 || d.len() < 4 + 2 * ns {
            return Err(ImageError::Corrupt);
        }
        let mut sc: Vec<usize> = Vec::with_capacity(ns);
        for i in 0..ns {
            let (cs, t) = (d[1 + 2 * i], d[2 + 2 * i]);
            let ci = self.comps.iter().position(|c| c.id == cs).ok_or(ImageError::Corrupt)?;
            let (td, ta) = ((t >> 4) as usize, (t & 15) as usize);
            if td > 3 || ta > 3 || sc.contains(&ci) {
                return Err(ImageError::Corrupt);
            }
            self.comps[ci].dc_tbl = td;
            self.comps[ci].ac_tbl = ta;
            sc.push(ci);
        }
        let p = 1 + 2 * ns;
        let (ss, se, ah, al) = (d[p] as usize, d[p + 1] as usize, (d[p + 2] >> 4) as u32, (d[p + 2] & 15) as u32);
        if self.progressive {
            if ss > se || se > 63 || (ss == 0 && se != 0) || (ss > 0 && ns != 1) || al > 13 || ah > 13 {
                return Err(ImageError::Corrupt);
            }
        }
        let (ss, se) = if self.progressive { (ss, se) } else { (0, 63) };
        if !self.bs_fixed {
            self.choose_scale();
            if self.progressive && self.bs < 8 {
                self.plan_skips();
            }
        }
        if self.progressive && sc.iter().all(|&ci| ss > max_zz(self.comp_bs(ci).0, self.comp_bs(ci).1) && ss > self.need_hi[ci]) {
            // A progressive AC band the reduced IDCT never reads: skip its
            // entropy data. The marker search in `decode` tolerates the
            // stuffed bytes / RST markers it walks over.
            return Ok(start);
        }
        // The tables this scan needs must exist.
        for &ci in &sc {
            let c = &self.comps[ci];
            if ss == 0 && ah == 0 && self.dc[c.dc_tbl].is_none() {
                return Err(ImageError::Corrupt);
            }
            if se > 0 && self.ac[c.ac_tbl].is_none() {
                return Err(ImageError::Corrupt);
            }
        }
        for c in self.comps.iter_mut() {
            c.pred = 0;
        }
        self.eobrun = 0;

        let mut br = BitReader::new(self.b, start);
        let mut mcu = 0usize;
        let total = if sc.len() == 1 {
            let c = &self.comps[sc[0]];
            c.cbw * c.cbh
        } else {
            self.mcus_x * self.mcus_y
        };
        while mcu < total {
            if self.restart != 0 && mcu != 0 && mcu % self.restart == 0 {
                br.restart();
                for c in self.comps.iter_mut() {
                    c.pred = 0;
                }
                self.eobrun = 0;
            }
            let ok = if sc.len() == 1 {
                let ci = sc[0];
                let cbw = self.comps[ci].cbw;
                let (bx, by) = (mcu % cbw, mcu / cbw);
                self.block(&mut br, ci, by * self.comps[ci].bw + bx, ss, se, ah, al)
            } else {
                let (mx, my) = (mcu % self.mcus_x, mcu / self.mcus_x);
                let mut ok = true;
                for &ci in &sc {
                    let (h, v, bw) = (self.comps[ci].h, self.comps[ci].v, self.comps[ci].bw);
                    for y in 0..v {
                        for x in 0..h {
                            let idx = (my * v + y) * bw + mx * h + x;
                            ok = ok && self.block(&mut br, ci, idx, ss, se, ah, al);
                        }
                    }
                }
                ok
            };
            if !ok {
                break; // corrupt entropy data: keep what we have
            }
            mcu += 1;
        }
        Ok(br.pos)
    }

    /// Pick the smallest output block size whose image is still at least
    /// `min_w`×`min_h` as displayed (after EXIF orientation).
    fn choose_scale(&mut self) {
        self.bs_fixed = true;
        let (mw, mh) = if self.orientation >= 5 { (self.min_h, self.min_w) } else { (self.min_w, self.min_h) };
        for bs in [1usize, 2, 4] {
            if (self.width * bs + 7) / 8 >= mw && (self.height * bs + 7) / 8 >= mh {
                self.bs = bs;
                return;
            }
        }
        self.bs = 8;
    }

    /// Walk every scan header in the file (entropy data is skipped by the
    /// marker search) and fill `need_hi`. Linear in the file size.
    fn plan_skips(&mut self) {
        let b = self.b;
        self.need_hi = [63; 4]; // until proven otherwise: skip nothing
        let mut need = [0usize; 4];
        let mut pos = 2;
        loop {
            while pos < b.len() && b[pos] != 0xFF {
                pos += 1;
            }
            while pos < b.len() && b[pos] == 0xFF {
                pos += 1;
            }
            let Some(&marker) = b.get(pos) else { break };
            pos += 1;
            match marker {
                0xD9 => break,
                0x00 | 0x01 | 0xD0..=0xD7 => continue,
                _ => {}
            }
            let Ok(len) = be16(b, pos) else { break };
            if len < 2 || pos + len > b.len() {
                break;
            }
            if marker == 0xDA {
                let d = &b[pos + 2..pos + len];
                let ns = d.first().copied().unwrap_or(0) as usize;
                if ns == 0 || ns > 4 || d.len() < 4 + 2 * ns {
                    return; // malformed: decode every band
                }
                let p = 1 + 2 * ns;
                let (ss, se, ah) = (d[p] as usize, d[p + 1] as usize, d[p + 2] >> 4);
                if ah > 0 && ss >= 1 {
                    for i in 0..ns {
                        if let Some(ci) = self.comps.iter().position(|c| c.id == d[1 + 2 * i]) {
                            if ss <= max_zz(self.comp_bs(ci).0, self.comp_bs(ci).1) {
                                need[ci] = need[ci].max(se.min(63));
                            }
                        }
                    }
                }
            }
            pos += len;
        }
        self.need_hi = need;
    }

    /// Output (pre-orientation) image size at the chosen scale.
    fn out_dims(&self) -> (usize, usize) {
        ((self.width * self.bs + 7) / 8, (self.height * self.bs + 7) / 8)
    }

    /// Decode one 8×8 block's contribution for the current scan.
    #[allow(clippy::too_many_arguments)]
    fn block(&mut self, br: &mut BitReader, ci: usize, idx: usize, ss: usize, se: usize, ah: u32, al: u32) -> bool {
        let c = &mut self.comps[ci];
        let Some(blk) = c.coefs.get_mut(idx * 64..idx * 64 + 64) else { return false };
        if !self.progressive {
            let (Some(dc), Some(ac)) = (&self.dc[c.dc_tbl], &self.ac[c.ac_tbl]) else { return false };
            let Some(t) = br.decode(dc) else { return false };
            let t = (t as u32).min(16);
            c.pred = c.pred.wrapping_add(extend(br.get_bits(t), t));
            blk[0] = c.pred.clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            let mut k = 1;
            while k < 64 {
                let Some(rs) = br.decode(ac) else { return false };
                let (r, s) = ((rs >> 4) as usize, (rs & 15) as u32);
                if s == 0 {
                    if r == 15 {
                        k += 16;
                        continue;
                    }
                    break;
                }
                k += r;
                if k >= 64 {
                    break;
                }
                blk[ZIGZAG[k]] = extend(br.get_bits(s), s) as i16;
                k += 1;
            }
            return true;
        }
        if ss == 0 {
            // DC scan (first or refinement).
            if ah == 0 {
                let Some(dc) = &self.dc[c.dc_tbl] else { return false };
                let Some(t) = br.decode(dc) else { return false };
                let t = (t as u32).min(16);
                c.pred = c.pred.wrapping_add(extend(br.get_bits(t), t));
                blk[0] = (c.pred.wrapping_shl(al)).clamp(i16::MIN as i32, i16::MAX as i32) as i16;
            } else if br.get_bit() {
                blk[0] |= 1 << al;
            }
            return true;
        }
        let Some(ac) = &self.ac[c.ac_tbl] else { return false };
        if ah == 0 {
            // AC first pass.
            if self.eobrun > 0 {
                self.eobrun -= 1;
                return true;
            }
            let mut k = ss;
            while k <= se {
                let Some(rs) = br.decode(ac) else { return false };
                let (r, s) = ((rs >> 4) as u32, (rs & 15) as u32);
                if s == 0 {
                    if r < 15 {
                        self.eobrun = (1 << r) - 1;
                        if r > 0 {
                            self.eobrun += br.get_bits(r) as u32;
                        }
                        break;
                    }
                    k += 16;
                    continue;
                }
                k += r as usize;
                if k > 63 {
                    break;
                }
                blk[ZIGZAG[k]] = (extend(br.get_bits(s), s) << al) as i16;
                k += 1;
            }
            return true;
        }
        // AC refinement.
        let p1 = 1i16 << al;
        let m1 = -1i16 << al;
        let refine = |v: &mut i16, br: &mut BitReader| {
            if br.get_bit() && (*v & p1) == 0 {
                *v = if *v >= 0 { v.wrapping_add(p1) } else { v.wrapping_add(m1) };
            }
        };
        let mut k = ss;
        if self.eobrun > 0 {
            self.eobrun -= 1;
            while k <= se {
                let z = ZIGZAG[k];
                if blk[z] != 0 {
                    refine(&mut blk[z], br);
                }
                k += 1;
            }
            return true;
        }
        while k <= se {
            let Some(rs) = br.decode(ac) else { return false };
            let (mut r, s) = ((rs >> 4) as i32, (rs & 15) as u32);
            let mut val = 0i16;
            if s == 0 {
                if r < 15 {
                    self.eobrun = (1 << r) - 1;
                    if r > 0 {
                        self.eobrun += br.get_bits(r as u32) as u32;
                    }
                    r = 64; // refine the rest of this block, then stop
                }
            } else {
                if s != 1 {
                    return false;
                }
                val = if br.get_bit() { p1 } else { m1 };
            }
            while k <= se {
                let z = ZIGZAG[k];
                k += 1;
                if blk[z] != 0 {
                    refine(&mut blk[z], br);
                } else {
                    if r == 0 {
                        blk[z] = val;
                        break;
                    }
                    r -= 1;
                }
            }
        }
        true
    }

    /// Dequantise + IDCT every block of component `ci` into a sample plane.
    fn plane(&self, ci: usize) -> Vec<u8> {
        if self.bs != 8 {
            return self.plane_reduced(ci);
        }
        let c = &self.comps[ci];
        let pw = c.bw * 8;
        let q = &self.qt[c.tq];
        let mut plane = alloc::vec![0u8; pw * c.bh * 8];
        let mut coef = [0i32; 64];
        let mut out = [0i32; 64];
        for by in 0..c.bh {
            for bx in 0..c.bw {
                let blk = &c.coefs[(by * c.bw + bx) * 64..][..64];
                let px0 = bx * 8;
                let py0 = by * 8;
                if blk[1..].iter().all(|&v| v == 0) {
                    // DC-only block: the IDCT is a constant fill of dc/8.
                    let v = clamp8((blk[0] as i32 * q[0] as i32 + 4) >> 3);
                    for yy in 0..8 {
                        plane[(py0 + yy) * pw + px0..][..8].fill(v);
                    }
                    continue;
                }
                for i in 0..64 {
                    coef[i] = blk[i] as i32 * q[i] as i32;
                }
                idct8x8(&coef, &mut out);
                for yy in 0..8 {
                    let row = &mut plane[(py0 + yy) * pw + px0..][..8];
                    for xx in 0..8 {
                        row[xx] = clamp8(out[yy * 8 + xx]);
                    }
                }
            }
        }
        plane
    }

    /// IDCT output size (horizontal, vertical) for component `ci`. At a
    /// reduced scale, a subsampled component whose ratio to the frame is a
    /// power of two on each axis is transformed at a larger size instead —
    /// libjpeg's trick — so it lands at output resolution: better chroma than
    /// upsampling a tiny plane, and no upsampling work.
    fn comp_bs(&self, ci: usize) -> (usize, usize) {
        let c = &self.comps[ci];
        let bs = self.bs;
        if bs == 8 || self.hmax % c.h != 0 || self.vmax % c.v != 0 {
            return (bs, bs);
        }
        let (rx, ry) = (self.hmax / c.h, self.vmax / c.v);
        let ok = |r: usize| r.is_power_of_two() && bs * r <= 8;
        if ok(rx) && ok(ry) {
            (bs * rx, bs * ry)
        } else {
            (bs, bs)
        }
    }

    /// `plane` at a reduced scale: each block becomes `nx`×`ny` samples via
    /// the DC term (1×1) or a 2/4-point IDCT (8-point on an axis where a
    /// subsampled component is scaled up) of its lowest frequencies.
    fn plane_reduced(&self, ci: usize) -> Vec<u8> {
        let c = &self.comps[ci];
        let (nx, ny) = self.comp_bs(ci);
        let pw = c.bw * nx;
        let q = &self.qt[c.tq];
        let mut plane = alloc::vec![0u8; pw * c.bh * ny];
        let mut coef = [0i32; 64];
        let mut out = [0i32; 64];
        for by in 0..c.bh {
            for bx in 0..c.bw {
                let blk = &c.coefs[(by * c.bw + bx) * 64..][..64];
                let (px0, py0) = (bx * nx, by * ny);
                let dc_only = (0..ny).all(|v| (0..nx).all(|u| (u | v) == 0 || blk[v * 8 + u] == 0));
                if dc_only {
                    let v = clamp8((blk[0] as i32 * q[0] as i32 + 4) >> 3);
                    for yy in 0..ny {
                        plane[(py0 + yy) * pw + px0..][..nx].fill(v);
                    }
                    continue;
                }
                for v in 0..ny {
                    for u in 0..nx {
                        let i = v * 8 + u;
                        coef[i] = blk[i] as i32 * q[i] as i32;
                    }
                }
                if nx == 8 && ny == 8 {
                    idct8x8(&coef, &mut out);
                } else {
                    idct_red(&coef, nx, ny, &mut out);
                }
                for yy in 0..ny {
                    let row = &mut plane[(py0 + yy) * pw + px0..][..nx];
                    for xx in 0..nx {
                        row[xx] = clamp8(out[yy * nx + xx]);
                    }
                }
            }
        }
        plane
    }

    /// Row `y` of component `ci` at full image resolution, from its sample
    /// plane. 2× subsampled axes use the libjpeg "fancy" triangle filter (¾
    /// nearest + ¼ next sample), which keeps chroma edges smooth; other ratios
    /// fall back to nearest sample. `near`/`far` are scratch rows.
    fn upsample_row(&self, ci: usize, plane: &[u8], y: usize, out: &mut [u8], near: &mut [u16], far: &mut [u16]) {
        let c = &self.comps[ci];
        let (width, height) = self.out_dims();
        let (nx, ny) = self.comp_bs(ci);
        let pw = c.bw * nx;
        if (c.h == self.hmax && c.v == self.vmax) || (nx, ny) != (self.bs, self.bs) {
            // Already at output resolution (full-res, or IDCT-scaled up).
            out.copy_from_slice(&plane[y * pw..y * pw + width]);
            return;
        }
        let cw = ((width * c.h + self.hmax - 1) / self.hmax).max(1);
        let ch = ((height * c.v + self.vmax - 1) / self.vmax).max(1);
        let fx2 = self.hmax == 2 * c.h;
        // Horizontal pass into ×4 fixed point.
        let hrow = |sy: usize, buf: &mut [u16]| {
            let row = &plane[sy * pw..sy * pw + cw];
            for x in 0..width {
                buf[x] = if fx2 {
                    let i = (x / 2).min(cw - 1);
                    let j = if x % 2 == 0 { i.saturating_sub(1) } else { (i + 1).min(cw - 1) };
                    3 * row[i] as u16 + row[j] as u16
                } else {
                    4 * row[(x * c.h / self.hmax).min(cw - 1)] as u16
                };
            }
        };
        if self.vmax == 2 * c.v {
            let i = (y / 2).min(ch - 1);
            let j = if y % 2 == 0 { i.saturating_sub(1) } else { (i + 1).min(ch - 1) };
            hrow(i, near);
            hrow(j, far);
            for x in 0..width {
                out[x] = ((3 * near[x] as u32 + far[x] as u32 + 8) >> 4) as u8;
            }
        } else {
            hrow((y * c.v / self.vmax).min(ch - 1), near);
            for x in 0..width {
                out[x] = ((near[x] + 2) >> 2) as u8;
            }
        }
    }

    fn finish(mut self) -> Image {
        if !self.bs_fixed {
            self.choose_scale();
        }
        let (width, height) = self.out_dims();
        let n = self.comps.len();
        // Sample planes at component resolution, freeing each component's
        // coefficients as soon as it is transformed (keeps peak memory low).
        let mut planes: Vec<Vec<u8>> = Vec::with_capacity(n);
        for ci in 0..n {
            planes.push(self.plane(ci));
            self.comps[ci].coefs = Vec::new();
        }
        let mut img = Image::new(width as u32, height as u32);
        // RGB stored directly: Adobe transform 0, or component ids 'R','G','B'.
        let rgb = n == 3
            && (self.adobe == Some(0)
                || (self.comps[0].id == b'R' && self.comps[1].id == b'G' && self.comps[2].id == b'B'));
        let ycck = n == 4 && self.adobe == Some(2);
        let mut rows: Vec<Vec<u8>> = (0..n).map(|_| alloc::vec![0u8; width]).collect();
        let mut near = alloc::vec![0u16; width];
        let mut far = alloc::vec![0u16; width];
        for y in 0..height {
            for ci in 0..n {
                self.upsample_row(ci, &planes[ci], y, &mut rows[ci], &mut near, &mut far);
            }
            let out = &mut img.px[y * width..(y + 1) * width];
            for x in 0..width {
                let s = |ci: usize| rows[ci][x] as i32;
                out[x] = match n {
                    1 => {
                        let v = s(0) as u32;
                        0xff00_0000 | v << 16 | v << 8 | v
                    }
                    3 if rgb => 0xff00_0000 | (s(0) as u32) << 16 | (s(1) as u32) << 8 | s(2) as u32,
                    3 => ycc_to_rgb(s(0), s(1), s(2)),
                    _ => {
                        // Adobe CMYK is stored inverted; YCCK converts to that first.
                        let (c, m, ye) = if ycck {
                            let p = ycc_to_rgb(s(0), s(1), s(2));
                            (255 - ((p >> 16) & 0xff) as i32, 255 - ((p >> 8) & 0xff) as i32, 255 - (p & 0xff) as i32)
                        } else {
                            (s(0), s(1), s(2))
                        };
                        let k = s(3);
                        let mul = |a: i32| ((a * k + 127) / 255) as u32;
                        0xff00_0000 | mul(c) << 16 | mul(m) << 8 | mul(ye)
                    }
                };
            }
        }
        drop(planes);
        orient(img, self.orientation)
    }
}

/// The EXIF orientation (1..=8) in an APP1 payload, if any.
fn exif_orientation(d: &[u8]) -> Option<u8> {
    if d.len() < 14 || &d[..6] != b"Exif\0\0" {
        return None;
    }
    let t = &d[6..];
    let le = match &t[..2] {
        b"II" => true,
        b"MM" => false,
        _ => return None,
    };
    let r16 = |o: usize| -> Option<u16> {
        let (a, b) = (*t.get(o)?, *t.get(o + 1)?);
        Some(if le { u16::from_le_bytes([a, b]) } else { u16::from_be_bytes([a, b]) })
    };
    let r32 = |o: usize| -> Option<u32> {
        let s = t.get(o..o + 4)?;
        let a = [s[0], s[1], s[2], s[3]];
        Some(if le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) })
    };
    let ifd = r32(4)? as usize;
    let n = r16(ifd)?;
    for i in 0..n.min(256) as usize {
        let e = ifd + 2 + i * 12;
        if r16(e) == Some(0x0112) {
            if let Some(v) = r16(e + 8) {
                if (1..=8).contains(&v) {
                    return Some(v as u8);
                }
            }
            return None;
        }
    }
    None
}

/// JFIF YCbCr → RGB in 16.16 fixed point.
#[inline]
fn ycc_to_rgb(y: i32, cb: i32, cr: i32) -> u32 {
    let yy = y << 16;
    let (cb, cr) = (cb - 128, cr - 128);
    const HALF: i32 = 1 << 15;
    let r = ((yy + 91_881 * cr + HALF) >> 16).clamp(0, 255) as u32;
    let g = ((yy - 22_554 * cb - 46_802 * cr + HALF) >> 16).clamp(0, 255) as u32;
    let b = ((yy + 116_130 * cb + HALF) >> 16).clamp(0, 255) as u32;
    0xff00_0000 | r << 16 | g << 8 | b
}

/// Apply an EXIF orientation (1..=8) so the image displays upright.
fn orient(img: Image, o: u8) -> Image {
    if o <= 1 || o > 8 {
        return img;
    }
    let (w, h) = (img.w as usize, img.h as usize);
    let transpose = o >= 5;
    let (nw, nh) = if transpose { (h, w) } else { (w, h) };
    let mut out = Image::new(nw as u32, nh as u32);
    for y in 0..nh {
        for x in 0..nw {
            // Source coordinates for destination (x, y).
            let (sx, sy) = match o {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (y, h - 1 - x),
                7 => (w - 1 - y, h - 1 - x),
                _ => (w - 1 - y, x), // 8
            };
            out.px[y * nw + x] = img.px[sy * w + sx];
        }
    }
    out
}

/// Decode at full resolution.
pub fn decode(b: &[u8]) -> Result<Image, ImageError> {
    decode_inner(b, 0, 0)
}

/// Decode at a reduced DCT scale (1/8, 1/4, 1/2 or 1): the smallest one whose
/// output, as displayed (after EXIF orientation), is still at least
/// `min_w`×`min_h` — or full size when the source is smaller than that. The
/// reduced scales run a DC-only / 2×2 / 4×4 IDCT per block and upsample and
/// colour-convert only the small image; progressive AC bands beyond what the
/// reduced IDCT reads aren't entropy-decoded at all. Output size at scale
/// `n/8` is `ceil(w·n/8)`×`ceil(h·n/8)`, like libjpeg's `scale_num/8`.
pub fn decode_scaled(b: &[u8], min_w: u32, min_h: u32) -> Result<Image, ImageError> {
    let min_w = (min_w as usize).min(MAX_DIM + 1);
    let min_h = (min_h as usize).min(MAX_DIM + 1);
    // 0×0 would mean "full size" inside: ask for at least one pixel instead.
    decode_inner(b, min_w.max(1), min_h.max(1))
}

/// Displayed size (after EXIF orientation) from the headers alone, without
/// decoding: what [`decode`] would return. `None` when no frame header is
/// found before the first scan.
pub fn dimensions(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 4 || b[0] != 0xFF || b[1] != 0xD8 {
        return None;
    }
    let mut orientation = 1u8;
    let mut size = None;
    let mut pos = 2;
    loop {
        while pos < b.len() && b[pos] != 0xFF {
            pos += 1;
        }
        while pos < b.len() && b[pos] == 0xFF {
            pos += 1;
        }
        let &marker = b.get(pos)?;
        pos += 1;
        match marker {
            0xD9 | 0xDA => break,
            0x00 | 0x01 | 0xD0..=0xD7 => continue,
            _ => {}
        }
        let len = be16(b, pos).ok().filter(|&l| l >= 2)?;
        let d = b.get(pos + 2..pos + len)?;
        match marker {
            0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF if size.is_none() && d.len() >= 5 => {
                let (h, w) = (be16(d, 1).ok()?, be16(d, 3).ok()?);
                size = Some((w as u32, h as u32));
            }
            0xE1 => {
                if let Some(o) = exif_orientation(d) {
                    orientation = o;
                }
            }
            _ => {}
        }
        pos += len;
    }
    let (w, h) = size.filter(|&(w, h)| w > 0 && h > 0)?;
    Some(if orientation >= 5 { (h, w) } else { (w, h) })
}

fn decode_inner(b: &[u8], min_w: usize, min_h: usize) -> Result<Image, ImageError> {
    if b.len() < 4 || b[0] != 0xFF || b[1] != 0xD8 {
        return Err(ImageError::BadSignature);
    }
    let mut dec = Decoder {
        b,
        qt: [[1; 64]; 4],
        dc: [None, None, None, None],
        ac: [None, None, None, None],
        comps: Vec::new(),
        width: 0,
        height: 0,
        hmax: 1,
        vmax: 1,
        mcus_x: 0,
        mcus_y: 0,
        progressive: false,
        restart: 0,
        eobrun: 0,
        adobe: None,
        orientation: 1,
        bs: 8,
        min_w,
        min_h,
        bs_fixed: min_w == 0 && min_h == 0,
        need_hi: [63; 4],
    };
    let mut scans = 0usize;
    let mut pos = 2;
    loop {
        // Find the next marker (tolerating garbage and 0xFF fill bytes).
        while pos < b.len() && b[pos] != 0xFF {
            pos += 1;
        }
        while pos < b.len() && b[pos] == 0xFF {
            pos += 1;
        }
        let Some(&marker) = b.get(pos) else { break };
        pos += 1;
        match marker {
            0xD9 => break,
            0x00 | 0x01 | 0xD0..=0xD7 => continue, // stray stuffing / RST: no length
            _ => {}
        }
        let len = match be16(b, pos) {
            Ok(l) if l >= 2 => l,
            _ => break, // truncated: draw whatever we have
        };
        let seg_end = pos + len;
        if seg_end > b.len() {
            if scans > 0 {
                break;
            }
            return Err(ImageError::Truncated);
        }
        let d = &b[pos + 2..seg_end];
        match marker {
            0xC0 | 0xC1 => dec.sof(d)?,
            0xC2 => {
                dec.progressive = true;
                dec.sof(d)?;
            }
            0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF => return Err(ImageError::Unsupported),
            0xC4 => dec.dht(d)?,
            0xDB => dec.dqt(d)?,
            0xDD => dec.restart = be16(d, 0)?,
            0xE1 => dec.exif(d),
            0xEE => {
                if d.len() >= 12 && &d[..5] == b"Adobe" {
                    dec.adobe = Some(d[11]);
                }
            }
            0xDA => {
                pos = dec.sos(d, seg_end)?;
                scans += 1;
                if !dec.progressive && dec.comps.len() == 1 {
                    break; // a single baseline scan is the whole image
                }
                continue;
            }
            _ => {} // APPn, COM, DNL, ...
        }
        pos = seg_end;
    }
    if scans == 0 || dec.comps.is_empty() {
        return Err(if pos >= b.len() { ImageError::Truncated } else { ImageError::Corrupt });
    }
    Ok(dec.finish())
}
