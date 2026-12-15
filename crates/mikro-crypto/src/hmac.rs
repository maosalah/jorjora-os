//! HMAC (RFC 2104), HKDF (RFC 5869) and PBKDF2 (RFC 8018), generic over
//! [`Digest`]. No allocation.

use crate::sha2::Sha256;
use crate::Digest;

/// Largest supported digest block (SHA-384/512).
const MAX_BLOCK: usize = 128;
/// Largest supported digest output (SHA-512).
pub const MAX_OUT: usize = 64;

/// Keyed HMAC state (inner hash already absorbed `key ^ ipad`).
#[derive(Clone)]
pub struct Hmac<D: Digest> {
    inner: D,
    outer: D,
}

impl<D: Digest> Hmac<D> {
    pub fn new(key: &[u8]) -> Self {
        let mut k = [0u8; MAX_BLOCK];
        if key.len() > D::BLOCK_LEN {
            let mut h = D::new();
            h.update(key);
            h.finish_into(&mut k[..D::OUTPUT_LEN]);
        } else {
            k[..key.len()].copy_from_slice(key);
        }
        let mut pad = [0u8; MAX_BLOCK];
        for i in 0..D::BLOCK_LEN {
            pad[i] = k[i] ^ 0x36;
        }
        let mut inner = D::new();
        inner.update(&pad[..D::BLOCK_LEN]);
        for i in 0..D::BLOCK_LEN {
            pad[i] = k[i] ^ 0x5c;
        }
        let mut outer = D::new();
        outer.update(&pad[..D::BLOCK_LEN]);
        crate::zeroize(&mut k);
        crate::zeroize(&mut pad);
        Hmac { inner, outer }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    /// Write `D::OUTPUT_LEN` bytes of tag into `out`.
    pub fn finish_into(self, out: &mut [u8]) {
        let mut ih = [0u8; MAX_OUT];
        self.inner.finish_into(&mut ih[..D::OUTPUT_LEN]);
        let mut o = self.outer;
        o.update(&ih[..D::OUTPUT_LEN]);
        o.finish_into(out);
    }
}

/// One-shot HMAC, writing `D::OUTPUT_LEN` bytes into `out`.
pub fn hmac<D: Digest>(key: &[u8], data: &[u8], out: &mut [u8]) {
    let mut h = Hmac::<D>::new(key);
    h.update(data);
    h.finish_into(out);
}

/// HMAC-SHA256 of `data` under `key`.
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    hmac::<Sha256>(key, data, &mut out);
    out
}

/// HKDF-Extract: PRK = HMAC(salt, ikm). Writes `D::OUTPUT_LEN` bytes.
pub fn hkdf_extract<D: Digest>(salt: &[u8], ikm: &[u8], prk: &mut [u8]) {
    let zeros = [0u8; MAX_OUT];
    let salt = if salt.is_empty() { &zeros[..D::OUTPUT_LEN] } else { salt };
    hmac::<D>(salt, ikm, prk);
}

/// HKDF-Expand with `info` given as a list of slices (concatenated), so callers
/// such as TLS 1.3's `HKDF-Expand-Label` need no allocation. Returns false if
/// `out` is longer than 255 * HashLen.
pub fn hkdf_expand_parts<D: Digest>(prk: &[u8], info: &[&[u8]], out: &mut [u8]) -> bool {
    if out.len() > 255 * D::OUTPUT_LEN {
        return false;
    }
    let base = Hmac::<D>::new(prk);
    let mut t = [0u8; MAX_OUT];
    let mut t_len = 0;
    let mut counter = 1u8;
    let mut off = 0;
    while off < out.len() {
        let mut h = base.clone();
        h.update(&t[..t_len]);
        for part in info {
            h.update(part);
        }
        h.update(&[counter]);
        h.finish_into(&mut t[..D::OUTPUT_LEN]);
        t_len = D::OUTPUT_LEN;
        let take = (out.len() - off).min(D::OUTPUT_LEN);
        out[off..off + take].copy_from_slice(&t[..take]);
        off += take;
        counter = counter.wrapping_add(1);
    }
    crate::zeroize(&mut t);
    true
}

/// HKDF-Expand (RFC 5869 §2.3).
pub fn hkdf_expand<D: Digest>(prk: &[u8], info: &[u8], out: &mut [u8]) -> bool {
    hkdf_expand_parts::<D>(prk, &[info], out)
}

/// PBKDF2 (RFC 8018 §5.2) with HMAC-`D` as the PRF.
pub fn pbkdf2<D: Digest>(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    let base = Hmac::<D>::new(password);
    let hl = D::OUTPUT_LEN;
    let mut block_idx = 1u32;
    let mut off = 0;
    while off < out.len() {
        let mut u = [0u8; MAX_OUT];
        let mut h = base.clone();
        h.update(salt);
        h.update(&block_idx.to_be_bytes());
        h.finish_into(&mut u[..hl]);
        let mut t = u;
        for _ in 1..iterations {
            let mut h = base.clone();
            h.update(&u[..hl]);
            h.finish_into(&mut u[..hl]);
            for i in 0..hl {
                t[i] ^= u[i];
            }
        }
        let take = (out.len() - off).min(hl);
        out[off..off + take].copy_from_slice(&t[..take]);
        off += take;
        block_idx += 1;
        crate::zeroize(&mut u);
        crate::zeroize(&mut t);
    }
}

/// PBKDF2-HMAC-SHA256.
pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    pbkdf2::<Sha256>(password, salt, iterations, out)
}
