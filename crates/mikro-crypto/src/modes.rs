//! AES modes: GCM (NIST SP 800-38D, 96-bit nonces) and XTS (IEEE 1619).
//!
//! GHASH multiplication is a branch-free shift-and-add over GF(2^128) (masks
//! instead of conditionals, no tables), so GCM stays constant-time.

use crate::aes::Aes;

/// Constant-time GF(2^128) multiply in GCM's bit-reflected convention.
fn gf_mul(x: u128, y: u128) -> u128 {
    const R: u128 = 0xE1 << 120;
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        let bit = (x >> (127 - i)) & 1;
        z ^= v & 0u128.wrapping_sub(bit);
        let lsb = v & 1;
        v = (v >> 1) ^ (R & 0u128.wrapping_sub(lsb));
    }
    z
}

struct Ghash {
    h: u128,
    acc: u128,
}

impl Ghash {
    fn absorb_padded(&mut self, data: &[u8]) {
        for chunk in data.chunks(16) {
            let mut b = [0u8; 16];
            b[..chunk.len()].copy_from_slice(chunk);
            self.acc = gf_mul(self.acc ^ u128::from_be_bytes(b), self.h);
        }
    }
}

/// AES-GCM context (AES-128-GCM or AES-256-GCM depending on key length).
pub struct AesGcm {
    aes: Aes,
    h: u128,
}

impl AesGcm {
    /// `key` must be 16 or 32 bytes.
    pub fn new(key: &[u8]) -> Option<AesGcm> {
        let aes = Aes::new(key)?;
        let mut hb = [0u8; 16];
        aes.encrypt_block(&mut hb);
        Some(AesGcm { aes, h: u128::from_be_bytes(hb) })
    }

    fn ctr(&self, nonce: &[u8; 12], data: &mut [u8]) {
        let mut counter = 2u32;
        for chunk in data.chunks_mut(16) {
            let mut ks = [0u8; 16];
            ks[..12].copy_from_slice(nonce);
            ks[12..].copy_from_slice(&counter.to_be_bytes());
            self.aes.encrypt_block(&mut ks);
            for (d, k) in chunk.iter_mut().zip(ks.iter()) {
                *d ^= *k;
            }
            counter = counter.wrapping_add(1);
        }
    }

    fn tag(&self, nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> [u8; 16] {
        let mut g = Ghash { h: self.h, acc: 0 };
        g.absorb_padded(aad);
        g.absorb_padded(ct);
        let lens = ((aad.len() as u128 * 8) << 64) | (ct.len() as u128 * 8);
        g.acc = gf_mul(g.acc ^ lens, g.h);
        let mut j0 = [0u8; 16];
        j0[..12].copy_from_slice(nonce);
        j0[15] = 1;
        self.aes.encrypt_block(&mut j0);
        (g.acc ^ u128::from_be_bytes(j0)).to_be_bytes()
    }

    /// Encrypt `buf` in place, returning the 16-byte tag.
    pub fn seal(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> [u8; 16] {
        self.ctr(nonce, buf);
        self.tag(nonce, aad, buf)
    }

    /// Verify `tag` (constant-time) then decrypt `buf` in place. On failure
    /// returns false and leaves `buf` as ciphertext.
    pub fn open(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> bool {
        let want = self.tag(nonce, aad, buf);
        if !crate::ct_eq(&want, tag) {
            return false;
        }
        self.ctr(nonce, buf);
        true
    }
}

/// Multiply an XTS tweak by x in GF(2^128) (little-endian convention).
fn xts_mul_x(t: &mut [u8; 16]) {
    let carry = t[15] >> 7;
    for i in (1..16).rev() {
        t[i] = (t[i] << 1) | (t[i - 1] >> 7);
    }
    t[0] = (t[0] << 1) ^ (0x87 & 0u8.wrapping_sub(carry));
}

/// XTS-AES (IEEE 1619-2007) with a data key and a tweak key of equal size
/// (AES-128-XTS: 2×16 bytes, AES-256-XTS: 2×32 bytes). Data units must be a
/// multiple of 16 bytes (no ciphertext stealing; MikroFS uses 512-byte units).
pub struct Xts {
    data: Aes,
    tweak: Aes,
}

impl Xts {
    pub fn new(data_key: &[u8], tweak_key: &[u8]) -> Option<Xts> {
        if data_key.len() != tweak_key.len() {
            return None;
        }
        Some(Xts { data: Aes::new(data_key)?, tweak: Aes::new(tweak_key)? })
    }

    fn initial_tweak(&self, unit: u128) -> [u8; 16] {
        let mut t = unit.to_le_bytes();
        self.tweak.encrypt_block(&mut t);
        t
    }

    /// Encrypt one data unit in place. `buf.len()` must be a multiple of 16.
    pub fn encrypt_unit(&self, buf: &mut [u8], unit: u128) {
        debug_assert!(buf.len() % 16 == 0);
        let mut t = self.initial_tweak(unit);
        for chunk in buf.chunks_exact_mut(16) {
            let mut b = [0u8; 16];
            for i in 0..16 {
                b[i] = chunk[i] ^ t[i];
            }
            self.data.encrypt_block(&mut b);
            for i in 0..16 {
                chunk[i] = b[i] ^ t[i];
            }
            xts_mul_x(&mut t);
        }
    }

    /// Decrypt one data unit in place. `buf.len()` must be a multiple of 16.
    pub fn decrypt_unit(&self, buf: &mut [u8], unit: u128) {
        debug_assert!(buf.len() % 16 == 0);
        let mut t = self.initial_tweak(unit);
        for chunk in buf.chunks_exact_mut(16) {
            let mut b = [0u8; 16];
            for i in 0..16 {
                b[i] = chunk[i] ^ t[i];
            }
            self.data.decrypt_block(&mut b);
            for i in 0..16 {
                chunk[i] = b[i] ^ t[i];
            }
            xts_mul_x(&mut t);
        }
    }
}
