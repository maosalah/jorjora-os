//! Embedded trust anchors (DER), extracted from the host system trust store
//! (`/etc/ssl/cert.pem` and the macOS System Roots keychain) at development
//! time. Covers the CAs behind the large majority of public HTTPS sites:
//! Let's Encrypt (ISRG), Google Trust Services, DigiCert, Sectigo/USERTrust,
//! GlobalSign, Amazon, Microsoft, SSL.com (Cloudflare), GoDaddy/Starfield.

/// (name, DER) pairs.
pub static ROOTS: &[(&str, &[u8])] = &[
    ("amazon_root_ca1", include_bytes!("../roots/amazon_root_ca1.der")),
    ("amazon_root_ca3", include_bytes!("../roots/amazon_root_ca3.der")),
    ("digicert_global_root_ca", include_bytes!("../roots/digicert_global_root_ca.der")),
    ("digicert_global_root_g2", include_bytes!("../roots/digicert_global_root_g2.der")),
    ("digicert_global_root_g3", include_bytes!("../roots/digicert_global_root_g3.der")),
    ("digicert_high_assurance_ev", include_bytes!("../roots/digicert_high_assurance_ev.der")),
    ("globalsign_root_ca", include_bytes!("../roots/globalsign_root_ca.der")),
    ("globalsign_root_r3", include_bytes!("../roots/globalsign_root_r3.der")),
    ("godaddy_root_g2", include_bytes!("../roots/godaddy_root_g2.der")),
    ("gts_root_r1", include_bytes!("../roots/gts_root_r1.der")),
    ("gts_root_r2", include_bytes!("../roots/gts_root_r2.der")),
    ("gts_root_r3", include_bytes!("../roots/gts_root_r3.der")),
    ("gts_root_r4", include_bytes!("../roots/gts_root_r4.der")),
    ("isrg_root_x1", include_bytes!("../roots/isrg_root_x1.der")),
    ("isrg_root_x2", include_bytes!("../roots/isrg_root_x2.der")),
    ("microsoft_ecc_root_2017", include_bytes!("../roots/microsoft_ecc_root_2017.der")),
    ("microsoft_rsa_root_2017", include_bytes!("../roots/microsoft_rsa_root_2017.der")),
    ("sectigo_server_root_e46", include_bytes!("../roots/sectigo_server_root_e46.der")),
    ("sectigo_server_root_r46", include_bytes!("../roots/sectigo_server_root_r46.der")),
    ("sslcom_tls_ecc_root_2022", include_bytes!("../roots/sslcom_tls_ecc_root_2022.der")),
    ("sslcom_tls_rsa_root_2022", include_bytes!("../roots/sslcom_tls_rsa_root_2022.der")),
    ("starfield_root_g2", include_bytes!("../roots/starfield_root_g2.der")),
    ("usertrust_ecc", include_bytes!("../roots/usertrust_ecc.der")),
    ("usertrust_rsa", include_bytes!("../roots/usertrust_rsa.der")),
];

/// Just the DER encodings, in `ROOTS` order.
pub fn root_ders() -> [&'static [u8]; ROOT_COUNT] {
    let mut out: [&'static [u8]; ROOT_COUNT] = [&[]; ROOT_COUNT];
    let mut i = 0;
    while i < ROOT_COUNT {
        out[i] = ROOTS[i].1;
        i += 1;
    }
    out
}

pub const ROOT_COUNT: usize = 24;
