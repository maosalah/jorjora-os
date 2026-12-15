//! NIST P-256 and P-384 (FIPS 186-4 / SEC 2): ECDH and ECDSA verification.
//!
//! Points use homogeneous projective coordinates with the complete addition
//! formula of Renes–Costello–Batina (2015, Algorithm 4, a = -3): one formula
//! for add *and* double, no exceptional cases, no branches on point values.
//! Scalar multiplication is double-and-add-always with a constant-time select,
//! so ECDH with a secret scalar is constant-time.

use crate::bignum::{self, Limbs, Mont};

pub struct Curve<const N: usize> {
    fp: Mont<N>,
    fn_: Mont<N>,
    b: Limbs<N>,
    gx: Limbs<N>,
    gy: Limbs<N>,
    /// Field element / scalar size in bytes.
    pub len: usize,
}

#[derive(Clone, Copy)]
pub struct Point<const N: usize> {
    x: Limbs<N>,
    y: Limbs<N>,
    z: Limbs<N>,
}

fn hex_limbs<const N: usize>(s: &str) -> Limbs<N> {
    let b = s.as_bytes();
    let mut out = [0u64; N];
    let mut nib = 0usize;
    for &c in b.iter().rev() {
        let v = match c {
            b'0'..=b'9' => c - b'0',
            b'a'..=b'f' => c - b'a' + 10,
            b'A'..=b'F' => c - b'A' + 10,
            _ => continue,
        } as u64;
        out[nib / 16] |= v << (4 * (nib % 16));
        nib += 1;
    }
    out
}

/// NIST P-256 (secp256r1).
pub fn p256() -> Curve<4> {
    Curve::new(
        "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
        "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
        "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b",
        "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
        "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
        32,
    )
}

/// NIST P-384 (secp384r1).
pub fn p384() -> Curve<6> {
    Curve::new(
        "fffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffeffffffff0000000000000000ffffffff",
        "ffffffffffffffffffffffffffffffffffffffffffffffffc7634d81f4372ddf581a0db248b0a77aecec196accc52973",
        "b3312fa7e23ee7e4988e056be3f82d19181d9c6efe8141120314088f5013875ac656398d8a2ed19d2a85c8edd3ec2aef",
        "aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab7",
        "3617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f",
        48,
    )
}

impl<const N: usize> Curve<N> {
    fn new(p: &str, n: &str, b: &str, gx: &str, gy: &str, len: usize) -> Self {
        let fp = Mont::new(hex_limbs(p));
        let fn_ = Mont::new(hex_limbs(n));
        let b = fp.to_mont(&hex_limbs(b));
        let gx = fp.to_mont(&hex_limbs(gx));
        let gy = fp.to_mont(&hex_limbs(gy));
        Curve { fp, fn_, b, gx, gy, len }
    }

    fn identity(&self) -> Point<N> {
        Point { x: [0; N], y: self.fp.one, z: [0; N] }
    }

    fn generator(&self) -> Point<N> {
        Point { x: self.gx, y: self.gy, z: self.fp.one }
    }

    /// Complete addition (RCB15 Algorithm 4, a = -3). Also valid for P == Q.
    fn add(&self, p: &Point<N>, q: &Point<N>) -> Point<N> {
        let f = &self.fp;
        let (x1, y1, z1) = (&p.x, &p.y, &p.z);
        let (x2, y2, z2) = (&q.x, &q.y, &q.z);
        let mut t0 = f.mul(x1, x2);
        let mut t1 = f.mul(y1, y2);
        let mut t2 = f.mul(z1, z2);
        let mut t3 = f.add(x1, y1);
        let mut t4 = f.add(x2, y2);
        t3 = f.mul(&t3, &t4);
        t4 = f.add(&t0, &t1);
        t3 = f.sub(&t3, &t4);
        t4 = f.add(y1, z1);
        let mut x3 = f.add(y2, z2);
        t4 = f.mul(&t4, &x3);
        x3 = f.add(&t1, &t2);
        t4 = f.sub(&t4, &x3);
        x3 = f.add(x1, z1);
        let mut y3 = f.add(x2, z2);
        x3 = f.mul(&x3, &y3);
        y3 = f.add(&t0, &t2);
        y3 = f.sub(&x3, &y3);
        let mut z3 = f.mul(&self.b, &t2);
        x3 = f.sub(&y3, &z3);
        z3 = f.add(&x3, &x3);
        x3 = f.add(&x3, &z3);
        z3 = f.sub(&t1, &x3);
        x3 = f.add(&t1, &x3);
        y3 = f.mul(&self.b, &y3);
        t1 = f.add(&t2, &t2);
        t2 = f.add(&t1, &t2);
        y3 = f.sub(&y3, &t2);
        y3 = f.sub(&y3, &t0);
        t1 = f.add(&y3, &y3);
        y3 = f.add(&t1, &y3);
        t1 = f.add(&t0, &t0);
        t0 = f.add(&t1, &t0);
        t0 = f.sub(&t0, &t2);
        t1 = f.mul(&t4, &y3);
        t2 = f.mul(&t0, &y3);
        y3 = f.mul(&x3, &z3);
        y3 = f.add(&y3, &t2);
        x3 = f.mul(&t3, &x3);
        x3 = f.sub(&x3, &t1);
        z3 = f.mul(&t4, &z3);
        t1 = f.mul(&t3, &t0);
        z3 = f.add(&z3, &t1);
        Point { x: x3, y: y3, z: z3 }
    }

    fn select(flag: u64, a: &Point<N>, b: &Point<N>) -> Point<N> {
        Point {
            x: bignum::select(flag, &a.x, &b.x),
            y: bignum::select(flag, &a.y, &b.y),
            z: bignum::select(flag, &a.z, &b.z),
        }
    }

    /// k·P for a big-endian scalar of `self.len` bytes. Constant-time in k.
    fn mul(&self, p: &Point<N>, k: &[u8]) -> Point<N> {
        let mut r = self.identity();
        for &byte in k {
            for bit in (0..8).rev() {
                r = self.add(&r, &r);
                let t = self.add(&r, p);
                r = Self::select(((byte >> bit) & 1) as u64, &t, &r);
            }
        }
        r
    }

    /// Affine (x, y) in normal (non-Montgomery) form; None for the identity.
    fn to_affine(&self, p: &Point<N>) -> Option<(Limbs<N>, Limbs<N>)> {
        if bignum::is_zero(&p.z) {
            return None;
        }
        let zi = self.fp.inv_prime(&p.z);
        let x = self.fp.from_mont(&self.fp.mul(&p.x, &zi));
        let y = self.fp.from_mont(&self.fp.mul(&p.y, &zi));
        Some((x, y))
    }

    /// Decode an uncompressed SEC1 point (0x04 || X || Y), validating that it
    /// lies on the curve.
    pub fn decode_point(&self, enc: &[u8]) -> Option<Point<N>> {
        let l = self.len;
        if enc.len() != 1 + 2 * l || enc[0] != 4 {
            return None;
        }
        let x: Limbs<N> = bignum::from_be_bytes(&enc[1..1 + l])?;
        let y: Limbs<N> = bignum::from_be_bytes(&enc[1 + l..])?;
        if !bignum::lt(&x, &self.fp.m) || !bignum::lt(&y, &self.fp.m) {
            return None;
        }
        let f = &self.fp;
        let xm = f.to_mont(&x);
        let ym = f.to_mont(&y);
        // y^2 == x^3 - 3x + b
        let lhs = f.sqr(&ym);
        let x3 = f.mul(&f.sqr(&xm), &xm);
        let three_x = f.add(&f.add(&xm, &xm), &xm);
        let rhs = f.add(&f.sub(&x3, &three_x), &self.b);
        if lhs != rhs {
            return None;
        }
        Some(Point { x: xm, y: ym, z: f.one })
    }

    fn encode_point(&self, x: &Limbs<N>, y: &Limbs<N>, out: &mut [u8]) {
        let l = self.len;
        out[0] = 4;
        bignum::to_be_bytes(x, &mut out[1..1 + l]);
        bignum::to_be_bytes(y, &mut out[1 + l..1 + 2 * l]);
    }

    /// Is `k` (big-endian, `len` bytes) a valid private scalar in [1, n-1]?
    pub fn scalar_valid(&self, k: &[u8]) -> bool {
        match bignum::from_be_bytes::<N>(k) {
            Some(v) => !bignum::is_zero(&v) && bignum::lt(&v, &self.fn_.m),
            None => false,
        }
    }

    /// Public key 0x04||X||Y for private scalar `k` (must satisfy
    /// `scalar_valid`). Writes 1 + 2·len bytes. Returns false on bad input.
    pub fn public_key(&self, k: &[u8], out: &mut [u8]) -> bool {
        if k.len() != self.len || !self.scalar_valid(k) || out.len() < 1 + 2 * self.len {
            return false;
        }
        let q = self.mul(&self.generator(), k);
        match self.to_affine(&q) {
            Some((x, y)) => {
                self.encode_point(&x, &y, out);
                true
            }
            None => false,
        }
    }

    /// ECDH: x-coordinate of k·Peer, written to `out[..len]`.
    pub fn ecdh(&self, k: &[u8], peer: &[u8], out: &mut [u8]) -> bool {
        if k.len() != self.len || !self.scalar_valid(k) {
            return false;
        }
        let p = match self.decode_point(peer) {
            Some(p) => p,
            None => return false,
        };
        let s = self.mul(&p, k);
        match self.to_affine(&s) {
            Some((x, _)) => {
                bignum::to_be_bytes(&x, &mut out[..self.len]);
                true
            }
            None => false,
        }
    }

    /// ECDSA verification with raw (r, s) big-endian integers and a message
    /// hash of any length (truncated to the order's bit length).
    pub fn ecdsa_verify(&self, pubkey: &[u8], hash: &[u8], r: &[u8], s: &[u8]) -> bool {
        let q = match self.decode_point(pubkey) {
            Some(q) => q,
            None => return false,
        };
        let n = &self.fn_;
        let r: Limbs<N> = match bignum::from_be_bytes(r) {
            Some(v) => v,
            None => return false,
        };
        let s: Limbs<N> = match bignum::from_be_bytes(s) {
            Some(v) => v,
            None => return false,
        };
        if bignum::is_zero(&r) || bignum::is_zero(&s) || !bignum::lt(&r, &n.m) || !bignum::lt(&s, &n.m) {
            return false;
        }
        // e = leftmost min(hashlen, len) bytes (n has exactly 8·len bits here).
        let take = hash.len().min(self.len);
        let e: Limbs<N> = bignum::from_be_bytes(&hash[..take]).unwrap();
        let e = n.reduce_once(&e);
        let w = n.inv_prime(&n.to_mont(&s));
        let u1 = n.from_mont(&n.mul(&n.to_mont(&e), &w));
        let u2 = n.from_mont(&n.mul(&n.to_mont(&r), &w));
        let mut b1 = [0u8; 72];
        let mut b2 = [0u8; 72];
        bignum::to_be_bytes(&u1, &mut b1[..self.len]);
        bignum::to_be_bytes(&u2, &mut b2[..self.len]);
        let p1 = self.mul(&self.generator(), &b1[..self.len]);
        let p2 = self.mul(&q, &b2[..self.len]);
        let sum = self.add(&p1, &p2);
        let (x, _) = match self.to_affine(&sum) {
            Some(v) => v,
            None => return false,
        };
        let v = n.reduce_once(&x);
        v == r
    }

    /// ECDSA verification with a DER `Ecdsa-Sig-Value` (SEQUENCE { r, s }).
    pub fn ecdsa_verify_der(&self, pubkey: &[u8], hash: &[u8], sig: &[u8]) -> bool {
        match parse_der_sig(sig) {
            Some((r, s)) => self.ecdsa_verify(pubkey, hash, r, s),
            None => false,
        }
    }
}

fn der_len(b: &[u8]) -> Option<(usize, usize)> {
    let first = *b.first()?;
    if first < 0x80 {
        return Some((first as usize, 1));
    }
    let n = (first & 0x7f) as usize;
    if n == 0 || n > 2 || b.len() < 1 + n {
        return None;
    }
    let mut len = 0usize;
    for i in 0..n {
        len = (len << 8) | b[1 + i] as usize;
    }
    Some((len, 1 + n))
}

fn der_int(b: &[u8]) -> Option<(&[u8], &[u8])> {
    if b.first()? != &0x02 {
        return None;
    }
    let (len, hl) = der_len(&b[1..])?;
    let start = 1 + hl;
    if len == 0 || b.len() < start + len {
        return None;
    }
    let v = &b[start..start + len];
    if v[0] & 0x80 != 0 {
        return None; // negative
    }
    Some((v, &b[start + len..]))
}

/// Parse DER SEQUENCE { INTEGER r, INTEGER s }.
pub fn parse_der_sig(sig: &[u8]) -> Option<(&[u8], &[u8])> {
    if sig.first()? != &0x30 {
        return None;
    }
    let (len, hl) = der_len(&sig[1..])?;
    if sig.len() != 1 + hl + len {
        return None;
    }
    let body = &sig[1 + hl..];
    let (r, rest) = der_int(body)?;
    let (s, rest) = der_int(rest)?;
    if !rest.is_empty() {
        return None;
    }
    Some((r, s))
}
