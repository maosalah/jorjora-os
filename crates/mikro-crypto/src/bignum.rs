//! Fixed-size multi-precision arithmetic modulo an odd modulus, in Montgomery
//! form (CIOS). `N` 64-bit limbs, little-endian limb order. Shared by the
//! NIST curves (N = 4, 6) and RSA (N = 64, i.e. up to 4096-bit moduli).
//!
//! `mul`, `add`, `sub` and `select` are branch-free in the operand values, so
//! they are suitable for secret data (ECDH scalars). `pow` branches on the
//! *exponent* bits and must only be used with public exponents.

pub type Limbs<const N: usize> = [u64; N];

#[inline]
fn adc(a: u64, b: u64, carry: u64) -> (u64, u64) {
    let t = a as u128 + b as u128 + carry as u128;
    (t as u64, (t >> 64) as u64)
}

#[inline]
fn sbb(a: u64, b: u64, borrow: u64) -> (u64, u64) {
    let t = (a as u128).wrapping_sub(b as u128 + borrow as u128);
    (t as u64, ((t >> 64) as u64) & 1)
}

#[inline]
fn mac(acc: u64, a: u64, b: u64, carry: u64) -> (u64, u64) {
    let t = acc as u128 + (a as u128) * (b as u128) + carry as u128;
    (t as u64, (t >> 64) as u64)
}

/// a - b, returning (difference, borrow).
pub fn sub_limbs<const N: usize>(a: &Limbs<N>, b: &Limbs<N>) -> (Limbs<N>, u64) {
    let mut r = [0u64; N];
    let mut borrow = 0;
    for i in 0..N {
        let (v, bo) = sbb(a[i], b[i], borrow);
        r[i] = v;
        borrow = bo;
    }
    (r, borrow)
}

/// a + b, returning (sum, carry).
pub fn add_limbs<const N: usize>(a: &Limbs<N>, b: &Limbs<N>) -> (Limbs<N>, u64) {
    let mut r = [0u64; N];
    let mut carry = 0;
    for i in 0..N {
        let (v, c) = adc(a[i], b[i], carry);
        r[i] = v;
        carry = c;
    }
    (r, carry)
}

/// Constant-time select: `flag` = 1 → a, 0 → b.
pub fn select<const N: usize>(flag: u64, a: &Limbs<N>, b: &Limbs<N>) -> Limbs<N> {
    let mask = 0u64.wrapping_sub(flag);
    let mut r = [0u64; N];
    for i in 0..N {
        r[i] = (a[i] & mask) | (b[i] & !mask);
    }
    r
}

/// Constant-time a < b.
pub fn lt<const N: usize>(a: &Limbs<N>, b: &Limbs<N>) -> bool {
    sub_limbs(a, b).1 == 1
}

pub fn is_zero<const N: usize>(a: &Limbs<N>) -> bool {
    a.iter().fold(0u64, |acc, x| acc | x) == 0
}

/// Parse big-endian bytes into limbs; None if it does not fit.
pub fn from_be_bytes<const N: usize>(b: &[u8]) -> Option<Limbs<N>> {
    // Strip leading zeros so DER-padded integers fit.
    let mut s = b;
    while s.len() > 8 * N && s[0] == 0 {
        s = &s[1..];
    }
    if s.len() > 8 * N {
        return None;
    }
    let mut r = [0u64; N];
    for (i, &byte) in s.iter().rev().enumerate() {
        r[i / 8] |= (byte as u64) << (8 * (i % 8));
    }
    Some(r)
}

/// Write the low `out.len()` bytes big-endian.
pub fn to_be_bytes<const N: usize>(a: &Limbs<N>, out: &mut [u8]) {
    let len = out.len();
    for (i, o) in out.iter_mut().enumerate() {
        let pos = len - 1 - i;
        *o = if pos / 8 < N { (a[pos / 8] >> (8 * (pos % 8))) as u8 } else { 0 };
    }
}

/// Bit length of a (public values only).
pub fn bit_len<const N: usize>(a: &Limbs<N>) -> usize {
    for i in (0..N).rev() {
        if a[i] != 0 {
            return 64 * i + 64 - a[i].leading_zeros() as usize;
        }
    }
    0
}

/// Montgomery context for an odd modulus `m`.
#[derive(Clone)]
pub struct Mont<const N: usize> {
    pub m: Limbs<N>,
    m0inv: u64,
    /// R^2 mod m
    r2: Limbs<N>,
    /// R mod m (Montgomery form of 1)
    pub one: Limbs<N>,
}

impl<const N: usize> Mont<N> {
    /// `m` must be odd and > 1.
    pub fn new(m: Limbs<N>) -> Self {
        // -m^-1 mod 2^64 by Newton iteration.
        let mut inv = 1u64;
        for _ in 0..6 {
            inv = inv.wrapping_mul(2u64.wrapping_sub(m[0].wrapping_mul(inv)));
        }
        let m0inv = inv.wrapping_neg();
        let mut ctx = Mont { m, m0inv, r2: [0; N], one: [0; N] };
        let mut x = [0u64; N];
        x[0] = 1;
        // Reduce 1 (in case m == 1 is excluded; m > 1 so 1 < m).
        for _ in 0..64 * N {
            x = ctx.add(&x, &x);
        }
        ctx.one = x;
        for _ in 0..64 * N {
            x = ctx.add(&x, &x);
        }
        ctx.r2 = x;
        ctx
    }

    /// (a + b) mod m, inputs < m.
    pub fn add(&self, a: &Limbs<N>, b: &Limbs<N>) -> Limbs<N> {
        let (s, carry) = add_limbs(a, b);
        let (d, borrow) = sub_limbs(&s, &self.m);
        // Use d when the sum overflowed or s >= m.
        let use_d = carry | (borrow ^ 1);
        select(use_d, &d, &s)
    }

    /// (a - b) mod m, inputs < m.
    pub fn sub(&self, a: &Limbs<N>, b: &Limbs<N>) -> Limbs<N> {
        let (d, borrow) = sub_limbs(a, b);
        let mask = 0u64.wrapping_sub(borrow);
        let mut madd = [0u64; N];
        for i in 0..N {
            madd[i] = self.m[i] & mask;
        }
        add_limbs(&d, &madd).0
    }

    /// Montgomery product a·b·R^-1 mod m (CIOS).
    pub fn mul(&self, a: &Limbs<N>, b: &Limbs<N>) -> Limbs<N> {
        let mut t = [0u64; N];
        let mut t_hi = 0u64; // limb N
        for i in 0..N {
            let mut c = 0u64;
            for j in 0..N {
                let (v, c2) = mac(t[j], a[j], b[i], c);
                t[j] = v;
                c = c2;
            }
            let (v, c2) = adc(t_hi, c, 0);
            t_hi = v;
            let t_hi2 = c2;
            let mq = t[0].wrapping_mul(self.m0inv);
            let (_, mut c) = mac(t[0], mq, self.m[0], 0);
            for j in 1..N {
                let (v, c2) = mac(t[j], mq, self.m[j], c);
                t[j - 1] = v;
                c = c2;
            }
            let (v, c2) = adc(t_hi, c, 0);
            t[N - 1] = v;
            t_hi = t_hi2 + c2;
        }
        let (d, borrow) = sub_limbs(&t, &self.m);
        let use_d = t_hi | (borrow ^ 1);
        select(use_d & 1, &d, &t)
    }

    pub fn sqr(&self, a: &Limbs<N>) -> Limbs<N> {
        self.mul(a, a)
    }

    /// Convert a (< m) into Montgomery form.
    pub fn to_mont(&self, a: &Limbs<N>) -> Limbs<N> {
        self.mul(a, &self.r2)
    }

    /// Convert out of Montgomery form.
    pub fn from_mont(&self, a: &Limbs<N>) -> Limbs<N> {
        let mut one = [0u64; N];
        one[0] = 1;
        self.mul(a, &one)
    }

    /// Reduce an arbitrary N-limb value into [0, m) by repeated conditional
    /// subtraction (only valid when a < 2^k·m for small k; used for a < 2m-ish).
    pub fn reduce_once(&self, a: &Limbs<N>) -> Limbs<N> {
        let (d, borrow) = sub_limbs(a, &self.m);
        select(borrow ^ 1, &d, a)
    }

    /// base^exp (base in Montgomery form, result in Montgomery form).
    /// `exp` is big-endian bytes and is treated as PUBLIC.
    pub fn pow_public(&self, base: &Limbs<N>, exp_be: &[u8]) -> Limbs<N> {
        let mut acc = self.one;
        for &byte in exp_be {
            for bit in (0..8).rev() {
                acc = self.sqr(&acc);
                if (byte >> bit) & 1 == 1 {
                    acc = self.mul(&acc, base);
                }
            }
        }
        acc
    }

    /// Inverse of a (Montgomery form) via Fermat; m must be prime.
    /// The exponent m-2 is public, so this is constant-time in `a`.
    pub fn inv_prime(&self, a: &Limbs<N>) -> Limbs<N> {
        let mut two = [0u64; N];
        two[0] = 2;
        let (e, _) = sub_limbs(&self.m, &two);
        let mut eb = [0u8; 512];
        let len = 8 * N;
        to_be_bytes(&e, &mut eb[..len]);
        self.pow_public(a, &eb[..len])
    }
}
