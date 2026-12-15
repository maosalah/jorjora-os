//! Arithmetic modulo p = 2^255 - 19 (radix 2^51) and X25519 (RFC 7748).
//! All field operations are branch-free; the Montgomery ladder uses a
//! constant-time conditional swap.

const MASK51: u64 = (1 << 51) - 1;

#[derive(Clone, Copy)]
pub struct Fe(pub [u64; 5]);

fn load64(b: &[u8]) -> u64 {
    let mut x = [0u8; 8];
    x.copy_from_slice(&b[..8]);
    u64::from_le_bytes(x)
}

impl Fe {
    pub const ZERO: Fe = Fe([0; 5]);
    pub const ONE: Fe = Fe([1, 0, 0, 0, 0]);

    /// Decode 32 little-endian bytes, ignoring the top bit.
    pub fn from_bytes(b: &[u8; 32]) -> Fe {
        let mut t = [0u8; 40];
        t[..32].copy_from_slice(b);
        Fe([
            load64(&t[0..]) & MASK51,
            (load64(&t[6..]) >> 3) & MASK51,
            (load64(&t[12..]) >> 6) & MASK51,
            (load64(&t[19..]) >> 1) & MASK51,
            (load64(&t[24..]) >> 12) & MASK51,
        ])
    }

    fn carry(mut h: [u64; 5]) -> Fe {
        let mut c;
        c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        c = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c;
        c = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c;
        c = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c;
        c = h[4] >> 51;
        h[4] &= MASK51;
        h[0] += c * 19;
        c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        Fe(h)
    }

    /// Canonical 32-byte little-endian encoding (fully reduced).
    pub fn to_bytes(&self) -> [u8; 32] {
        let mut h = Fe::carry(self.0).0;
        // Now h < 2^255 + small; compute q = floor((h + 19) / 2^255) ∈ {0,1}.
        let mut q = (h[0] + 19) >> 51;
        q = (h[1] + q) >> 51;
        q = (h[2] + q) >> 51;
        q = (h[3] + q) >> 51;
        q = (h[4] + q) >> 51;
        h[0] += 19 * q;
        let mut c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        c = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c;
        c = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c;
        c = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c;
        h[4] &= MASK51;
        let mut out = [0u8; 32];
        let w0 = h[0] | (h[1] << 51);
        let w1 = (h[1] >> 13) | (h[2] << 38);
        let w2 = (h[2] >> 26) | (h[3] << 25);
        let w3 = (h[3] >> 39) | (h[4] << 12);
        out[0..8].copy_from_slice(&w0.to_le_bytes());
        out[8..16].copy_from_slice(&w1.to_le_bytes());
        out[16..24].copy_from_slice(&w2.to_le_bytes());
        out[24..32].copy_from_slice(&w3.to_le_bytes());
        out
    }

    pub fn add(&self, o: &Fe) -> Fe {
        let a = self.0;
        let b = o.0;
        Fe::carry([a[0] + b[0], a[1] + b[1], a[2] + b[2], a[3] + b[3], a[4] + b[4]])
    }

    pub fn sub(&self, o: &Fe) -> Fe {
        // a + 4p - b (inputs are carried, limbs < 2^52).
        let a = self.0;
        let b = o.0;
        Fe::carry([
            (a[0] + 0x1fffffffffffb4) - b[0],
            (a[1] + 0x1ffffffffffffc) - b[1],
            (a[2] + 0x1ffffffffffffc) - b[2],
            (a[3] + 0x1ffffffffffffc) - b[3],
            (a[4] + 0x1ffffffffffffc) - b[4],
        ])
    }

    pub fn neg(&self) -> Fe {
        Fe::ZERO.sub(self)
    }

    pub fn mul(&self, o: &Fe) -> Fe {
        let a = self.0.map(|x| x as u128);
        let b = o.0.map(|x| x as u128);
        let b1 = b[1] * 19;
        let b2 = b[2] * 19;
        let b3 = b[3] * 19;
        let b4 = b[4] * 19;
        let r0 = a[0] * b[0] + a[1] * b4 + a[2] * b3 + a[3] * b2 + a[4] * b1;
        let mut r1 = a[0] * b[1] + a[1] * b[0] + a[2] * b4 + a[3] * b3 + a[4] * b2;
        let mut r2 = a[0] * b[2] + a[1] * b[1] + a[2] * b[0] + a[3] * b4 + a[4] * b3;
        let mut r3 = a[0] * b[3] + a[1] * b[2] + a[2] * b[1] + a[3] * b[0] + a[4] * b4;
        let mut r4 = a[0] * b[4] + a[1] * b[3] + a[2] * b[2] + a[3] * b[1] + a[4] * b[0];
        let m = MASK51 as u128;
        let mut c = r0 >> 51;
        let h0 = (r0 & m) as u64;
        r1 += c;
        c = r1 >> 51;
        let h1 = (r1 & m) as u64;
        r2 += c;
        c = r2 >> 51;
        let h2 = (r2 & m) as u64;
        r3 += c;
        c = r3 >> 51;
        let h3 = (r3 & m) as u64;
        r4 += c;
        c = r4 >> 51;
        let h4 = (r4 & m) as u64;
        let h0 = h0 as u128 + c * 19;
        let c2 = (h0 >> 51) as u64;
        Fe([(h0 & m) as u64, h1 + c2, h2, h3, h4])
    }

    pub fn square(&self) -> Fe {
        self.mul(self)
    }

    pub fn mul_small(&self, k: u64) -> Fe {
        let m = MASK51 as u128;
        let mut r = [0u128; 5];
        for i in 0..5 {
            r[i] = self.0[i] as u128 * k as u128;
        }
        let mut out = [0u64; 5];
        let mut c = 0u128;
        for i in 0..5 {
            let v = r[i] + c;
            out[i] = (v & m) as u64;
            c = v >> 51;
        }
        out[0] += (c * 19) as u64;
        Fe::carry(out)
    }

    /// self^(2^k)
    fn pow2k(&self, k: u32) -> Fe {
        let mut x = *self;
        for _ in 0..k {
            x = x.square();
        }
        x
    }

    /// Returns (self^(2^250 - 1), self^11) — shared by invert and pow22523.
    fn pow_core(&self) -> (Fe, Fe) {
        let z2 = self.square();
        let z9 = z2.pow2k(2).mul(self);
        let z11 = z9.mul(&z2);
        let z2_5_0 = z11.square().mul(&z9);
        let z2_10_0 = z2_5_0.pow2k(5).mul(&z2_5_0);
        let z2_20_0 = z2_10_0.pow2k(10).mul(&z2_10_0);
        let z2_40_0 = z2_20_0.pow2k(20).mul(&z2_20_0);
        let z2_50_0 = z2_40_0.pow2k(10).mul(&z2_10_0);
        let z2_100_0 = z2_50_0.pow2k(50).mul(&z2_50_0);
        let z2_200_0 = z2_100_0.pow2k(100).mul(&z2_100_0);
        let z2_250_0 = z2_200_0.pow2k(50).mul(&z2_50_0);
        (z2_250_0, z11)
    }

    /// Multiplicative inverse (self^(p-2)); maps 0 to 0.
    pub fn invert(&self) -> Fe {
        let (t, z11) = self.pow_core();
        t.pow2k(5).mul(&z11)
    }

    /// self^((p-5)/8) = self^(2^252 - 3), used for square roots.
    pub fn pow22523(&self) -> Fe {
        let (t, _) = self.pow_core();
        t.pow2k(2).mul(self)
    }

    /// Constant-time conditional swap (`swap` must be 0 or 1).
    pub fn cswap(a: &mut Fe, b: &mut Fe, swap: u64) {
        let mask = 0u64.wrapping_sub(swap);
        for i in 0..5 {
            let t = mask & (a.0[i] ^ b.0[i]);
            a.0[i] ^= t;
            b.0[i] ^= t;
        }
    }

    pub fn is_zero(&self) -> bool {
        let b = self.to_bytes();
        let mut acc = 0u8;
        for x in b.iter() {
            acc |= *x;
        }
        acc == 0
    }

    pub fn is_negative(&self) -> bool {
        self.to_bytes()[0] & 1 == 1
    }

    pub fn ct_eq(&self, o: &Fe) -> bool {
        crate::ct_eq(&self.to_bytes(), &o.to_bytes())
    }
}

/// X25519(k, u) per RFC 7748 §5.
pub fn x25519(scalar: &[u8; 32], u: &[u8; 32]) -> [u8; 32] {
    let mut k = *scalar;
    k[0] &= 248;
    k[31] &= 127;
    k[31] |= 64;
    let x1 = Fe::from_bytes(u);
    let mut x2 = Fe::ONE;
    let mut z2 = Fe::ZERO;
    let mut x3 = x1;
    let mut z3 = Fe::ONE;
    let mut swap = 0u64;
    for t in (0..255).rev() {
        let kt = ((k[t / 8] >> (t % 8)) & 1) as u64;
        swap ^= kt;
        Fe::cswap(&mut x2, &mut x3, swap);
        Fe::cswap(&mut z2, &mut z3, swap);
        swap = kt;
        let a = x2.add(&z2);
        let aa = a.square();
        let b = x2.sub(&z2);
        let bb = b.square();
        let e = aa.sub(&bb);
        let c = x3.add(&z3);
        let d = x3.sub(&z3);
        let da = d.mul(&a);
        let cb = c.mul(&b);
        x3 = da.add(&cb).square();
        z3 = x1.mul(&da.sub(&cb).square());
        x2 = aa.mul(&bb);
        z2 = e.mul(&aa.add(&e.mul_small(121665)));
    }
    Fe::cswap(&mut x2, &mut x3, swap);
    Fe::cswap(&mut z2, &mut z3, swap);
    crate::zeroize(&mut k);
    x2.mul(&z2.invert()).to_bytes()
}

/// The X25519 base point u = 9.
pub const X25519_BASEPOINT: [u8; 32] = {
    let mut b = [0u8; 32];
    b[0] = 9;
    b
};

/// Derive the X25519 public key for a 32-byte private key.
pub fn x25519_public(private: &[u8; 32]) -> [u8; 32] {
    x25519(private, &X25519_BASEPOINT)
}
