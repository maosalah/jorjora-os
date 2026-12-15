//! DEFLATE decompression (RFC 1951) — stored, fixed- and dynamic-Huffman blocks.
//! A real implementation (no external crate) used by the PNG decoder: canonical
//! Huffman decoding with a 10-bit lookahead table, and an optional output cap
//! so a hostile stream can't balloon memory ("zip bomb").

use alloc::vec::Vec;

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    bitbuf: u64,
    bitcnt: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        BitReader { data, pos: 0, bitbuf: 0, bitcnt: 0 }
    }
    /// Top up to ≥ 32 buffered bits where the input allows.
    #[inline]
    fn refill(&mut self) {
        while self.bitcnt <= 56 {
            let Some(&byte) = self.data.get(self.pos) else { return };
            self.pos += 1;
            self.bitbuf |= (byte as u64) << self.bitcnt;
            self.bitcnt += 8;
        }
    }
    /// Read `n` bits (LSB-first), 0..=24.
    #[inline]
    fn bits(&mut self, n: u32) -> Result<u32, ()> {
        if self.bitcnt < n {
            self.refill();
            if self.bitcnt < n {
                return Err(());
            }
        }
        let val = (self.bitbuf & ((1u64 << n) - 1)) as u32;
        self.bitbuf >>= n;
        self.bitcnt -= n;
        Ok(val)
    }
    /// Discard bits up to the next byte boundary and rewind any whole bytes
    /// still buffered, so `pos` is the next unread byte.
    fn align(&mut self) {
        let drop = self.bitcnt % 8;
        self.bitbuf >>= drop;
        self.bitcnt -= drop;
        self.pos -= (self.bitcnt / 8) as usize;
        self.bitbuf = 0;
        self.bitcnt = 0;
    }
}

const FAST: u32 = 10;

/// Canonical Huffman decoder built from per-symbol code lengths.
struct Huff {
    /// Indexed by the next FAST input bits: `len << 9 | symbol`, 0 = slow path.
    fast: Vec<u16>,
    counts: [u16; 16],
    symbols: Vec<u16>,
}

impl Huff {
    fn build(lengths: &[u8]) -> Huff {
        let mut counts = [0u16; 16];
        for &l in lengths {
            counts[(l & 15) as usize] += 1;
        }
        counts[0] = 0;
        let mut offs = [0u16; 16];
        for i in 1..15 {
            offs[i + 1] = offs[i] + counts[i];
        }
        let mut symbols = alloc::vec![0u16; lengths.len()];
        for (sym, &l) in lengths.iter().enumerate() {
            let l = (l & 15) as usize;
            if l != 0 {
                symbols[offs[l] as usize] = sym as u16;
                offs[l] += 1;
            }
        }
        // Fast table: walk the canonical codes of length ≤ FAST, bit-reversed.
        let mut fast = alloc::vec![0u16; 1 << FAST];
        let mut code = 0u32;
        let mut idx = 0usize;
        for len in 1..=FAST as usize {
            for _ in 0..counts[len] {
                if code >= (1 << len) {
                    return Huff { fast, counts, symbols }; // over-subscribed: slow path errors
                }
                let rev = (code.reverse_bits() >> (32 - len)) as usize;
                let entry = (len as u16) << 9 | symbols[idx];
                let mut r = rev;
                while r < (1 << FAST) {
                    fast[r] = entry;
                    r += 1 << len;
                }
                code += 1;
                idx += 1;
            }
            code <<= 1;
        }
        Huff { fast, counts, symbols }
    }

    #[inline]
    fn decode(&self, br: &mut BitReader) -> Result<u16, ()> {
        if br.bitcnt < 16 {
            br.refill();
        }
        let e = self.fast[(br.bitbuf & ((1 << FAST) - 1)) as usize];
        if e != 0 && (e >> 9) as u32 <= br.bitcnt {
            let len = (e >> 9) as u32;
            br.bitbuf >>= len;
            br.bitcnt -= len;
            return Ok(e & 0x1ff);
        }
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..=15 {
            code |= br.bits(1)? as i32;
            let count = self.counts[len] as i32;
            if code - first < count {
                return self.symbols.get((index + (code - first)) as usize).copied().ok_or(());
            }
            index += count;
            first += count;
            first <<= 1;
            code <<= 1;
        }
        Err(())
    }
}

const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13,
];
const CLEN_ORDER: [usize; 19] =
    [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

fn fixed_trees() -> (Huff, Huff) {
    let mut lit = [0u8; 288];
    for (i, l) in lit.iter_mut().enumerate() {
        *l = match i {
            0..=143 => 8,
            144..=255 => 9,
            256..=279 => 7,
            _ => 8,
        };
    }
    let dist = [5u8; 30];
    (Huff::build(&lit), Huff::build(&dist))
}

fn dynamic_trees(br: &mut BitReader) -> Result<(Huff, Huff), ()> {
    let hlit = br.bits(5)? as usize + 257;
    let hdist = br.bits(5)? as usize + 1;
    let hclen = br.bits(4)? as usize + 4;
    if hlit > 286 || hdist > 30 {
        return Err(());
    }
    let mut clen = [0u8; 19];
    for &o in &CLEN_ORDER[..hclen] {
        clen[o] = br.bits(3)? as u8;
    }
    let clh = Huff::build(&clen);
    let mut lengths = alloc::vec![0u8; hlit + hdist];
    let mut i = 0;
    while i < lengths.len() {
        let sym = clh.decode(br)?;
        let (val, rep) = match sym {
            0..=15 => (sym as u8, 1),
            16 => {
                if i == 0 {
                    return Err(());
                }
                (lengths[i - 1], br.bits(2)? as usize + 3)
            }
            17 => (0, br.bits(3)? as usize + 3),
            18 => (0, br.bits(7)? as usize + 11),
            _ => return Err(()),
        };
        if i + rep > lengths.len() {
            return Err(());
        }
        lengths[i..i + rep].fill(val);
        i += rep;
    }
    if lengths[256] == 0 {
        return Err(()); // no end-of-block code
    }
    Ok((Huff::build(&lengths[..hlit]), Huff::build(&lengths[hlit..])))
}

fn inflate_block(br: &mut BitReader, lit: &Huff, dist: &Huff, out: &mut Vec<u8>, limit: usize) -> Result<(), ()> {
    loop {
        let sym = lit.decode(br)?;
        if sym < 256 {
            if out.len() >= limit {
                return Err(());
            }
            out.push(sym as u8);
        } else if sym == 256 {
            return Ok(());
        } else {
            let li = (sym - 257) as usize;
            if li >= 29 {
                return Err(());
            }
            let len = LEN_BASE[li] as usize + br.bits(LEN_EXTRA[li] as u32)? as usize;
            let dsym = dist.decode(br)? as usize;
            if dsym >= 30 {
                return Err(());
            }
            let distance = DIST_BASE[dsym] as usize + br.bits(DIST_EXTRA[dsym] as u32)? as usize;
            if distance > out.len() || out.len() + len > limit {
                return Err(());
            }
            let start = out.len() - distance;
            if distance >= len {
                out.extend_from_within(start..start + len);
            } else {
                for k in 0..len {
                    let byte = out[start + k];
                    out.push(byte);
                }
            }
        }
    }
}

fn inflate_into(data: &[u8], limit: usize, out: &mut Vec<u8>) -> Result<(), ()> {
    let mut br = BitReader::new(data);
    loop {
        let bfinal = br.bits(1)?;
        let btype = br.bits(2)?;
        match btype {
            0 => {
                br.align();
                let hdr = br.data.get(br.pos..br.pos + 4).ok_or(())?;
                let len = u16::from_le_bytes([hdr[0], hdr[1]]) as usize;
                let nlen = u16::from_le_bytes([hdr[2], hdr[3]]) as usize;
                if len != !nlen & 0xffff {
                    return Err(());
                }
                br.pos += 4;
                let body = br.data.get(br.pos..br.pos + len).ok_or(())?;
                if out.len() + len > limit {
                    return Err(());
                }
                out.extend_from_slice(body);
                br.pos += len;
            }
            1 => {
                let (lit, dist) = fixed_trees();
                inflate_block(&mut br, &lit, &dist, out, limit)?;
            }
            2 => {
                let (lit, dist) = dynamic_trees(&mut br)?;
                inflate_block(&mut br, &lit, &dist, out, limit)?;
            }
            _ => return Err(()),
        }
        if bfinal == 1 {
            return Ok(());
        }
    }
}

/// Inflate a raw DEFLATE stream, failing if the output would exceed `limit`.
pub fn inflate_limited(data: &[u8], limit: usize) -> Result<Vec<u8>, ()> {
    let mut out = Vec::new();
    inflate_into(data, limit, &mut out)?;
    Ok(out)
}

/// Inflate a raw DEFLATE stream into a byte vector.
pub fn inflate(data: &[u8]) -> Result<Vec<u8>, ()> {
    inflate_limited(data, usize::MAX)
}

/// Inflate a zlib stream (RFC 1950) with an output cap.
pub fn zlib_inflate_limited(data: &[u8], limit: usize) -> Result<Vec<u8>, ()> {
    if data.len() < 6 || data[0] & 0x0f != 8 {
        return Err(());
    }
    let fdict = (data[1] & 0x20) != 0;
    let start = if fdict { 6 } else { 2 };
    inflate_limited(&data[start..], limit)
}

/// Inflate as much of a zlib stream as possible (at most `limit` bytes).
/// Returns the output and whether the stream decoded cleanly; a truncated or
/// corrupt stream still yields everything before the damage.
pub fn zlib_inflate_partial(data: &[u8], limit: usize) -> (Vec<u8>, bool) {
    let mut out = Vec::new();
    if data.len() < 2 || data[0] & 0x0f != 8 {
        return (out, false);
    }
    let start = if (data[1] & 0x20) != 0 { 6 } else { 2 };
    let ok = inflate_into(data.get(start..).unwrap_or(&[]), limit, &mut out).is_ok();
    (out, ok)
}

/// Inflate a zlib stream (RFC 1950): 2-byte header + DEFLATE + Adler-32. Skips
/// the header (and optional preset dictionary) and inflates the body.
pub fn zlib_inflate(data: &[u8]) -> Result<Vec<u8>, ()> {
    zlib_inflate_limited(data, usize::MAX)
}
