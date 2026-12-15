//! Host unit tests for the RIFF/WAVE decoder (`cargo test -p mikro-audio`,
//! run from outside the repo root so the bare-metal .cargo/config.toml does
//! not apply — see .github/workflows/ci.yml).

use mikro_audio::{decode, WavError};

/// Build a WAV file from parts: fmt fields + optional extra chunks + data.
fn wav(format_tag: u16, channels: u16, rate: u32, bits: u16, extra: &[(&[u8; 4], Vec<u8>)], data: &[u8]) -> Vec<u8> {
    let mut fmt = Vec::new();
    fmt.extend_from_slice(&format_tag.to_le_bytes());
    fmt.extend_from_slice(&channels.to_le_bytes());
    fmt.extend_from_slice(&rate.to_le_bytes());
    let block = channels as u32 * bits as u32 / 8;
    fmt.extend_from_slice(&(rate * block).to_le_bytes());
    fmt.extend_from_slice(&(block as u16).to_le_bytes());
    fmt.extend_from_slice(&bits.to_le_bytes());

    let mut body = Vec::new();
    body.extend_from_slice(b"WAVE");
    let chunk = |id: &[u8; 4], payload: &[u8], body: &mut Vec<u8>| {
        body.extend_from_slice(id);
        body.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        body.extend_from_slice(payload);
        if payload.len() & 1 == 1 {
            body.push(0); // RIFF pad byte
        }
    };
    chunk(b"fmt ", &fmt, &mut body);
    for (id, p) in extra {
        chunk(id, p, &mut body);
    }
    chunk(b"data", data, &mut body);

    let mut out = Vec::new();
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(&body);
    out
}

#[test]
fn decodes_48k_stereo_16bit() {
    let samples: Vec<u8> = (0u8..16).collect();
    let pcm = decode(&wav(1, 2, 48_000, 16, &[], &samples)).expect("valid wav");
    assert_eq!(pcm.sample_rate, 48_000);
    assert_eq!(pcm.channels, 2);
    assert_eq!(pcm.bits_per_sample, 16);
    assert_eq!(pcm.data, samples);
    assert!(pcm.is_ac97_native());
}

#[test]
fn mono_8bit_is_not_ac97_native() {
    let pcm = decode(&wav(1, 1, 22_050, 8, &[], &[1, 2, 3])).expect("valid wav");
    assert_eq!(pcm.data, vec![1, 2, 3]);
    assert!(!pcm.is_ac97_native());
}

#[test]
fn skips_unknown_and_odd_sized_chunks() {
    // A 3-byte LIST chunk exercises the pad-byte skip before "data".
    let file = wav(1, 2, 44_100, 16, &[(b"LIST", vec![9, 9, 9])], &[7, 7, 8, 8]);
    let pcm = decode(&file).expect("valid wav");
    assert_eq!(pcm.sample_rate, 44_100);
    assert_eq!(pcm.data, vec![7, 7, 8, 8]);
}

#[test]
fn rejects_bad_signature() {
    assert_eq!(decode(b"").err(), Some(WavError::BadSignature));
    assert_eq!(decode(b"RIFF\0\0\0\0WAVX").err(), Some(WavError::BadSignature));
    let mut f = wav(1, 2, 48_000, 16, &[], &[0; 4]);
    f[0] = b'X';
    assert_eq!(decode(&f).err(), Some(WavError::BadSignature));
}

#[test]
fn rejects_non_pcm_and_bad_depths() {
    // 3 = IEEE float
    assert_eq!(decode(&wav(3, 2, 48_000, 32, &[], &[0; 8])).err(), Some(WavError::Unsupported));
    assert_eq!(decode(&wav(1, 2, 48_000, 12, &[], &[0; 8])).err(), Some(WavError::Unsupported));
    assert_eq!(decode(&wav(1, 0, 48_000, 16, &[], &[0; 8])).err(), Some(WavError::Unsupported));
    assert_eq!(decode(&wav(1, 2, 0, 16, &[], &[0; 8])).err(), Some(WavError::Unsupported));
}

#[test]
fn truncated_files_error_instead_of_panicking() {
    let full = wav(1, 2, 48_000, 16, &[], &[1; 64]);
    for cut in 12..full.len() {
        let r = decode(&full[..cut]);
        assert!(r.is_err(), "prefix of len {cut} unexpectedly decoded");
    }
}

#[test]
fn missing_chunks_are_reported() {
    // Only a "data" chunk, no "fmt ".
    let mut f = Vec::new();
    f.extend_from_slice(b"RIFF\x10\0\0\0WAVEdata\x00\0\0\0");
    assert_eq!(decode(&f).err(), Some(WavError::MissingFmt));
    // fmt present but no data.
    let full = wav(1, 2, 48_000, 16, &[], &[]);
    let without_data = &full[..full.len() - 8];
    assert_eq!(decode(without_data).err(), Some(WavError::MissingData));
}

#[test]
fn chunk_size_overflow_is_truncated_not_ub() {
    let mut f = wav(1, 2, 48_000, 16, &[], &[0; 4]);
    // Overwrite the data chunk size with 0xFFFF_FFFF.
    let n = f.len();
    f[n - 8..n - 4].copy_from_slice(&u32::MAX.to_le_bytes());
    assert_eq!(decode(&f).err(), Some(WavError::Truncated));
}
