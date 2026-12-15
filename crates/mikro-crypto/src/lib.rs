//! `mikro-crypto` — the MikroOS cryptography library.
//!
//! `#![no_std]`, no allocation, no dependencies. One implementation shared by
//! the kernel (executable signatures, PBKDF2, disk encryption), the kernel's
//! `build.rs` (signature manifest) and Ring-3 userland (`mikro-tls`, keychain).
//!
//! | Primitive | Module | Reference |
//! |---|---|---|
//! | SHA-256 / SHA-384 / SHA-512 | [`sha2`] | FIPS 180-4 |
//! | HMAC, HKDF, PBKDF2 | [`hmac`] | RFC 2104 / 5869 / 8018 |
//! | ChaCha20, Poly1305, ChaCha20-Poly1305 | [`chacha`] | RFC 8439 |
//! | AES-128/256 (constant-time, bitsliced S-box) | [`aes`] | FIPS 197 |
//! | AES-GCM, AES-XTS | [`modes`] | SP 800-38D, IEEE 1619 |
//! | X25519 | [`curve25519`] | RFC 7748 |
//! | Ed25519 verify | [`ed25519`] | RFC 8032 |
//! | P-256 / P-384 ECDH + ECDSA verify | [`ec`] | FIPS 186-4 |
//! | RSA PKCS#1 v1.5 / PSS verify | [`rsa`] | RFC 8017 |
//!
//! Secret-dependent code paths are constant-time: no secret-indexed tables, no
//! secret-dependent branches (AES, GHASH, ChaCha/Poly1305, X25519 ladder,
//! P-256/P-384 scalar multiplication, tag comparison). Signature verification
//! (RSA, ECDSA, Ed25519) operates on public data only.
#![no_std]
#![allow(clippy::needless_range_loop)]

pub mod aes;
pub mod bignum;
pub mod chacha;
pub mod curve25519;
pub mod ec;
pub mod ed25519;
pub mod hmac;
pub mod modes;
pub mod rsa;
pub mod sha2;

#[cfg(test)]
mod tests;

pub use chacha::{chacha20poly1305_open, chacha20poly1305_seal};
pub use curve25519::{x25519, x25519_public};
pub use ed25519::ed25519_verify;
pub use hmac::{hkdf_expand, hkdf_extract, hmac_sha256, pbkdf2, pbkdf2_hmac_sha256, Hmac};
pub use modes::{AesGcm, Xts};
pub use sha2::{sha256, sha384, sha512, Sha256, Sha384, Sha512};

/// A streaming hash function.
pub trait Digest: Clone {
    const BLOCK_LEN: usize;
    const OUTPUT_LEN: usize;
    fn new() -> Self;
    fn update(&mut self, data: &[u8]);
    /// Write `OUTPUT_LEN` bytes of digest into `out[..OUTPUT_LEN]`.
    fn finish_into(self, out: &mut [u8]);
}

/// Runtime-selected SHA-2 hash (for protocol code: TLS suites, X.509).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum HashAlg {
    Sha256,
    Sha384,
    Sha512,
}

/// A running hash of a runtime-selected algorithm.
#[derive(Clone)]
pub enum AnyHash {
    Sha256(Sha256),
    Sha384(Sha384),
    Sha512(Sha512),
}

impl HashAlg {
    pub fn output_len(self) -> usize {
        match self {
            HashAlg::Sha256 => 32,
            HashAlg::Sha384 => 48,
            HashAlg::Sha512 => 64,
        }
    }

    pub fn hasher(self) -> AnyHash {
        match self {
            HashAlg::Sha256 => AnyHash::Sha256(Sha256::new()),
            HashAlg::Sha384 => AnyHash::Sha384(Sha384::new()),
            HashAlg::Sha512 => AnyHash::Sha512(Sha512::new()),
        }
    }

    /// One-shot digest; returns (buffer, length).
    pub fn digest(self, data: &[u8]) -> ([u8; 64], usize) {
        let mut h = self.hasher();
        h.update(data);
        h.finish()
    }

    /// HMAC under this hash; returns (buffer, length).
    pub fn hmac(self, key: &[u8], data: &[&[u8]]) -> ([u8; 64], usize) {
        let mut out = [0u8; 64];
        match self {
            HashAlg::Sha256 => {
                let mut h = Hmac::<Sha256>::new(key);
                data.iter().for_each(|d| h.update(d));
                h.finish_into(&mut out);
            }
            HashAlg::Sha384 => {
                let mut h = Hmac::<Sha384>::new(key);
                data.iter().for_each(|d| h.update(d));
                h.finish_into(&mut out);
            }
            HashAlg::Sha512 => {
                let mut h = Hmac::<Sha512>::new(key);
                data.iter().for_each(|d| h.update(d));
                h.finish_into(&mut out);
            }
        }
        (out, self.output_len())
    }

    /// HKDF-Extract; returns (PRK buffer, length).
    pub fn hkdf_extract(self, salt: &[u8], ikm: &[u8]) -> ([u8; 64], usize) {
        let mut out = [0u8; 64];
        match self {
            HashAlg::Sha256 => hmac::hkdf_extract::<Sha256>(salt, ikm, &mut out),
            HashAlg::Sha384 => hmac::hkdf_extract::<Sha384>(salt, ikm, &mut out),
            HashAlg::Sha512 => hmac::hkdf_extract::<Sha512>(salt, ikm, &mut out),
        }
        (out, self.output_len())
    }

    /// HKDF-Expand with the info given in parts.
    pub fn hkdf_expand(self, prk: &[u8], info: &[&[u8]], out: &mut [u8]) -> bool {
        match self {
            HashAlg::Sha256 => hmac::hkdf_expand_parts::<Sha256>(prk, info, out),
            HashAlg::Sha384 => hmac::hkdf_expand_parts::<Sha384>(prk, info, out),
            HashAlg::Sha512 => hmac::hkdf_expand_parts::<Sha512>(prk, info, out),
        }
    }
}

impl AnyHash {
    pub fn update(&mut self, data: &[u8]) {
        match self {
            AnyHash::Sha256(h) => h.update(data),
            AnyHash::Sha384(h) => h.update(data),
            AnyHash::Sha512(h) => h.update(data),
        }
    }

    pub fn finish(self) -> ([u8; 64], usize) {
        let mut out = [0u8; 64];
        let n = match self {
            AnyHash::Sha256(h) => {
                out[..32].copy_from_slice(&h.finalize());
                32
            }
            AnyHash::Sha384(h) => {
                out[..48].copy_from_slice(&h.finalize());
                48
            }
            AnyHash::Sha512(h) => {
                out.copy_from_slice(&h.finalize());
                64
            }
        };
        (out, n)
    }
}

/// Constant-time equality (length is not secret).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut acc = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        acc |= x ^ y;
    }
    // Avoid the optimiser turning this into an early-exit compare.
    core::hint::black_box(acc) == 0
}

/// Overwrite a buffer with zeros in a way the optimiser will not elide.
pub fn zeroize(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    core::sync::atomic::compiler_fence(core::sync::atomic::Ordering::SeqCst);
}
