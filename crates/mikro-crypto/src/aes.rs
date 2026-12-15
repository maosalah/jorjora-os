//! AES-128 / AES-256 block cipher (FIPS 197), constant-time.
//!
//! No secret-indexed tables: SubBytes is evaluated as the Boyar–Peralta
//! 113-gate Boolean circuit on bit-planes (all 16 state bytes in parallel, one
//! bit of each byte per lane — the same circuit BearSSL's `aes_ct` uses).
//! ShiftRows is a fixed permutation and MixColumns uses branch-free `xtime`, so
//! the whole cipher's timing and memory-access pattern are independent of the
//! key and data.

/// Bitsliced AES S-box on 8 bit-planes (`q[i]` holds bit `i` of every byte).
#[allow(clippy::many_single_char_names)]
fn sbox_planes(q: &mut [u32; 8]) {
    let x0 = q[7];
    let x1 = q[6];
    let x2 = q[5];
    let x3 = q[4];
    let x4 = q[3];
    let x5 = q[2];
    let x6 = q[1];
    let x7 = q[0];

    // Top linear transformation.
    let y14 = x3 ^ x5;
    let y13 = x0 ^ x6;
    let y9 = x0 ^ x3;
    let y8 = x0 ^ x5;
    let t0 = x1 ^ x2;
    let y1 = t0 ^ x7;
    let y4 = y1 ^ x3;
    let y12 = y13 ^ y14;
    let y2 = y1 ^ x0;
    let y5 = y1 ^ x6;
    let y3 = y5 ^ y8;
    let t1 = x4 ^ y12;
    let y15 = t1 ^ x5;
    let y20 = t1 ^ x1;
    let y6 = y15 ^ x7;
    let y10 = y15 ^ t0;
    let y11 = y20 ^ y9;
    let y7 = x7 ^ y11;
    let y17 = y10 ^ y11;
    let y19 = y10 ^ y8;
    let y16 = t0 ^ y11;
    let y21 = y13 ^ y16;
    let y18 = x0 ^ y16;

    // Non-linear section.
    let t2 = y12 & y15;
    let t3 = y3 & y6;
    let t4 = t3 ^ t2;
    let t5 = y4 & x7;
    let t6 = t5 ^ t2;
    let t7 = y13 & y16;
    let t8 = y5 & y1;
    let t9 = t8 ^ t7;
    let t10 = y2 & y7;
    let t11 = t10 ^ t7;
    let t12 = y9 & y11;
    let t13 = y14 & y17;
    let t14 = t13 ^ t12;
    let t15 = y8 & y10;
    let t16 = t15 ^ t12;
    let t17 = t4 ^ t14;
    let t18 = t6 ^ t16;
    let t19 = t9 ^ t14;
    let t20 = t11 ^ t16;
    let t21 = t17 ^ y20;
    let t22 = t18 ^ y19;
    let t23 = t19 ^ y21;
    let t24 = t20 ^ y18;

    let t25 = t21 ^ t22;
    let t26 = t21 & t23;
    let t27 = t24 ^ t26;
    let t28 = t25 & t27;
    let t29 = t28 ^ t22;
    let t30 = t23 ^ t24;
    let t31 = t22 ^ t26;
    let t32 = t31 & t30;
    let t33 = t32 ^ t24;
    let t34 = t23 ^ t33;
    let t35 = t27 ^ t33;
    let t36 = t24 & t35;
    let t37 = t36 ^ t34;
    let t38 = t27 ^ t36;
    let t39 = t29 & t38;
    let t40 = t25 ^ t39;

    let t41 = t40 ^ t37;
    let t42 = t29 ^ t33;
    let t43 = t29 ^ t40;
    let t44 = t33 ^ t37;
    let t45 = t42 ^ t41;
    let z0 = t44 & y15;
    let z1 = t37 & y6;
    let z2 = t33 & x7;
    let z3 = t43 & y16;
    let z4 = t40 & y1;
    let z5 = t29 & y7;
    let z6 = t42 & y11;
    let z7 = t45 & y17;
    let z8 = t41 & y10;
    let z9 = t44 & y12;
    let z10 = t37 & y3;
    let z11 = t33 & y4;
    let z12 = t43 & y13;
    let z13 = t40 & y5;
    let z14 = t29 & y2;
    let z15 = t42 & y9;
    let z16 = t45 & y14;
    let z17 = t41 & y8;

    // Bottom linear transformation.
    let t46 = z15 ^ z16;
    let t47 = z10 ^ z11;
    let t48 = z5 ^ z13;
    let t49 = z9 ^ z10;
    let t50 = z2 ^ z12;
    let t51 = z2 ^ z5;
    let t52 = z7 ^ z8;
    let t53 = z0 ^ z3;
    let t54 = z6 ^ z7;
    let t55 = z16 ^ z17;
    let t56 = z12 ^ t48;
    let t57 = t50 ^ t53;
    let t58 = z4 ^ t46;
    let t59 = z3 ^ t54;
    let t60 = t46 ^ t57;
    let t61 = z14 ^ t57;
    let t62 = t52 ^ t58;
    let t63 = t49 ^ t58;
    let t64 = z4 ^ t59;
    let t65 = t61 ^ t62;
    let t66 = z1 ^ t63;
    let s0 = t59 ^ t63;
    let s6 = t56 ^ !t62;
    let s7 = t48 ^ !t60;
    let t67 = t64 ^ t65;
    let s3 = t53 ^ t66;
    let s4 = t51 ^ t66;
    let s5 = t47 ^ t65;
    let s1 = t64 ^ !s3;
    let s2 = t55 ^ !t67;

    q[7] = s0;
    q[6] = s1;
    q[5] = s2;
    q[4] = s3;
    q[3] = s4;
    q[2] = s5;
    q[1] = s6;
    q[0] = s7;
}

/// Inverse affine map used to build InvSubBytes from SubBytes:
/// `S^-1(y) = A^-1(S(A^-1(y ^ 63)) ^ 63)` where `A^-1(v ^ 63)` is
/// `rotl(v,1) ^ rotl(v,3) ^ rotl(v,6) ^ 0x05` per byte.
fn inv_affine_planes(q: &mut [u32; 8]) {
    let v = *q;
    for i in 0..8 {
        q[i] = v[(i + 7) % 8] ^ v[(i + 5) % 8] ^ v[(i + 2) % 8];
    }
    q[0] = !q[0];
    q[2] = !q[2];
}

fn pack(bytes: &[u8]) -> [u32; 8] {
    let mut q = [0u32; 8];
    for (j, &b) in bytes.iter().enumerate() {
        let b = b as u32;
        for (i, plane) in q.iter_mut().enumerate() {
            *plane |= ((b >> i) & 1) << j;
        }
    }
    q
}

fn unpack(q: &[u32; 8], bytes: &mut [u8]) {
    for (j, out) in bytes.iter_mut().enumerate() {
        let mut b = 0u32;
        for (i, plane) in q.iter().enumerate() {
            b |= ((plane >> j) & 1) << i;
        }
        *out = b as u8;
    }
}

/// Constant-time SubBytes over up to 32 bytes.
fn sub_bytes(bytes: &mut [u8]) {
    let mut q = pack(bytes);
    sbox_planes(&mut q);
    unpack(&q, bytes);
}

/// Constant-time InvSubBytes over up to 32 bytes.
fn inv_sub_bytes(bytes: &mut [u8]) {
    let mut q = pack(bytes);
    inv_affine_planes(&mut q);
    sbox_planes(&mut q);
    inv_affine_planes(&mut q);
    unpack(&q, bytes);
}

#[inline]
fn xtime(a: u8) -> u8 {
    (a << 1) ^ (0x1b & 0u8.wrapping_sub(a >> 7))
}

fn shift_rows(s: &mut [u8; 16]) {
    let o = *s;
    for c in 0..4 {
        for r in 0..4 {
            s[c * 4 + r] = o[((c + r) % 4) * 4 + r];
        }
    }
}

fn inv_shift_rows(s: &mut [u8; 16]) {
    let o = *s;
    for c in 0..4 {
        for r in 0..4 {
            s[((c + r) % 4) * 4 + r] = o[c * 4 + r];
        }
    }
}

fn mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = c * 4;
        let (a0, a1, a2, a3) = (s[i], s[i + 1], s[i + 2], s[i + 3]);
        let all = a0 ^ a1 ^ a2 ^ a3;
        s[i] = a0 ^ all ^ xtime(a0 ^ a1);
        s[i + 1] = a1 ^ all ^ xtime(a1 ^ a2);
        s[i + 2] = a2 ^ all ^ xtime(a2 ^ a3);
        s[i + 3] = a3 ^ all ^ xtime(a3 ^ a0);
    }
}

fn inv_mix_columns(s: &mut [u8; 16]) {
    for c in 0..4 {
        let i = c * 4;
        let u = xtime(xtime(s[i] ^ s[i + 2]));
        let v = xtime(xtime(s[i + 1] ^ s[i + 3]));
        s[i] ^= u;
        s[i + 1] ^= v;
        s[i + 2] ^= u;
        s[i + 3] ^= v;
    }
    mix_columns(s);
}

fn add_round_key(s: &mut [u8; 16], k: &[u8; 16]) {
    for i in 0..16 {
        s[i] ^= k[i];
    }
}

/// An expanded AES key (128- or 256-bit).
#[derive(Clone)]
pub struct Aes {
    rk: [[u8; 16]; 15],
    rounds: usize,
}

impl Drop for Aes {
    fn drop(&mut self) {
        for k in self.rk.iter_mut() {
            crate::zeroize(k);
        }
    }
}

impl Aes {
    /// Expand a 16- or 32-byte key. Returns `None` for other lengths.
    pub fn new(key: &[u8]) -> Option<Aes> {
        let nk = match key.len() {
            16 => 4,
            32 => 8,
            _ => return None,
        };
        let rounds = nk + 6;
        let total = 4 * (rounds + 1);
        let mut w = [[0u8; 4]; 60];
        for i in 0..nk {
            w[i].copy_from_slice(&key[4 * i..4 * i + 4]);
        }
        let mut rcon = 1u8;
        for i in nk..total {
            let mut t = w[i - 1];
            if i % nk == 0 {
                t.rotate_left(1);
                sub_bytes(&mut t);
                t[0] ^= rcon;
                rcon = xtime(rcon);
            } else if nk > 6 && i % nk == 4 {
                sub_bytes(&mut t);
            }
            for j in 0..4 {
                w[i][j] = w[i - nk][j] ^ t[j];
            }
        }
        let mut rk = [[0u8; 16]; 15];
        for r in 0..=rounds {
            for c in 0..4 {
                rk[r][4 * c..4 * c + 4].copy_from_slice(&w[4 * r + c]);
            }
        }
        for x in w.iter_mut() {
            crate::zeroize(x);
        }
        Some(Aes { rk, rounds })
    }

    /// Construct from a key known to be 16 bytes.
    pub fn new128(key: &[u8; 16]) -> Aes {
        Aes::new(key).unwrap()
    }

    /// Construct from a key known to be 32 bytes.
    pub fn new256(key: &[u8; 32]) -> Aes {
        Aes::new(key).unwrap()
    }

    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        add_round_key(block, &self.rk[0]);
        for r in 1..self.rounds {
            sub_bytes(block);
            shift_rows(block);
            mix_columns(block);
            add_round_key(block, &self.rk[r]);
        }
        sub_bytes(block);
        shift_rows(block);
        add_round_key(block, &self.rk[self.rounds]);
    }

    pub fn decrypt_block(&self, block: &mut [u8; 16]) {
        add_round_key(block, &self.rk[self.rounds]);
        inv_shift_rows(block);
        inv_sub_bytes(block);
        for r in (1..self.rounds).rev() {
            add_round_key(block, &self.rk[r]);
            inv_mix_columns(block);
            inv_shift_rows(block);
            inv_sub_bytes(block);
        }
        add_round_key(block, &self.rk[0]);
    }
}

#[cfg(test)]
pub(crate) fn sbox_for_test(x: u8) -> u8 {
    let mut b = [x];
    sub_bytes(&mut b);
    b[0]
}

#[cfg(test)]
pub(crate) fn inv_sbox_for_test(x: u8) -> u8 {
    let mut b = [x];
    inv_sub_bytes(&mut b);
    b[0]
}
