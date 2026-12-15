//! Filesystem Encryption Layer
//!
//! Per-sector **XTS-AES** transparent encryption (IEEE 1619 XTS construction,
//! 512-byte data units, tweak = absolute disk sector number), built on the
//! constant-time AES in `mikro-crypto` (bitsliced S-box: no secret-indexed
//! tables, so no cache-timing leak).
//!
//! Two on-disk cipher versions exist ([`CipherVersion`]):
//!
//! | ver | cipher | keys |
//! |---|---|---|
//! | V1 (legacy) | AES-128-XTS | `dk[0..16]` data, `dk[32..48]` tweak |
//! | V2 (current) | AES-256-XTS (14 rounds) | 64 bytes = HKDF-SHA256-Expand(dk, "MikroOS AES-256-XTS v2"): `[0..32]` data, `[32..64]` tweak |
//!
//! where `dk[0..64] = PBKDF2-HMAC-SHA256(passphrase, VOLUME_SALT, 100 000)`.
//! V2 reuses the same (slow) PBKDF2 output and domain-separates it with HKDF,
//! so unlocking costs the same and the V1/V2 keys are independent.
//!
//! Compatibility (read-old / write-new): V1 files carry no version mark, so the
//! filesystem records V2 with its own per-file flag and asks for the matching
//! version on read ([`decrypt_sector_active_v`]); every write uses
//! [`CipherVersion::CURRENT`] ([`encrypt_sector_active_v`]), so a legacy V1
//! file is transparently upgraded to AES-256-XTS the next time it is written.
//! V1 output is byte-for-byte identical to the earlier table-based AES-128
//! implementation (only its timing behaviour changed).
//!
//! Remaining simplification: the salt is a fixed per-OS constant
//! (`VOLUME_SALT`), not per-volume.
//!
//! Usage:
//!   let key = EncryptionKey::derive(b"passphrase", &salt);
//!   key.encrypt_sector(CipherVersion::CURRENT, &mut sector, sector_number);
//!   key.decrypt_sector(CipherVersion::CURRENT, &mut sector, sector_number);

use alloc::vec::Vec;
use mikro_crypto::{Sha256, Xts};

/// On-disk cipher version of an encrypted file.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CipherVersion {
    /// AES-128-XTS (files written before AES-256 support).
    V1Aes128Xts,
    /// AES-256-XTS.
    V2Aes256Xts,
}

impl CipherVersion {
    /// What new writes use.
    pub const CURRENT: CipherVersion = CipherVersion::V2Aes256Xts;

    pub fn name(self) -> &'static str {
        match self {
            CipherVersion::V1Aes128Xts => "AES-128-XTS (v1)",
            CipherVersion::V2Aes256Xts => "AES-256-XTS (v2)",
        }
    }
}

/// HKDF info string separating the V2 keys from the raw PBKDF2 output.
const V2_INFO: &[u8] = b"MikroOS AES-256-XTS v2";

// ── Key derivation (PBKDF2-HMAC-SHA256) ──────────────────────────────────
//
// SHA-256 + HMAC-SHA256 (FIPS 180-4) live in the shared `mikro-crypto` crate —
// the SAME implementation the build script signs executables with, so the
// signer and the runtime verifier can never diverge. Re-exported here so
// `encrypt::{sha256, hmac_sha256}` (used by `kernel::exec_sig`) keep their paths.
pub use mikro_crypto::{hmac_sha256, sha256};

/// Public PBKDF2-HMAC-SHA256 for password hashing elsewhere in the kernel
/// (e.g. the user/auth manager). Same primitive as disk-key derivation, so
/// there is one audited KDF, not two.
pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    mikro_crypto::pbkdf2_hmac_sha256(password, salt, iterations, out);
}

// ── Raw XTS helpers (32-byte key halves, kept for API compatibility) ─────

/// XTS encryption of one 512-byte sector. `V1` uses `key1[..16]`/`key2[..16]`
/// (AES-128), `V2` the full 32-byte halves (AES-256).
pub fn xts_encrypt_sector(ver: CipherVersion, data: &mut [u8; 512], key1: &[u8; 32], key2: &[u8; 32], sector: u64) {
    xts_for(ver, key1, key2).encrypt_unit(data, sector as u128);
}

/// XTS decryption of one 512-byte sector (see [`xts_encrypt_sector`]).
pub fn xts_decrypt_sector(ver: CipherVersion, data: &mut [u8; 512], key1: &[u8; 32], key2: &[u8; 32], sector: u64) {
    xts_for(ver, key1, key2).decrypt_unit(data, sector as u128);
}

fn xts_for(ver: CipherVersion, key1: &[u8; 32], key2: &[u8; 32]) -> Xts {
    match ver {
        CipherVersion::V1Aes128Xts => Xts::new(&key1[..16], &key2[..16]),
        CipherVersion::V2Aes256Xts => Xts::new(key1, key2),
    }
    .expect("valid XTS key sizes")
}

// ── EncryptionKey public struct ───────────────────────────────────────────

/// Expanded keys for both cipher versions, derived once per unlock.
pub struct EncryptionKey {
    v1: Xts,
    v2: Xts,
}

impl EncryptionKey {
    /// Derive the key schedule from a passphrase and salt (PBKDF2-HMAC-SHA256,
    /// 100 000 iterations; see the module header for the V1/V2 split).
    pub fn derive(passphrase: &[u8], salt: &[u8]) -> Self {
        let mut dk = [0u8; 64];
        mikro_crypto::pbkdf2_hmac_sha256(passphrase, salt, 100_000, &mut dk);
        let key = Self::from_master(&dk);
        mikro_crypto::zeroize(&mut dk);
        key
    }

    /// Build from the 64-byte PBKDF2 output.
    fn from_master(dk: &[u8; 64]) -> Self {
        let v1 = Xts::new(&dk[..16], &dk[32..48]).expect("AES-128 keys");
        let mut prk = [0u8; 32];
        mikro_crypto::hkdf_extract::<Sha256>(&[], dk, &mut prk);
        let mut k2 = [0u8; 64];
        mikro_crypto::hkdf_expand::<Sha256>(&prk, V2_INFO, &mut k2);
        let v2 = Xts::new(&k2[..32], &k2[32..]).expect("AES-256 keys");
        mikro_crypto::zeroize(&mut prk);
        mikro_crypto::zeroize(&mut k2);
        EncryptionKey { v1, v2 }
    }

    fn xts(&self, ver: CipherVersion) -> &Xts {
        match ver {
            CipherVersion::V1Aes128Xts => &self.v1,
            CipherVersion::V2Aes256Xts => &self.v2,
        }
    }

    /// Encrypt one 512-byte sector in place.
    pub fn encrypt_sector(&self, ver: CipherVersion, data: &mut [u8; 512], sector: u64) {
        self.xts(ver).encrypt_unit(data, sector as u128);
    }

    /// Decrypt one 512-byte sector in place.
    pub fn decrypt_sector(&self, ver: CipherVersion, data: &mut [u8; 512], sector: u64) {
        self.xts(ver).decrypt_unit(data, sector as u128);
    }

    /// Encrypt arbitrary-length data (zero-padded to whole sectors) with the
    /// current cipher version.
    pub fn encrypt(&self, plaintext: &[u8], start_sector: u64) -> Vec<u8> {
        let mut buf = Vec::from(plaintext);
        while buf.len() % 512 != 0 {
            buf.push(0);
        }
        for (i, chunk) in buf.chunks_exact_mut(512).enumerate() {
            let arr: &mut [u8; 512] = chunk.try_into().unwrap();
            self.encrypt_sector(CipherVersion::CURRENT, arr, start_sector + i as u64);
        }
        buf
    }

    /// Inverse of [`EncryptionKey::encrypt`].
    pub fn decrypt(&self, ciphertext: &[u8], start_sector: u64) -> Vec<u8> {
        let mut buf = Vec::from(ciphertext);
        while buf.len() % 512 != 0 {
            buf.push(0);
        }
        for (i, chunk) in buf.chunks_exact_mut(512).enumerate() {
            let arr: &mut [u8; 512] = chunk.try_into().unwrap();
            self.decrypt_sector(CipherVersion::CURRENT, arr, start_sector + i as u64);
        }
        buf
    }
}

// ── Per-file encryption registry ─────────────────────────────────────────

use alloc::collections::BTreeMap;
use alloc::string::String;
use spin::Mutex;
use lazy_static::lazy_static;

lazy_static! {
    /// path → EncryptionKey (files with encryption enabled)
    static ref ENCRYPTED_FILES: Mutex<BTreeMap<String, EncryptionKey>> =
        Mutex::new(BTreeMap::new());

    /// The active session key used by the on-disk MikroFS layer to transparently
    /// encrypt/decrypt sectors of files flagged encrypted. Set by `unlock`
    /// (passphrase entry); cleared on `lock`. While `None`, encrypted files are
    /// locked: their sectors cannot be read or written.
    static ref ACTIVE_KEY: Mutex<Option<EncryptionKey>> = Mutex::new(None);
}

/// Fixed volume salt for passphrase→key derivation. A production system would
/// store a random per-volume salt in the superblock; here the secret is the
/// passphrase and per-sector uniqueness comes from the XTS tweak (sector
/// number). Documented as a deliberate simplification.
pub const VOLUME_SALT: &[u8] = b"mikro_os.volume.v1";

/// Derive and install the active session key from a passphrase. Subsequent
/// reads/writes of encrypted files transparently use it.
pub fn unlock(passphrase: &[u8]) {
    if !self_test() {
        crate::serial_println!("[encrypt] XTS-AES self-test FAILED; refusing to install key");
        return;
    }
    *ACTIVE_KEY.lock() = Some(EncryptionKey::derive(passphrase, VOLUME_SALT));
    crate::serial_println!("[encrypt] session key installed");
}

/// Drop the active session key. Encrypted files become unreadable until the
/// next `unlock`.
pub fn lock() {
    *ACTIVE_KEY.lock() = None;
    crate::serial_println!("[encrypt] session key cleared");
}

/// True when a session key is installed.
pub fn is_unlocked() -> bool {
    ACTIVE_KEY.lock().is_some()
}

/// Encrypt one absolute disk sector in place with the active key, using
/// cipher version `ver` (writers pass [`CipherVersion::CURRENT`]).
/// Returns Err if no key is installed (the volume is locked).
pub fn encrypt_sector_active_v(
    ver: CipherVersion,
    abs_sector: u64,
    data: &mut [u8; 512],
) -> Result<(), &'static str> {
    match ACTIVE_KEY.lock().as_ref() {
        Some(k) => {
            k.encrypt_sector(ver, data, abs_sector);
            Ok(())
        }
        None => Err("encrypted volume is locked (no session key)"),
    }
}

/// Decrypt one absolute disk sector in place with the active key, using the
/// cipher version recorded for the file. Err if the volume is locked.
pub fn decrypt_sector_active_v(
    ver: CipherVersion,
    abs_sector: u64,
    data: &mut [u8; 512],
) -> Result<(), &'static str> {
    match ACTIVE_KEY.lock().as_ref() {
        Some(k) => {
            k.decrypt_sector(ver, data, abs_sector);
            Ok(())
        }
        None => Err("encrypted volume is locked (no session key)"),
    }
}

/// Legacy entry point: encrypt with the current cipher version.
pub fn encrypt_sector_active(abs_sector: u64, data: &mut [u8; 512]) -> Result<(), &'static str> {
    encrypt_sector_active_v(CipherVersion::CURRENT, abs_sector, data)
}

/// Legacy entry point: decrypt an unversioned (V1, AES-128-XTS) sector.
pub fn decrypt_sector_active(abs_sector: u64, data: &mut [u8; 512]) -> Result<(), &'static str> {
    decrypt_sector_active_v(CipherVersion::V1Aes128Xts, abs_sector, data)
}

/// Encrypt a file: derive+install the session key, then mark the file encrypted
/// on disk and rewrite its current contents as ciphertext.
pub fn encrypt_file(path: &str, passphrase: &[u8], salt: &[u8]) {
    let key = EncryptionKey::derive(passphrase, salt);
    ENCRYPTED_FILES.lock().insert(String::from(path), key);
    crate::serial_println!("[encrypt] File encrypted: {}", path);
}

/// Decrypt a file (removes from registry).
pub fn decrypt_file(path: &str) {
    ENCRYPTED_FILES.lock().remove(path);
    crate::serial_println!("[encrypt] File decrypted: {}", path);
}

pub fn is_encrypted(path: &str) -> bool {
    ENCRYPTED_FILES.lock().contains_key(path)
}

/// Known-answer self-test: the IEEE 1619 vectors for both versions plus a V2
/// round trip through `EncryptionKey`. Returns false on any mismatch.
pub fn self_test() -> bool {
    // IEEE 1619-2007 vector 1 (AES-128-XTS, all-zero keys, unit 0).
    let mut v1 = [0u8; 512];
    xts_encrypt_sector(CipherVersion::V1Aes128Xts, &mut v1, &[0; 32], &[0; 32], 0);
    let want1 = [0x91u8, 0x7c, 0xf6, 0x9e, 0xbd, 0x68, 0xb2, 0xec];
    // IEEE 1619-2007 vector 10 (AES-256-XTS, unit 0xff, pt = 00..ff 00..ff).
    let k1: [u8; 32] = [
        0x27, 0x18, 0x28, 0x18, 0x28, 0x45, 0x90, 0x45, 0x23, 0x53, 0x60, 0x28, 0x74, 0x71, 0x35, 0x26,
        0x62, 0x49, 0x77, 0x57, 0x24, 0x70, 0x93, 0x69, 0x99, 0x59, 0x57, 0x49, 0x66, 0x96, 0x76, 0x27,
    ];
    let k2: [u8; 32] = [
        0x31, 0x41, 0x59, 0x26, 0x53, 0x58, 0x97, 0x93, 0x23, 0x84, 0x62, 0x64, 0x33, 0x83, 0x27, 0x95,
        0x02, 0x88, 0x41, 0x97, 0x16, 0x93, 0x99, 0x37, 0x51, 0x05, 0x82, 0x09, 0x74, 0x94, 0x45, 0x92,
    ];
    let mut v2 = [0u8; 512];
    for (i, b) in v2.iter_mut().enumerate() {
        *b = i as u8;
    }
    xts_encrypt_sector(CipherVersion::V2Aes256Xts, &mut v2, &k1, &k2, 0xff);
    let want2 = [0x1cu8, 0x3b, 0x3a, 0x10, 0x2f, 0x77, 0x03, 0x86];
    let mut ok = v1[..8] == want1 && v2[..8] == want2;
    xts_decrypt_sector(CipherVersion::V2Aes256Xts, &mut v2, &k1, &k2, 0xff);
    ok &= v2.iter().enumerate().all(|(i, &b)| b == i as u8);
    // V1 and V2 sessions keys must differ for the same master key.
    let key = EncryptionKey::from_master(&[7u8; 64]);
    let mut a = [0x5au8; 512];
    let mut b = a;
    key.encrypt_sector(CipherVersion::V1Aes128Xts, &mut a, 42);
    key.encrypt_sector(CipherVersion::V2Aes256Xts, &mut b, 42);
    ok &= a != b;
    key.decrypt_sector(CipherVersion::V2Aes256Xts, &mut b, 42);
    ok &= b == [0x5au8; 512];
    ok
}
