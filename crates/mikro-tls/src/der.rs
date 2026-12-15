//! Minimal strict DER reader (X.690) — definite lengths only, no indefinite
//! forms, minimal length encodings enforced.

#[derive(Clone, Copy)]
pub struct Reader<'a> {
    data: &'a [u8],
}

pub const SEQUENCE: u8 = 0x30;
pub const SET: u8 = 0x31;
pub const INTEGER: u8 = 0x02;
pub const BIT_STRING: u8 = 0x03;
pub const OCTET_STRING: u8 = 0x04;
pub const NULL: u8 = 0x05;
pub const OID: u8 = 0x06;
pub const BOOLEAN: u8 = 0x01;
pub const UTC_TIME: u8 = 0x17;
pub const GENERALIZED_TIME: u8 = 0x18;

impl<'a> Reader<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Reader { data }
    }

    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn peek_tag(&self) -> Option<u8> {
        self.data.first().copied()
    }

    /// Read one TLV, returning (tag, value, full encoding).
    pub fn read_any(&mut self) -> Option<(u8, &'a [u8], &'a [u8])> {
        let d = self.data;
        let tag = *d.first()?;
        if tag & 0x1f == 0x1f {
            return None; // high-tag-number form: not used in X.509
        }
        let first = *d.get(1)?;
        let (len, hl) = if first < 0x80 {
            (first as usize, 2)
        } else {
            let n = (first & 0x7f) as usize;
            if n == 0 || n > 3 || d.len() < 2 + n {
                return None;
            }
            let mut len = 0usize;
            for i in 0..n {
                len = (len << 8) | d[2 + i] as usize;
            }
            // Minimal encoding.
            if len < 0x80 || (n > 1 && d[2] == 0) {
                return None;
            }
            (len, 2 + n)
        };
        if d.len() < hl + len {
            return None;
        }
        let value = &d[hl..hl + len];
        let full = &d[..hl + len];
        self.data = &d[hl + len..];
        Some((tag, value, full))
    }

    /// Read a TLV with the expected tag, returning its value.
    pub fn read(&mut self, tag: u8) -> Option<&'a [u8]> {
        if self.peek_tag()? != tag {
            return None;
        }
        self.read_any().map(|(_, v, _)| v)
    }

    /// Read a TLV with the expected tag, returning the full encoding.
    pub fn read_full(&mut self, tag: u8) -> Option<&'a [u8]> {
        if self.peek_tag()? != tag {
            return None;
        }
        self.read_any().map(|(_, _, f)| f)
    }

    /// Read a nested reader over a constructed value.
    pub fn nested(&mut self, tag: u8) -> Option<Reader<'a>> {
        self.read(tag).map(Reader::new)
    }

    /// Optional TLV: returns the value if the next tag matches.
    pub fn optional(&mut self, tag: u8) -> Option<&'a [u8]> {
        if self.peek_tag() == Some(tag) {
            self.read(tag)
        } else {
            None
        }
    }

    /// BIT STRING with zero unused bits.
    pub fn bit_string(&mut self) -> Option<&'a [u8]> {
        let v = self.read(BIT_STRING)?;
        if v.first()? != &0 {
            return None;
        }
        Some(&v[1..])
    }
}

/// Strip the leading zero of a positive DER INTEGER.
pub fn unsigned_int(v: &[u8]) -> &[u8] {
    if v.len() > 1 && v[0] == 0 {
        &v[1..]
    } else {
        v
    }
}
