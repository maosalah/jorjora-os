//! Pure validation rules for user-account management (no kernel state, no
//! allocation) — kept separate so they can be unit-tested on the host.
//!
//! Used by `kernel::users` (create / delete accounts) and the account
//! syscalls (`kernel::syscall::accounts`).

/// Longest login name (fits the 32-byte NUL-padded name field of the
/// `list_users` / `user_list` records, with room for the terminator).
pub const MAX_USERNAME_LEN: usize = 31;
/// Minimum / maximum length of a password chosen at account creation.
pub const MIN_PASSWORD_CHARS: usize = 6;
pub const MAX_PASSWORD_BYTES: usize = 128;
/// Largest avatar PNG the kernel stores.
pub const AVATAR_MAX_BYTES: usize = 256 * 1024;
/// Largest avatar edge the kernel accepts (decoding is userland's job; this
/// only bounds what a decoder will be asked to allocate).
pub const AVATAR_MAX_DIM: u32 = 1024;

/// Names that can never be given to a new account: built-in accounts and
/// groups, service identities, and words that would be confusing on a login
/// screen or in a path.
const RESERVED: &[&str] = &[
    "adm", "admin", "administrator", "audio", "bin", "compositor", "daemon",
    "desktop", "fsd", "games", "greeter", "guest", "input", "inputd", "kernel",
    "lp", "mail", "mikro", "mikroos", "netd", "news", "nobody", "nogroup",
    "operator", "root", "service", "services", "shadow", "staff", "sudo",
    "superuser", "sync", "sys", "system", "tty", "user", "users", "video",
    "wheel", "windowd", "www", "www-data",
];

/// Why a name was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    Empty,
    TooLong,
    /// Must start with a lowercase ASCII letter.
    BadStart,
    /// Only `a-z`, `0-9`, `_` and `-` are allowed.
    BadChar,
    Reserved,
}

/// Validate a login name for a NEW account: 1–31 bytes of `a-z 0-9 _ -`,
/// starting with a letter, and not a reserved name.
pub fn validate_username(name: &[u8]) -> Result<(), NameError> {
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if name.len() > MAX_USERNAME_LEN {
        return Err(NameError::TooLong);
    }
    if !name[0].is_ascii_lowercase() {
        return Err(NameError::BadStart);
    }
    if !name.iter().all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-') {
        return Err(NameError::BadChar);
    }
    if RESERVED.iter().any(|r| r.as_bytes() == name) {
        return Err(NameError::Reserved);
    }
    Ok(())
}

/// Syntactic check for a name used to LOOK UP an existing account (delete,
/// avatars): same character set and length as a new name (existing names like
/// `root` / `user` pass), so arbitrary bytes never reach path building.
pub fn lookup_name_ok(name: &[u8]) -> bool {
    !name.is_empty()
        && name.len() <= MAX_USERNAME_LEN
        && name.iter().all(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_' || c == b'-')
}

/// Validate a new account's password: at least `MIN_PASSWORD_CHARS` characters
/// (like `set_initial_password`), at most `MAX_PASSWORD_BYTES` bytes, no NUL or
/// other ASCII control characters (they can't be typed at the greeter).
pub fn validate_password(pw: &str) -> bool {
    pw.chars().count() >= MIN_PASSWORD_CHARS
        && pw.len() <= MAX_PASSWORD_BYTES
        && !pw.chars().any(|c| c.is_control())
}

fn be32(b: &[u8]) -> u32 {
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

/// CRC-32 (IEEE, as used by PNG chunks). Bitwise — only run over a few bytes.
pub fn crc32(parts: &[&[u8]]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for part in parts {
        for &b in part.iter() {
            crc ^= b as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
            }
        }
    }
    !crc
}

const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n'];

/// Why an avatar was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PngError {
    TooLarge,
    NotPng,
    BadHeader,
    BadStructure,
}

/// Cheap structural PNG check (no decompression): signature; a first `IHDR`
/// chunk of 13 bytes with a valid CRC, sane dimensions (1..=`AVATAR_MAX_DIM`),
/// a legal colour-type / bit-depth pair, compression 0, filter 0, interlace
/// 0/1; then every chunk fits in the buffer, there is at least one `IDAT`,
/// and the stream ends exactly with `IEND`. Returns `(width, height)`.
pub fn check_png(data: &[u8]) -> Result<(u32, u32), PngError> {
    if data.len() > AVATAR_MAX_BYTES {
        return Err(PngError::TooLarge);
    }
    if data.len() < 8 + 25 + 12 || data[..8] != PNG_SIG {
        return Err(PngError::NotPng);
    }
    // IHDR
    let ihdr = &data[8..8 + 25];
    if be32(&ihdr[0..4]) != 13 || &ihdr[4..8] != b"IHDR" {
        return Err(PngError::BadHeader);
    }
    let body = &ihdr[8..21];
    if crc32(&[&ihdr[4..8], body]) != be32(&ihdr[21..25]) {
        return Err(PngError::BadHeader);
    }
    let (w, h) = (be32(&body[0..4]), be32(&body[4..8]));
    let (depth, color, comp, filter, interlace) = (body[8], body[9], body[10], body[11], body[12]);
    if w == 0 || h == 0 || w > AVATAR_MAX_DIM || h > AVATAR_MAX_DIM {
        return Err(PngError::BadHeader);
    }
    let depth_ok = match color {
        0 => matches!(depth, 1 | 2 | 4 | 8 | 16),
        3 => matches!(depth, 1 | 2 | 4 | 8),
        2 | 4 | 6 => matches!(depth, 8 | 16),
        _ => false,
    };
    if !depth_ok || comp != 0 || filter != 0 || interlace > 1 {
        return Err(PngError::BadHeader);
    }
    // Walk the remaining chunks.
    let mut off = 8 + 25;
    let mut saw_idat = false;
    loop {
        if data.len() - off < 12 {
            return Err(PngError::BadStructure);
        }
        let len = be32(&data[off..off + 4]) as usize;
        let ty = &data[off + 4..off + 8];
        if !ty.iter().all(|c| c.is_ascii_alphabetic()) {
            return Err(PngError::BadStructure);
        }
        // len + type + crc must fit in what is left (no overflow: len < 2^32).
        if len > data.len() - off - 12 {
            return Err(PngError::BadStructure);
        }
        if ty == b"IHDR" {
            return Err(PngError::BadStructure);
        }
        if ty == b"IDAT" {
            saw_idat = true;
        }
        off += 12 + len;
        if ty == b"IEND" {
            return if len == 0 && off == data.len() && saw_idat { Ok((w, h)) } else { Err(PngError::BadStructure) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(out: &mut Vec<u8>, ty: &[u8; 4], body: &[u8]) {
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(ty);
        out.extend_from_slice(body);
        out.extend_from_slice(&crc32(&[ty, body]).to_be_bytes());
    }

    fn png(w: u32, h: u32, depth: u8, color: u8) -> Vec<u8> {
        let mut v = PNG_SIG.to_vec();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&w.to_be_bytes());
        ihdr.extend_from_slice(&h.to_be_bytes());
        ihdr.extend_from_slice(&[depth, color, 0, 0, 0]);
        chunk(&mut v, b"IHDR", &ihdr);
        chunk(&mut v, b"IDAT", &[0x78, 0x9c, 0x63, 0, 0, 0, 1, 0, 1]);
        chunk(&mut v, b"IEND", &[]);
        v
    }

    #[test]
    fn crc_matches_known_value() {
        // CRC of "IEND" is the well-known AE 42 60 82.
        assert_eq!(crc32(&[b"IEND"]), 0xAE42_6082);
    }

    #[test]
    fn names() {
        assert!(validate_username(b"alice").is_ok());
        assert!(validate_username(b"bob_2-x").is_ok());
        assert_eq!(validate_username(b""), Err(NameError::Empty));
        assert_eq!(validate_username(&[b'a'; 32]), Err(NameError::TooLong));
        assert!(validate_username(&[b'a'; 31]).is_ok());
        assert_eq!(validate_username(b"1abc"), Err(NameError::BadStart));
        assert_eq!(validate_username(b"-rf"), Err(NameError::BadStart));
        assert_eq!(validate_username(b"Alice"), Err(NameError::BadStart));
        assert_eq!(validate_username(b"al ice"), Err(NameError::BadChar));
        assert_eq!(validate_username(b"a/../b"), Err(NameError::BadChar));
        assert_eq!(validate_username(b"a:b"), Err(NameError::BadChar));
        assert_eq!(validate_username("aé".as_bytes()), Err(NameError::BadChar));
        assert_eq!(validate_username(b"root"), Err(NameError::Reserved));
        assert_eq!(validate_username(b"guest"), Err(NameError::Reserved));
        assert_eq!(validate_username(b"system"), Err(NameError::Reserved));
        assert!(lookup_name_ok(b"root"));
        assert!(!lookup_name_ok(b"../etc"));
        assert!(!lookup_name_ok(b""));
    }

    #[test]
    fn passwords() {
        assert!(validate_password("secret"));
        assert!(!validate_password("short"));
        assert!(!validate_password("abc\0def"));
        assert!(!validate_password("abc\ndef"));
        assert!(validate_password("éééééé"));
        assert!(!validate_password(&"x".repeat(129)));
    }

    #[test]
    fn png_checks() {
        assert_eq!(check_png(&png(64, 48, 8, 6)), Ok((64, 48)));
        assert_eq!(check_png(&png(1, 1, 1, 0)), Ok((1, 1)));
        assert_eq!(check_png(&png(0, 4, 8, 6)), Err(PngError::BadHeader));
        assert_eq!(check_png(&png(1025, 4, 8, 6)), Err(PngError::BadHeader));
        assert_eq!(check_png(&png(1024, 1024, 8, 6)), Ok((1024, 1024)));
        assert_eq!(check_png(&png(4, 4, 4, 2)), Err(PngError::BadHeader));
        assert_eq!(check_png(&png(4, 4, 8, 5)), Err(PngError::BadHeader));
        assert_eq!(check_png(b"GIF89a"), Err(PngError::NotPng));
        // Corrupt IHDR CRC.
        let mut p = png(8, 8, 8, 2);
        p[30] ^= 1;
        assert_eq!(check_png(&p), Err(PngError::BadHeader));
        // Truncated stream / trailing garbage / bogus chunk length.
        let p = png(8, 8, 8, 2);
        assert_eq!(check_png(&p[..p.len() - 1]), Err(PngError::BadStructure));
        let mut q = p.clone();
        q.push(0);
        assert_eq!(check_png(&q), Err(PngError::BadStructure));
        let mut r = p.clone();
        r[33..37].copy_from_slice(&u32::MAX.to_be_bytes());
        assert_eq!(check_png(&r), Err(PngError::BadStructure));
        // Too big.
        let big = vec![0u8; AVATAR_MAX_BYTES + 1];
        assert_eq!(check_png(&big), Err(PngError::TooLarge));
        // No IDAT.
        let mut s = PNG_SIG.to_vec();
        s.extend_from_slice(&p[8..33]);
        chunk(&mut s, b"IEND", &[]);
        assert_eq!(check_png(&s), Err(PngError::BadStructure));
    }
}
