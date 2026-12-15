//! RSA signature verification (RFC 8017): RSASSA-PKCS1-v1_5 and RSASSA-PSS
//! (MGF1, salt length = hash length as required by TLS 1.3). Moduli from 1024
//! up to 4096 bits. Verification uses only public data.

use crate::bignum::{self, Mont};
use crate::HashAlg;

const MAX_LIMBS: usize = 64;
const MAX_BYTES: usize = MAX_LIMBS * 8;

/// RSA public key (big-endian modulus and exponent bytes, leading zeros ok).
pub struct RsaPublicKey<'a> {
    pub n: &'a [u8],
    pub e: &'a [u8],
}

fn strip(mut b: &[u8]) -> &[u8] {
    while let Some((&0, rest)) = b.split_first() {
        b = rest;
    }
    b
}

/// Compute s^e mod n into `out[..k]` (k = modulus length). Returns k.
fn rsavp1(key: &RsaPublicKey, sig: &[u8], out: &mut [u8; MAX_BYTES]) -> Option<usize> {
    let n_bytes = strip(key.n);
    let k = n_bytes.len();
    if !(128..=MAX_BYTES).contains(&k) || n_bytes[k - 1] & 1 == 0 || sig.len() != k {
        return None;
    }
    let e = strip(key.e);
    if e.is_empty() || e.len() > 8 {
        return None;
    }
    let n: [u64; MAX_LIMBS] = bignum::from_be_bytes(n_bytes)?;
    let s: [u64; MAX_LIMBS] = bignum::from_be_bytes(sig)?;
    if !bignum::lt(&s, &n) {
        return None;
    }
    let ctx = Mont::new(n);
    let sm = ctx.to_mont(&s);
    let m = ctx.from_mont(&ctx.pow_public(&sm, e));
    bignum::to_be_bytes(&m, &mut out[..k]);
    Some(k)
}

fn digest_info_prefix(alg: HashAlg) -> &'static [u8] {
    match alg {
        HashAlg::Sha256 => &[
            0x30, 0x31, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01,
            0x05, 0x00, 0x04, 0x20,
        ],
        HashAlg::Sha384 => &[
            0x30, 0x41, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02,
            0x05, 0x00, 0x04, 0x30,
        ],
        HashAlg::Sha512 => &[
            0x30, 0x51, 0x30, 0x0d, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03,
            0x05, 0x00, 0x04, 0x40,
        ],
    }
}

/// RSASSA-PKCS1-v1_5 verify. `hash` is the message digest under `alg`.
pub fn verify_pkcs1v15(key: &RsaPublicKey, alg: HashAlg, hash: &[u8], sig: &[u8]) -> bool {
    if hash.len() != alg.output_len() {
        return false;
    }
    let mut em = [0u8; MAX_BYTES];
    let k = match rsavp1(key, sig, &mut em) {
        Some(k) => k,
        None => return false,
    };
    // Build the expected encoding and compare in full.
    let prefix = digest_info_prefix(alg);
    let t_len = prefix.len() + hash.len();
    if k < t_len + 11 {
        return false;
    }
    let mut want = [0u8; MAX_BYTES];
    want[0] = 0;
    want[1] = 1;
    for b in want[2..k - t_len - 1].iter_mut() {
        *b = 0xff;
    }
    want[k - t_len - 1] = 0;
    want[k - t_len..k - hash.len()].copy_from_slice(prefix);
    want[k - hash.len()..k].copy_from_slice(hash);
    crate::ct_eq(&em[..k], &want[..k])
}

fn mgf1_xor(alg: HashAlg, seed: &[u8], out: &mut [u8]) {
    let hl = alg.output_len();
    let mut counter = 0u32;
    let mut off = 0;
    while off < out.len() {
        let mut h = alg.hasher();
        h.update(seed);
        h.update(&counter.to_be_bytes());
        let (d, _) = h.finish();
        let take = (out.len() - off).min(hl);
        for i in 0..take {
            out[off + i] ^= d[i];
        }
        off += take;
        counter += 1;
    }
}

/// RSASSA-PSS verify (MGF1 with the same hash, salt length = hash length).
pub fn verify_pss(key: &RsaPublicKey, alg: HashAlg, hash: &[u8], sig: &[u8]) -> bool {
    verify_pss_salt(key, alg, hash, sig, alg.output_len())
}

/// RSASSA-PSS verify with an explicit salt length.
pub fn verify_pss_salt(key: &RsaPublicKey, alg: HashAlg, hash: &[u8], sig: &[u8], s_len: usize) -> bool {
    let hl = alg.output_len();
    if hash.len() != hl {
        return false;
    }
    let mut buf = [0u8; MAX_BYTES];
    let k = match rsavp1(key, sig, &mut buf) {
        Some(k) => k,
        None => return false,
    };
    let n_bytes = strip(key.n);
    let mod_bits = 8 * k - n_bytes[0].leading_zeros() as usize;
    let em_bits = mod_bits - 1;
    let em_len = (em_bits + 7) / 8;
    // If em_len < k the leading byte of the integer must be zero.
    if em_len < k && buf[0] != 0 {
        return false;
    }
    let em = &mut buf[k - em_len..k];
    if em_len < hl + s_len + 2 || em[em_len - 1] != 0xbc {
        return false;
    }
    let db_len = em_len - hl - 1;
    let mut h = [0u8; 64];
    h[..hl].copy_from_slice(&em[db_len..db_len + hl]);
    let top_bits = 8 * em_len - em_bits;
    let top_mask = (0xffu16 >> top_bits) as u8;
    if em[0] & !top_mask != 0 {
        return false;
    }
    let db = &mut em[..db_len];
    mgf1_xor(alg, &h[..hl], db);
    db[0] &= top_mask;
    let ps_len = db_len - s_len - 1;
    if db[..ps_len].iter().any(|&b| b != 0) || db[ps_len] != 1 {
        return false;
    }
    let salt = &db[db_len - s_len..];
    let mut hh = alg.hasher();
    hh.update(&[0u8; 8]);
    hh.update(hash);
    hh.update(salt);
    let (d, _) = hh.finish();
    crate::ct_eq(&d[..hl], &h[..hl])
}
