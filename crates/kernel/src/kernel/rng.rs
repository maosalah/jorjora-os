//! Kernel CSPRNG — a ChaCha20-based DRBG with fast key erasure.
//!
//! Every kernel consumer of randomness (ASLR slides, stack canaries, password
//! salts, TCP ISNs, DNS ids, ephemeral ports, DHCP xids) and the `getrandom`
//! syscall draw from this one generator.
//!
//! Construction:
//!   * State is a single 256-bit ChaCha20 key. A request is served by running
//!     ChaCha20 (20 rounds, 64-bit block counter, zero nonce) under the current
//!     key; the first 32 bytes of block 0 immediately become the *next* key and
//!     the remaining keystream is the output ("fast key erasure", Bernstein
//!     2017). A later compromise of the state therefore can't reveal earlier
//!     output.
//!   * Seeding/reseeding mixes fresh entropy into the key: up to 4 × RDSEED and
//!     4 × RDRAND words when the CPU has them, 64 TSC-jitter samples, the PIT tick
//!     count, the boot-time stack address, and the event pool fed by
//!     `add_entropy` (NIC RX timing etc.). The mix is `key ^= entropy` followed by
//!     a ChaCha20 block whose output replaces the key, so the new key depends on
//!     both the old secret state and all new input.
//!   * The generator lazily seeds itself on first use (so callers during early
//!     boot are safe) and reseeds every `RESEED_BYTES` of output or
//!     `RESEED_MS` of wall time, whichever comes first.
//!
//! No heap allocation: usable from any context, including before the heap and
//! from interrupt handlers (the state lock is taken with interrupts disabled).

use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

/// Reseed after this many output bytes.
const RESEED_BYTES: u64 = 1 << 20;
/// Reseed after this much time (ms) has passed since the last reseed.
const RESEED_MS: u64 = 60_000;

struct Drbg {
    key: [u32; 8],
    seeded: bool,
    bytes_since_reseed: u64,
    last_reseed_tick: u64,
    reseeds: u64,
}

static DRBG: Mutex<Drbg> = Mutex::new(Drbg {
    key: [0; 8],
    seeded: false,
    bytes_since_reseed: 0,
    last_reseed_tick: 0,
    reseeds: 0,
});

/// Entropy event pool: cheap lock-free accumulator for timing samples gathered
/// on hot paths (`add_entropy`). Folded into the key at the next reseed.
static POOL: AtomicU64 = AtomicU64::new(0);
static POOL_EVENTS: AtomicU64 = AtomicU64::new(0);

// ── ChaCha20 block function (RFC 8439 core, original 64/64 counter/nonce) ────

#[inline(always)]
fn qr(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]); s[d] ^= s[a]; s[d] = s[d].rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]); s[b] ^= s[c]; s[b] = s[b].rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]); s[d] ^= s[a]; s[d] = s[d].rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]); s[b] ^= s[c]; s[b] = s[b].rotate_left(7);
}

/// One 64-byte ChaCha20 keystream block for (`key`, `counter`, `nonce`).
fn chacha20_block(key: &[u32; 8], counter: u64, nonce: u64, out: &mut [u8; 64]) {
    let mut init = [0u32; 16];
    // "expand 32-byte k"
    init[0] = 0x6170_7865;
    init[1] = 0x3320_646e;
    init[2] = 0x7962_2d32;
    init[3] = 0x6b20_6574;
    init[4..12].copy_from_slice(key);
    init[12] = counter as u32;
    init[13] = (counter >> 32) as u32;
    init[14] = nonce as u32;
    init[15] = (nonce >> 32) as u32;
    let mut s = init;
    for _ in 0..10 {
        qr(&mut s, 0, 4, 8, 12);
        qr(&mut s, 1, 5, 9, 13);
        qr(&mut s, 2, 6, 10, 14);
        qr(&mut s, 3, 7, 11, 15);
        qr(&mut s, 0, 5, 10, 15);
        qr(&mut s, 1, 6, 11, 12);
        qr(&mut s, 2, 7, 8, 13);
        qr(&mut s, 3, 4, 9, 14);
    }
    for i in 0..16 {
        let w = s[i].wrapping_add(init[i]);
        out[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
    }
}

// ── Hardware entropy sources ─────────────────────────────────────────────────

#[cfg(target_arch = "x86_64")]
fn cpuid_has_rdrand() -> bool {
    let ecx: u32;
    unsafe {
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "pop rbx",
            inout("eax") 1u32 => _,
            out("ecx") ecx,
            out("edx") _,
            options(nomem, nostack),
        );
    }
    ecx & (1 << 30) != 0
}

#[cfg(target_arch = "x86_64")]
fn cpuid_has_rdseed() -> bool {
    let ebx: u32;
    unsafe {
        core::arch::asm!(
            "push rbx",
            "xor ecx, ecx",
            "cpuid",
            "mov {ebx_out:e}, ebx",
            "pop rbx",
            inout("eax") 7u32 => _,
            ebx_out = out(reg) ebx,
            out("ecx") _,
            out("edx") _,
            options(nomem, nostack),
        );
    }
    ebx & (1 << 18) != 0
}

#[cfg(target_arch = "x86_64")]
/// One RDRAND word (retried a few times, as Intel recommends), if supported.
pub fn rdrand64() -> Option<u64> {
    if !cpuid_has_rdrand() {
        return None;
    }
    for _ in 0..10 {
        let val: u64;
        let ok: u8;
        unsafe {
            core::arch::asm!(
                "rdrand {val}",
                "setc {ok}",
                val = out(reg) val,
                ok = out(reg_byte) ok,
                options(nomem, nostack),
            );
        }
        if ok != 0 {
            return Some(val);
        }
    }
    None
}

#[cfg(target_arch = "x86_64")]
/// One RDSEED word (retried; RDSEED may transiently underflow), if supported.
pub fn rdseed64() -> Option<u64> {
    if !cpuid_has_rdseed() {
        return None;
    }
    for _ in 0..32 {
        let val: u64;
        let ok: u8;
        unsafe {
            core::arch::asm!(
                "rdseed {val}",
                "setc {ok}",
                val = out(reg) val,
                ok = out(reg_byte) ok,
                options(nomem, nostack),
            );
        }
        if ok != 0 {
            return Some(val);
        }
        core::hint::spin_loop();
    }
    None
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
fn rdtsc() -> u64 {
    let lo: u32;
    let hi: u32;
    unsafe {
        core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi, options(nomem, nostack));
    }
    ((hi as u64) << 32) | (lo as u64)
}

// aarch64: FEAT_RNG's RNDR (DRBG output, the RDRAND analogue) and RNDRRS
// (reseeded from the TRNG first, the RDSEED analogue); NZCV.Z set = failure.
// The timing source is the virtual counter.

#[cfg(target_arch = "aarch64")]
fn has_rndr() -> bool {
    let isar0: u64;
    unsafe { core::arch::asm!("mrs {}, id_aa64isar0_el1", out(reg) isar0, options(nomem, nostack)) };
    (isar0 >> 60) & 0xf != 0
}

#[cfg(target_arch = "aarch64")]
fn cpuid_has_rdrand() -> bool {
    has_rndr()
}

#[cfg(target_arch = "aarch64")]
fn cpuid_has_rdseed() -> bool {
    has_rndr()
}

/// One RNDR word, if FEAT_RNG is present.
#[cfg(target_arch = "aarch64")]
pub fn rdrand64() -> Option<u64> {
    if !has_rndr() {
        return None;
    }
    for _ in 0..10 {
        let val: u64;
        let fail: u64;
        unsafe {
            core::arch::asm!(
                "mrs {val}, s3_3_c2_c4_0",
                "cset {fail}, eq",
                val = out(reg) val,
                fail = out(reg) fail,
                options(nomem, nostack),
            );
        }
        if fail == 0 {
            return Some(val);
        }
    }
    None
}

/// One RNDRRS word, if FEAT_RNG is present.
#[cfg(target_arch = "aarch64")]
pub fn rdseed64() -> Option<u64> {
    if !has_rndr() {
        return None;
    }
    for _ in 0..32 {
        let val: u64;
        let fail: u64;
        unsafe {
            core::arch::asm!(
                "mrs {val}, s3_3_c2_c4_1",
                "cset {fail}, eq",
                val = out(reg) val,
                fail = out(reg) fail,
                options(nomem, nostack),
            );
        }
        if fail == 0 {
            return Some(val);
        }
        core::hint::spin_loop();
    }
    None
}

#[cfg(target_arch = "aarch64")]
#[inline(always)]
fn rdtsc() -> u64 {
    let v: u64;
    unsafe { core::arch::asm!("isb", "mrs {}, cntvct_el0", out(reg) v, options(nomem, nostack)) };
    v
}

/// Feed a timing/event sample into the entropy pool (lock-free, IRQ-safe).
/// Hot paths (NIC RX, keyboard, disk completion) may call this freely; the
/// pool is folded into the generator key at the next reseed.
pub fn add_entropy(sample: u64) {
    let t = rdtsc();
    let mix = sample.rotate_left(17) ^ t;
    let _ = POOL.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |p| {
        Some(p.rotate_left(7).wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ mix)
    });
    POOL_EVENTS.fetch_add(1, Ordering::Relaxed);
}

/// Gather 24 words of fresh entropy from every available source.
fn gather(out: &mut [u64; 24]) {
    let mut i = 0;
    // Hardware conditioners first (each word is full-entropy when present).
    for _ in 0..4 {
        if let Some(v) = rdseed64() {
            out[i] ^= v;
        }
        i += 1;
    }
    for _ in 0..4 {
        if let Some(v) = rdrand64() {
            out[i] ^= v;
        }
        i += 1;
    }
    // TSC jitter: time small, data-dependent busy loops; the low bits of the
    // deltas vary with cache/pipeline/interrupt state.
    let mut acc: u64 = 0;
    let mut prev = rdtsc();
    for n in 0..64u64 {
        let spin = (prev ^ acc) & 0x3f;
        for _ in 0..spin {
            core::hint::spin_loop();
        }
        let now = rdtsc();
        let delta = now.wrapping_sub(prev);
        acc = acc.rotate_left(5) ^ delta ^ n;
        out[8 + (n as usize % 12)] ^= delta.rotate_left((n % 64) as u32) ^ acc;
        prev = now;
    }
    // Boot / runtime state: tick count, a stack address (ASLR'd stacks and
    // per-CPU differences), the event pool.
    let local = 0u8;
    out[20] ^= crate::kernel::interrupts::TICKS.load(Ordering::Relaxed);
    out[21] ^= &local as *const u8 as u64;
    out[22] ^= POOL.swap(0, Ordering::Relaxed);
    out[23] ^= rdtsc() ^ POOL_EVENTS.load(Ordering::Relaxed);
}

impl Drbg {
    /// Mix fresh entropy into the key: key ^= E[0..8]; then
    /// key = ChaCha20(key, counter = E[8..], nonce = E[..])[0..32]. Two rounds
    /// so every gathered word influences the final key.
    fn reseed(&mut self) {
        let mut e = [0u64; 24];
        gather(&mut e);
        for chunk in 0..3 {
            let w = &e[chunk * 8..chunk * 8 + 8];
            for j in 0..4 {
                self.key[j * 2] ^= w[j] as u32;
                self.key[j * 2 + 1] ^= (w[j] >> 32) as u32;
            }
            let mut blk = [0u8; 64];
            chacha20_block(&self.key, w[4] ^ w[5], w[6] ^ w[7] ^ self.reseeds, &mut blk);
            for j in 0..8 {
                self.key[j] = u32::from_le_bytes([blk[j * 4], blk[j * 4 + 1], blk[j * 4 + 2], blk[j * 4 + 3]]);
            }
            blk.fill(0);
        }
        e.fill(0);
        self.seeded = true;
        self.bytes_since_reseed = 0;
        self.last_reseed_tick = crate::kernel::interrupts::TICKS.load(Ordering::Relaxed);
        self.reseeds = self.reseeds.wrapping_add(1);
    }

    fn needs_reseed(&self) -> bool {
        if !self.seeded || self.bytes_since_reseed >= RESEED_BYTES {
            return true;
        }
        let now = crate::kernel::interrupts::TICKS.load(Ordering::Relaxed);
        let hz = crate::kernel::interrupts::TIMER_FREQ_HZ.max(1);
        now.wrapping_sub(self.last_reseed_tick).saturating_mul(1000) / hz >= RESEED_MS
    }

    /// Fill `buf` from the keystream, rotating the key first (fast key erasure).
    fn generate(&mut self, buf: &mut [u8]) {
        if self.needs_reseed() {
            self.reseed();
        }
        let mut blk = [0u8; 64];
        // Block 0: bytes 0..32 become the next key; 32..64 are output.
        chacha20_block(&self.key, 0, 0, &mut blk);
        let mut old_key = self.key;
        for j in 0..8 {
            self.key[j] = u32::from_le_bytes([blk[j * 4], blk[j * 4 + 1], blk[j * 4 + 2], blk[j * 4 + 3]]);
        }
        let mut off = 0;
        let take = buf.len().min(32);
        buf[..take].copy_from_slice(&blk[32..32 + take]);
        off += take;
        let mut counter = 1u64;
        while off < buf.len() {
            chacha20_block(&old_key, counter, 0, &mut blk);
            let take = (buf.len() - off).min(64);
            buf[off..off + take].copy_from_slice(&blk[..take]);
            off += take;
            counter += 1;
        }
        blk.fill(0);
        old_key.fill(0);
        self.bytes_since_reseed = self.bytes_since_reseed.saturating_add(buf.len() as u64);
    }
}

// ── Public API ───────────────────────────────────────────────────────────────

/// Fill `buf` with cryptographically secure random bytes.
pub fn fill(buf: &mut [u8]) {
    // Large requests are served in 4 KiB slices so the key rotates (and the
    // lock is released) regularly.
    for chunk in buf.chunks_mut(4096) {
        x86_64::instructions::interrupts::without_interrupts(|| {
            DRBG.lock().generate(chunk);
        });
    }
}

/// 64 cryptographically secure random bits.
pub fn next_u64() -> u64 {
    let mut b = [0u8; 8];
    fill(&mut b);
    u64::from_le_bytes(b)
}

/// Force a reseed now (e.g. after the hardware has accumulated more state).
pub fn reseed_now() {
    x86_64::instructions::interrupts::without_interrupts(|| DRBG.lock().reseed());
}

/// (reseed count, hardware RDSEED available, hardware RDRAND available).
pub fn status() -> (u64, bool, bool) {
    let n = x86_64::instructions::interrupts::without_interrupts(|| DRBG.lock().reseeds);
    (n, cpuid_has_rdseed(), cpuid_has_rdrand())
}

/// Seed at boot and log which sources were found.
pub fn init() {
    reseed_now();
    let (_, seed, rand) = status();
    crate::serial_println!(
        "[rng] ChaCha20 DRBG seeded (RDSEED={} RDRAND={} +TSC jitter); reseed every {} KiB / {} s",
        seed,
        rand,
        RESEED_BYTES / 1024,
        RESEED_MS / 1000
    );
}

// ── Self-test (RFC 8439 §2.3.2 block test vector) ────────────────────────────

/// Verify the ChaCha20 core against the RFC 8439 block vector. Returns true on
/// match. RFC uses a 32-bit counter + 96-bit nonce; with counter=1 and nonce
/// bytes (00 00 00 09 00 00 00 4a 00 00 00 00) that maps onto our 64/64 layout
/// (state words 12..15) as counter = 0x0900_0000_0000_0001, nonce = 0x4a00_0000.
pub fn self_test() -> bool {
    let mut key = [0u32; 8];
    for i in 0..8 {
        let b = (i * 4) as u8;
        key[i] = u32::from_le_bytes([b, b + 1, b + 2, b + 3]);
    }
    let mut out = [0u8; 64];
    chacha20_block(&key, 0x0900_0000_0000_0001, 0x4a00_0000, &mut out);
    const EXPECT_PREFIX: [u8; 16] = [
        0x10, 0xf1, 0xe7, 0xe4, 0xd1, 0x3b, 0x59, 0x15, 0x50, 0x0f, 0xdd, 0x1f, 0xa3, 0x20, 0x71, 0xc4,
    ];
    out[..16] == EXPECT_PREFIX
}
