//! PNG decoder + encoder. Decodes every standard format: colour types 0/2/3/4/6
//! at bit depths 1/2/4/8/16, palette + tRNS transparency, Adam7 interlacing,
//! all five filters. Hostile-input safe: chunk bounds are checked, sizes are
//! capped, decompression is bounded by the expected size, and a truncated file
//! still shows the rows that arrived. CRCs are not verified.

use alloc::vec::Vec;

use super::{deflate, inflate};
use super::{Image, ImageError};

const MAX_DIM: u32 = 16384;
const MAX_PIXELS: u64 = 50 << 20;

#[inline]
fn u32be(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

#[inline]
fn paeth(a: i32, b: i32, c: i32) -> i32 {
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

/// Adam7 passes: (x0, y0, dx, dy).
const ADAM7: [(u32, u32, u32, u32); 7] =
    [(0, 0, 8, 8), (4, 0, 8, 8), (0, 4, 4, 8), (2, 0, 4, 4), (0, 2, 2, 4), (1, 0, 2, 2), (0, 1, 1, 2)];

struct Format {
    color: u8,
    depth: u8,
    channels: usize,
    palette: Vec<u32>,
    /// tRNS colour key for gray / RGB images (16-bit-wide samples).
    key: Option<[u16; 3]>,
}

impl Format {
    /// Bytes per complete pixel for filtering (at least 1).
    fn filter_bpp(&self) -> usize {
        ((self.channels * self.depth as usize) / 8).max(1)
    }
    fn stride(&self, w: u32) -> usize {
        (w as usize * self.channels * self.depth as usize + 7) / 8
    }
    /// Sample `i` (counted in samples, not pixels) of an unfiltered row, at full depth.
    #[inline]
    fn sample(&self, row: &[u8], i: usize) -> u16 {
        match self.depth {
            8 => row[i] as u16,
            16 => (row[2 * i] as u16) << 8 | row[2 * i + 1] as u16,
            d => {
                let bit = i * d as usize;
                let shift = 8 - d as usize - bit % 8;
                ((row[bit / 8] >> shift) as u16) & ((1 << d) - 1)
            }
        }
    }
    /// Scale a sample to 8 bits.
    #[inline]
    fn to8(&self, v: u16) -> u32 {
        match self.depth {
            16 => (v as u32 * 255 + 32767) / 65535,
            8 => v as u32,
            d => v as u32 * 255 / ((1u32 << d) - 1),
        }
    }
    fn pixel(&self, row: &[u8], x: usize) -> u32 {
        let c = self.channels;
        let s = |k: usize| self.sample(row, x * c + k);
        match self.color {
            0 => {
                let v = s(0);
                let g = self.to8(v);
                let a = if self.key.map_or(false, |k| k[0] == v) { 0 } else { 0xff };
                a << 24 | g << 16 | g << 8 | g
            }
            2 => {
                let (r, g, b) = (s(0), s(1), s(2));
                let a = if self.key == Some([r, g, b]) { 0 } else { 0xff };
                a << 24 | self.to8(r) << 16 | self.to8(g) << 8 | self.to8(b)
            }
            3 => self.palette.get(s(0) as usize).copied().unwrap_or(0xff00_0000),
            4 => {
                let g = self.to8(s(0));
                self.to8(s(1)) << 24 | g << 16 | g << 8 | g
            }
            _ => self.to8(s(3)) << 24 | self.to8(s(0)) << 16 | self.to8(s(1)) << 8 | self.to8(s(2)),
        }
    }
}

/// Undo the row filter in place. `prev` is the previous unfiltered row (zeros
/// for the first row of a pass).
fn unfilter(filter: u8, row: &mut [u8], prev: &[u8], bpp: usize) -> Result<(), ImageError> {
    let n = row.len();
    match filter {
        0 => {}
        1 => {
            for i in bpp..n {
                row[i] = row[i].wrapping_add(row[i - bpp]);
            }
        }
        2 => {
            for i in 0..n {
                row[i] = row[i].wrapping_add(prev[i]);
            }
        }
        3 => {
            for i in 0..n {
                let a = if i >= bpp { row[i - bpp] as u16 } else { 0 };
                row[i] = row[i].wrapping_add(((a + prev[i] as u16) / 2) as u8);
            }
        }
        4 => {
            for i in 0..n {
                let (a, c) = if i >= bpp { (row[i - bpp] as i32, prev[i - bpp] as i32) } else { (0, 0) };
                row[i] = row[i].wrapping_add(paeth(a, prev[i] as i32, c) as u8);
            }
        }
        _ => return Err(ImageError::Corrupt),
    }
    Ok(())
}

pub fn decode(b: &[u8]) -> Result<Image, ImageError> {
    if b.len() < 8 || &b[..8] != b"\x89PNG\r\n\x1a\n" {
        return Err(ImageError::BadSignature);
    }
    let mut pos = 8;
    let mut ihdr: Option<[u8; 13]> = None;
    let mut palette: Vec<u32> = Vec::new();
    let mut trns: Vec<u8> = Vec::new();
    let mut idat: Vec<u8> = Vec::new();
    let mut truncated = false;

    while pos + 8 <= b.len() {
        let len = u32be(b, pos) as usize;
        let typ = &b[pos + 4..pos + 8];
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(len);
        if data_end > b.len() {
            // Keep a partial IDAT; anything else cut off is just dropped.
            if typ == b"IDAT" {
                idat.extend_from_slice(&b[data_start..]);
            }
            truncated = true;
            break;
        }
        let data = &b[data_start..data_end];
        match typ {
            b"IHDR" => {
                if len < 13 {
                    return Err(ImageError::Corrupt);
                }
                let mut h = [0u8; 13];
                h.copy_from_slice(&data[..13]);
                ihdr = Some(h);
            }
            b"PLTE" => {
                palette = data
                    .chunks_exact(3)
                    .take(256)
                    .map(|c| 0xff00_0000 | (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32)
                    .collect();
            }
            b"tRNS" => trns = data.to_vec(),
            b"IDAT" => idat.extend_from_slice(data),
            b"IEND" => break,
            _ => {}
        }
        pos = data_end.saturating_add(4); // skip CRC
    }

    let Some(h) = ihdr else { return Err(ImageError::Truncated) };
    let (w, ht) = (u32be(&h, 0), u32be(&h, 4));
    let (depth, color, interlace) = (h[8], h[9], h[12]);
    if w == 0 || ht == 0 || w > MAX_DIM || ht > MAX_DIM || w as u64 * ht as u64 > MAX_PIXELS {
        return Err(ImageError::Corrupt);
    }
    let channels = match (color, depth) {
        (0, 1 | 2 | 4 | 8 | 16) => 1,
        (3, 1 | 2 | 4 | 8) => 1,
        (2, 8 | 16) => 3,
        (4, 8 | 16) => 2,
        (6, 8 | 16) => 4,
        _ => return Err(ImageError::Unsupported),
    };
    if interlace > 1 {
        return Err(ImageError::Unsupported);
    }
    if color == 3 {
        if palette.is_empty() {
            return Err(ImageError::Corrupt);
        }
        for (p, &a) in palette.iter_mut().zip(trns.iter()) {
            *p = (*p & 0x00ff_ffff) | (a as u32) << 24;
        }
    }
    let rd = |i: usize| trns.get(2 * i..2 * i + 2).map(|s| (s[0] as u16) << 8 | s[1] as u16);
    let key = match color {
        0 => rd(0).map(|g| [g, 0, 0]),
        2 => match (rd(0), rd(1), rd(2)) {
            (Some(r), Some(g), Some(b)) => Some([r, g, b]),
            _ => None,
        },
        _ => None,
    };
    let fmt = Format { color, depth, channels, palette, key };

    // Sub-images to decode: the whole image, or the 7 Adam7 passes.
    let passes: Vec<(u32, u32, u32, u32, u32, u32)> = if interlace == 0 {
        alloc::vec![(0, 0, 1, 1, w, ht)]
    } else {
        ADAM7
            .iter()
            .map(|&(x0, y0, dx, dy)| {
                let pw = if w > x0 { (w - x0 + dx - 1) / dx } else { 0 };
                let ph = if ht > y0 { (ht - y0 + dy - 1) / dy } else { 0 };
                (x0, y0, dx, dy, pw, ph)
            })
            .filter(|p| p.4 > 0 && p.5 > 0)
            .collect()
    };
    let expected: usize = passes.iter().map(|p| (fmt.stride(p.4) + 1) * p.5 as usize).sum();

    let (raw, _clean) = inflate::zlib_inflate_partial(&idat, expected);
    let first_row = passes.first().map_or(0, |p| fmt.stride(p.4) + 1);
    if raw.len() < first_row {
        return Err(if truncated || raw.len() < expected { ImageError::Truncated } else { ImageError::Corrupt });
    }

    let mut img = Image::new(w, ht);
    let bpp = fmt.filter_bpp();
    let mut rp = 0usize;
    'passes: for &(x0, y0, dx, dy, pw, ph) in &passes {
        let stride = fmt.stride(pw);
        let mut prev = alloc::vec![0u8; stride];
        let mut row = alloc::vec![0u8; stride];
        for j in 0..ph {
            if rp + 1 + stride > raw.len() {
                break 'passes; // truncated: keep the rows we have
            }
            let filter = raw[rp];
            row.copy_from_slice(&raw[rp + 1..rp + 1 + stride]);
            rp += 1 + stride;
            unfilter(filter, &mut row, &prev, bpp)?;
            let y = y0 + j * dy;
            let out = &mut img.px[(y * w) as usize..((y + 1) * w) as usize];
            for i in 0..pw as usize {
                out[(x0 + i as u32 * dx) as usize] = fmt.pixel(&row, i);
            }
            core::mem::swap(&mut prev, &mut row);
        }
    }
    Ok(img)
}

fn put_chunk(out: &mut Vec<u8>, typ: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    let start = out.len();
    out.extend_from_slice(typ);
    out.extend_from_slice(data);
    let crc = deflate::crc32(&out[start..]);
    out.extend_from_slice(&crc.to_be_bytes());
}

/// Encode as an 8-bit PNG: RGBA, or RGB when every pixel is opaque. Each row
/// gets the filter with the smallest sum of absolute residuals (the libpng
/// heuristic), then the whole stream is DEFLATE-compressed.
pub fn encode(img: &Image) -> Vec<u8> {
    let (w, h) = (img.w as usize, img.h as usize);
    let n = (w * h).min(img.px.len());
    let opaque = img.px[..n].iter().all(|&p| p >> 24 == 0xff);
    let bpp = if opaque { 3 } else { 4 };
    let stride = w * bpp;

    let mut raw: Vec<u8> = Vec::with_capacity((stride + 1) * h);
    let mut prev = alloc::vec![0u8; stride];
    let mut cur = alloc::vec![0u8; stride];
    let mut cand = alloc::vec![0u8; stride];
    let mut best = alloc::vec![0u8; stride];
    for y in 0..h {
        for x in 0..w {
            let p = img.px.get(y * w + x).copied().unwrap_or(0);
            let o = x * bpp;
            cur[o] = (p >> 16) as u8;
            cur[o + 1] = (p >> 8) as u8;
            cur[o + 2] = p as u8;
            if bpp == 4 {
                cur[o + 3] = (p >> 24) as u8;
            }
        }
        let mut best_f = 0u8;
        let mut best_cost = u64::MAX;
        for f in 0..5u8 {
            let mut cost = 0u64;
            for i in 0..stride {
                let a = if i >= bpp { cur[i - bpp] as i32 } else { 0 };
                let b = prev[i] as i32;
                let c = if i >= bpp { prev[i - bpp] as i32 } else { 0 };
                let pred = match f {
                    0 => 0,
                    1 => a,
                    2 => b,
                    3 => (a + b) >> 1,
                    _ => paeth(a, b, c),
                };
                let v = (cur[i] as i32 - pred) as u8;
                cand[i] = v;
                cost += (v as i8).unsigned_abs() as u64;
            }
            if cost < best_cost {
                best_cost = cost;
                best_f = f;
                core::mem::swap(&mut best, &mut cand);
            }
        }
        raw.push(best_f);
        raw.extend_from_slice(&best);
        core::mem::swap(&mut prev, &mut cur);
    }

    let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
    let mut ihdr = [0u8; 13];
    ihdr[0..4].copy_from_slice(&img.w.to_be_bytes());
    ihdr[4..8].copy_from_slice(&img.h.to_be_bytes());
    ihdr[8] = 8;
    ihdr[9] = if opaque { 2 } else { 6 };
    put_chunk(&mut out, b"IHDR", &ihdr);
    let z = deflate::zlib_compress(&raw);
    for part in z.chunks(1 << 20) {
        put_chunk(&mut out, b"IDAT", part);
    }
    put_chunk(&mut out, b"IEND", &[]);
    out
}

/// Pack row `y` of `px` (`w` pixels, 0xAARRGGBB) into `cur` as RGB / RGBA.
fn pack_row(px: &[u32], w: usize, y: usize, bpp: usize, cur: &mut [u8]) {
    for x in 0..w {
        let p = px.get(y * w + x).copied().unwrap_or(0);
        let o = x * bpp;
        cur[o] = (p >> 16) as u8;
        cur[o + 1] = (p >> 8) as u8;
        cur[o + 2] = p as u8;
        if bpp == 4 {
            cur[o + 3] = (p >> 24) as u8;
        }
    }
}

/// Pick the filter with the smallest residual sum for `cur` (given `prev`),
/// leaving the filtered bytes in `best`. Returns the filter type.
fn filter_row(cur: &[u8], prev: &[u8], bpp: usize, cand: &mut Vec<u8>, best: &mut Vec<u8>) -> u8 {
    let stride = cur.len();
    let mut best_f = 0u8;
    let mut best_cost = u64::MAX;
    for f in 0..5u8 {
        let mut cost = 0u64;
        for i in 0..stride {
            let a = if i >= bpp { cur[i - bpp] as i32 } else { 0 };
            let b = prev[i] as i32;
            let c = if i >= bpp { prev[i - bpp] as i32 } else { 0 };
            let pred = match f {
                0 => 0,
                1 => a,
                2 => b,
                3 => (a + b) >> 1,
                _ => paeth(a, b, c),
            };
            let v = (cur[i] as i32 - pred) as u8;
            cand[i] = v;
            cost += (v as i8).unsigned_abs() as u64;
        }
        if cost < best_cost {
            best_cost = cost;
            best_f = f;
            core::mem::swap(best, cand);
        }
    }
    best_f
}

/// Incremental PNG encoder: the same output format as [`encode`] (RGB or
/// RGBA, per-row adaptive filters, DEFLATE), but produced a band of rows at a
/// time so a caller with a frame budget (the compositor) can spread the work
/// over many frames. Each band is compressed as its own sync-flushed DEFLATE
/// segment.
pub struct Encoder {
    w: usize,
    h: usize,
    bpp: usize,
    y: usize,
    prev: Vec<u8>,
    cur: Vec<u8>,
    cand: Vec<u8>,
    best: Vec<u8>,
    raw: Vec<u8>,
    z: Vec<u8>,
    adler: u32,
}

impl Encoder {
    /// An encoder for a `w`×`h` image; `opaque` writes RGB (alpha ignored),
    /// otherwise RGBA.
    pub fn new(w: u32, h: u32, opaque: bool) -> Encoder {
        let bpp = if opaque { 3 } else { 4 };
        let stride = w as usize * bpp;
        Encoder {
            w: w as usize,
            h: h as usize,
            bpp,
            y: 0,
            prev: alloc::vec![0u8; stride],
            cur: alloc::vec![0u8; stride],
            cand: alloc::vec![0u8; stride],
            best: alloc::vec![0u8; stride],
            raw: Vec::new(),
            z: alloc::vec![0x78, 0x9C],
            adler: 1,
        }
    }

    /// Encode up to `rows` more rows of `px` (the whole `w`×`h` image, row
    /// major). Returns true once every row is done.
    pub fn step(&mut self, px: &[u32], rows: usize) -> bool {
        let end = (self.y + rows.max(1)).min(self.h);
        self.raw.clear();
        while self.y < end {
            pack_row(px, self.w, self.y, self.bpp, &mut self.cur);
            let f = filter_row(&self.cur, &self.prev, self.bpp, &mut self.cand, &mut self.best);
            self.raw.push(f);
            self.raw.extend_from_slice(&self.best);
            core::mem::swap(&mut self.prev, &mut self.cur);
            self.y += 1;
        }
        if !self.raw.is_empty() {
            self.adler = deflate::adler32_update(self.adler, &self.raw);
            let seg = deflate::deflate_segment(&self.raw);
            self.z.extend_from_slice(&seg);
        }
        self.done()
    }

    pub fn done(&self) -> bool {
        self.y >= self.h
    }

    /// Rows encoded so far.
    pub fn rows_done(&self) -> usize {
        self.y
    }

    /// The finished PNG file (encodes any remaining rows first).
    pub fn finish(mut self, px: &[u32]) -> Vec<u8> {
        while !self.done() {
            self.step(px, 64);
        }
        let mut z = core::mem::take(&mut self.z);
        z.extend_from_slice(&deflate::DEFLATE_END);
        z.extend_from_slice(&self.adler.to_be_bytes());
        let mut out = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut ihdr = [0u8; 13];
        ihdr[0..4].copy_from_slice(&(self.w as u32).to_be_bytes());
        ihdr[4..8].copy_from_slice(&(self.h as u32).to_be_bytes());
        ihdr[8] = 8;
        ihdr[9] = if self.bpp == 3 { 2 } else { 6 };
        put_chunk(&mut out, b"IHDR", &ihdr);
        for part in z.chunks(1 << 20) {
            put_chunk(&mut out, b"IDAT", part);
        }
        put_chunk(&mut out, b"IEND", &[]);
        out
    }
}
