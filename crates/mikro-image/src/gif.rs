//! GIF decoder (87a/89a): LZW, global/local palettes, interlacing,
//! transparency, frame disposal (none / background / previous) and the
//! NETSCAPE loop count. Frames come out fully composited onto the logical
//! screen, ready to show — all at once ([`decode_frames`]) or streamed one at a
//! time ([`Animation`]).
//!
//! Hostile-input safe: every read is bounds-checked, the LZW decoder never
//! trusts a code, and the total memory spent on frames is capped. A file that is
//! cut short still yields the frames decoded so far.

use alloc::vec::Vec;

use super::{Image, ImageError};

/// Logical-screen size limit (each side).
const MAX_DIM: u32 = 8192;
/// Upper bound on the total pixels across all returned frames (32 MiB).
const MAX_TOTAL_PIXELS: usize = 8 << 20;
/// Upper bound on the number of frames returned.
const MAX_FRAMES: usize = 1000;

struct Reader<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn u8(&mut self) -> Option<u8> {
        let v = *self.b.get(self.pos)?;
        self.pos += 1;
        Some(v)
    }
    fn u16(&mut self) -> Option<u16> {
        Some(self.u8()? as u16 | (self.u8()? as u16) << 8)
    }
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let s = self.b.get(self.pos..self.pos.checked_add(n)?)?;
        self.pos += n;
        Some(s)
    }
    /// Concatenate a chain of data sub-blocks (ends at a zero-length block).
    fn sub_blocks(&mut self, out: &mut Vec<u8>) -> Option<()> {
        loop {
            let n = self.u8()? as usize;
            if n == 0 {
                return Some(());
            }
            out.extend_from_slice(self.take(n)?);
        }
    }
    fn skip_sub_blocks(&mut self) -> Option<()> {
        loop {
            let n = self.u8()? as usize;
            if n == 0 {
                return Some(());
            }
            self.take(n)?;
        }
    }
}

fn read_palette(r: &mut Reader, flags: u8) -> Option<Vec<u32>> {
    let n = 2usize << (flags & 7);
    let raw = r.take(n * 3)?;
    Some(raw.chunks_exact(3).map(|c| 0xff00_0000 | (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32).collect())
}

/// Decode a GIF LZW stream into at most `out.len()` palette indices. Returns the
/// count produced; corrupt or short data simply ends the output early.
fn lzw_decode(data: &[u8], min_size: u8, out: &mut [u8]) -> usize {
    if !(1..=11).contains(&min_size) {
        return 0;
    }
    let clear = 1u16 << min_size;
    let eoi = clear + 1;
    let mut prefix = [0u16; 4096];
    let mut suffix = [0u8; 4096];
    let mut first = [0u8; 4096]; // first byte of each code's string
    let mut lens = [0u16; 4096];
    for c in 0..clear {
        suffix[c as usize] = c as u8;
        first[c as usize] = c as u8;
        lens[c as usize] = 1;
    }
    let mut size = min_size as u32 + 1;
    let mut next = eoi + 1;
    let mut prev: Option<u16> = None;
    let (mut acc, mut nbits, mut p) = (0u32, 0u32, 0usize);
    let mut n = 0usize;

    while n < out.len() {
        while nbits < size {
            let Some(&byte) = data.get(p) else { return n };
            acc |= (byte as u32) << nbits;
            nbits += 8;
            p += 1;
        }
        let code = (acc & ((1 << size) - 1)) as u16;
        acc >>= size;
        nbits -= size;

        if code == clear {
            size = min_size as u32 + 1;
            next = eoi + 1;
            prev = None;
            continue;
        }
        if code == eoi {
            break;
        }
        let Some(pc) = prev else {
            // First code after a clear must be a literal.
            if code >= clear {
                break;
            }
            out[n] = code as u8;
            n += 1;
            prev = Some(code);
            continue;
        };
        let (emit, extra) = if code < next {
            (code, None)
        } else if code == next {
            (pc, Some(first[pc as usize])) // KwKwK: prev string + its first byte
        } else {
            break; // code from the future: corrupt
        };
        // Write the string for `emit` backwards into its slot.
        let len = lens[emit as usize] as usize;
        let total = len + extra.is_some() as usize;
        let room = out.len() - n;
        let mut c = emit;
        let mut i = len;
        while i > 0 {
            i -= 1;
            if i < room {
                out[n + i] = suffix[c as usize];
            }
            c = prefix[c as usize];
        }
        if let Some(e) = extra {
            if len < room {
                out[n + len] = e;
            }
        }
        n += total.min(room);
        if next < 4096 {
            prefix[next as usize] = pc;
            suffix[next as usize] = if extra.is_some() { first[pc as usize] } else { first[emit as usize] };
            first[next as usize] = first[pc as usize];
            lens[next as usize] = lens[pc as usize] + 1;
            next += 1;
            if next == (1 << size) && size < 12 {
                size += 1;
            }
        }
        prev = Some(code);
    }
    n
}

/// Rows of an interlaced image in storage order → their display row.
fn interlaced_rows(h: usize) -> Vec<usize> {
    let mut rows = Vec::with_capacity(h);
    for (start, step) in [(0, 8), (4, 8), (2, 4), (1, 2)] {
        let mut y = start;
        while y < h {
            rows.push(y);
            y += step;
        }
    }
    rows
}

/// A GIF decoded one frame at a time: memory stays at one canvas (plus one
/// saved copy for "restore to previous") however long the animation is. Owns
/// the file bytes. [`Animation::next_frame`] composites the next frame onto
/// [`Animation::frame`]; [`Animation::rewind`] starts over for looping.
pub struct Animation {
    data: Vec<u8>,
    /// Offset of the first block after the header + global palette.
    start: usize,
    pos: usize,
    global: Option<Vec<u32>>,
    sw: u32,
    sh: u32,
    canvas: Option<Image>,
    /// Disposal still to apply to the last drawn frame: (mode, x, y, w, h).
    pending: Option<(u8, u32, u32, u32, u32)>,
    saved: Option<Vec<u32>>,
    loops: u16,
    index: usize,
    // Scratch buffers reused across frames.
    lzw_data: Vec<u8>,
    indices: Vec<u8>,
}

impl Animation {
    /// Parse the header. Fails on a non-GIF or a missing/oversized screen.
    pub fn new(data: Vec<u8>) -> Result<Animation, ImageError> {
        if data.len() < 6 || (&data[..6] != b"GIF87a" && &data[..6] != b"GIF89a") {
            return Err(ImageError::BadSignature);
        }
        let t = ImageError::Truncated;
        let mut r = Reader { b: &data, pos: 6 };
        let sw = r.u16().ok_or(t)? as u32;
        let sh = r.u16().ok_or(t)? as u32;
        let flags = r.u8().ok_or(t)?;
        r.take(2).ok_or(t)?; // background index, aspect
        let global = if flags & 0x80 != 0 { Some(read_palette(&mut r, flags).ok_or(t)?) } else { None };
        if sw > MAX_DIM || sh > MAX_DIM {
            return Err(ImageError::Corrupt);
        }
        let start = r.pos;
        Ok(Animation {
            data,
            start,
            pos: start,
            global,
            sw,
            sh,
            canvas: None,
            pending: None,
            saved: None,
            loops: 0,
            index: 0,
            lzw_data: Vec::new(),
            indices: Vec::new(),
        })
    }

    /// Logical screen size (0×0 until the first frame when the header says 0).
    pub fn size(&self) -> (u32, u32) {
        (self.sw, self.sh)
    }

    /// The composited current frame (after the first `next_frame`).
    pub fn frame(&self) -> Option<&Image> {
        self.canvas.as_ref()
    }

    /// Zero-based index of the frame last returned by `next_frame`.
    pub fn index(&self) -> usize {
        self.index.saturating_sub(1)
    }

    /// NETSCAPE loop count seen so far: 0 = forever (also the default).
    pub fn loops(&self) -> u16 {
        self.loops
    }

    /// Restart from the first frame.
    pub fn rewind(&mut self) {
        self.pos = self.start;
        self.pending = None;
        self.saved = None;
        self.index = 0;
        if let Some(c) = self.canvas.as_mut() {
            c.px.fill(0);
        }
    }

    /// Composite the next frame; returns its display time in ms, or `None` at
    /// the end of the stream (or where the data is cut off / corrupt).
    pub fn next_frame(&mut self) -> Option<u16> {
        let mut r = Reader { b: &self.data, pos: self.pos };
        let (mut delay, mut transparent, mut disposal) = (0u16, None::<u8>, 0u8);
        let result = loop {
            let Some(block) = r.u8() else { break None };
            match block {
                0x21 => {
                    let Some(label) = r.u8() else { break None };
                    if label == 0xF9 || label == 0xFF {
                        self.lzw_data.clear();
                        if r.sub_blocks(&mut self.lzw_data).is_none() {
                            break None;
                        }
                        let d = &self.lzw_data;
                        if label == 0xF9 && d.len() >= 4 {
                            disposal = (d[0] >> 2) & 7;
                            delay = d[1] as u16 | (d[2] as u16) << 8;
                            transparent = if d[0] & 1 != 0 { Some(d[3]) } else { None };
                        } else if label == 0xFF && d.len() >= 14 && &d[..11] == b"NETSCAPE2.0" && d[11] == 1 {
                            self.loops = d[12] as u16 | (d[13] as u16) << 8;
                        }
                    } else if r.skip_sub_blocks().is_none() {
                        break None;
                    }
                }
                0x2C => {
                    let Some(hdr) = r.take(9) else { break None };
                    let fx = (hdr[0] as u32) | (hdr[1] as u32) << 8;
                    let fy = (hdr[2] as u32) | (hdr[3] as u32) << 8;
                    let fw = (hdr[4] as u32) | (hdr[5] as u32) << 8;
                    let fh = (hdr[6] as u32) | (hdr[7] as u32) << 8;
                    let lflags = hdr[8];
                    let local = if lflags & 0x80 != 0 {
                        match read_palette(&mut r, lflags) {
                            Some(p) => Some(p),
                            None => break None,
                        }
                    } else {
                        None
                    };
                    let Some(min_size) = r.u8() else { break None };
                    self.lzw_data.clear();
                    if r.sub_blocks(&mut self.lzw_data).is_none() && self.lzw_data.is_empty() {
                        break None;
                    }
                    if self.canvas.is_none() {
                        // A zero logical screen means "use the first frame's extent".
                        if self.sw == 0 || self.sh == 0 {
                            self.sw = fx + fw;
                            self.sh = fy + fh;
                        }
                        if self.sw == 0 || self.sh == 0 || self.sw > MAX_DIM || self.sh > MAX_DIM {
                            break None;
                        }
                        self.canvas = Some(Image::new(self.sw, self.sh));
                    }
                    let (sw, sh) = (self.sw, self.sh);
                    let cv = self.canvas.as_mut()?;

                    // Dispose of the previous frame first.
                    match self.pending.take() {
                        Some((2, px, py, pw, ph)) => {
                            for y in py..(py + ph).min(sh) {
                                let row = (y * sw) as usize;
                                cv.px[row + px.min(sw) as usize..row + (px + pw).min(sw) as usize].fill(0);
                            }
                        }
                        Some((3, ..)) => {
                            if let Some(s) = self.saved.take() {
                                cv.px = s;
                            }
                        }
                        _ => {}
                    }
                    if disposal == 3 {
                        self.saved = Some(cv.px.clone());
                    }
                    self.pending = Some((disposal, fx, fy, fw, fh));

                    // Rows below the screen are never shown; skip decoding them unless
                    // interlacing scatters them through the stream.
                    let interlaced = lflags & 0x40 != 0;
                    let shown_rows = if interlaced { fh } else { fh.min(sh.saturating_sub(fy)) };
                    let npx = fw as usize * shown_rows as usize;
                    if npx > MAX_TOTAL_PIXELS {
                        break None;
                    }
                    self.indices.clear();
                    self.indices.resize(npx, 0);
                    let got = lzw_decode(&self.lzw_data, min_size, &mut self.indices);
                    let palette: &[u32] = match (&local, &self.global) {
                        (Some(l), _) => l,
                        (None, Some(g)) => g,
                        _ => &[],
                    };
                    let rows: Vec<usize> =
                        if interlaced { interlaced_rows(fh as usize) } else { (0..shown_rows as usize).collect() };
                    for (k, &row) in rows.iter().enumerate() {
                        let y = fy + row as u32;
                        let base = k * fw as usize;
                        if base >= got {
                            break;
                        }
                        if y >= sh {
                            continue;
                        }
                        for x in 0..fw as usize {
                            let cx = fx + x as u32;
                            if base + x >= got || cx >= sw {
                                break;
                            }
                            let idx = self.indices[base + x];
                            if Some(idx) == transparent {
                                continue;
                            }
                            // Out-of-palette indices are drawn black (as browsers do).
                            cv.px[(y * sw + cx) as usize] = palette.get(idx as usize).copied().unwrap_or(0xff00_0000);
                        }
                    }
                    break Some(frame_delay(delay));
                }
                _ => break None, // trailer (0x3B) or an unknown block
            }
        };
        self.pos = r.pos;
        if result.is_some() {
            self.index += 1;
        } else {
            self.pos = self.data.len(); // stay at the end
        }
        result
    }
}

fn decode_impl(b: &[u8], max_frames: usize, max_pixels: usize) -> Result<Vec<(Image, u16)>, ImageError> {
    let mut anim = Animation::new(b.to_vec())?;
    let mut frames: Vec<(Image, u16)> = Vec::new();
    let mut total = 0usize;
    while frames.len() < max_frames {
        let Some(delay) = anim.next_frame() else { break };
        let Some(f) = anim.frame() else { break };
        total += f.px.len();
        if !frames.is_empty() && total > max_pixels {
            break;
        }
        frames.push((f.clone(), delay));
    }
    if frames.is_empty() {
        // Ran out of bytes before any image → truncated; else malformed.
        let eof = anim.data.last() != Some(&0x3B);
        return Err(if eof { ImageError::Truncated } else { ImageError::Corrupt });
    }
    Ok(frames)
}

/// Frame delay in ms. Like browsers, delays under 20 ms play at 100 ms (many
/// files say 0 and expect "a sensible default").
fn frame_delay(cs: u16) -> u16 {
    if cs < 2 {
        100
    } else {
        cs.saturating_mul(10)
    }
}

/// Decode the first frame.
pub fn decode(bytes: &[u8]) -> Result<Image, ImageError> {
    let mut f = decode_impl(bytes, 1, MAX_TOTAL_PIXELS)?;
    Ok(f.swap_remove(0).0)
}

/// Decode every frame, composited onto the logical screen, each with its
/// display time in milliseconds. Memory is capped (`MAX_TOTAL_PIXELS`, 32 MiB
/// of frames): a huge animation returns its leading frames. To play long or
/// large animations, stream them with [`Animation`] instead.
pub fn decode_frames(bytes: &[u8]) -> Result<Vec<(Image, u16)>, ImageError> {
    decode_impl(bytes, MAX_FRAMES, MAX_TOTAL_PIXELS)
}

/// [`decode_frames`] with a caller-chosen budget of total pixels.
pub fn decode_frames_limited(bytes: &[u8], max_pixels: usize) -> Result<Vec<(Image, u16)>, ImageError> {
    decode_impl(bytes, MAX_FRAMES, max_pixels)
}

/// Number of frames in a GIF, counted by walking the block structure without
/// decompressing anything (0 if `bytes` is not a GIF). A cut-off file counts
/// the frames that start before the cut.
pub fn frame_count(bytes: &[u8]) -> usize {
    if bytes.len() < 13 || (&bytes[..6] != b"GIF87a" && &bytes[..6] != b"GIF89a") {
        return 0;
    }
    let mut r = Reader { b: bytes, pos: 13 };
    let flags = bytes[10];
    if flags & 0x80 != 0 && r.take(3 * (2usize << (flags & 7))).is_none() {
        return 0;
    }
    let mut images = 0;
    while let Some(block) = r.u8() {
        match block {
            0x21 => {
                if r.u8().is_none() || r.skip_sub_blocks().is_none() {
                    break;
                }
            }
            0x2C => {
                let Some(hdr) = r.take(9) else { break };
                if hdr[8] & 0x80 != 0 && r.take(3 * (2usize << (hdr[8] & 7))).is_none() {
                    break;
                }
                images += 1;
                if r.u8().is_none() || r.skip_sub_blocks().is_none() {
                    break;
                }
            }
            _ => break,
        }
    }
    images
}

/// True if `bytes` is a GIF with more than one frame (cheap: no decoding).
pub fn is_animated(bytes: &[u8]) -> bool {
    frame_count(bytes) > 1
}
