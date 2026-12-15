//! MikroOS keychain — a small persistent secret store.
//!
//! Included by the `keychain`, `curl` and `wget` binaries via
//! `#[path = "../keychain.rs"] mod keychain;`. References the sibling modules as
//! `crate::sys` / `crate::util`.
//!
//! Records live in `/etc/keychain.db`, one per line:
//!   `v1<TAB>base64(service)<TAB>base64(account)<TAB>kind<TAB>base64(cipher)`
//! The secret is XORed with a SHA-256 keystream keyed on a fixed master and the
//! (service, account) pair, so the file is not plaintext at rest. This is
//! obfuscation, NOT strong encryption — a determined local attacker who can read
//! the binary can recover the master. Real protection (per-user master key,
//! TLS private-key isolation) lands with the staged TLS work; the store schema
//! already carries a `kind` so it can hold `password`, `token`, `ca-cert` and
//! `client-key` entries side by side.

#![allow(dead_code)]

use alloc::string::String;
use alloc::vec::Vec;

use crate::sys;
use crate::util;

pub const STORE_PATH: &[u8] = b"/etc/keychain.db";

/// Domain-separation master for the keystream. Obfuscation only (see above).
const MASTER: &[u8] = b"mikro-keychain-v1-master-7f3a";

#[derive(Clone)]
pub struct Entry {
    pub service: Vec<u8>,
    pub account: Vec<u8>,
    /// `password`, `token`, `ca-cert`, `client-key`, … (free-form ascii word).
    pub kind: String,
    pub secret: Vec<u8>,
}

/// Derive the XOR keystream for one record and (de)obfuscate `data` in place.
fn crypt(service: &[u8], account: &[u8], data: &mut [u8]) {
    let mut block: [u8; 32] = [0; 32];
    let mut have = 0usize;
    let mut counter: u32 = 0;
    for byte in data.iter_mut() {
        if have == 0 {
            let mut msg = Vec::with_capacity(MASTER.len() + service.len() + account.len() + 6);
            msg.extend_from_slice(MASTER);
            msg.extend_from_slice(service);
            msg.push(0);
            msg.extend_from_slice(account);
            msg.push(0);
            msg.extend_from_slice(&counter.to_le_bytes());
            block = mikro_crypto::sha256(&msg);
            have = 32;
            counter += 1;
        }
        *byte ^= block[32 - have];
        have -= 1;
    }
}

/// Load all entries from the store. Missing/empty store → empty Vec.
pub fn load() -> Vec<Entry> {
    let raw = match util::read_file(STORE_PATH) {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();
    for line in raw.split(|&c| c == b'\n') {
        let line = trim(line);
        if line.is_empty() {
            continue;
        }
        let mut f = line.split(|&c| c == b'\t');
        if f.next() != Some(b"v1") {
            continue;
        }
        let (svc_b, acc_b, kind_b, cipher_b) = match (f.next(), f.next(), f.next(), f.next()) {
            (Some(a), Some(b), Some(c), Some(d)) => (a, b, c, d),
            _ => continue,
        };
        let service = match util::base64_decode(svc_b) {
            Some(v) => v,
            None => continue,
        };
        let account = match util::base64_decode(acc_b) {
            Some(v) => v,
            None => continue,
        };
        let mut secret = match util::base64_decode(cipher_b) {
            Some(v) => v,
            None => continue,
        };
        crypt(&service, &account, &mut secret);
        out.push(Entry {
            service,
            account,
            kind: String::from_utf8_lossy(kind_b).into_owned(),
            secret,
        });
    }
    out
}

/// Persist the entire set of entries, replacing the store (mode 0600).
pub fn store(entries: &[Entry]) -> Result<(), i64> {
    let mut out: Vec<u8> = Vec::new();
    for e in entries {
        let mut cipher = e.secret.clone();
        crypt(&e.service, &e.account, &mut cipher);
        out.extend_from_slice(b"v1\t");
        out.extend_from_slice(util::base64_encode(&e.service).as_bytes());
        out.push(b'\t');
        out.extend_from_slice(util::base64_encode(&e.account).as_bytes());
        out.push(b'\t');
        out.extend_from_slice(e.kind.as_bytes());
        out.push(b'\t');
        out.extend_from_slice(util::base64_encode(&cipher).as_bytes());
        out.push(b'\n');
    }
    let path = util::cstr(STORE_PATH);
    let fd = sys::open(&path, sys::O_WRONLY | sys::O_CREAT | sys::O_TRUNC, 0o600);
    if fd < 0 {
        return Err(fd);
    }
    let mut off = 0usize;
    while off < out.len() {
        let n = sys::write(fd, &out[off..]);
        if n <= 0 {
            sys::close(fd);
            return Err(if n == 0 { -5 } else { n });
        }
        off += n as usize;
    }
    sys::close(fd);
    Ok(())
}

/// Insert or replace the entry for (service, account).
pub fn upsert(entry: Entry) -> Result<(), i64> {
    let mut all = load();
    if let Some(slot) = all
        .iter_mut()
        .find(|e| e.service == entry.service && e.account == entry.account)
    {
        *slot = entry;
    } else {
        all.push(entry);
    }
    store(&all)
}

/// Remove the entry for (service, account). Returns true if one was removed.
pub fn remove(service: &[u8], account: &[u8]) -> Result<bool, i64> {
    let mut all = load();
    let before = all.len();
    all.retain(|e| !(e.service == service && e.account == account));
    let removed = all.len() != before;
    if removed {
        store(&all)?;
    }
    Ok(removed)
}

/// Look up the secret for an exact (service, account) pair.
pub fn get(service: &[u8], account: &[u8]) -> Option<Entry> {
    load()
        .into_iter()
        .find(|e| e.service == service && e.account == account)
}

/// First entry for a service (any account) — used by curl/wget for "use whatever
/// credential is stored for this host".
pub fn first_for_service(service: &[u8]) -> Option<Entry> {
    load().into_iter().find(|e| e.service == service)
}

fn trim(l: &[u8]) -> &[u8] {
    let mut s = 0;
    let mut e = l.len();
    while s < e && (l[s] == b'\r' || l[s] == b' ' || l[s] == b'\t') {
        s += 1;
    }
    while e > s && (l[e - 1] == b'\r' || l[e - 1] == b' ') {
        e -= 1;
    }
    &l[s..e]
}
