//! X.509 v3 certificate parsing (RFC 5280), signature verification, chain
//! building against a trust store, validity-period and hostname checks.

use crate::der::{self, Reader};
use crate::Error;
use mikro_crypto::{ec, rsa, HashAlg};

// OID contents (DER value bytes, without tag/length).
const OID_RSA_ENCRYPTION: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
const OID_SHA256_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
const OID_SHA384_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0c];
const OID_SHA512_RSA: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0d];
const OID_EC_PUBLIC_KEY: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
const OID_P256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
const OID_P384: &[u8] = &[0x2b, 0x81, 0x04, 0x00, 0x22];
const OID_ECDSA_SHA256: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x02];
const OID_ECDSA_SHA384: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x03];
const OID_ECDSA_SHA512: &[u8] = &[0x2a, 0x86, 0x48, 0xce, 0x3d, 0x04, 0x03, 0x04];
const OID_ED25519: &[u8] = &[0x2b, 0x65, 0x70];
const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
const OID_SAN: &[u8] = &[0x55, 0x1d, 0x11];
const OID_BASIC_CONSTRAINTS: &[u8] = &[0x55, 0x1d, 0x13];
const OID_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x0f];
const OID_EXT_KEY_USAGE: &[u8] = &[0x55, 0x1d, 0x25];
const OID_SKI: &[u8] = &[0x55, 0x1d, 0x0e];
const OID_AKI: &[u8] = &[0x55, 0x1d, 0x23];
const OID_CERT_POLICIES: &[u8] = &[0x55, 0x1d, 0x20];
const OID_CRL_DP: &[u8] = &[0x55, 0x1d, 0x1f];
const OID_AIA: &[u8] = &[0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x01, 0x01];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum KeyType {
    Rsa,
    P256,
    P384,
    Ed25519,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SigAlg {
    RsaPkcs1(HashAlg),
    Ecdsa(HashAlg),
    Ed25519,
    /// An algorithm we do not implement (e.g. SHA-1 self-signatures on old
    /// roots). Parsing succeeds; verifying such a signature always fails.
    Unsupported,
}

/// A parsed certificate borrowing from its DER encoding.
pub struct Certificate<'a> {
    pub der: &'a [u8],
    pub tbs: &'a [u8],
    pub sig_alg: SigAlg,
    pub signature: &'a [u8],
    pub issuer: &'a [u8],
    pub subject: &'a [u8],
    pub not_before: i64,
    pub not_after: i64,
    pub key_type: KeyType,
    /// RSA: the RSAPublicKey SEQUENCE body; EC: the SEC1 point; Ed25519: 32 bytes.
    pub key: &'a [u8],
    pub is_ca: bool,
    pub path_len: Option<u8>,
    /// keyUsage present and lacks keyCertSign.
    pub no_cert_sign: bool,
    /// Raw SAN GeneralNames (SEQUENCE body), if present.
    pub san: Option<&'a [u8]>,
}

fn sig_alg_from(alg: &[u8]) -> Result<SigAlg, Error> {
    let mut r = Reader::new(alg);
    let oid = r.read(der::OID).ok_or(Error::BadCertificate)?;
    let a = match oid {
        o if o == OID_SHA256_RSA => SigAlg::RsaPkcs1(HashAlg::Sha256),
        o if o == OID_SHA384_RSA => SigAlg::RsaPkcs1(HashAlg::Sha384),
        o if o == OID_SHA512_RSA => SigAlg::RsaPkcs1(HashAlg::Sha512),
        o if o == OID_ECDSA_SHA256 => SigAlg::Ecdsa(HashAlg::Sha256),
        o if o == OID_ECDSA_SHA384 => SigAlg::Ecdsa(HashAlg::Sha384),
        o if o == OID_ECDSA_SHA512 => SigAlg::Ecdsa(HashAlg::Sha512),
        o if o == OID_ED25519 => SigAlg::Ed25519,
        _ => SigAlg::Unsupported,
    };
    Ok(a)
}

fn digits(b: &[u8]) -> Option<i64> {
    let mut v = 0i64;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + (c - b'0') as i64;
    }
    Some(v)
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn parse_time(tag: u8, v: &[u8]) -> Option<i64> {
    let (year, rest) = match tag {
        der::UTC_TIME => {
            if v.len() != 13 {
                return None;
            }
            let yy = digits(&v[0..2])?;
            (if yy < 50 { 2000 + yy } else { 1900 + yy }, &v[2..])
        }
        der::GENERALIZED_TIME => {
            if v.len() != 15 {
                return None;
            }
            (digits(&v[0..4])?, &v[4..])
        }
        _ => return None,
    };
    if rest[10] != b'Z' {
        return None;
    }
    let mo = digits(&rest[0..2])?;
    let d = digits(&rest[2..4])?;
    let h = digits(&rest[4..6])?;
    let mi = digits(&rest[6..8])?;
    let s = digits(&rest[8..10])?;
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 60 {
        return None;
    }
    Some(days_from_civil(year, mo, d) * 86400 + h * 3600 + mi * 60 + s)
}

impl<'a> Certificate<'a> {
    pub fn parse(der_bytes: &'a [u8]) -> Result<Certificate<'a>, Error> {
        let bad = Error::BadCertificate;
        let mut outer = Reader::new(der_bytes);
        let mut cert = outer.nested(der::SEQUENCE).ok_or(bad)?;
        if !outer.is_empty() {
            return Err(bad);
        }
        let tbs_full = cert.read_full(der::SEQUENCE).ok_or(bad)?;
        let outer_alg = cert.read(der::SEQUENCE).ok_or(bad)?;
        let signature = cert.bit_string().ok_or(bad)?;
        if !cert.is_empty() {
            return Err(bad);
        }
        let sig_alg = sig_alg_from(outer_alg)?;

        let mut tbs = Reader::new(tbs_full).nested(der::SEQUENCE).ok_or(bad)?;
        // version [0] EXPLICIT
        let _ = tbs.optional(0xa0);
        let _serial = tbs.read(der::INTEGER).ok_or(bad)?;
        let inner_alg = tbs.read(der::SEQUENCE).ok_or(bad)?;
        if sig_alg_from(inner_alg)? != sig_alg {
            return Err(bad);
        }
        let issuer = tbs.read_full(der::SEQUENCE).ok_or(bad)?;
        let mut validity = tbs.nested(der::SEQUENCE).ok_or(bad)?;
        let (t1, v1, _) = validity.read_any().ok_or(bad)?;
        let (t2, v2, _) = validity.read_any().ok_or(bad)?;
        let not_before = parse_time(t1, v1).ok_or(bad)?;
        let not_after = parse_time(t2, v2).ok_or(bad)?;
        let subject = tbs.read_full(der::SEQUENCE).ok_or(bad)?;

        let mut spki = tbs.nested(der::SEQUENCE).ok_or(bad)?;
        let mut alg = spki.nested(der::SEQUENCE).ok_or(bad)?;
        let key_oid = alg.read(der::OID).ok_or(bad)?;
        let key_bits = spki.bit_string().ok_or(bad)?;
        let (key_type, key) = if key_oid == OID_RSA_ENCRYPTION {
            let body = Reader::new(key_bits).read(der::SEQUENCE).ok_or(bad)?;
            (KeyType::Rsa, body)
        } else if key_oid == OID_EC_PUBLIC_KEY {
            let curve = alg.read(der::OID).ok_or(bad)?;
            if curve == OID_P256 {
                (KeyType::P256, key_bits)
            } else if curve == OID_P384 {
                (KeyType::P384, key_bits)
            } else {
                return Err(Error::UnsupportedCertificate);
            }
        } else if key_oid == OID_ED25519 {
            if key_bits.len() != 32 {
                return Err(bad);
            }
            (KeyType::Ed25519, key_bits)
        } else {
            return Err(Error::UnsupportedCertificate);
        };

        let _ = tbs.optional(0x81); // issuerUniqueID
        let _ = tbs.optional(0x82); // subjectUniqueID
        let mut is_ca = false;
        let mut path_len = None;
        let mut no_cert_sign = false;
        let mut san = None;
        if let Some(ext_wrap) = tbs.optional(0xa3) {
            let mut exts = Reader::new(ext_wrap).nested(der::SEQUENCE).ok_or(bad)?;
            while !exts.is_empty() {
                let mut ext = exts.nested(der::SEQUENCE).ok_or(bad)?;
                let oid = ext.read(der::OID).ok_or(bad)?;
                let critical = match ext.optional(der::BOOLEAN) {
                    Some(v) => v == [0xff],
                    None => false,
                };
                let value = ext.read(der::OCTET_STRING).ok_or(bad)?;
                if oid == OID_BASIC_CONSTRAINTS {
                    let mut bc = Reader::new(value).nested(der::SEQUENCE).ok_or(bad)?;
                    if let Some(v) = bc.optional(der::BOOLEAN) {
                        is_ca = v == [0xff];
                    }
                    if let Some(v) = bc.optional(der::INTEGER) {
                        path_len = Some(*v.last().unwrap_or(&0));
                    }
                } else if oid == OID_KEY_USAGE {
                    let ku = Reader::new(value).read(der::BIT_STRING).ok_or(bad)?;
                    // keyCertSign is bit 5 of the first byte (0x04).
                    no_cert_sign = ku.len() < 2 || ku[1] & 0x04 == 0;
                } else if oid == OID_SAN {
                    san = Some(Reader::new(value).read(der::SEQUENCE).ok_or(bad)?);
                } else if critical
                    && oid != OID_EXT_KEY_USAGE
                    && oid != OID_SKI
                    && oid != OID_AKI
                    && oid != OID_CERT_POLICIES
                    && oid != OID_CRL_DP
                    && oid != OID_AIA
                {
                    // Unknown critical extension (e.g. nameConstraints): reject.
                    return Err(Error::UnsupportedCertificate);
                }
            }
        }
        Ok(Certificate {
            der: der_bytes,
            tbs: tbs_full,
            sig_alg,
            signature,
            issuer,
            subject,
            not_before,
            not_after,
            key_type,
            key,
            is_ca,
            path_len,
            no_cert_sign,
            san,
        })
    }

    /// RSA modulus and exponent.
    pub fn rsa_key(&self) -> Option<(&'a [u8], &'a [u8])> {
        if self.key_type != KeyType::Rsa {
            return None;
        }
        let mut r = Reader::new(self.key);
        let n = der::unsigned_int(r.read(der::INTEGER)?);
        let e = der::unsigned_int(r.read(der::INTEGER)?);
        Some((n, e))
    }

    /// Verify `signature` over `msg` with this certificate's public key.
    pub fn verify_signature(&self, alg: SigAlg, msg: &[u8], signature: &[u8], pss: bool) -> bool {
        match (alg, self.key_type) {
            (SigAlg::RsaPkcs1(h), KeyType::Rsa) => {
                let (n, e) = match self.rsa_key() {
                    Some(k) => k,
                    None => return false,
                };
                let (d, l) = h.digest(msg);
                let key = rsa::RsaPublicKey { n, e };
                if pss {
                    rsa::verify_pss(&key, h, &d[..l], signature)
                } else {
                    rsa::verify_pkcs1v15(&key, h, &d[..l], signature)
                }
            }
            (SigAlg::Ecdsa(h), KeyType::P256) => {
                let (d, l) = h.digest(msg);
                ec::p256().ecdsa_verify_der(self.key, &d[..l], signature)
            }
            (SigAlg::Ecdsa(h), KeyType::P384) => {
                let (d, l) = h.digest(msg);
                ec::p384().ecdsa_verify_der(self.key, &d[..l], signature)
            }
            (SigAlg::Ed25519, KeyType::Ed25519) => {
                let pk: [u8; 32] = match self.key.try_into() {
                    Ok(k) => k,
                    Err(_) => return false,
                };
                let sig: [u8; 64] = match signature.try_into() {
                    Ok(s) => s,
                    Err(_) => return false,
                };
                mikro_crypto::ed25519_verify(&pk, msg, &sig)
            }
            _ => false,
        }
    }

    /// Does `issuer` (a CA certificate) sign this certificate?
    pub fn is_signed_by(&self, issuer: &Certificate) -> bool {
        self.issuer == issuer.subject && issuer.verify_signature(self.sig_alg, self.tbs, self.signature, false)
    }

    pub fn valid_at(&self, now: i64) -> bool {
        self.not_before <= now && now <= self.not_after
    }

    /// The first commonName in the subject, if any (for display).
    pub fn subject_cn(&self) -> Option<&'a [u8]> {
        find_cn(self.subject)
    }

    pub fn issuer_cn(&self) -> Option<&'a [u8]> {
        find_cn(self.issuer)
    }

    /// RFC 6125 hostname check: SAN dNSName (with left-most-label wildcard) or
    /// iPAddress; CN fallback only when no SAN is present.
    pub fn matches_host(&self, host: &str) -> bool {
        let ip = parse_ipv4(host);
        if let Some(san) = self.san {
            let mut r = Reader::new(san);
            while let Some((tag, v, _)) = r.read_any() {
                match (tag, ip) {
                    (0x82, None) => {
                        if dns_match(v, host.as_bytes()) {
                            return true;
                        }
                    }
                    (0x87, Some(addr)) => {
                        if v == addr {
                            return true;
                        }
                    }
                    _ => {}
                }
            }
            return false;
        }
        match (self.subject_cn(), ip) {
            (Some(cn), None) => dns_match(cn, host.as_bytes()),
            _ => false,
        }
    }
}

fn find_cn(name: &[u8]) -> Option<&[u8]> {
    let mut seq = Reader::new(name).nested(der::SEQUENCE)?;
    while !seq.is_empty() {
        let mut set = seq.nested(der::SET)?;
        while !set.is_empty() {
            let mut atv = set.nested(der::SEQUENCE)?;
            let oid = atv.read(der::OID)?;
            let (_, v, _) = atv.read_any()?;
            if oid == OID_CN {
                return Some(v);
            }
        }
    }
    None
}

fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut out = [0u8; 4];
    let mut parts = s.split('.');
    for o in out.iter_mut() {
        let p = parts.next()?;
        if p.is_empty() || p.len() > 3 || !p.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let v: u32 = p.parse().ok()?;
        if v > 255 {
            return None;
        }
        *o = v as u8;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(out)
}

fn eq_ci(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(x, y)| x.eq_ignore_ascii_case(y))
}

/// Match a certificate DNS name pattern against a host name.
pub fn dns_match(pattern: &[u8], host: &[u8]) -> bool {
    let host = host.strip_suffix(b".").unwrap_or(host);
    if pattern.is_empty() || host.is_empty() {
        return false;
    }
    if let Some(rest) = pattern.strip_prefix(b"*.") {
        // Wildcard covers exactly one non-empty left-most label, and the
        // remaining pattern must have at least two labels.
        if rest.iter().filter(|&&c| c == b'.').count() < 1 {
            return false;
        }
        match host.iter().position(|&c| c == b'.') {
            Some(p) if p > 0 => eq_ci(&host[p + 1..], rest),
            _ => false,
        }
    } else {
        eq_ci(pattern, host)
    }
}

/// Outcome details of a successful chain verification.
pub struct ChainInfo {
    /// Number of certificates in the validated path (leaf .. last intermediate).
    pub depth: usize,
    /// Index of the trust anchor in the root store.
    pub root_index: usize,
}

/// Validate `chain[0]` (leaf) for `host` up to one of `roots` (DER).
/// `now`: Unix seconds, or None to skip the validity-period check.
pub fn verify_chain(chain: &[&[u8]], roots: &[&[u8]], host: &str, now: Option<i64>) -> Result<ChainInfo, Error> {
    if chain.is_empty() {
        return Err(Error::BadCertificate);
    }
    let leaf = Certificate::parse(chain[0])?;
    if let Some(t) = now {
        if !leaf.valid_at(t) {
            return Err(Error::CertificateExpired);
        }
    }
    if !leaf.matches_host(host) {
        return Err(Error::HostnameMismatch);
    }
    let mut current_der = chain[0];
    let mut used = [false; 16];
    for depth in 0..10 {
        let current = Certificate::parse(current_der)?;
        // Directly anchored?
        for (ri, root_der) in roots.iter().enumerate() {
            if *root_der == current_der {
                return Ok(ChainInfo { depth, root_index: ri });
            }
            let root = match Certificate::parse(root_der) {
                Ok(r) => r,
                Err(_) => continue,
            };
            if current.issuer == root.subject && current.is_signed_by(&root) {
                return Ok(ChainInfo { depth: depth + 1, root_index: ri });
            }
        }
        // Otherwise find a presented intermediate that issued it.
        let mut next = None;
        for (i, cand_der) in chain.iter().enumerate().skip(1).take(15) {
            if used[i] {
                continue;
            }
            let cand = match Certificate::parse(cand_der) {
                Ok(c) => c,
                Err(_) => continue,
            };
            if cand.subject != current.issuer {
                continue;
            }
            if !cand.is_ca || cand.no_cert_sign {
                continue;
            }
            if let Some(pl) = cand.path_len {
                if (depth as u32) > pl as u32 {
                    continue;
                }
            }
            if let Some(t) = now {
                if !cand.valid_at(t) {
                    return Err(Error::CertificateExpired);
                }
            }
            if !current.is_signed_by(&cand) {
                return Err(Error::BadSignature);
            }
            next = Some(i);
            break;
        }
        match next {
            Some(i) => {
                used[i] = true;
                current_der = chain[i];
            }
            None => return Err(Error::UnknownIssuer),
        }
    }
    Err(Error::UnknownIssuer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_roots_parse() {
        for (name, der) in crate::roots::ROOTS {
            let c = Certificate::parse(der).unwrap_or_else(|e| panic!("{name}: {e:?}"));
            assert!(c.is_ca, "{name} is not a CA");
            assert_eq!(c.subject, c.issuer, "{name} is not self-issued");
            assert!(c.not_after > 1_830_000_000, "{name} expires before 2028");
        }
    }

    #[test]
    fn civil_days() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 3, 1), 11017);
        assert_eq!(days_from_civil(2038, 1, 19) * 86400 + 3 * 3600 + 14 * 60 + 7, 2147483647);
        assert_eq!(parse_time(der::UTC_TIME, b"491231235959Z"), Some(2524607999));
        assert_eq!(parse_time(der::UTC_TIME, b"500101000000Z"), Some(-631152000));
        assert_eq!(parse_time(der::GENERALIZED_TIME, b"20500101000000Z"), Some(2524608000));
        assert_eq!(parse_time(der::UTC_TIME, b"491331235959Z"), None);
    }

    #[test]
    fn hostname_rules() {
        assert!(dns_match(b"example.com", b"EXAMPLE.com"));
        assert!(dns_match(b"example.com", b"example.com."));
        assert!(dns_match(b"*.example.com", b"www.example.com"));
        assert!(!dns_match(b"*.example.com", b"example.com"));
        assert!(!dns_match(b"*.example.com", b"a.b.example.com"));
        assert!(!dns_match(b"*.com", b"example.com"));
        assert!(!dns_match(b"www.example.com", b"wwwXexample.com"));
        assert_eq!(parse_ipv4("10.0.2.2"), Some([10, 0, 2, 2]));
        assert_eq!(parse_ipv4("10.0.2"), None);
        assert_eq!(parse_ipv4("256.0.0.1"), None);
    }
}
