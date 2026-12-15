//! `mikro-tls` — a TLS 1.3 client (RFC 8446) for MikroOS.
//!
//! * Key exchange: X25519 and P-256 (both key shares offered up front, so no
//!   HelloRetryRequest round-trip is needed; HRR with a cookie is handled).
//! * Cipher suites: TLS_CHACHA20_POLY1305_SHA256, TLS_AES_128_GCM_SHA256,
//!   TLS_AES_256_GCM_SHA384.
//! * Server authentication: X.509 chain building to an embedded root store
//!   ([`roots`]), validity period against the caller's clock, RFC 6125
//!   hostname matching, CertificateVerify with ECDSA P-256/P-384, RSA-PSS and
//!   Ed25519; certificate signatures additionally with RSA PKCS#1 v1.5.
//! * No session resumption / 0-RTT / client certificates (an empty Certificate
//!   is sent if the server asks for one).
//!
//! The byte transport, the randomness source and the clock are injected (see
//! [`Transport`] and [`Config`]), so the same code runs over MikroOS sockets and
//! over `std::net` in the host tests.
#![no_std]

extern crate alloc;

mod client;
pub mod der;
pub mod roots;
pub mod x509;

pub use client::{Config, SessionInfo, TlsClient};

/// TLS errors.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    /// The transport failed.
    Io,
    /// The peer closed the transport mid-handshake.
    Closed,
    /// The randomness source failed.
    Rng,
    /// Malformed message.
    Decode,
    UnexpectedMessage,
    HandshakeFailure,
    /// The server does not speak TLS 1.3.
    ProtocolVersion,
    IllegalParameter,
    BadRecordMac,
    RecordOverflow,
    /// The peer sent a fatal alert with this description code.
    Alert(u8),
    BadCertificate,
    UnsupportedCertificate,
    CertificateExpired,
    UnknownIssuer,
    HostnameMismatch,
    BadSignature,
    BadFinished,
    Internal,
}

impl Error {
    pub fn as_str(&self) -> &'static str {
        match self {
            Error::Io => "transport I/O error",
            Error::Closed => "connection closed by peer during handshake",
            Error::Rng => "random number generator failed",
            Error::Decode => "malformed TLS message",
            Error::UnexpectedMessage => "unexpected TLS message",
            Error::HandshakeFailure => "handshake failure (no common parameters)",
            Error::ProtocolVersion => "server does not support TLS 1.3",
            Error::IllegalParameter => "illegal parameter from server",
            Error::BadRecordMac => "record authentication failed",
            Error::RecordOverflow => "record too large",
            Error::Alert(_) => "fatal alert from server",
            Error::BadCertificate => "malformed certificate",
            Error::UnsupportedCertificate => "unsupported certificate (key or algorithm)",
            Error::CertificateExpired => "certificate expired or not yet valid",
            Error::UnknownIssuer => "certificate chain does not lead to a trusted root",
            Error::HostnameMismatch => "certificate does not match host name",
            Error::BadSignature => "signature verification failed",
            Error::BadFinished => "Finished verification failed",
            Error::Internal => "internal error",
        }
    }
}

/// A reliable, ordered byte stream (a TCP socket).
pub trait Transport {
    /// Send all of `data`.
    fn send(&mut self, data: &[u8]) -> Result<(), Error>;
    /// Receive up to `buf.len()` bytes; Ok(0) means the peer closed.
    fn recv(&mut self, buf: &mut [u8]) -> Result<usize, Error>;
}
