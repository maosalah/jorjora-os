//! TLS 1.3 client state machine, key schedule and record layer (RFC 8446).

use alloc::vec::Vec;

use mikro_crypto::chacha::{chacha20poly1305_open, chacha20poly1305_seal};
use mikro_crypto::{ec, x25519, x25519_public, AesGcm, AnyHash, HashAlg};

use crate::x509::{self, Certificate, KeyType, SigAlg};
use crate::{Error, Transport};

// ── Constants ────────────────────────────────────────────────────────────────

const CT_CHANGE_CIPHER_SPEC: u8 = 20;
const CT_ALERT: u8 = 21;
const CT_HANDSHAKE: u8 = 22;
const CT_APPLICATION_DATA: u8 = 23;

const HS_CLIENT_HELLO: u8 = 1;
const HS_SERVER_HELLO: u8 = 2;
const HS_NEW_SESSION_TICKET: u8 = 4;
const HS_ENCRYPTED_EXTENSIONS: u8 = 8;
const HS_CERTIFICATE: u8 = 11;
const HS_CERTIFICATE_REQUEST: u8 = 13;
const HS_CERTIFICATE_VERIFY: u8 = 15;
const HS_FINISHED: u8 = 20;
const HS_KEY_UPDATE: u8 = 24;
const HS_MESSAGE_HASH: u8 = 254;

const EXT_SERVER_NAME: u16 = 0;
const EXT_SUPPORTED_GROUPS: u16 = 10;
const EXT_SIGNATURE_ALGORITHMS: u16 = 13;
const EXT_SUPPORTED_VERSIONS: u16 = 43;
const EXT_COOKIE: u16 = 44;
const EXT_KEY_SHARE: u16 = 51;

const GROUP_X25519: u16 = 0x001d;
const GROUP_P256: u16 = 0x0017;

const MAX_PLAINTEXT: usize = 16384;
const MAX_CIPHERTEXT: usize = MAX_PLAINTEXT + 256;
const MAX_HANDSHAKE: usize = 64 * 1024;

/// SHA-256("HelloRetryRequest")
const HRR_RANDOM: [u8; 32] = [
    0xcf, 0x21, 0xad, 0x74, 0xe5, 0x9a, 0x61, 0x11, 0xbe, 0x1d, 0x8c, 0x02, 0x1e, 0x65, 0xb8, 0x91, 0xc2,
    0xa2, 0x11, 0x16, 0x7a, 0xbb, 0x8c, 0x5e, 0x07, 0x9e, 0x09, 0xe2, 0xc8, 0xa8, 0x33, 0x9c,
];

const SIG_SCHEMES: &[u16] = &[
    0x0403, // ecdsa_secp256r1_sha256
    0x0503, // ecdsa_secp384r1_sha384
    0x0804, // rsa_pss_rsae_sha256
    0x0805, // rsa_pss_rsae_sha384
    0x0806, // rsa_pss_rsae_sha512
    0x0807, // ed25519
    0x0401, // rsa_pkcs1_sha256 (certificates only)
    0x0501, // rsa_pkcs1_sha384 (certificates only)
    0x0601, // rsa_pkcs1_sha512 (certificates only)
];

#[derive(Clone, Copy)]
struct Suite {
    id: u16,
    hash: HashAlg,
    key_len: usize,
    chacha: bool,
    name: &'static str,
}

/// Client preference order. ChaCha20 first: it is the fastest suite in pure
/// software (no AES-NI under QEMU TCG).
const SUITES: [Suite; 3] = [
    Suite { id: 0x1303, hash: HashAlg::Sha256, key_len: 32, chacha: true, name: "TLS_CHACHA20_POLY1305_SHA256" },
    Suite { id: 0x1301, hash: HashAlg::Sha256, key_len: 16, chacha: false, name: "TLS_AES_128_GCM_SHA256" },
    Suite { id: 0x1302, hash: HashAlg::Sha384, key_len: 32, chacha: false, name: "TLS_AES_256_GCM_SHA384" },
];

// ── Public configuration / info ──────────────────────────────────────────────

/// Client configuration.
pub struct Config<'a> {
    /// Trust anchors (DER). Usually `&mikro_tls::roots::root_ders()`.
    pub roots: &'a [&'a [u8]],
    /// Current Unix time for certificate validity checks; None skips them.
    pub now: Option<i64>,
    /// false = do NOT validate the chain or host name (like `curl -k`). The
    /// CertificateVerify signature is still checked against the leaf key.
    pub verify: bool,
}

/// What was negotiated, for display.
#[derive(Default, Clone, Debug)]
pub struct SessionInfo {
    pub suite: &'static str,
    pub group: &'static str,
    pub sig_scheme: u16,
    pub subject_cn: Vec<u8>,
    pub issuer_cn: Vec<u8>,
    pub not_after: i64,
    pub chain_len: usize,
    /// Name of the trust anchor, when verified.
    pub root: &'static str,
    pub verified: bool,
}

// ── Small parsing helper ─────────────────────────────────────────────────────

struct Bytes<'a> {
    d: &'a [u8],
}

impl<'a> Bytes<'a> {
    fn new(d: &'a [u8]) -> Self {
        Bytes { d }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        if self.d.len() < n {
            return Err(Error::Decode);
        }
        let (a, b) = self.d.split_at(n);
        self.d = b;
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, Error> {
        let b = self.take(2)?;
        Ok(u16::from_be_bytes([b[0], b[1]]))
    }
    fn u24(&mut self) -> Result<usize, Error> {
        let b = self.take(3)?;
        Ok(((b[0] as usize) << 16) | ((b[1] as usize) << 8) | b[2] as usize)
    }
    fn vec8(&mut self) -> Result<&'a [u8], Error> {
        let n = self.u8()? as usize;
        self.take(n)
    }
    fn vec16(&mut self) -> Result<&'a [u8], Error> {
        let n = self.u16()? as usize;
        self.take(n)
    }
    fn vec24(&mut self) -> Result<&'a [u8], Error> {
        let n = self.u24()?;
        self.take(n)
    }
    fn is_empty(&self) -> bool {
        self.d.is_empty()
    }
}

fn put_u16(v: &mut Vec<u8>, x: u16) {
    v.extend_from_slice(&x.to_be_bytes());
}

fn put_u24(v: &mut Vec<u8>, x: usize) {
    v.extend_from_slice(&[(x >> 16) as u8, (x >> 8) as u8, x as u8]);
}

/// Patch a big-endian length of `width` bytes at `at` to cover v[at+width..].
fn patch_len(v: &mut [u8], at: usize, width: usize) {
    let len = v.len() - at - width;
    for i in 0..width {
        v[at + i] = (len >> (8 * (width - 1 - i))) as u8;
    }
}

// ── Key schedule ─────────────────────────────────────────────────────────────

fn expand_label(h: HashAlg, secret: &[u8], label: &[u8], ctx: &[u8], out: &mut [u8]) {
    let len = (out.len() as u16).to_be_bytes();
    let llen = [6 + label.len() as u8];
    let clen = [ctx.len() as u8];
    h.hkdf_expand(secret, &[&len, &llen, b"tls13 ", label, &clen, ctx], out);
}

/// Derive-Secret(secret, label, transcript_hash) into a 64-byte buffer.
fn derive_secret(h: HashAlg, secret: &[u8], label: &[u8], th: &[u8]) -> [u8; 64] {
    let mut out = [0u8; 64];
    let hl = h.output_len();
    expand_label(h, secret, label, th, &mut out[..hl]);
    out
}

enum Cipher {
    Gcm(AesGcm),
    Chacha([u8; 32]),
}

struct Keys {
    cipher: Cipher,
    iv: [u8; 12],
    seq: u64,
}

impl Keys {
    fn new(suite: &Suite, secret: &[u8]) -> Keys {
        let mut key = [0u8; 32];
        let mut iv = [0u8; 12];
        expand_label(suite.hash, secret, b"key", &[], &mut key[..suite.key_len]);
        expand_label(suite.hash, secret, b"iv", &[], &mut iv);
        let cipher = if suite.chacha {
            Cipher::Chacha(key)
        } else {
            Cipher::Gcm(AesGcm::new(&key[..suite.key_len]).unwrap())
        };
        mikro_crypto::zeroize(&mut key);
        Keys { cipher, iv, seq: 0 }
    }

    fn nonce(&mut self) -> Result<[u8; 12], Error> {
        let mut n = self.iv;
        let s = self.seq.to_be_bytes();
        for i in 0..8 {
            n[4 + i] ^= s[i];
        }
        self.seq = self.seq.checked_add(1).ok_or(Error::Internal)?;
        Ok(n)
    }

    fn seal(&mut self, aad: &[u8], buf: &mut [u8]) -> Result<[u8; 16], Error> {
        let n = self.nonce()?;
        Ok(match &self.cipher {
            Cipher::Gcm(g) => g.seal(&n, aad, buf),
            Cipher::Chacha(k) => chacha20poly1305_seal(k, &n, aad, buf),
        })
    }

    fn open(&mut self, aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> Result<(), Error> {
        let n = self.nonce()?;
        let ok = match &self.cipher {
            Cipher::Gcm(g) => g.open(&n, aad, buf, tag),
            Cipher::Chacha(k) => chacha20poly1305_open(k, &n, aad, buf, tag),
        };
        if ok {
            Ok(())
        } else {
            Err(Error::BadRecordMac)
        }
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        if let Cipher::Chacha(k) = &mut self.cipher {
            mikro_crypto::zeroize(k);
        }
        mikro_crypto::zeroize(&mut self.iv);
    }
}

// ── The client ───────────────────────────────────────────────────────────────

/// An established TLS 1.3 connection over transport `T`.
pub struct TlsClient<T: Transport> {
    io: T,
    suite: Suite,
    /// Raw bytes from the transport; unconsumed data is `rbuf[rpos..]`.
    rbuf: Vec<u8>,
    rpos: usize,
    /// The current record's (decrypted) payload.
    rec: Vec<u8>,
    /// Pending handshake bytes.
    hs: Vec<u8>,
    /// The current complete handshake message (with its 4-byte header).
    msg: Vec<u8>,
    /// Outgoing record scratch.
    wbuf: Vec<u8>,
    /// Pending application data is `rec[app_pos..app_end]` when `app_live`.
    app_pos: usize,
    app_end: usize,
    app_live: bool,
    read_keys: Option<Keys>,
    write_keys: Option<Keys>,
    read_secret: [u8; 64],
    write_secret: [u8; 64],
    eof: bool,
    info: SessionInfo,
}

impl<T: Transport> TlsClient<T> {
    /// Perform the full handshake with `server_name` over `io`. `rng` must fill
    /// its argument with cryptographically secure random bytes.
    pub fn connect(
        io: T,
        server_name: &str,
        config: &Config,
        rng: &mut dyn FnMut(&mut [u8]) -> bool,
    ) -> Result<TlsClient<T>, Error> {
        let mut c = TlsClient {
            io,
            suite: SUITES[0],
            rbuf: Vec::with_capacity(MAX_CIPHERTEXT + 5 + 4096),
            rpos: 0,
            rec: Vec::with_capacity(MAX_CIPHERTEXT),
            hs: Vec::with_capacity(16 * 1024),
            msg: Vec::with_capacity(16 * 1024),
            wbuf: Vec::with_capacity(MAX_PLAINTEXT + 5 + 1 + 16),
            app_pos: 0,
            app_end: 0,
            app_live: false,
            read_keys: None,
            write_keys: None,
            read_secret: [0; 64],
            write_secret: [0; 64],
            eof: false,
            info: SessionInfo::default(),
        };
        c.handshake(server_name, config, rng)?;
        Ok(c)
    }

    pub fn info(&self) -> &SessionInfo {
        &self.info
    }

    /// Access the underlying transport (e.g. to close a socket).
    pub fn transport(&mut self) -> &mut T {
        &mut self.io
    }

    // ── Record layer ─────────────────────────────────────────────────────

    /// Ensure at least `n` unconsumed bytes are buffered.
    fn fill(&mut self, n: usize) -> Result<(), Error> {
        while self.rbuf.len() - self.rpos < n {
            if self.rpos > 0 {
                self.rbuf.copy_within(self.rpos.., 0);
                let keep = self.rbuf.len() - self.rpos;
                self.rbuf.truncate(keep);
                self.rpos = 0;
            }
            let old = self.rbuf.len();
            let room = self.rbuf.capacity() - old;
            if room == 0 {
                return Err(Error::RecordOverflow);
            }
            self.rbuf.resize(old + room, 0);
            let got = match self.io.recv(&mut self.rbuf[old..]) {
                Ok(g) => g,
                Err(e) => {
                    self.rbuf.truncate(old);
                    return Err(e);
                }
            };
            self.rbuf.truncate(old + got);
            if got == 0 {
                return Err(Error::Closed);
            }
        }
        Ok(())
    }

    /// Read one record into `self.rec`; returns its (inner) content type.
    fn read_record(&mut self) -> Result<u8, Error> {
        loop {
            self.fill(5)?;
            let mut hdr = [0u8; 5];
            hdr.copy_from_slice(&self.rbuf[self.rpos..self.rpos + 5]);
            let ctype = hdr[0];
            let len = u16::from_be_bytes([hdr[3], hdr[4]]) as usize;
            if len > MAX_CIPHERTEXT {
                return Err(Error::RecordOverflow);
            }
            self.fill(5 + len)?;
            self.rec.clear();
            self.rec.extend_from_slice(&self.rbuf[self.rpos + 5..self.rpos + 5 + len]);
            self.rpos += 5 + len;

            if ctype == CT_CHANGE_CIPHER_SPEC {
                // Middlebox-compatibility CCS: ignore a single 0x01 byte while
                // the handshake is in progress.
                if self.rec.as_slice() == [1] && self.write_keys.is_none() {
                    continue;
                }
                return Err(Error::UnexpectedMessage);
            }
            let keys = match self.read_keys.as_mut() {
                None => {
                    if ctype == CT_APPLICATION_DATA {
                        return Err(Error::UnexpectedMessage);
                    }
                    if self.rec.len() > MAX_PLAINTEXT {
                        return Err(Error::RecordOverflow);
                    }
                    return Ok(ctype);
                }
                Some(k) => k,
            };
            if ctype != CT_APPLICATION_DATA || len < 17 {
                return Err(Error::UnexpectedMessage);
            }
            let body_len = len - 16;
            let mut tag = [0u8; 16];
            tag.copy_from_slice(&self.rec[body_len..]);
            keys.open(&hdr, &mut self.rec[..body_len], &tag)?;
            self.rec.truncate(body_len);
            // Strip zero padding; the last non-zero byte is the real type.
            let inner = loop {
                match self.rec.pop() {
                    Some(0) => continue,
                    Some(t) => break t,
                    None => return Err(Error::UnexpectedMessage),
                }
            };
            if self.rec.len() > MAX_PLAINTEXT {
                return Err(Error::RecordOverflow);
            }
            return match inner {
                CT_APPLICATION_DATA | CT_HANDSHAKE | CT_ALERT => Ok(inner),
                _ => Err(Error::UnexpectedMessage),
            };
        }
    }

    fn write_record(&mut self, ctype: u8, data: &[u8]) -> Result<(), Error> {
        if data.is_empty() {
            return self.write_one(ctype, data);
        }
        for chunk in data.chunks(MAX_PLAINTEXT) {
            self.write_one(ctype, chunk)?;
        }
        Ok(())
    }

    fn write_one(&mut self, ctype: u8, chunk: &[u8]) -> Result<(), Error> {
        self.wbuf.clear();
        match self.write_keys.as_mut() {
            None => {
                let ver: u16 = if ctype == CT_HANDSHAKE && chunk.first() == Some(&HS_CLIENT_HELLO) {
                    0x0301
                } else {
                    0x0303
                };
                self.wbuf.push(ctype);
                put_u16(&mut self.wbuf, ver);
                put_u16(&mut self.wbuf, chunk.len() as u16);
                self.wbuf.extend_from_slice(chunk);
            }
            Some(keys) => {
                let ct_len = chunk.len() + 1 + 16;
                self.wbuf.push(CT_APPLICATION_DATA);
                put_u16(&mut self.wbuf, 0x0303);
                put_u16(&mut self.wbuf, ct_len as u16);
                self.wbuf.extend_from_slice(chunk);
                self.wbuf.push(ctype);
                let mut hdr = [0u8; 5];
                hdr.copy_from_slice(&self.wbuf[..5]);
                let tag = keys.seal(&hdr, &mut self.wbuf[5..])?;
                self.wbuf.extend_from_slice(&tag);
            }
        }
        self.io.send(&self.wbuf)
    }

    fn send_alert(&mut self, desc: u8) {
        let _ = self.write_record(CT_ALERT, &[if desc == 0 { 1 } else { 2 }, desc]);
    }

    /// Read the next complete handshake message into `self.msg`; returns its type.
    fn read_handshake(&mut self) -> Result<u8, Error> {
        loop {
            if self.hs.len() >= 4 {
                let l = ((self.hs[1] as usize) << 16) | ((self.hs[2] as usize) << 8) | self.hs[3] as usize;
                if l > MAX_HANDSHAKE {
                    return Err(Error::RecordOverflow);
                }
                if self.hs.len() >= 4 + l {
                    self.msg.clear();
                    self.msg.extend_from_slice(&self.hs[..4 + l]);
                    self.hs.copy_within(4 + l.., 0);
                    let keep = self.hs.len() - 4 - l;
                    self.hs.truncate(keep);
                    return Ok(self.msg[0]);
                }
            }
            match self.read_record()? {
                CT_HANDSHAKE => {
                    if self.rec.is_empty() {
                        return Err(Error::UnexpectedMessage);
                    }
                    let rec = core::mem::take(&mut self.rec);
                    self.hs.extend_from_slice(&rec);
                    self.rec = rec;
                }
                CT_ALERT => return Err(self.alert_error()),
                _ => return Err(Error::UnexpectedMessage),
            }
        }
    }

    fn alert_error(&self) -> Error {
        if self.rec.len() == 2 {
            Error::Alert(self.rec[1])
        } else {
            Error::Decode
        }
    }

    // ── Handshake ───────────────────────────────────────────────────────

    fn build_client_hello(
        host: &str,
        random: &[u8; 32],
        session_id: &[u8; 32],
        shares: &[(u16, &[u8])],
        cookie: Option<&[u8]>,
    ) -> Vec<u8> {
        let mut m = Vec::with_capacity(512);
        m.push(HS_CLIENT_HELLO);
        put_u24(&mut m, 0);
        put_u16(&mut m, 0x0303);
        m.extend_from_slice(random);
        m.push(32);
        m.extend_from_slice(session_id);
        put_u16(&mut m, (SUITES.len() * 2) as u16);
        for s in SUITES.iter() {
            put_u16(&mut m, s.id);
        }
        m.extend_from_slice(&[1, 0]); // compression: null
        let ext_at = m.len();
        put_u16(&mut m, 0);

        // server_name (only for DNS names, not IP literals)
        let is_ip = !host.is_empty() && host.bytes().all(|c| c.is_ascii_digit() || c == b'.');
        if !is_ip && !host.is_empty() {
            put_u16(&mut m, EXT_SERVER_NAME);
            put_u16(&mut m, (host.len() + 5) as u16);
            put_u16(&mut m, (host.len() + 3) as u16);
            m.push(0); // host_name
            put_u16(&mut m, host.len() as u16);
            m.extend_from_slice(host.as_bytes());
        }
        // supported_groups
        put_u16(&mut m, EXT_SUPPORTED_GROUPS);
        put_u16(&mut m, 6);
        put_u16(&mut m, 4);
        put_u16(&mut m, GROUP_X25519);
        put_u16(&mut m, GROUP_P256);
        // signature_algorithms
        put_u16(&mut m, EXT_SIGNATURE_ALGORITHMS);
        put_u16(&mut m, (SIG_SCHEMES.len() * 2 + 2) as u16);
        put_u16(&mut m, (SIG_SCHEMES.len() * 2) as u16);
        for s in SIG_SCHEMES {
            put_u16(&mut m, *s);
        }
        // supported_versions: TLS 1.3 only
        put_u16(&mut m, EXT_SUPPORTED_VERSIONS);
        put_u16(&mut m, 3);
        m.push(2);
        put_u16(&mut m, 0x0304);
        // cookie (HRR echo)
        if let Some(ck) = cookie {
            put_u16(&mut m, EXT_COOKIE);
            put_u16(&mut m, (ck.len() + 2) as u16);
            put_u16(&mut m, ck.len() as u16);
            m.extend_from_slice(ck);
        }
        // key_share
        put_u16(&mut m, EXT_KEY_SHARE);
        let ks_at = m.len();
        put_u16(&mut m, 0);
        put_u16(&mut m, 0);
        for (g, k) in shares {
            put_u16(&mut m, *g);
            put_u16(&mut m, k.len() as u16);
            m.extend_from_slice(k);
        }
        patch_len(&mut m, ks_at + 2, 2);
        patch_len(&mut m, ks_at, 2);
        patch_len(&mut m, ext_at, 2);
        patch_len(&mut m, 1, 3);
        m
    }

    fn handshake(
        &mut self,
        host: &str,
        config: &Config,
        rng: &mut dyn FnMut(&mut [u8]) -> bool,
    ) -> Result<(), Error> {
        let r = self.handshake_inner(host, config, rng);
        if let Err(e) = r {
            // Best-effort fatal alert matching the failure.
            let desc = match e {
                Error::Decode => 50,
                Error::BadRecordMac => 20,
                Error::UnexpectedMessage => 10,
                Error::ProtocolVersion => 70,
                Error::IllegalParameter => 47,
                Error::BadCertificate | Error::HostnameMismatch => 42,
                Error::UnsupportedCertificate => 43,
                Error::CertificateExpired => 45,
                Error::UnknownIssuer => 48,
                Error::BadSignature | Error::BadFinished => 51,
                Error::HandshakeFailure => 40,
                _ => 0xff,
            };
            if desc != 0xff {
                self.send_alert(desc);
            }
        }
        r
    }

    fn handshake_inner(
        &mut self,
        host: &str,
        config: &Config,
        rng: &mut dyn FnMut(&mut [u8]) -> bool,
    ) -> Result<(), Error> {
        // Ephemeral keys for both groups.
        let mut x_priv = [0u8; 32];
        if !rng(&mut x_priv) {
            return Err(Error::Rng);
        }
        let x_pub = x25519_public(&x_priv);
        let p256 = ec::p256();
        let mut p_priv = [0u8; 32];
        loop {
            if !rng(&mut p_priv) {
                return Err(Error::Rng);
            }
            if p256.scalar_valid(&p_priv) {
                break;
            }
        }
        let mut p_pub = [0u8; 65];
        if !p256.public_key(&p_priv, &mut p_pub) {
            return Err(Error::Internal);
        }
        let mut random = [0u8; 32];
        let mut sid = [0u8; 32];
        if !rng(&mut random) || !rng(&mut sid) {
            return Err(Error::Rng);
        }

        let ch1 = Self::build_client_hello(
            host,
            &random,
            &sid,
            &[(GROUP_X25519, &x_pub), (GROUP_P256, &p_pub)],
            None,
        );
        self.write_record(CT_HANDSHAKE, &ch1)?;

        // ServerHello (possibly preceded by a HelloRetryRequest).
        let mut transcript: Option<AnyHash> = None;
        let mut ch_for_transcript = ch1;
        let mut retried = false;
        let (suite, group, server_share) = loop {
            if self.read_handshake()? != HS_SERVER_HELLO {
                return Err(Error::UnexpectedMessage);
            }
            let sh = self.parse_server_hello(&sid)?;
            if sh.is_hrr {
                if retried {
                    return Err(Error::UnexpectedMessage);
                }
                retried = true;
                // Transcript := message_hash(Hash(CH1)) || HRR
                let mut t = sh.suite.hash.hasher();
                let (d, l) = sh.suite.hash.digest(&ch_for_transcript);
                t.update(&[HS_MESSAGE_HASH, 0, 0, l as u8]);
                t.update(&d[..l]);
                t.update(&self.msg);
                let share: (u16, &[u8]) = match sh.group {
                    GROUP_X25519 => (GROUP_X25519, &x_pub),
                    GROUP_P256 => (GROUP_P256, &p_pub),
                    _ => return Err(Error::IllegalParameter),
                };
                let ch2 = Self::build_client_hello(host, &random, &sid, &[share], sh.cookie.as_deref());
                t.update(&ch2);
                self.write_record(CT_HANDSHAKE, &ch2)?;
                transcript = Some(t);
                self.suite = sh.suite;
                ch_for_transcript = Vec::new();
                continue;
            }
            if retried && sh.suite.id != self.suite.id {
                return Err(Error::IllegalParameter);
            }
            let mut t = match transcript.take() {
                Some(t) => t,
                None => {
                    let mut t = sh.suite.hash.hasher();
                    t.update(&ch_for_transcript);
                    t
                }
            };
            t.update(&self.msg);
            transcript = Some(t);
            break (sh.suite, sh.group, sh.share);
        };
        let mut transcript = transcript.unwrap();
        self.suite = suite;
        let h = suite.hash;
        let hl = h.output_len();

        // ECDHE shared secret.
        let mut shared = [0u8; 32];
        let ok = match group {
            GROUP_X25519 => {
                let peer: [u8; 32] = server_share.as_slice().try_into().map_err(|_| Error::IllegalParameter)?;
                shared = x25519(&x_priv, &peer);
                // Reject the all-zero output (small-order peer point).
                shared.iter().any(|&b| b != 0)
            }
            GROUP_P256 => p256.ecdh(&p_priv, &server_share, &mut shared),
            _ => false,
        };
        mikro_crypto::zeroize(&mut x_priv);
        mikro_crypto::zeroize(&mut p_priv);
        if !ok {
            return Err(Error::IllegalParameter);
        }
        self.info.suite = suite.name;
        self.info.group = if group == GROUP_X25519 { "x25519" } else { "secp256r1" };

        // Key schedule up to the handshake traffic secrets.
        let zeros = [0u8; 64];
        let (early, _) = h.hkdf_extract(&[], &zeros[..hl]);
        let (empty_hash, _) = h.digest(&[]);
        let derived = derive_secret(h, &early[..hl], b"derived", &empty_hash[..hl]);
        let (hs_secret, _) = h.hkdf_extract(&derived[..hl], &shared);
        mikro_crypto::zeroize(&mut shared);
        let (th, _) = transcript.clone().finish();
        let c_hs = derive_secret(h, &hs_secret[..hl], b"c hs traffic", &th[..hl]);
        let s_hs = derive_secret(h, &hs_secret[..hl], b"s hs traffic", &th[..hl]);
        self.read_keys = Some(Keys::new(&suite, &s_hs[..hl]));

        // EncryptedExtensions.
        if self.read_handshake()? != HS_ENCRYPTED_EXTENSIONS {
            return Err(Error::UnexpectedMessage);
        }
        transcript.update(&self.msg);

        // Optional CertificateRequest, then Certificate.
        let mut cert_request_ctx: Option<Vec<u8>> = None;
        let mut ty = self.read_handshake()?;
        if ty == HS_CERTIFICATE_REQUEST {
            let mut b = Bytes::new(&self.msg[4..]);
            cert_request_ctx = Some(b.vec8()?.to_vec());
            transcript.update(&self.msg);
            ty = self.read_handshake()?;
        }
        if ty != HS_CERTIFICATE {
            return Err(Error::UnexpectedMessage);
        }
        transcript.update(&self.msg);
        let cert_msg = core::mem::take(&mut self.msg);
        let mut chain: Vec<&[u8]> = Vec::with_capacity(8);
        {
            let mut b = Bytes::new(&cert_msg[4..]);
            let ctx = b.vec8()?;
            if !ctx.is_empty() {
                return Err(Error::IllegalParameter);
            }
            let mut list = Bytes::new(b.vec24()?);
            if !b.is_empty() {
                return Err(Error::Decode);
            }
            while !list.is_empty() {
                let cert = list.vec24()?;
                let _exts = list.vec16()?;
                if cert.is_empty() {
                    return Err(Error::Decode);
                }
                if chain.len() < 16 {
                    chain.push(cert);
                }
            }
        }
        if chain.is_empty() {
            return Err(Error::BadCertificate);
        }
        let leaf = Certificate::parse(chain[0])?;
        self.info.subject_cn = leaf.subject_cn().unwrap_or(b"").to_vec();
        self.info.issuer_cn = leaf.issuer_cn().unwrap_or(b"").to_vec();
        self.info.not_after = leaf.not_after;
        self.info.chain_len = chain.len();
        if config.verify {
            let ci = x509::verify_chain(&chain, config.roots, host, config.now)?;
            self.info.verified = true;
            self.info.root = crate::roots::ROOTS
                .iter()
                .find(|(_, d)| *d == config.roots[ci.root_index])
                .map(|(n, _)| *n)
                .unwrap_or("custom root");
        }

        // CertificateVerify over the transcript through Certificate.
        let (th, _) = transcript.clone().finish();
        self.msg = Vec::with_capacity(4096);
        if self.read_handshake()? != HS_CERTIFICATE_VERIFY {
            return Err(Error::UnexpectedMessage);
        }
        {
            let mut b = Bytes::new(&self.msg[4..]);
            let scheme = b.u16()?;
            let sig = b.vec16()?;
            if !b.is_empty() {
                return Err(Error::Decode);
            }
            let (alg, pss, need_key) = match scheme {
                0x0403 => (SigAlg::Ecdsa(HashAlg::Sha256), false, KeyType::P256),
                0x0503 => (SigAlg::Ecdsa(HashAlg::Sha384), false, KeyType::P384),
                0x0804 => (SigAlg::RsaPkcs1(HashAlg::Sha256), true, KeyType::Rsa),
                0x0805 => (SigAlg::RsaPkcs1(HashAlg::Sha384), true, KeyType::Rsa),
                0x0806 => (SigAlg::RsaPkcs1(HashAlg::Sha512), true, KeyType::Rsa),
                0x0807 => (SigAlg::Ed25519, false, KeyType::Ed25519),
                _ => return Err(Error::IllegalParameter),
            };
            if leaf.key_type != need_key {
                return Err(Error::IllegalParameter);
            }
            let mut content = [0x20u8; 64 + 34 + 64];
            content[64..98].copy_from_slice(b"TLS 1.3, server CertificateVerify\0");
            content[98..98 + hl].copy_from_slice(&th[..hl]);
            if !leaf.verify_signature(alg, &content[..98 + hl], sig, pss) {
                return Err(Error::BadSignature);
            }
            self.info.sig_scheme = scheme;
        }
        drop(chain);
        drop(leaf);
        drop(cert_msg);
        transcript.update(&self.msg);

        // Server Finished.
        let (th, _) = transcript.clone().finish();
        if self.read_handshake()? != HS_FINISHED {
            return Err(Error::UnexpectedMessage);
        }
        {
            let mut fk = [0u8; 64];
            expand_label(h, &s_hs[..hl], b"finished", &[], &mut fk[..hl]);
            let (want, _) = h.hmac(&fk[..hl], &[&th[..hl]]);
            if self.msg.len() != 4 + hl || !mikro_crypto::ct_eq(&self.msg[4..], &want[..hl]) {
                return Err(Error::BadFinished);
            }
        }
        transcript.update(&self.msg);

        // Application traffic secrets (transcript through server Finished).
        let (th, _) = transcript.clone().finish();
        let derived = derive_secret(h, &hs_secret[..hl], b"derived", &empty_hash[..hl]);
        let (master, _) = h.hkdf_extract(&derived[..hl], &zeros[..hl]);
        let c_ap = derive_secret(h, &master[..hl], b"c ap traffic", &th[..hl]);
        let s_ap = derive_secret(h, &master[..hl], b"s ap traffic", &th[..hl]);

        // Client flight: CCS (compat), [empty Certificate], Finished.
        self.io.send(&[CT_CHANGE_CIPHER_SPEC, 3, 3, 0, 1, 1])?;
        self.write_keys = Some(Keys::new(&suite, &c_hs[..hl]));
        if let Some(ctx) = cert_request_ctx {
            let mut m = Vec::with_capacity(8 + ctx.len());
            m.push(HS_CERTIFICATE);
            put_u24(&mut m, 0);
            m.push(ctx.len() as u8);
            m.extend_from_slice(&ctx);
            put_u24(&mut m, 0);
            patch_len(&mut m, 1, 3);
            transcript.update(&m);
            self.write_record(CT_HANDSHAKE, &m)?;
        }
        let (th, _) = transcript.clone().finish();
        let mut fk = [0u8; 64];
        expand_label(h, &c_hs[..hl], b"finished", &[], &mut fk[..hl]);
        let (vd, _) = h.hmac(&fk[..hl], &[&th[..hl]]);
        let mut fin = Vec::with_capacity(4 + hl);
        fin.push(HS_FINISHED);
        put_u24(&mut fin, hl);
        fin.extend_from_slice(&vd[..hl]);
        self.write_record(CT_HANDSHAKE, &fin)?;

        self.read_keys = Some(Keys::new(&suite, &s_ap[..hl]));
        self.write_keys = Some(Keys::new(&suite, &c_ap[..hl]));
        self.read_secret = s_ap;
        self.write_secret = c_ap;
        Ok(())
    }

    fn parse_server_hello(&self, sid: &[u8; 32]) -> Result<ServerHello, Error> {
        let mut b = Bytes::new(&self.msg[4..]);
        let _legacy_version = b.u16()?;
        let random = b.take(32)?;
        let is_hrr = random == HRR_RANDOM;
        let echo = b.vec8()?;
        if echo != sid {
            return Err(Error::IllegalParameter);
        }
        let suite_id = b.u16()?;
        let suite = *SUITES.iter().find(|s| s.id == suite_id).ok_or(Error::IllegalParameter)?;
        if b.u8()? != 0 {
            return Err(Error::IllegalParameter);
        }
        let mut version = 0u16;
        let mut group = 0u16;
        let mut share = Vec::new();
        let mut cookie = None;
        if !b.is_empty() {
            let mut exts = Bytes::new(b.vec16()?);
            while !exts.is_empty() {
                let ty = exts.u16()?;
                let mut body = Bytes::new(exts.vec16()?);
                match ty {
                    EXT_SUPPORTED_VERSIONS => version = body.u16()?,
                    EXT_KEY_SHARE => {
                        group = body.u16()?;
                        if !is_hrr {
                            share = body.vec16()?.to_vec();
                        }
                    }
                    EXT_COOKIE => cookie = Some(body.vec16()?.to_vec()),
                    _ => {}
                }
            }
        }
        if version != 0x0304 {
            return Err(Error::ProtocolVersion);
        }
        if group != GROUP_X25519 && group != GROUP_P256 {
            return Err(if is_hrr { Error::HandshakeFailure } else { Error::IllegalParameter });
        }
        Ok(ServerHello { is_hrr, suite, group, share, cookie })
    }

    // ── Application data ────────────────────────────────────────────────

    /// Send application data.
    pub fn write(&mut self, data: &[u8]) -> Result<(), Error> {
        self.write_record(CT_APPLICATION_DATA, data)
    }

    /// Read application data. Returns Ok(0) at end of stream (close_notify,
    /// or the transport closing).
    pub fn read(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        loop {
            if self.app_live && self.app_pos < self.app_end {
                let n = buf.len().min(self.app_end - self.app_pos);
                buf[..n].copy_from_slice(&self.rec[self.app_pos..self.app_pos + n]);
                self.app_pos += n;
                return Ok(n);
            }
            self.app_live = false;
            if self.eof || buf.is_empty() {
                return Ok(0);
            }
            let ty = match self.read_record() {
                Ok(t) => t,
                Err(Error::Closed) => {
                    // Truncated without close_notify: report EOF (HTTP/1.0
                    // framing by connection close is still bounded by the
                    // caller's own length checks).
                    self.eof = true;
                    return Ok(0);
                }
                Err(e) => return Err(e),
            };
            match ty {
                CT_APPLICATION_DATA => {
                    self.app_pos = 0;
                    self.app_end = self.rec.len();
                    self.app_live = true;
                }
                CT_HANDSHAKE => {
                    let rec = core::mem::take(&mut self.rec);
                    self.hs.extend_from_slice(&rec);
                    self.rec = rec;
                    self.process_post_handshake()?;
                }
                CT_ALERT => {
                    if self.rec.len() == 2 && self.rec[1] == 0 {
                        self.eof = true;
                        return Ok(0);
                    }
                    return Err(self.alert_error());
                }
                _ => return Err(Error::UnexpectedMessage),
            }
        }
    }

    fn process_post_handshake(&mut self) -> Result<(), Error> {
        while self.hs.len() >= 4 {
            let l = ((self.hs[1] as usize) << 16) | ((self.hs[2] as usize) << 8) | self.hs[3] as usize;
            if l > MAX_HANDSHAKE {
                return Err(Error::RecordOverflow);
            }
            if self.hs.len() < 4 + l {
                break;
            }
            let ty = self.hs[0];
            let first_body = if l > 0 { self.hs[4] } else { 0xff };
            self.hs.copy_within(4 + l.., 0);
            let keep = self.hs.len() - 4 - l;
            self.hs.truncate(keep);
            match ty {
                HS_NEW_SESSION_TICKET => {} // no resumption support: ignore
                HS_KEY_UPDATE => {
                    if l != 1 || first_body > 1 {
                        return Err(Error::Decode);
                    }
                    let h = self.suite.hash;
                    let hl = h.output_len();
                    let mut next = [0u8; 64];
                    expand_label(h, &self.read_secret[..hl], b"traffic upd", &[], &mut next[..hl]);
                    self.read_secret = next;
                    self.read_keys = Some(Keys::new(&self.suite, &next[..hl]));
                    if first_body == 1 {
                        // update_requested: answer, then rotate our keys.
                        self.write_record(CT_HANDSHAKE, &[HS_KEY_UPDATE, 0, 0, 1, 0])?;
                        let mut nw = [0u8; 64];
                        expand_label(h, &self.write_secret[..hl], b"traffic upd", &[], &mut nw[..hl]);
                        self.write_secret = nw;
                        self.write_keys = Some(Keys::new(&self.suite, &nw[..hl]));
                    }
                }
                _ => return Err(Error::UnexpectedMessage),
            }
        }
        Ok(())
    }

    /// Send close_notify. The transport itself is left for the caller to close.
    pub fn close(&mut self) {
        self.send_alert(0);
    }
}

impl<T: Transport> Drop for TlsClient<T> {
    fn drop(&mut self) {
        mikro_crypto::zeroize(&mut self.read_secret);
        mikro_crypto::zeroize(&mut self.write_secret);
    }
}

struct ServerHello {
    is_hrr: bool,
    suite: Suite,
    group: u16,
    share: Vec<u8>,
    cookie: Option<Vec<u8>>,
}
