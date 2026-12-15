//! `fsd` — Ring-3 filesystem server (R2).
//!
//! The kernel forwards filesystem syscalls for the `/fsd` subtree to this
//! process over the FS-server RPC transport (`SYS_FS_NEXT_REQ` / `SYS_FS_REPLY`).
//! `fsd` owns a real **on-disk** filesystem served entirely from user space —
//! the microkernel-FS model end-to-end, with the kernel acting only as a message
//! router and a thin block transport.
//!
//! ## On-disk filesystem (R2-P3 — "MikroFS in user space")
//! `fsd` owns a reserved region at the **top** of the persistence disk (drive 1),
//! far above where the in-kernel MikroFS allocates (it grows upward from sector
//! 133 for a small rootfs), so the two filesystems never collide. Region layout
//! (`base = total_sectors - RESERVED_SECTORS`):
//!   base+0                    superblock ("FSD2")
//!   base+1                    free-block bitmap (1 sector = 4096 bits)
//!   base+2  .. +INODE_SECTORS inode table (name, size, extents)
//!   base+18 .. +JOURNAL_SECS  write-ahead journal (crash consistency)
//!   DATA_BASE ..              data blocks (extent-allocated)
//!
//! v3/v4 volumes have 4 bitmap sectors (base+1..+5), shifting the rest by 3.
//! A v2 volume (1 bitmap sector → 2 MiB of data) is grown in place to v5 on
//! mount: same geometry, with bitmap sectors 1..3 stored in data blocks
//! 4096..4098 — which v2 could never allocate — and marked used.
//!
//! Real-filesystem features, all in this Ring-3 process:
//! * **Extent/bitmap allocation** — files grow past any fixed slot cap; free
//!   blocks live in a bitmap, addressed by per-inode extents.
//! * **Journaling** — every mutation commits as a transaction (stage to journal →
//!   mark committed → write final locations → clear); a crash mid-commit is
//!   repaired by replaying the journal on the next mount.
//! * **At-rest encryption** — data blocks are XORed with a SHA-256 keystream keyed
//!   per block before hitting the disk; plaintext never lands on the platter.
//!
//! ## Allocation discipline
//! `fsd` is a long-running server on a non-freeing bump heap, so the request path
//! must not heap-allocate (it would leak until OOM). Inodes are fixed-size and
//! `Copy`; transactions, the read buffer, and the readdir scratch list all live on
//! the stack; the SHA-256 keystream is allocation-free. The only heap use is a
//! one-time inode-table load at mount.
//!
//! ## Ownership (FSD2 v4)
//! Each inode sector holds 3 × 160-byte inodes (480 bytes); the 32-byte tail
//! carries one 10-byte owner record per inode (mode u16 with bit 15 = "set",
//! uid u32, gid u32) at 480 + j*10, and the marker "OW" at 510. Inodes from
//! older volumes (no record) report mode 0644/0755 and the owner of their
//! nearest ancestor that has a record (root if none). The kernel does the
//! sandbox/DAC checks before forwarding; fsd stamps the caller's uid/gid
//! (from the request header) on everything it creates.
//!
//! ## Failure handling
//! Every block write is checked. A mutation that fails before its journal
//! commit point is rolled back in memory (inode + bitmap — no leaked blocks
//! or extents) and reports EIO/ENOSPC. If a home write fails *after* the
//! commit point the journal stays committed (replayed on the next mount) and
//! fsd turns read-only ("degraded") so nothing overwrites that journal.
//!
//! Wire protocol (must match `kernel/syscall/fsd.rs`):
//!   request header (48B): op u32, path_len u32, payload_len u32, pad u32,
//!                         arg0 u64, arg1 u64, uid u32, gid u32, mode u32,
//!                         reserved u32; then path bytes, then payload.
//!   reply: status i64 (op-specific) + data bytes (<= MAX_REPLY).
#![no_std]
#![no_main]
#![feature(alloc_error_handler)]

extern crate alloc;

#[path = "../sys.rs"]
mod sys;
#[path = "../rt.rs"]
mod rt;

// Op codes — keep in lockstep with `FS_OP_*` in the kernel transport.
const FS_OP_STAT: u32 = 1;
const FS_OP_OPEN: u32 = 2;
const FS_OP_READ: u32 = 3;
const FS_OP_WRITE: u32 = 4;
const FS_OP_READDIR: u32 = 5;
const FS_OP_UNLINK: u32 = 6;
const FS_OP_LOCK: u32 = 7;
const FS_OP_MKDIR: u32 = 8;
/// arg0 = uid | gid << 32; arg1 = mode | flags << 16 (SETOWNER_*).
const FS_OP_SETOWNER: u32 = 9;
const SETOWNER_MODE: u64 = 1;
const SETOWNER_OWNER: u64 = 2;
const SETOWNER_LEGACY_ONLY: u64 = 4;
/// Volume usage (Disk Utility). Reply data: 6 × u64 LE — quota capacity,
/// bytes used by files (what the quota counts), physical data blocks,
/// allocated data blocks, inodes used, inode count.
const FS_OP_STATFS: u32 = 10;
/// Request header length on the wire.
const WIRE_HDR: usize = 48;
const EIO: i64 = -5;
const ENOSPC: i64 = -28;

/// Filesystem space quota: a soft cap below the physical region capacity, enforced
/// on write growth (returns EDQUOT). A real per-uid quota would key this on the
/// caller uid (carried on the wire); here it is a single filesystem-wide budget.
const QUOTA_BYTES: usize = 6 * 1024 * 1024; // filesystem space budget (< region)
/// Per-file size cap. Bounds any single file (and is what `fstest` exercises with a
/// loop-written oversized file); comfortably above the largest app binary (~196 KiB).
// Per-file cap. Must exceed the largest seeded /Applications binary (the
// file manager is ~360 KB; 256 KiB silently refused it at seed time).
const MAX_FILE_BYTES: usize = 4 * 1024 * 1024;

const O_CREAT: u64 = 0x40;

// On-disk geometry (block == sector == 512 bytes).
const SECTOR: usize = 512;
const FSD_MAGIC: u32 = 0x4653_4432; // "FSD2"
/// v4 = v3 layout + per-inode owner records in the inode-sector tails.
const FSD_VERSION: u32 = 4;
/// Free-block bitmap sectors per layout version: v2 had one (4096 blocks =
/// 2 MiB — too small once /Applications + /Library are seeded); v3 has
/// enough to cover the whole partition. v2 volumes still mount as v2.
const BMP_SECTORS_V2: u64 = 1;
const BMP_SECTORS_V3: u64 = 4;
const BMP_MAX: usize = BMP_SECTORS_V3 as usize;
/// v2 geometry grown to 4 bitmap sectors (see module docs). Has owner records.
const FSD_VERSION_V2_GROWN: u32 = 5;
/// First data block holding a v5 volume's extra bitmap sectors.
const V2_GROWN_BMP_BLOCK: u64 = 4096;
const RESERVED_SECTORS: u64 = 16384; // 8 MiB region fsd owns at top of disk
const INODE_SECTORS: u64 = 16;
const JOURNAL_SECTORS: u64 = 64; // 1 header + up to 63 data sectors
const INODE_SIZE: usize = 160;
const INODES_PER_SECTOR: usize = SECTOR / INODE_SIZE; // 3
const INODE_COUNT: usize = INODE_SECTORS as usize * INODES_PER_SECTOR; // 48
/// Owner records in the inode-sector tail (see module docs).
const OWNER_OFF: usize = INODES_PER_SECTOR * INODE_SIZE; // 480
const OWNER_REC: usize = 10;
const OWNER_MAGIC: [u8; 2] = *b"OW";
const OWNER_SET: u16 = 0x8000;
const MAX_EXTENTS: usize = 6;
const NAME_MAX: usize = 128;
// Transport chunk: bytes per read-reply / write-payload RPC. Bigger chunks mean
// far fewer kernel<->fsd round-trips per file (each round-trip costs ~a scheduler
// tick), which is what made exec-from-fsd and large reads crawl. 3584 = 7 sectors,
// comfortably under one 4 KiB message and within the journal's MAX_TXN budget.
const MAX_REPLY: usize = 3584;
// Sectors a single mutation may stage in the write-ahead journal (data blocks +
// inode + bitmap). The on-disk journal reserves JOURNAL_SECTORS (64), so this can
// grow freely; 16 covers a full 3584-byte (7-block, +unaligned) write + metadata.
const MAX_TXN: usize = 16 + BMP_MAX;
const JRN_MAGIC: u32 = 0x4A_52_4E_31; // "JRN1"
const JRN_MAX_ENTRIES: usize = 63;

/// Demo master key for at-rest encryption. A real system seals a per-volume key
/// with the user's passphrase / a TPM; here it is a fixed constant so the
/// mechanism (keystream + XOR) can be demonstrated.
const MASTER_KEY: &[u8] = b"mikro-fsd-at-rest-key-v1";

/// Report a failed write on the console: kernel seed writes are
/// fire-and-forget, so this is the only place such a failure is visible.
/// Logged once per (path, errno) run: a seed streams a file in many chunks, and
/// a failure on one chunk would otherwise repeat for every following chunk.
fn log_write_err(path: &str, status: i64) {
    use core::sync::atomic::{AtomicU64, Ordering};
    static LAST: AtomicU64 = AtomicU64::new(0);
    let mut h: u64 = 0xcbf2_9ce4_8422_2325 ^ status as u64;
    for &b in path.as_bytes() {
        h = (h ^ b as u64).wrapping_mul(0x100_0000_01b3);
    }
    if LAST.swap(h, Ordering::Relaxed) == h {
        return;
    }
    sys::write(sys::STDERR, alloc::format!("[fsd] write {} failed: errno {}\n", path, -status).as_bytes());
}

fn reply(status: i64, data: &[u8]) {
    sys::fs_reply(status, data);
}
fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}
fn le64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

// ── allocation-free SHA-256 (single 64-byte block; messages <= 55 bytes) ──────
const SHA_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn sha256_short(msg: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    block[..msg.len()].copy_from_slice(msg);
    block[msg.len()] = 0x80;
    let bits = (msg.len() as u64) * 8;
    block[56..64].copy_from_slice(&bits.to_be_bytes());
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let mut w = [0u32; 64];
    for i in 0..16 {
        w[i] = u32::from_be_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
    }
    for i in 16..64 {
        let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
        let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
        w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
    }
    let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) =
        (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
    for i in 0..64 {
        let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = (e & f) ^ ((!e) & g);
        let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(SHA_K[i]).wrapping_add(w[i]);
        let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) ^ (a & c) ^ (b & c);
        let t2 = s0.wrapping_add(maj);
        hh = g; g = f; f = e; e = d.wrapping_add(t1); d = c; c = b; b = a; a = t1.wrapping_add(t2);
    }
    h[0] = h[0].wrapping_add(a); h[1] = h[1].wrapping_add(b); h[2] = h[2].wrapping_add(c);
    h[3] = h[3].wrapping_add(d); h[4] = h[4].wrapping_add(e); h[5] = h[5].wrapping_add(f);
    h[6] = h[6].wrapping_add(g); h[7] = h[7].wrapping_add(hh);
    let mut out = [0u8; 32];
    for i in 0..8 {
        out[i * 4..i * 4 + 4].copy_from_slice(&h[i].to_be_bytes());
    }
    out
}

/// 512-byte keystream for data block `b`: chunks of SHA256(KEY || b || counter).
fn crypt_block(b: u16, data: &[u8; SECTOR]) -> [u8; SECTOR] {
    let mut out = [0u8; SECTOR];
    let mut msg = [0u8; 33];
    let kl = MASTER_KEY.len(); // 23
    msg[..kl].copy_from_slice(MASTER_KEY);
    msg[kl..kl + 8].copy_from_slice(&(b as u64).to_le_bytes());
    for c in 0..(SECTOR / 32) {
        msg[kl + 8] = c as u8;
        let ks = sha256_short(&msg[..kl + 9]);
        for j in 0..32 {
            out[c * 32 + j] = data[c * 32 + j] ^ ks[j];
        }
    }
    out
}

// ── raw block I/O ────────────────────────────────────────────────────────────
/// Read one sector; None on a device error.
fn read_raw(lba: u64) -> Option<[u8; SECTOR]> {
    let mut buf = [0u8; SECTOR];
    if sys::blk_read(lba, 1, &mut buf) < 0 {
        return None;
    }
    Some(buf)
}
/// Read one sector, zeros on error (mount-time metadata scans).
fn read_raw_or_zero(lba: u64) -> [u8; SECTOR] {
    read_raw(lba).unwrap_or([0u8; SECTOR])
}
/// Write one sector; false on a device error.
#[must_use]
fn write_raw(lba: u64, buf: &[u8; SECTOR]) -> bool {
    sys::blk_write(lba, 1, buf) >= 0
}

#[derive(Clone, Copy)]
struct Inode {
    used: bool,
    is_dir: bool, // directory inode (no data/extents); else a regular file
    name: [u8; NAME_MAX],
    name_len: u8,
    size: u32,
    n_ext: u8,
    ext: [(u16, u16); MAX_EXTENTS], // (start_block, len) in data-block units
    /// Ownership record present (v4); else legacy defaults / inherited.
    has_owner: bool,
    mode: u16,
    uid: u32,
    gid: u32,
}
const EMPTY_INODE: Inode = Inode {
    used: false,
    is_dir: false,
    name: [0; NAME_MAX],
    name_len: 0,
    size: 0,
    n_ext: 0,
    ext: [(0, 0); MAX_EXTENTS],
    has_owner: false,
    mode: 0,
    uid: 0,
    gid: 0,
};

/// Creator identity carried in a request header.
#[derive(Clone, Copy)]
struct Creds {
    uid: u32,
    gid: u32,
    /// Requested mode for a create (0 = default 0644 file / 0755 dir).
    mode: u32,
}

impl Inode {
    fn name_eq(&self, s: &str) -> bool {
        self.used && &self.name[..self.name_len as usize] == s.as_bytes()
    }
}

struct Fs {
    base: u64,
    /// Home LBA of each bitmap sector (contiguous except on v5 volumes).
    bmp_lba: [u64; BMP_MAX],
    inode_lba: u64,
    journal_lba: u64,
    data_base: u64,
    data_blocks: usize,
    bitmap: [[u8; SECTOR]; BMP_MAX],
    /// Bitmap sectors this volume's layout has (`BMP_SECTORS_V2`/`_V3`).
    bmp_sectors: usize,
    /// Bitmap sectors modified since the last commit (bit k = sector k).
    bmp_dirty: u8,
    inodes: [Inode; INODE_COUNT],
    locked: [bool; INODE_COUNT], // advisory exclusive locks (runtime, not persisted)
    /// A committed transaction could not be written home: it stays in the
    /// journal for the next mount to replay, and every further mutation is
    /// refused (EIO) so nothing overwrites it.
    degraded: core::cell::Cell<bool>,
}

impl Fs {
    /// Returns `(fs, fresh)` — `fresh == true` if the region had to be formatted
    /// (no FSD2 superblock), so the kernel knows it must seed pivoted subtrees;
    /// `false` means an existing filesystem was mounted (data already on disk).
    fn mount() -> (Fs, bool) {
        let total = sys::blk_info();
        let total = if total > 0 { total as u64 } else { RESERVED_SECTORS };
        let base = total.saturating_sub(RESERVED_SECTORS);
        // The superblock's version picks the layout; a blank region is
        // formatted with the current (v3) layout.
        let sb = read_raw_or_zero(base);
        let fresh = le32(&sb[0..4]) != FSD_MAGIC;
        let ver = if fresh { FSD_VERSION } else { le32(&sb[4..8]) };
        // v2 and v5 share the v2 geometry (one bitmap sector before the inodes).
        let v2_geom = ver < 3 || ver == FSD_VERSION_V2_GROWN;
        let bmp_sectors = if ver < 3 { BMP_SECTORS_V2 } else { BMP_SECTORS_V3 };
        let bitmap_lba = base + 1;
        let inode_lba = bitmap_lba + if v2_geom { BMP_SECTORS_V2 } else { BMP_SECTORS_V3 };
        let journal_lba = inode_lba + INODE_SECTORS;
        let data_base = journal_lba + JOURNAL_SECTORS;
        let mut bmp_lba = [0u64; BMP_MAX];
        for (k, lba) in bmp_lba.iter_mut().enumerate() {
            *lba = if v2_geom && k > 0 { data_base + V2_GROWN_BMP_BLOCK + k as u64 - 1 } else { bitmap_lba + k as u64 };
        }
        // Usable blocks are capped at what the bitmap can track (indexing past
        // it panicked fsd); 16-bit block numbers cap it too.
        let data_blocks = ((RESERVED_SECTORS - (data_base - base)) as usize)
            .min(bmp_sectors as usize * SECTOR * 8)
            .min(u16::MAX as usize);
        let mut fs = Fs {
            base, bmp_lba, inode_lba, journal_lba, data_base, data_blocks,
            bitmap: [[0u8; SECTOR]; BMP_MAX],
            bmp_sectors: bmp_sectors as usize,
            bmp_dirty: 0,
            inodes: [EMPTY_INODE; INODE_COUNT],
            locked: [false; INODE_COUNT],
            degraded: core::cell::Cell::new(false),
        };
        fs.recover(); // replay a committed-but-unfinished journal first
        if !fresh {
            fs.load();
            if ver < 3 && !fs.degraded.get() {
                fs.grow_v2(&sb);
            }
            // v3 -> v4 is the same layout plus owner records: just bump it.
            if ver == 3 {
                let mut nsb = sb;
                nsb[4..8].copy_from_slice(&FSD_VERSION.to_le_bytes());
                if !write_raw(base, &nsb) {
                    sys::write(sys::STDERR, b"[fsd] superblock v4 upgrade write failed\n");
                }
            }
            sys::write(sys::STDOUT, b"\x1b[1;35m[fsd]\x1b[0m mounted on-disk /fsd (FSD2: bitmap+extents+journal+crypto)\n");
        } else {
            if !fs.format() {
                sys::write(sys::STDERR, b"[fsd] format: block write failed (read-only)\n");
                fs.degraded.set(true);
            }
            sys::write(sys::STDOUT, b"\x1b[1;35m[fsd]\x1b[0m formatted fresh on-disk /fsd (FSD2 v4)\n");
        }
        (fs, fresh)
    }

    /// Grow a v2 volume (2 MiB bitmap) to v5 in place: write bitmap sectors
    /// 1..3 into data blocks 4096..4098 (beyond anything v2 allocates), marking
    /// those blocks used, then flip the superblock version — the single-sector
    /// commit point. A crash before it leaves a valid v2 volume.
    fn grow_v2(&mut self, sb: &[u8; SECTOR]) {
        let blocks = ((RESERVED_SECTORS - (self.data_base - self.base)) as usize)
            .min(BMP_MAX * SECTOR * 8)
            .min(u16::MAX as usize);
        if blocks <= V2_GROWN_BMP_BLOCK as usize + BMP_MAX {
            return; // partition too small to gain anything
        }
        let mut extra = [[0u8; SECTOR]; BMP_MAX];
        for b in 0..BMP_MAX - 1 {
            let bit = V2_GROWN_BMP_BLOCK as usize + b;
            extra[bit / (SECTOR * 8)][(bit / 8) % SECTOR] |= 1 << (bit % 8);
        }
        for k in 1..BMP_MAX {
            if !write_raw(self.bmp_lba[k], &extra[k]) {
                sys::write(sys::STDERR, b"[fsd] v2 -> v5 grow: bitmap write failed; staying v2\n");
                return;
            }
        }
        let mut nsb = *sb;
        nsb[4..8].copy_from_slice(&FSD_VERSION_V2_GROWN.to_le_bytes());
        if !write_raw(self.base, &nsb) {
            sys::write(sys::STDERR, b"[fsd] v2 -> v5 grow: superblock write failed; staying v2\n");
            return;
        }
        for k in 1..BMP_MAX {
            self.bitmap[k] = extra[k];
        }
        self.bmp_sectors = BMP_MAX;
        self.data_blocks = blocks;
        sys::write(sys::STDOUT, alloc::format!(
            "[fsd] grew v2 volume to v5: {} KiB of data space (was 2048 KiB)\n", blocks / 2).as_bytes());
    }

    fn format(&mut self) -> bool {
        let zero = [0u8; SECTOR];
        let mut ok = true;
        for k in 0..self.bmp_sectors as u64 {
            ok &= write_raw(self.bmp_lba[k as usize], &zero);
        }
        for s in 0..INODE_SECTORS {
            ok &= write_raw(self.inode_lba + s, &zero);
        }
        ok &= write_raw(self.journal_lba, &zero);
        let mut sb = [0u8; SECTOR];
        sb[0..4].copy_from_slice(&FSD_MAGIC.to_le_bytes());
        sb[4..8].copy_from_slice(&FSD_VERSION.to_le_bytes());
        // Superblock last: a failed format leaves the region unformatted.
        ok = ok && write_raw(self.base, &sb);
        self.bitmap = [[0u8; SECTOR]; BMP_MAX];
        ok
    }

    fn load(&mut self) {
        for k in 0..self.bmp_sectors {
            self.bitmap[k] = read_raw_or_zero(self.bmp_lba[k]);
        }
        for s in 0..INODE_SECTORS as usize {
            let sec = read_raw_or_zero(self.inode_lba + s as u64);
            let has_owners = sec[510..512] == OWNER_MAGIC;
            for j in 0..INODES_PER_SECTOR {
                let idx = s * INODES_PER_SECTOR + j;
                if idx >= INODE_COUNT {
                    break;
                }
                let e = &sec[j * INODE_SIZE..(j + 1) * INODE_SIZE];
                if e[0] != 1 {
                    continue;
                }
                let mut nd = EMPTY_INODE;
                nd.used = true;
                nd.is_dir = e[158] == 1;
                let nlen = e[1..1 + NAME_MAX].iter().position(|&c| c == 0).unwrap_or(NAME_MAX);
                nd.name[..nlen].copy_from_slice(&e[1..1 + nlen]);
                nd.name_len = nlen as u8;
                nd.size = le32(&e[129..133]);
                let nx = (e[133] as usize).min(MAX_EXTENTS);
                for k in 0..nx {
                    let o = 134 + k * 4;
                    let (start, len) = (
                        u16::from_le_bytes([e[o], e[o + 1]]),
                        u16::from_le_bytes([e[o + 2], e[o + 3]]),
                    );
                    // A run past the data area (corrupt/hostile disk) would
                    // index past the bitmap on unlink and overflow `phys`:
                    // keep only the valid leading runs.
                    if start as usize + len as usize > self.data_blocks {
                        break;
                    }
                    nd.ext[k] = (start, len);
                    nd.n_ext += 1;
                }
                if has_owners {
                    let r = &sec[OWNER_OFF + j * OWNER_REC..OWNER_OFF + (j + 1) * OWNER_REC];
                    let m = u16::from_le_bytes([r[0], r[1]]);
                    if m & OWNER_SET != 0 {
                        nd.has_owner = true;
                        nd.mode = m & 0o7777;
                        nd.uid = le32(&r[2..6]);
                        nd.gid = le32(&r[6..10]);
                    }
                }
                self.inodes[idx] = nd;
            }
        }
    }

    // ── journaling ──────────────────────────────────────────────────────────
    /// Journal and apply one transaction. `Err` means it was NOT committed
    /// (nothing on disk changed; the caller rolls its in-memory state back).
    /// `Ok` means it is durable — if a home write then failed, the journal
    /// keeps it for the next mount and fsd goes read-only (`degraded`).
    fn commit(&self, writes: &[(u64, [u8; SECTOR])]) -> Result<(), i64> {
        if self.degraded.get() {
            return Err(EIO);
        }
        let n = writes.len();
        if n > JRN_MAX_ENTRIES {
            return Err(ENOSPC);
        }
        for (k, (_, buf)) in writes.iter().enumerate() {
            if !write_raw(self.journal_lba + 1 + k as u64, buf) {
                return Err(EIO);
            }
        }
        let mut h = [0u8; SECTOR];
        h[0..4].copy_from_slice(&JRN_MAGIC.to_le_bytes());
        h[4] = 1; // committed
        h[5..7].copy_from_slice(&(n as u16).to_le_bytes());
        for k in 0..n {
            h[8 + k * 8..16 + k * 8].copy_from_slice(&writes[k].0.to_le_bytes());
        }
        if !write_raw(self.journal_lba, &h) {
            return Err(EIO); // commit point not reached
        }
        let mut home_ok = true;
        for (lba, buf) in writes {
            // One retry (the kernel already resets + retries the device).
            if !write_raw(*lba, buf) && !write_raw(*lba, buf) {
                home_ok = false;
            }
        }
        if !home_ok || !write_raw(self.journal_lba, &[0u8; SECTOR]) {
            self.degraded.set(true);
            sys::write(sys::STDERR, b"[fsd] home write failed after commit: journal kept for replay, now read-only\n");
        }
        Ok(())
    }

    fn recover(&mut self) {
        let Some(h) = read_raw(self.journal_lba) else {
            sys::write(sys::STDERR, b"[fsd] journal header unreadable\n");
            return;
        };
        if le32(&h[0..4]) != JRN_MAGIC || h[4] != 1 {
            return;
        }
        let n = u16::from_le_bytes([h[5], h[6]]) as usize;
        let mut ok = true;
        for k in 0..n.min(JRN_MAX_ENTRIES) {
            let lba = le64(&h[8 + k * 8..16 + k * 8]);
            match read_raw(self.journal_lba + 1 + k as u64) {
                Some(buf) => ok &= write_raw(lba, &buf),
                None => ok = false,
            }
        }
        if ok && write_raw(self.journal_lba, &[0u8; SECTOR]) {
            sys::write(sys::STDOUT, b"\x1b[1;33m[fsd]\x1b[0m journal replayed (crash recovery)\n");
        } else {
            // Keep the committed journal for the next attempt; serve read-only.
            self.degraded.set(true);
            sys::write(sys::STDERR, b"[fsd] journal replay incomplete: read-only until it succeeds\n");
        }
    }

    // ── bitmap / extents ──────────────────────────────────────────────────────
    fn bit(&self, b: usize) -> bool {
        let (s, byte) = (b / (SECTOR * 8), (b / 8) % SECTOR);
        self.bitmap[s][byte] & (1 << (b % 8)) != 0
    }
    fn set_bit(&mut self, b: usize, v: bool) {
        let (s, byte) = (b / (SECTOR * 8), (b / 8) % SECTOR);
        if v {
            self.bitmap[s][byte] |= 1 << (b % 8);
        } else {
            self.bitmap[s][byte] &= !(1 << (b % 8));
        }
        self.bmp_dirty |= 1 << s;
    }

    /// The dirty bitmap sectors as journal writes (clears the dirty mask).
    fn take_dirty_bitmap(&mut self, out: &mut [(u64, [u8; SECTOR])]) -> usize {
        let mut n = 0;
        for k in 0..self.bmp_sectors {
            if self.bmp_dirty & (1 << k) != 0 && n < out.len() {
                out[n] = (self.bmp_lba[k], self.bitmap[k]);
                n += 1;
            }
        }
        self.bmp_dirty = 0;
        n
    }
    fn phys(&self, i: usize, lblk: usize) -> Option<u16> {
        let nd = &self.inodes[i];
        let mut acc = 0usize;
        for k in 0..nd.n_ext as usize {
            let (start, len) = nd.ext[k];
            if lblk < acc + len as usize {
                return Some(start + (lblk - acc) as u16);
            }
            acc += len as usize;
        }
        None
    }
    fn nblocks(&self, i: usize) -> usize {
        let nd = &self.inodes[i];
        (0..nd.n_ext as usize).map(|k| nd.ext[k].1 as usize).sum()
    }
    /// Start of the longest run of free blocks (first one on ties).
    fn largest_free_run(&self) -> Option<usize> {
        let (mut best, mut best_len) = (None, 0usize);
        let mut b = 0;
        while b < self.data_blocks {
            if self.bit(b) {
                b += 1;
                continue;
            }
            let start = b;
            while b < self.data_blocks && !self.bit(b) {
                b += 1;
            }
            if b - start > best_len {
                best = Some(start);
                best_len = b - start;
            }
        }
        best
    }
    /// Append one block to inode `i`. Files hold at most `MAX_EXTENTS` runs, so
    /// allocation is contiguity-first: extend the last run in place when the
    /// next block is free, otherwise open a new run at the start of the largest
    /// free gap. (First-fit filled the holes left by unlinked files one block
    /// run at a time and hit the extent cap — ENOSPC on a mostly empty volume.)
    fn grow_one(&mut self, i: usize) -> Option<u16> {
        let n_ext = self.inodes[i].n_ext as usize;
        if n_ext > 0 {
            let (start, len) = self.inodes[i].ext[n_ext - 1];
            let next = start as usize + len as usize;
            if next < self.data_blocks && !self.bit(next) {
                self.set_bit(next, true);
                self.inodes[i].ext[n_ext - 1].1 += 1;
                return Some(next as u16);
            }
        }
        if n_ext >= MAX_EXTENTS {
            return None;
        }
        let nb = self.largest_free_run()? as u16;
        self.set_bit(nb as usize, true);
        let nd = &mut self.inodes[i];
        let k = nd.n_ext as usize;
        nd.ext[k] = (nb, 1);
        nd.n_ext += 1;
        Some(nb)
    }
    fn read_data_block(&self, pb: u16) -> Option<[u8; SECTOR]> {
        Some(crypt_block(pb, &read_raw(self.data_base + pb as u64)?)) // XOR is symmetric
    }

    // ── inode (de)serialization ──────────────────────────────────────────────
    fn inode_sector_bytes(&self, sector: usize) -> [u8; SECTOR] {
        let mut buf = [0u8; SECTOR];
        for j in 0..INODES_PER_SECTOR {
            let idx = sector * INODES_PER_SECTOR + j;
            if idx >= INODE_COUNT {
                break;
            }
            let nd = &self.inodes[idx];
            if !nd.used {
                continue;
            }
            let e = &mut buf[j * INODE_SIZE..(j + 1) * INODE_SIZE];
            e[0] = 1;
            let nl = nd.name_len as usize;
            e[1..1 + nl].copy_from_slice(&nd.name[..nl]);
            e[129..133].copy_from_slice(&nd.size.to_le_bytes());
            e[133] = nd.n_ext;
            for k in 0..nd.n_ext as usize {
                let o = 134 + k * 4;
                e[o..o + 2].copy_from_slice(&nd.ext[k].0.to_le_bytes());
                e[o + 2..o + 4].copy_from_slice(&nd.ext[k].1.to_le_bytes());
            }
            e[158] = nd.is_dir as u8;
            if nd.has_owner {
                let r = &mut buf[OWNER_OFF + j * OWNER_REC..OWNER_OFF + (j + 1) * OWNER_REC];
                r[0..2].copy_from_slice(&((nd.mode & 0o7777) | OWNER_SET).to_le_bytes());
                r[2..6].copy_from_slice(&nd.uid.to_le_bytes());
                r[6..10].copy_from_slice(&nd.gid.to_le_bytes());
            }
        }
        buf[510..512].copy_from_slice(&OWNER_MAGIC);
        buf
    }
    fn inode_lba_of(&self, i: usize) -> u64 {
        self.inode_lba + (i / INODES_PER_SECTOR) as u64
    }

    fn find(&self, name: &str) -> Option<usize> {
        self.inodes.iter().position(|n| n.name_eq(name))
    }
    fn free_inode(&self) -> Option<usize> {
        self.inodes.iter().position(|n| !n.used)
    }

    /// Effective (mode, uid, gid) of inode `i`: its own record, else the
    /// legacy defaults (0755 dir / 0644 file) owned by the nearest ancestor
    /// that has a record (root if none).
    fn owner_of(&self, i: usize) -> (u16, u32, u32) {
        let nd = &self.inodes[i];
        if nd.has_owner {
            return (nd.mode, nd.uid, nd.gid);
        }
        let mode = if nd.is_dir { 0o755 } else { 0o644 };
        let name = &nd.name[..nd.name_len as usize];
        let mut end = name.len();
        while let Some(pos) = name[..end].iter().rposition(|&c| c == b'/') {
            if pos == 0 {
                break;
            }
            let anc = &name[..pos];
            if let Some(a) = self.inodes.iter().find(|n| n.used && n.has_owner && &n.name[..n.name_len as usize] == anc) {
                return (mode, a.uid, a.gid);
            }
            end = pos;
        }
        (mode, 0, 0)
    }

    // ── operations (each commits one journaled transaction) ───────────────────
    fn make_inode(&mut self, name: &str, is_dir: bool, who: Creds) -> Result<usize, i64> {
        let nb = name.as_bytes();
        if nb.len() > NAME_MAX {
            return Err(-36); // ENAMETOOLONG
        }
        let i = self.free_inode().ok_or(ENOSPC)?;
        let mut nd = EMPTY_INODE;
        nd.used = true;
        nd.is_dir = is_dir;
        nd.name[..nb.len()].copy_from_slice(nb);
        nd.name_len = nb.len() as u8;
        nd.has_owner = true;
        nd.uid = who.uid;
        nd.gid = who.gid;
        nd.mode = match who.mode as u16 & 0o7777 {
            0 if is_dir => 0o755,
            0 => 0o644,
            m => m,
        };
        self.inodes[i] = nd;
        let isec = self.inode_sector_bytes(i / INODES_PER_SECTOR);
        if let Err(e) = self.commit(&[(self.inode_lba_of(i), isec)]) {
            self.inodes[i] = EMPTY_INODE; // not committed: undo
            return Err(e);
        }
        Ok(i)
    }

    /// Ensure every ancestor directory of `path` exists as a dir inode (mkdir -p),
    /// stopping at the mount root (the first two path components, e.g. `/Library`).
    /// New ancestors belong to the requester, mode 0755.
    fn ensure_parents(&mut self, path: &str, who: Creds) -> Result<(), i64> {
        // ancestors: for "/a/b/c.txt" -> create "/a/b" (and "/a" if missing).
        let bytes = path.as_bytes();
        let dir = Creds { mode: 0o755, ..who };
        // find each '/' after index 0; the prefix up to it is an ancestor dir.
        let mut idx = 1;
        while idx < bytes.len() {
            if bytes[idx] == b'/' {
                let anc = &path[..idx];
                // skip the mount root itself (e.g. "/Library") — it is synthetic
                if anc.matches('/').count() >= 2 && self.find(anc).is_none() {
                    self.make_inode(anc, true, dir)?;
                }
            }
            idx += 1;
        }
        Ok(())
    }

    fn create(&mut self, name: &str, who: Creds) -> Result<usize, i64> {
        self.ensure_parents(name, who)?;
        self.make_inode(name, false, who)
    }

    fn mkdir(&mut self, name: &str, who: Creds) -> Result<usize, i64> {
        self.ensure_parents(name, who)?;
        match self.find(name) {
            Some(i) if self.inodes[i].is_dir => Ok(i), // already a dir
            Some(_) => Err(-17),                       // exists as a file
            None => self.make_inode(name, true, who),
        }
    }

    /// Set the owner and/or mode of inode `i` (SETOWNER flags).
    fn set_owner(&mut self, i: usize, uid: u32, gid: u32, mode: u16, flags: u64) -> i64 {
        if flags & SETOWNER_LEGACY_ONLY != 0 && self.inodes[i].has_owner {
            return 0; // already has an owner record: keep it
        }
        let saved = self.inodes[i];
        let (cur_mode, cur_uid, cur_gid) = self.owner_of(i);
        let nd = &mut self.inodes[i];
        nd.has_owner = true;
        nd.mode = if flags & SETOWNER_MODE != 0 { mode & 0o7777 } else { cur_mode };
        if flags & SETOWNER_OWNER != 0 {
            nd.uid = uid;
            nd.gid = gid;
        } else {
            nd.uid = cur_uid;
            nd.gid = cur_gid;
        }
        let isec = self.inode_sector_bytes(i / INODES_PER_SECTOR);
        match self.commit(&[(self.inode_lba_of(i), isec)]) {
            Ok(()) => 0,
            Err(e) => {
                self.inodes[i] = saved;
                e
            }
        }
    }

    fn used_bytes(&self) -> usize {
        self.inodes.iter().filter(|n| n.used).map(|n| n.size as usize).sum()
    }

    /// Write `data` at `off`. All-or-nothing: on any failure (ENOSPC, extent
    /// limit, transaction too large, read/commit I/O error) the inode, the
    /// bitmap and its dirty mask are restored, so blocks/extents allocated
    /// along the way are released, not leaked.
    fn write(&mut self, i: usize, off: usize, data: &[u8]) -> i64 {
        // Per-file cap: bound any single file (checked: `off` is the client's).
        if off.checked_add(data.len()).map_or(true, |end| end > MAX_FILE_BYTES) {
            return -27; // EFBIG
        }
        // Quota: reject growth that would exceed the filesystem budget.
        let growth = (off + data.len()).saturating_sub(self.inodes[i].size as usize);
        if self.used_bytes() + growth > QUOTA_BYTES {
            return -122; // EDQUOT
        }
        if self.degraded.get() {
            return EIO;
        }
        let saved_inode = self.inodes[i];
        let saved_bitmap = self.bitmap;
        let saved_dirty = self.bmp_dirty;
        let r = self.write_inner(i, off, data);
        if r < 0 {
            self.inodes[i] = saved_inode;
            self.bitmap = saved_bitmap;
            self.bmp_dirty = saved_dirty;
        }
        r
    }

    fn write_inner(&mut self, i: usize, off: usize, data: &[u8]) -> i64 {
        let mut txn: [(u64, [u8; SECTOR]); MAX_TXN] = [(0, [0u8; SECTOR]); MAX_TXN];
        let mut tc = 0usize;
        let mut pos = off;
        let mut dptr = 0usize;
        while dptr < data.len() {
            let lblk = pos / SECTOR;
            let boff = pos % SECTOR;
            // Newly allocated blocks still hold whatever a deleted file left
            // there: zero the holes a write past EOF skips (directly — they are
            // unreferenced on disk until the commit) and never read back a
            // fresh target block, so stale data can't show through.
            let mut fresh = false;
            while self.nblocks(i) <= lblk {
                let Some(nb) = self.grow_one(i) else {
                    return ENOSPC;
                };
                fresh = self.nblocks(i) - 1 == lblk;
                if !fresh && !write_raw(self.data_base + nb as u64, &crypt_block(nb, &[0u8; SECTOR])) {
                    return EIO;
                }
            }
            let pb = match self.phys(i, lblk) {
                Some(pb) => pb,
                None => return EIO,
            };
            let take = (SECTOR - boff).min(data.len() - dptr);
            // A whole-block overwrite or a fresh block needs no read-modify-write.
            let mut block = if take == SECTOR || fresh {
                [0u8; SECTOR]
            } else {
                match self.read_data_block(pb) {
                    Some(b) => b,
                    None => return EIO,
                }
            };
            block[boff..boff + take].copy_from_slice(&data[dptr..dptr + take]);
            if tc >= MAX_TXN - 1 - BMP_MAX {
                return ENOSPC; // would overflow the journal txn buffer
            }
            txn[tc] = (self.data_base + pb as u64, crypt_block(pb, &block));
            tc += 1;
            pos += take;
            dptr += take;
        }
        if (off + data.len()) as u32 > self.inodes[i].size {
            self.inodes[i].size = (off + data.len()) as u32;
        }
        txn[tc] = (self.inode_lba_of(i), self.inode_sector_bytes(i / INODES_PER_SECTOR));
        tc += 1;
        tc += self.take_dirty_bitmap(&mut txn[tc..]);
        match self.commit(&txn[..tc]) {
            Ok(()) => data.len() as i64,
            Err(e) => e,
        }
    }

    /// Read up to `MAX_REPLY` bytes into `out`, returning the count (or EIO).
    fn read(&self, i: usize, off: usize, len: usize, out: &mut [u8; MAX_REPLY]) -> i64 {
        let size = self.inodes[i].size as usize;
        if off >= size {
            return 0;
        }
        let end = off.saturating_add(len).min(size).min(off + MAX_REPLY);
        let mut pos = off;
        let mut o = 0usize;
        while pos < end {
            let lblk = pos / SECTOR;
            let boff = pos % SECTOR;
            let chunk = match self.phys(i, lblk) {
                Some(pb) => match self.read_data_block(pb) {
                    Some(b) => b,
                    None => return EIO,
                },
                None => [0u8; SECTOR],
            };
            let take = (SECTOR - boff).min(end - pos);
            out[o..o + take].copy_from_slice(&chunk[boff..boff + take]);
            pos += take;
            o += take;
        }
        o as i64
    }

    fn unlink(&mut self, i: usize) -> i64 {
        if self.degraded.get() {
            return EIO;
        }
        let saved_inode = self.inodes[i];
        let saved_bitmap = self.bitmap;
        let saved_dirty = self.bmp_dirty;
        let nd = self.inodes[i];
        for k in 0..nd.n_ext as usize {
            let (start, len) = nd.ext[k];
            for b in start..start + len {
                self.set_bit(b as usize, false);
            }
        }
        self.inodes[i] = EMPTY_INODE;
        let isec = self.inode_sector_bytes(i / INODES_PER_SECTOR);
        let mut txn: [(u64, [u8; SECTOR]); 1 + BMP_MAX] = [(0, [0u8; SECTOR]); 1 + BMP_MAX];
        txn[0] = (self.inode_lba_of(i), isec);
        let n = 1 + self.take_dirty_bitmap(&mut txn[1..]);
        match self.commit(&txn[..n]) {
            Ok(()) => {
                self.locked[i] = false;
                0
            }
            Err(e) => {
                self.inodes[i] = saved_inode;
                self.bitmap = saved_bitmap;
                self.bmp_dirty = saved_dirty;
                e
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn rust_main(_argc: usize, _argv: *const *const u8) -> i32 {
    // R2-P0 self-test: read the kernel MikroFS superblock (sector 100) to confirm
    // the HW_BLOCK-gated raw-device path works from Ring-3.
    // The kernel confines raw block I/O to fsd's own partition, so the probe
    // reads fsd's first sector (its FSD2 superblock), not the kernel's MikroFS.
    let probe_lba = (sys::blk_info().max(0) as u64).saturating_sub(RESERVED_SECTORS);
    let mut sbk = [0u8; 512];
    let r = sys::blk_read(probe_lba, 1, &mut sbk);
    if r >= 0 && sbk[..4] == FSD_MAGIC.to_le_bytes() {
        sys::write(sys::STDOUT, b"\x1b[1;35m[fsd]\x1b[0m FSD2 superblock read via SYS_BLK_READ (magic OK)\n");
    } else if r < 0 {
        sys::write(sys::STDERR, b"[fsd] SYS_BLK_READ failed\n");
    }

    // R6-P14 self-test: async block I/O. Submit a read of the probe sector and return
    // immediately, do other work while the disk runs (driven by the ATA completion
    // IRQ), then reap — and confirm it matches the synchronous read. Proves the
    // submission/completion path works end-to-end from Ring-3.
    {
        let mut ab = [0u8; 512];
        if sys::blk_submit(probe_lba) == 0 {
            let mut spins = 0u32;
            let mut work = 0u64;
            let status = loop {
                let r = sys::blk_reap(&mut ab);
                if r != 0 { break r; }          // 1=done(poll) 2=done(IRQ) <0=err
                // The submit returned without blocking — do unrelated work here while
                // the disk completes in the background, then poll the completion again.
                work = work.wrapping_add(1);
                spins += 1;
                if spins > 5_000_000 { break -1; }
            };
            let _ = work;
            if status == 2 && ab == sbk {
                sys::write(sys::STDOUT, b"\x1b[1;35m[fsd]\x1b[0m R6-P14 async block I/O: submit\xe2\x86\x92work\xe2\x86\x92reap OK, matches sync read, completed via IRQ\n");
            } else if status == 1 && ab == sbk {
                sys::write(sys::STDOUT, b"\x1b[1;35m[fsd]\x1b[0m R6-P14 async block I/O: submit\xe2\x86\x92work\xe2\x86\x92reap OK, matches sync read, completed via poll fallback\n");
            } else {
                sys::write(sys::STDERR, b"[fsd] R6-P14 async block I/O FAILED\n");
            }
        }
    }

    // R3-P0: publish ourselves in the service registry so clients can find the
    // filesystem server by name ("fs") instead of a hardcoded pid.
    if sys::svc_register("fs") == 0 {
        sys::write(sys::STDOUT, b"\x1b[1;35m[fsd]\x1b[0m registered service \"fs\" in the kernel registry\n");
    }

    let (mut fs, fresh) = Fs::mount();

    // Tell the kernel we are serving: it performs the boot-fs pivot (routes the
    // Data-volume subtrees here). On a fresh format it also seeds their resident
    // contents into us; on a remount the data is already on disk, so it skips
    // re-seeding (re-seeding ~1 MiB of apps every boot would be far too slow).
    sys::fs_ready(if fresh { 1 } else { 0 });

    let mut req = [0u8; 4096];
    loop {
        let n = sys::fs_next_request(&mut req);
        if n <= 0 {
            sys::sleep(1);
            continue;
        }
        let n = n as usize;
        if n < WIRE_HDR {
            reply(-22, &[]);
            continue;
        }
        let op = le32(&req[0..4]);
        let path_len = le32(&req[4..8]) as usize;
        let payload_len = le32(&req[8..12]) as usize;
        let arg0 = le64(&req[16..24]);
        let arg1 = le64(&req[24..32]);
        let who = Creds { uid: le32(&req[32..36]), gid: le32(&req[36..40]), mode: le32(&req[40..44]) };
        if WIRE_HDR + path_len + payload_len > n {
            reply(-22, &[]);
            continue;
        }
        let path = match core::str::from_utf8(&req[WIRE_HDR..WIRE_HDR + path_len]) {
            Ok(p) => p,
            Err(_) => {
                reply(-22, &[]);
                continue;
            }
        };
        let payload = &req[WIRE_HDR + path_len..WIRE_HDR + path_len + payload_len];

        match op {
            FS_OP_OPEN => {
                let flags = arg0;
                if fs.find(path).is_none() && (flags & O_CREAT) != 0 {
                    if let Err(e) = fs.create(path, who) {
                        reply(e, &[]);
                        continue;
                    }
                }
                match fs.find(path) {
                    Some(i) if fs.inodes[i].is_dir => reply(-21, &[]), // EISDIR
                    Some(i) => reply(0, &(fs.inodes[i].size as u64).to_le_bytes()),
                    None => reply(-2, &[]),
                }
            }
            FS_OP_STAT => match fs.find(path) {
                Some(i) => {
                    // reply: size u64, kind u8 (1 = dir), mode u16, uid u32, gid u32
                    let (mode, uid, gid) = fs.owner_of(i);
                    let mut s = [0u8; 19];
                    s[..8].copy_from_slice(&(fs.inodes[i].size as u64).to_le_bytes());
                    s[8] = fs.inodes[i].is_dir as u8;
                    s[9..11].copy_from_slice(&mode.to_le_bytes());
                    s[11..15].copy_from_slice(&uid.to_le_bytes());
                    s[15..19].copy_from_slice(&gid.to_le_bytes());
                    reply(0, &s);
                }
                None => reply(-2, &[]),
            },
            FS_OP_READ => match fs.find(path) {
                Some(i) => {
                    let mut buf = [0u8; MAX_REPLY];
                    let nread = fs.read(i, arg0 as usize, arg1 as usize, &mut buf);
                    if nread < 0 {
                        reply(nread, &[]);
                    } else {
                        reply(nread, &buf[..nread as usize]);
                    }
                }
                None => reply(-2, &[]),
            },
            FS_OP_SETOWNER => match fs.find(path) {
                Some(i) => {
                    let st = fs.set_owner(i, arg0 as u32, (arg0 >> 32) as u32, arg1 as u16, arg1 >> 16);
                    reply(st, &[]);
                }
                None => reply(-2, &[]),
            },
            FS_OP_WRITE => {
                let i = match fs.find(path) {
                    Some(i) => i,
                    None => match fs.create(path, who) {
                        Ok(i) => i,
                        Err(e) => {
                            log_write_err(path, e);
                            reply(e, &[]);
                            continue;
                        }
                    },
                };
                if fs.inodes[i].is_dir {
                    reply(-21, &[]); // EISDIR
                    continue;
                }
                let st = fs.write(i, arg0 as usize, payload);
                if st < 0 {
                    log_write_err(path, st);
                }
                reply(st, &[]);
            }
            FS_OP_MKDIR => match fs.mkdir(path, who) {
                Ok(_) => reply(0, &[]),
                Err(e) => reply(e, &[]), // EEXIST (exists as a file) / ENOSPC / EIO
            },
            FS_OP_READDIR => {
                // List entries directly under the requested directory `path` (any
                // mount, e.g. /fsd or /data). Collect into a stack list, sort, pick.
                let idx = arg1 as usize;
                let mut names: [&str; INODE_COUNT] = [""; INODE_COUNT];
                let mut cnt = 0usize;
                for nd in fs.inodes.iter() {
                    if !nd.used {
                        continue;
                    }
                    if let Ok(full) = core::str::from_utf8(&nd.name[..nd.name_len as usize]) {
                        if let Some(rest) = full.strip_prefix(path) {
                            let rest = rest.strip_prefix('/').unwrap_or(rest);
                            if !rest.is_empty() && !rest.contains('/') {
                                names[cnt] = rest;
                                cnt += 1;
                            }
                        }
                    }
                }
                names[..cnt].sort_unstable();
                if idx < cnt {
                    reply(names[idx].len() as i64, names[idx].as_bytes());
                } else {
                    reply(0, &[]);
                }
            }
            FS_OP_UNLINK => match fs.find(path) {
                Some(i) => {
                    let st = fs.unlink(i);
                    reply(st, &[]);
                }
                None => reply(-2, &[]),
            },
            FS_OP_LOCK => match fs.find(path) {
                Some(i) => {
                    if arg0 == 1 {
                        // lock
                        if fs.locked[i] {
                            reply(-11, &[]); // EAGAIN: already locked
                        } else {
                            fs.locked[i] = true;
                            reply(0, &[]);
                        }
                    } else {
                        // unlock
                        fs.locked[i] = false;
                        reply(0, &[]);
                    }
                }
                None => reply(-2, &[]),
            },
            FS_OP_STATFS => {
                let used_blocks = (0..fs.data_blocks).filter(|&b| fs.bit(b)).count();
                let inodes_used = fs.inodes.iter().filter(|n| n.used).count();
                let vals = [
                    QUOTA_BYTES as u64,
                    fs.used_bytes() as u64,
                    fs.data_blocks as u64,
                    used_blocks as u64,
                    inodes_used as u64,
                    INODE_COUNT as u64,
                ];
                let mut out = [0u8; 48];
                for (k, v) in vals.iter().enumerate() {
                    out[k * 8..k * 8 + 8].copy_from_slice(&v.to_le_bytes());
                }
                reply(0, &out);
            }
            _ => reply(-22, &[]),
        }
    }
}
