//! `mikro-audio` — a minimal, defensive RIFF/WAVE (PCM) decoder for MikroOS.
//!
//! Scope, stated plainly: **PCM only** (integer, uncompressed). No ADPCM, no
//! IEEE float, no MP3-in-WAV, no resampling and no channel/bit-depth
//! conversion — the caller gets exactly the sample rate / channel count / bit
//! depth the file was encoded at, or a clear `WavError` if the format can't be
//! read at all. Playing a decoded `Pcm` at whatever rate the hardware actually
//! wants is a separate concern (see the kernel's AC97 driver, which only
//! accepts 48 kHz/16-bit/stereo and rejects anything else rather than
//! resampling) — this crate does not know or care what plays it.
//!
//! Pure `#![no_std]` + `alloc`: operates on byte slices, no dependency on the
//! kernel, syscalls, or any audio device — same shape as `mikro-image`.

#![no_std]
#![allow(dead_code)]

extern crate alloc;

use alloc::vec::Vec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WavError {
    BadSignature,   // not "RIFF....WAVE"
    Truncated,      // a chunk header or body runs past the end of the input
    MissingFmt,     // no "fmt " chunk found before "data"
    MissingData,    // no "data" chunk found
    Unsupported,    // a real WAV, but not PCM (or an unsupported bit depth)
}

/// Decoded PCM audio: `data` is the raw sample bytes exactly as stored in the
/// file's "data" chunk (interleaved if `channels > 1`), least-significant byte
/// first per the WAV spec (already the native format for this kernel's x86-64
/// targets, so no byte-swapping is ever needed downstream).
pub struct Pcm {
    pub sample_rate: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    pub data: Vec<u8>,
}

impl Pcm {
    /// True if this is exactly 48 kHz / 16-bit / stereo — the one format
    /// this kernel's AC97 driver plays directly (see its module docs for why
    /// resampling is out of scope).
    pub fn is_ac97_native(&self) -> bool {
        self.sample_rate == 48_000 && self.bits_per_sample == 16 && self.channels == 2
    }
}

#[inline]
fn u16le(b: &[u8], o: usize) -> u16 {
    (b[o] as u16) | ((b[o + 1] as u16) << 8)
}
#[inline]
fn u32le(b: &[u8], o: usize) -> u32 {
    (b[o] as u32) | ((b[o + 1] as u32) << 8) | ((b[o + 2] as u32) << 16) | ((b[o + 3] as u32) << 24)
}

const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;

/// Decode a RIFF/WAVE file into raw PCM. Every chunk header and body is
/// bounds-checked before it's read — a truncated or malformed file returns an
/// error, never panics or reads out of bounds.
pub fn decode(b: &[u8]) -> Result<Pcm, WavError> {
    if b.len() < 12 || &b[0..4] != b"RIFF" || &b[8..12] != b"WAVE" {
        return Err(WavError::BadSignature);
    }

    let mut off = 12usize;
    let mut fmt: Option<(u16, u16, u32, u16)> = None; // (format_tag, channels, rate, bits)
    let mut data_range: Option<(usize, usize)> = None; // (start, len) within `b`

    while off + 8 <= b.len() {
        let id = &b[off..off + 4];
        let size = u32le(b, off + 4) as usize;
        let body = off + 8;
        if body > b.len() || body.checked_add(size).map_or(true, |end| end > b.len()) {
            return Err(WavError::Truncated);
        }

        if id == b"fmt " {
            if size < 16 {
                return Err(WavError::Truncated);
            }
            let mut format_tag = u16le(b, body);
            let channels = u16le(b, body + 2);
            let rate = u32le(b, body + 4);
            let bits = u16le(b, body + 14);
            if format_tag == WAVE_FORMAT_EXTENSIBLE {
                // WAVEFORMATEXTENSIBLE: the real format lives in the first two
                // bytes of the 16-byte sub-format GUID, at a fixed offset past
                // the base fmt fields + the 2-byte cbSize + 2+4-byte
                // valid-bits/channel-mask fields.
                let sub_off = body + 24;
                if size < 40 || sub_off + 2 > b.len() {
                    return Err(WavError::Unsupported);
                }
                format_tag = u16le(b, sub_off);
            }
            fmt = Some((format_tag, channels, rate, bits));
        } else if id == b"data" {
            data_range = Some((body, size));
        }
        // Chunks are padded to an even byte boundary; skip the pad byte too.
        off = body + size + (size & 1);
    }

    let (format_tag, channels, rate, bits) = fmt.ok_or(WavError::MissingFmt)?;
    let (data_start, data_len) = data_range.ok_or(WavError::MissingData)?;

    if format_tag != WAVE_FORMAT_PCM {
        return Err(WavError::Unsupported);
    }
    if bits != 8 && bits != 16 && bits != 24 && bits != 32 {
        return Err(WavError::Unsupported);
    }
    if channels == 0 || rate == 0 {
        return Err(WavError::Unsupported);
    }

    Ok(Pcm {
        sample_rate: rate,
        channels,
        bits_per_sample: bits,
        data: b[data_start..data_start + data_len].to_vec(),
    })
}
