//! Ed25519 signature verification (RFC 8032 §5.1.7). Verification only uses
//! public data, so variable-time scalar multiplication is acceptable here.

use crate::bignum::{self, Mont};
use crate::curve25519::Fe;
use crate::sha2::Sha512;

#[derive(Clone, Copy)]
struct Ext {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

struct Consts {
    d2: Fe,
    d: Fe,
    sqrt_m1: Fe,
}

fn fe_pow(base: &Fe, exp_le: &[u8; 32]) -> Fe {
    let mut acc = Fe::ONE;
    for i in (0..256).rev() {
        acc = acc.square();
        if (exp_le[i / 8] >> (i % 8)) & 1 == 1 {
            acc = acc.mul(base);
        }
    }
    acc
}

fn consts() -> Consts {
    let n121665 = Fe([121665, 0, 0, 0, 0]);
    let n121666 = Fe([121666, 0, 0, 0, 0]);
    let d = n121665.neg().mul(&n121666.invert());
    // (p - 1) / 4 = 2^253 - 5
    let mut e = [0xffu8; 32];
    e[0] = 0xfb;
    e[31] = 0x1f;
    let sqrt_m1 = fe_pow(&Fe([2, 0, 0, 0, 0]), &e);
    Consts { d2: d.add(&d), d, sqrt_m1 }
}

fn identity() -> Ext {
    Ext { x: Fe::ZERO, y: Fe::ONE, z: Fe::ONE, t: Fe::ZERO }
}

fn add(c: &Consts, p: &Ext, q: &Ext) -> Ext {
    let a = p.y.sub(&p.x).mul(&q.y.sub(&q.x));
    let b = p.y.add(&p.x).mul(&q.y.add(&q.x));
    let cc = p.t.mul(&c.d2).mul(&q.t);
    let dd = p.z.add(&p.z).mul(&q.z);
    let e = b.sub(&a);
    let f = dd.sub(&cc);
    let g = dd.add(&cc);
    let h = b.add(&a);
    Ext { x: e.mul(&f), y: g.mul(&h), t: e.mul(&h), z: f.mul(&g) }
}

/// Variable-time scalar multiplication (public scalars only).
fn mul_vartime(c: &Consts, p: &Ext, k_le: &[u8; 32]) -> Ext {
    let mut r = identity();
    for i in (0..256).rev() {
        r = add(c, &r, &r);
        if (k_le[i / 8] >> (i % 8)) & 1 == 1 {
            r = add(c, &r, p);
        }
    }
    r
}

fn decode(c: &Consts, b: &[u8; 32]) -> Option<Ext> {
    let sign = b[31] >> 7;
    let y = Fe::from_bytes(b);
    // Reject non-canonical y (y >= p).
    let mut yb = *b;
    yb[31] &= 0x7f;
    if y.to_bytes() != yb {
        return None;
    }
    let yy = y.square();
    let u = yy.sub(&Fe::ONE);
    let v = yy.mul(&c.d).add(&Fe::ONE);
    let v3 = v.square().mul(&v);
    let v7 = v3.square().mul(&v);
    let mut x = u.mul(&v3).mul(&u.mul(&v7).pow22523());
    let vxx = v.mul(&x.square());
    if !vxx.ct_eq(&u) {
        if vxx.ct_eq(&u.neg()) {
            x = x.mul(&c.sqrt_m1);
        } else {
            return None;
        }
    }
    if x.is_zero() && sign == 1 {
        return None;
    }
    if (x.is_negative() as u8) != sign {
        x = x.neg();
    }
    Some(Ext { x, y, z: Fe::ONE, t: x.mul(&y) })
}

fn encode(p: &Ext) -> [u8; 32] {
    let zi = p.z.invert();
    let x = p.x.mul(&zi);
    let y = p.y.mul(&zi);
    let mut out = y.to_bytes();
    out[31] |= (x.is_negative() as u8) << 7;
    out
}

/// Group order L = 2^252 + 27742317777372353535851937790883648493 (LE limbs).
const L: [u64; 4] = [0x5812631a5cf5d3ed, 0x14def9dea2f79cd6, 0, 0x1000000000000000];

/// Reduce a 64-byte little-endian integer modulo L.
fn reduce_wide(h: &[u8; 64]) -> [u8; 32] {
    let mut be = [0u8; 64];
    for i in 0..64 {
        be[i] = h[63 - i];
    }
    let x: [u64; 8] = bignum::from_be_bytes(&be).unwrap();
    let mut l8 = [0u64; 8];
    l8[..4].copy_from_slice(&L);
    let ctx = Mont::new(l8);
    let r = ctx.from_mont(&ctx.to_mont(&x));
    let mut out_be = [0u8; 32];
    bignum::to_be_bytes(&r, &mut out_be);
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = out_be[31 - i];
    }
    out
}

/// Verify an Ed25519 signature (`sig` = R || S, 64 bytes) on `msg`.
pub fn ed25519_verify(public_key: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    let c = consts();
    let a = match decode(&c, public_key) {
        Some(a) => a,
        None => return false,
    };
    let mut r_bytes = [0u8; 32];
    r_bytes.copy_from_slice(&sig[..32]);
    let mut s = [0u8; 32];
    s.copy_from_slice(&sig[32..]);
    // S must be < L.
    let mut s_be = [0u8; 32];
    for i in 0..32 {
        s_be[i] = s[31 - i];
    }
    let s_l: [u64; 4] = bignum::from_be_bytes(&s_be).unwrap();
    if !bignum::lt(&s_l, &L) {
        return false;
    }
    let mut h = Sha512::new();
    h.update(&r_bytes);
    h.update(public_key);
    h.update(msg);
    let k = reduce_wide(&h.finalize());
    let mut b_enc = [0x66u8; 32];
    b_enc[0] = 0x58;
    let base = decode(&c, &b_enc).unwrap();
    let sb = mul_vartime(&c, &base, &s);
    let neg_a = Ext { x: a.x.neg(), y: a.y, z: a.z, t: a.t.neg() };
    let ka = mul_vartime(&c, &neg_a, &k);
    let check = add(&c, &sb, &ka);
    crate::ct_eq(&encode(&check), &r_bytes)
}
