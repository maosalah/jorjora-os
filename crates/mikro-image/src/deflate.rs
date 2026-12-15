//! DEFLATE (RFC 1951) + zlib (RFC 1950) compressor, the counterpart of
//! [`crate::inflate`]. Greedy LZ77 over a 32 KiB window with hash chains, then
//! one dynamic-Huffman block per run of tokens (code lengths limited to 15 bits).
//! Integer-only: the GUI target has no SSE, so floats would be soft-float calls.

use alloc::vec::Vec;

const WINDOW: usize = 1 << 15;
const HASH_BITS: u32 = 15;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
/// Hash-chain probes per position: compression vs speed under emulation.
const MAX_CHAIN: u32 = 48;
/// Stop searching once a match this long is found.
const NICE_LEN: usize = 96;
/// Tokens per DEFLATE block (each block gets its own Huffman tables).
const BLOCK_TOKENS: usize = 1 << 15;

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
const CLEN_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

/// A token: literal byte, or a back-reference (`len` 3..=258, `dist` 1..=32768).
#[derive(Clone, Copy)]
enum Tok {
    Lit(u8),
    Match(u16, u16),
}

struct BitWriter {
    out: Vec<u8>,
    acc: u64,
    n: u32,
}

impl BitWriter {
    fn put(&mut self, v: u32, bits: u32) {
        self.acc |= (v as u64) << self.n;
        self.n += bits;
        while self.n >= 8 {
            self.out.push(self.acc as u8);
            self.acc >>= 8;
            self.n -= 8;
        }
    }
    /// Write a Huffman code (stored MSB-first in `code`, emitted bit-reversed).
    fn code(&mut self, code: u16, len: u8) {
        let rev = (code.reverse_bits() >> (16 - len as u32)) as u32;
        self.put(rev, len as u32);
    }
    fn finish(mut self) -> Vec<u8> {
        if self.n > 0 {
            self.out.push(self.acc as u8);
        }
        self.out
    }
}

/// Huffman code lengths for `freq`, each at most `limit` bits. At least two
/// symbols always get a code so every table is complete (strict inflaters reject
/// incomplete code sets).
fn code_lengths(freq: &[u32], limit: u8) -> Vec<u8> {
    let mut f: Vec<u32> = freq.to_vec();
    let mut used = f.iter().filter(|&&x| x > 0).count();
    let mut k = 0;
    while used < 2 && k < f.len() {
        if f[k] == 0 {
            f[k] = 1;
            used += 1;
        }
        k += 1;
    }
    loop {
        let lens = huffman_lengths(&f);
        if lens.iter().all(|&l| l <= limit) {
            return lens;
        }
        // Flatten the distribution and retry; converges quickly.
        for x in f.iter_mut() {
            if *x > 0 {
                *x = (*x >> 1) | 1;
            }
        }
    }
}

/// Unbounded Huffman code lengths (classic two-smallest merge, O(n²) on ≤ 288
/// symbols).
fn huffman_lengths(freq: &[u32]) -> Vec<u8> {
    // Nodes: leaves 0..n, internal after. parent[] links up to the root.
    let n = freq.len();
    let mut weight: Vec<u64> = Vec::with_capacity(2 * n);
    let mut parent: Vec<usize> = Vec::with_capacity(2 * n);
    let mut alive: Vec<usize> = Vec::new();
    for (i, &w) in freq.iter().enumerate() {
        weight.push(w as u64);
        parent.push(usize::MAX);
        if w > 0 {
            alive.push(i);
        }
    }
    while alive.len() > 1 {
        let (mut a, mut b) = (0usize, 1usize);
        if weight[alive[b]] < weight[alive[a]] {
            core::mem::swap(&mut a, &mut b);
        }
        for k in 2..alive.len() {
            let w = weight[alive[k]];
            if w < weight[alive[a]] {
                b = a;
                a = k;
            } else if w < weight[alive[b]] {
                b = k;
            }
        }
        let (na, nb) = (alive[a], alive[b]);
        let id = weight.len();
        weight.push(weight[na] + weight[nb]);
        parent.push(usize::MAX);
        parent[na] = id;
        parent[nb] = id;
        let (hi, lo) = if a > b { (a, b) } else { (b, a) };
        alive.swap_remove(hi);
        alive[lo] = id;
    }
    let mut lens = alloc::vec![0u8; n];
    for i in 0..n {
        if freq[i] == 0 {
            continue;
        }
        let mut d = 0u32;
        let mut p = parent[i];
        while p != usize::MAX {
            d += 1;
            p = parent[p];
        }
        lens[i] = d.min(255) as u8;
    }
    lens
}

/// Canonical codes (MSB-first) for the given lengths.
fn canonical(lens: &[u8]) -> Vec<u16> {
    let mut count = [0u16; 16];
    for &l in lens {
        count[l as usize] += 1;
    }
    count[0] = 0;
    let mut next = [0u16; 16];
    let mut code = 0u16;
    for bits in 1..16 {
        code = (code + count[bits - 1]) << 1;
        next[bits] = code;
    }
    lens.iter()
        .map(|&l| {
            if l == 0 {
                0
            } else {
                let c = next[l as usize];
                next[l as usize] += 1;
                c
            }
        })
        .collect()
}

fn len_sym(len: usize) -> usize {
    let mut i = 28;
    while LEN_BASE[i] as usize > len {
        i -= 1;
    }
    i
}

fn dist_sym(dist: usize) -> usize {
    let mut i = 29;
    while DIST_BASE[i] as usize > dist {
        i -= 1;
    }
    i
}

fn lz77(data: &[u8]) -> Vec<Tok> {
    let mut toks = Vec::with_capacity(data.len() / 2 + 16);
    let mut head = alloc::vec![u32::MAX; 1 << HASH_BITS];
    let mut prev = alloc::vec![u32::MAX; WINDOW];
    let hash = |p: usize| -> usize {
        let v = (data[p] as u32) | (data[p + 1] as u32) << 8 | (data[p + 2] as u32) << 16;
        (v.wrapping_mul(0x9E37_79B1) >> (32 - HASH_BITS)) as usize
    };
    let insert = |p: usize, head: &mut Vec<u32>, prev: &mut Vec<u32>| {
        if p + MIN_MATCH <= data.len() {
            let h = hash(p);
            prev[p & (WINDOW - 1)] = head[h];
            head[h] = p as u32;
        }
    };
    let mut i = 0usize;
    while i < data.len() {
        let mut best_len = 0usize;
        let mut best_dist = 0usize;
        if i + MIN_MATCH <= data.len() {
            let max_len = (data.len() - i).min(MAX_MATCH);
            let mut cand = head[hash(i)];
            let mut chain = MAX_CHAIN;
            while cand != u32::MAX && chain > 0 {
                let c = cand as usize;
                if c >= i || i - c > WINDOW - 1 {
                    break;
                }
                // Cheap reject: the byte that would extend the best match.
                if data[c + best_len.min(max_len - 1)] == data[i + best_len.min(max_len - 1)] {
                    let mut l = 0;
                    while l < max_len && data[c + l] == data[i + l] {
                        l += 1;
                    }
                    if l > best_len {
                        best_len = l;
                        best_dist = i - c;
                        if l >= NICE_LEN || l == max_len {
                            break;
                        }
                    }
                }
                let nxt = prev[c & (WINDOW - 1)];
                if nxt != u32::MAX && nxt as usize >= c {
                    break; // stale ring entry
                }
                cand = nxt;
                chain -= 1;
            }
        }
        if best_len >= MIN_MATCH {
            toks.push(Tok::Match(best_len as u16, best_dist as u16));
            for p in i..i + best_len {
                insert(p, &mut head, &mut prev);
            }
            i += best_len;
        } else {
            toks.push(Tok::Lit(data[i]));
            insert(i, &mut head, &mut prev);
            i += 1;
        }
    }
    toks
}

fn write_block(bw: &mut BitWriter, toks: &[Tok], last: bool) {
    let mut lfreq = [0u32; 286];
    let mut dfreq = [0u32; 30];
    for t in toks {
        match *t {
            Tok::Lit(b) => lfreq[b as usize] += 1,
            Tok::Match(l, d) => {
                lfreq[257 + len_sym(l as usize)] += 1;
                dfreq[dist_sym(d as usize)] += 1;
            }
        }
    }
    lfreq[256] = 1;
    let llen = code_lengths(&lfreq, 15);
    let dlen = code_lengths(&dfreq, 15);
    let lcode = canonical(&llen);
    let dcode = canonical(&dlen);

    let mut hlit = 286;
    while hlit > 257 && llen[hlit - 1] == 0 {
        hlit -= 1;
    }
    let mut hdist = 30;
    while hdist > 1 && dlen[hdist - 1] == 0 {
        hdist -= 1;
    }
    // Run-length encode the concatenated code lengths with symbols 16/17/18.
    let mut all: Vec<u8> = Vec::with_capacity(hlit + hdist);
    all.extend_from_slice(&llen[..hlit]);
    all.extend_from_slice(&dlen[..hdist]);
    let mut rle: Vec<(u8, u8)> = Vec::new(); // (symbol, extra bits value)
    let mut i = 0;
    while i < all.len() {
        let v = all[i];
        let mut run = 1;
        while i + run < all.len() && all[i + run] == v {
            run += 1;
        }
        let mut left = run;
        if v == 0 {
            while left >= 11 {
                let n = left.min(138);
                rle.push((18, (n - 11) as u8));
                left -= n;
            }
            if left >= 3 {
                rle.push((17, (left - 3) as u8));
                left = 0;
            }
        } else {
            rle.push((v, 0));
            left -= 1;
            while left >= 3 {
                let n = left.min(6);
                rle.push((16, (n - 3) as u8));
                left -= n;
            }
        }
        for _ in 0..left {
            rle.push((v, 0));
        }
        i += run;
    }
    let mut cfreq = [0u32; 19];
    for &(s, _) in &rle {
        cfreq[s as usize] += 1;
    }
    let clen = code_lengths(&cfreq, 7);
    let ccode = canonical(&clen);
    let mut hclen = 19;
    while hclen > 4 && clen[CLEN_ORDER[hclen - 1]] == 0 {
        hclen -= 1;
    }

    bw.put(last as u32, 1);
    bw.put(2, 2);
    bw.put((hlit - 257) as u32, 5);
    bw.put((hdist - 1) as u32, 5);
    bw.put((hclen - 4) as u32, 4);
    for &o in &CLEN_ORDER[..hclen] {
        bw.put(clen[o] as u32, 3);
    }
    for &(s, e) in &rle {
        bw.code(ccode[s as usize], clen[s as usize]);
        match s {
            16 => bw.put(e as u32, 2),
            17 => bw.put(e as u32, 3),
            18 => bw.put(e as u32, 7),
            _ => {}
        }
    }
    for t in toks {
        match *t {
            Tok::Lit(b) => bw.code(lcode[b as usize], llen[b as usize]),
            Tok::Match(l, d) => {
                let ls = len_sym(l as usize);
                bw.code(lcode[257 + ls], llen[257 + ls]);
                bw.put((l - LEN_BASE[ls]) as u32, LEN_EXTRA[ls] as u32);
                let ds = dist_sym(d as usize);
                bw.code(dcode[ds], dlen[ds]);
                bw.put((d - DIST_BASE[ds]) as u32, DIST_EXTRA[ds] as u32);
            }
        }
    }
    bw.code(lcode[256], llen[256]);
}

/// Compress `data` to a raw DEFLATE stream.
pub fn deflate(data: &[u8]) -> Vec<u8> {
    let toks = lz77(data);
    let mut bw = BitWriter { out: Vec::with_capacity(data.len() / 3 + 64), acc: 0, n: 0 };
    if toks.is_empty() {
        write_block(&mut bw, &[], true);
    } else {
        let nblocks = (toks.len() + BLOCK_TOKENS - 1) / BLOCK_TOKENS;
        for (k, chunk) in toks.chunks(BLOCK_TOKENS).enumerate() {
            write_block(&mut bw, chunk, k + 1 == nblocks);
        }
    }
    bw.finish()
}

/// Compress `data` as non-final DEFLATE blocks ending on a byte boundary (a
/// "sync flush": an empty stored block), for streaming encoders. Segments
/// concatenated in order, followed by [`DEFLATE_END`], form one valid DEFLATE
/// stream. (Matches never reach back into earlier segments.)
pub fn deflate_segment(data: &[u8]) -> Vec<u8> {
    let toks = lz77(data);
    let mut bw = BitWriter { out: Vec::with_capacity(data.len() / 3 + 16), acc: 0, n: 0 };
    for chunk in toks.chunks(BLOCK_TOKENS) {
        write_block(&mut bw, chunk, false);
    }
    // Empty stored block: BFINAL=0, BTYPE=00, pad to a byte, LEN=0, NLEN=!0.
    bw.put(0, 3);
    let mut out = bw.finish();
    out.extend_from_slice(&[0x00, 0x00, 0xFF, 0xFF]);
    out
}

/// The byte-aligned final (empty, stored) block that ends a stream built from
/// [`deflate_segment`]s.
pub const DEFLATE_END: [u8; 5] = [0x01, 0x00, 0x00, 0xFF, 0xFF];

/// Continue an Adler-32 checksum (`adler32_update(1, x)` == `adler32(x)`).
pub fn adler32_update(adler: u32, data: &[u8]) -> u32 {
    let (mut a, mut b) = (adler & 0xFFFF, adler >> 16);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

pub fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for chunk in data.chunks(5552) {
        for &x in chunk {
            a += x as u32;
            b += a;
        }
        a %= 65521;
        b %= 65521;
    }
    (b << 16) | a
}

const fn crc_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    let mut n = 0;
    while n < 256 {
        let mut c = n as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
            k += 1;
        }
        t[n] = c;
        n += 1;
    }
    t
}
static CRC_TABLE: [u32; 256] = crc_table();

/// CRC-32 (IEEE, as used by PNG and zip).
pub fn crc32(data: &[u8]) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for &b in data {
        c = CRC_TABLE[((c ^ b as u32) & 0xff) as usize] ^ (c >> 8);
    }
    c ^ 0xFFFF_FFFF
}

/// Compress `data` to a zlib stream (header + DEFLATE + Adler-32).
pub fn zlib_compress(data: &[u8]) -> Vec<u8> {
    let mut out = alloc::vec![0x78, 0x9C];
    out.extend_from_slice(&deflate(data));
    out.extend_from_slice(&adler32(data).to_be_bytes());
    out
}
