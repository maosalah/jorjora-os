//! Pure USB Video Class (UVC 1.0/1.1/1.5) logic — no hardware access.
//!
//! * [`UvcInfo::parse`] walks a full configuration descriptor and extracts the
//!   VideoControl / VideoStreaming interfaces, the VS formats (MJPEG, YUY2,
//!   NV12) with their frame sizes and intervals, and the streaming endpoint of
//!   every alternate setting (isochronous, with high-bandwidth / SuperSpeed
//!   burst+mult) or the bulk endpoint of alternate setting 0.
//! * [`choose`] picks a format/frame (MJPEG ≤ 640×480 first, else YUY2, else
//!   NV12) and an interval close to 30 fps; [`pick_alt`] picks the smallest
//!   isochronous alternate setting that carries the negotiated payload.
//! * [`Probe`] encodes/decodes the VS_PROBE/VS_COMMIT control block (26/34/48
//!   bytes by UVC version).
//! * [`Assembler`] strips UVC payload headers (length, FID, EOF, ERR) and
//!   assembles complete frames into a caller-provided buffer ([`Sink`]),
//!   for isochronous (one payload per service interval) and bulk (a payload
//!   spans transfers until a short one or `dwMaxPayloadTransferSize`).
//! * [`convert`] turns YUY2 / NV12 into 0xAARRGGBB with integer BT.601 math.
//! * [`mjpeg`] inserts the standard Huffman tables most webcams omit.
//!
//! Every input is treated as hostile: lengths and indices from the device are
//! bounds-checked, tables are fixed-size, nothing panics on malformed data.

#![no_std]

extern crate alloc;

pub mod convert;
pub mod mjpeg;

// ── Class codes / descriptor types ──────────────────────────────────────────
pub const CC_VIDEO: u8 = 0x0E;
pub const SC_VIDEOCONTROL: u8 = 0x01;
pub const SC_VIDEOSTREAMING: u8 = 0x02;
pub const SC_VIDEO_INTERFACE_COLLECTION: u8 = 0x03;

pub const DESC_INTERFACE: u8 = 0x04;
pub const DESC_ENDPOINT: u8 = 0x05;
pub const DESC_IAD: u8 = 0x0B;
pub const DESC_SS_EP_COMPANION: u8 = 0x30;
pub const CS_INTERFACE: u8 = 0x24;

pub const VC_HEADER: u8 = 0x01;
pub const VS_INPUT_HEADER: u8 = 0x01;
pub const VS_FORMAT_UNCOMPRESSED: u8 = 0x04;
pub const VS_FRAME_UNCOMPRESSED: u8 = 0x05;
pub const VS_FORMAT_MJPEG: u8 = 0x06;
pub const VS_FRAME_MJPEG: u8 = 0x07;

// ── Class-specific requests ─────────────────────────────────────────────────
pub const SET_CUR: u8 = 0x01;
pub const GET_CUR: u8 = 0x81;
pub const VS_PROBE_CONTROL: u8 = 0x01;
pub const VS_COMMIT_CONTROL: u8 = 0x02;
/// bmRequestType: class request to an interface, host→device / device→host.
pub const RT_CLASS_IFACE_OUT: u8 = 0x21;
pub const RT_CLASS_IFACE_IN: u8 = 0xA1;
/// Standard SET_INTERFACE.
pub const RT_STD_IFACE_OUT: u8 = 0x01;
pub const REQ_SET_INTERFACE: u8 = 0x0B;

// ── Limits ──────────────────────────────────────────────────────────────────
pub const MAX_FORMATS: usize = 4;
pub const MAX_FRAMES: usize = 12;
pub const MAX_INTERVALS: usize = 8;
pub const MAX_ALTS: usize = 16;
/// Largest frame the driver will buffer (a 1280×800 YUY2 frame + slack).
pub const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
/// Largest per-interval isochronous payload the driver queues (one page per TD).
pub const MAX_ISO_ESIT: u32 = 4096;
/// 30 fps in 100 ns units.
pub const INTERVAL_30FPS: u32 = 333_333;

/// GUIDs of the uncompressed formats we can convert (first 4 bytes = FourCC;
/// the rest is the standard `-0000-0010-8000-00AA00389B71` suffix).
const GUID_SUFFIX: [u8; 12] = [0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelFormat {
    Mjpeg,
    Yuy2,
    Nv12,
}

impl PixelFormat {
    /// Exact frame size for uncompressed formats.
    pub fn frame_bytes(self, w: u32, h: u32) -> Option<usize> {
        let px = (w as usize).checked_mul(h as usize)?;
        match self {
            PixelFormat::Mjpeg => None,
            PixelFormat::Yuy2 => px.checked_mul(2),
            PixelFormat::Nv12 => px.checked_mul(3).map(|v| v / 2),
        }
    }
}

#[inline]
fn le16(b: &[u8], o: usize) -> u16 {
    if o + 2 <= b.len() { u16::from_le_bytes([b[o], b[o + 1]]) } else { 0 }
}
#[inline]
fn le32(b: &[u8], o: usize) -> u32 {
    if o + 4 <= b.len() { u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]]) } else { 0 }
}

/// One VS frame descriptor.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FrameDesc {
    pub index: u8,
    pub width: u16,
    pub height: u16,
    /// dwMaxVideoFrameBufferSize (deprecated in 1.5 but universally filled).
    pub max_frame_bytes: u32,
    pub default_interval: u32,
    /// Discrete intervals (100 ns units); for `continuous` frames
    /// `[min, max, step]`.
    pub intervals: [u32; MAX_INTERVALS],
    pub n_intervals: u8,
    pub continuous: bool,
}

/// One VS format descriptor with its frames.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FormatDesc {
    pub index: u8,
    /// `None` for formats we can't decode (H.264 GUIDs, RGB, …).
    pub kind: Option<PixelFormat>,
    pub default_frame: u8,
    pub frames: [FrameDesc; MAX_FRAMES],
    pub n_frames: usize,
}

/// Endpoint transfer types (bmAttributes & 3).
pub const EP_ISOCH: u8 = 1;
pub const EP_BULK: u8 = 2;

/// The streaming endpoint of one VS alternate setting.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AltSetting {
    pub alt: u8,
    pub ep_addr: u8,
    pub ep_type: u8,
    /// Raw wMaxPacketSize (bits 12:11 = additional transactions at high speed).
    pub max_packet: u16,
    pub interval: u8,
    /// SuperSpeed endpoint companion (0 when absent).
    pub ss_burst: u8,
    pub ss_mult: u8,
    pub ss_bytes_per_interval: u16,
}

/// Bus speed of the device (xHCI PORTSC speed IDs 1/2 = full/low, 3 = high,
/// 4+ = SuperSpeed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speed {
    Full,
    High,
    Super,
}

impl Speed {
    pub fn from_xhci(id: u8) -> Speed {
        match id {
            3 => Speed::High,
            4..=15 => Speed::Super,
            _ => Speed::Full,
        }
    }
}

/// xHCI endpoint-context parameters for a streaming endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpParams {
    pub max_packet: u32,
    /// Max Burst Size (HS isoch: additional transactions; SS: bMaxBurst).
    pub max_burst: u32,
    /// Mult (SuperSpeed isoch only).
    pub mult: u32,
    /// Interval exponent in 125 µs units.
    pub interval: u32,
    /// Max ESIT payload (bytes per service interval).
    pub esit: u32,
}

impl AltSetting {
    pub fn is_in(&self) -> bool {
        self.ep_addr & 0x80 != 0
    }
    pub fn mps(&self) -> u32 {
        (self.max_packet & 0x7FF) as u32
    }
    /// Bytes the endpoint can move per service interval.
    pub fn bandwidth(&self, speed: Speed) -> u32 {
        let mps = self.mps();
        match speed {
            Speed::Full => mps,
            Speed::High => {
                if self.ep_type == EP_ISOCH {
                    mps * (((self.max_packet >> 11) & 3) as u32 + 1).min(3)
                } else {
                    mps
                }
            }
            Speed::Super => {
                if self.ss_bytes_per_interval != 0 {
                    self.ss_bytes_per_interval as u32
                } else {
                    mps * (self.ss_burst as u32 + 1) * ((self.ss_mult & 3) as u32 + 1)
                }
            }
        }
    }
    /// Endpoint-context parameters (see xHCI 6.2.3 / 4.14.2).
    pub fn ep_params(&self, speed: Speed) -> EpParams {
        let mps = self.mps().max(1);
        let (max_burst, mult) = match speed {
            Speed::Full => (0, 0),
            Speed::High => {
                if self.ep_type == EP_ISOCH {
                    (((self.max_packet >> 11) & 3).min(2) as u32, 0)
                } else {
                    (0, 0)
                }
            }
            Speed::Super => (
                (self.ss_burst as u32).min(15),
                if self.ep_type == EP_ISOCH { (self.ss_mult & 3).min(2) as u32 } else { 0 },
            ),
        };
        let interval = if self.ep_type == EP_ISOCH {
            let b = self.interval.clamp(1, 16) as u32 - 1;
            match speed {
                Speed::Full => b + 3,
                _ => b,
            }
        } else {
            0
        };
        let esit = if self.ep_type == EP_ISOCH { self.bandwidth(speed) } else { 0 };
        EpParams { max_packet: mps, max_burst, mult, interval, esit }
    }
}

/// Transfer Burst Count / Transfer Last Burst Packet Count of a one-TRB isoch
/// TD of `len` bytes (xHCI 4.11.2.3).
pub fn iso_td_counts(len: u32, max_packet: u32, max_burst: u32) -> (u32, u32) {
    let mps = max_packet.max(1);
    let tdpc = if len == 0 { 1 } else { (len + mps - 1) / mps };
    let per = max_burst + 1;
    let tbc = (tdpc + per - 1) / per - 1;
    let rem = tdpc % per;
    let tlbpc = if rem == 0 { max_burst } else { rem - 1 };
    (tbc, tlbpc)
}

/// Everything the driver needs from a camera's configuration descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UvcInfo {
    pub vc_interface: u8,
    pub vs_interface: u8,
    /// bcdUVC from the VC header (e.g. 0x0100, 0x0110, 0x0150).
    pub uvc_version: u16,
    /// bEndpointAddress from the VS input header.
    pub vs_endpoint: u8,
    pub formats: [FormatDesc; MAX_FORMATS],
    pub n_formats: usize,
    /// Isochronous IN alternate settings (alt ≥ 1).
    pub alts: [AltSetting; MAX_ALTS],
    pub n_alts: usize,
    /// Bulk IN endpoint on alternate setting 0, if the camera streams over bulk.
    pub bulk: Option<AltSetting>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Ctx {
    None,
    Vc,
    /// The VS interface we track, with its current alternate setting.
    Vs(u8),
    /// Another VS interface (a second camera function) or anything else.
    Other,
}

impl UvcInfo {
    pub const EMPTY: UvcInfo = UvcInfo {
        vc_interface: 0,
        vs_interface: 0,
        uvc_version: 0,
        vs_endpoint: 0,
        formats: [FormatDesc {
            index: 0,
            kind: None,
            default_frame: 0,
            frames: [FrameDesc {
                index: 0,
                width: 0,
                height: 0,
                max_frame_bytes: 0,
                default_interval: 0,
                intervals: [0; MAX_INTERVALS],
                n_intervals: 0,
                continuous: false,
            }; MAX_FRAMES],
            n_frames: 0,
        }; MAX_FORMATS],
        n_formats: 0,
        alts: [AltSetting {
            alt: 0,
            ep_addr: 0,
            ep_type: 0,
            max_packet: 0,
            interval: 0,
            ss_burst: 0,
            ss_mult: 0,
            ss_bytes_per_interval: 0,
        }; MAX_ALTS],
        n_alts: 0,
        bulk: None,
    };

    /// Parse into `self` (reset first). Returns true when the configuration
    /// holds a VideoControl interface and a VideoStreaming interface with at
    /// least one usable format and a streaming endpoint.
    pub fn parse_into(&mut self, b: &[u8]) -> bool {
        *self = UvcInfo::EMPTY;
        let mut have_vc = false;
        let mut have_vs = false;
        let mut ctx = Ctx::None;
        // Index of the format the following frame descriptors belong to.
        let mut cur_fmt: Option<usize> = None;
        // Index in `alts` of the last isoch endpoint (for a SS companion), or
        // usize::MAX for the bulk endpoint.
        let mut last_ep: Option<usize> = None;
        let mut i = 0usize;
        while i + 2 <= b.len() {
            let len = b[i] as usize;
            if len < 2 || i + len > b.len() {
                break;
            }
            let d = &b[i..i + len];
            match d[1] {
                DESC_INTERFACE if len >= 9 => {
                    last_ep = None;
                    let (num, alt, class, sub) = (d[2], d[3], d[5], d[6]);
                    ctx = if class == CC_VIDEO && sub == SC_VIDEOCONTROL {
                        if !have_vc {
                            have_vc = true;
                            self.vc_interface = num;
                            Ctx::Vc
                        } else {
                            Ctx::Other
                        }
                    } else if class == CC_VIDEO && sub == SC_VIDEOSTREAMING {
                        if !have_vs {
                            have_vs = true;
                            self.vs_interface = num;
                            Ctx::Vs(alt)
                        } else if num == self.vs_interface {
                            Ctx::Vs(alt)
                        } else {
                            Ctx::Other
                        }
                    } else {
                        Ctx::Other
                    };
                    if !matches!(ctx, Ctx::Vs(0)) {
                        cur_fmt = None;
                    }
                }
                CS_INTERFACE if len >= 3 => match ctx {
                    Ctx::Vc if d[2] == VC_HEADER && len >= 5 => {
                        self.uvc_version = le16(d, 3);
                    }
                    Ctx::Vs(0) => self.parse_vs_cs(d, &mut cur_fmt),
                    _ => {}
                },
                DESC_ENDPOINT if len >= 7 => {
                    last_ep = None;
                    if let Ctx::Vs(alt) = ctx {
                        let a = AltSetting {
                            alt,
                            ep_addr: d[2],
                            ep_type: d[3] & 3,
                            max_packet: le16(d, 4),
                            interval: d[6],
                            ..Default::default()
                        };
                        if a.is_in() && a.mps() > 0 {
                            if a.ep_type == EP_ISOCH && alt != 0 {
                                if self.n_alts < MAX_ALTS {
                                    self.alts[self.n_alts] = a;
                                    last_ep = Some(self.n_alts);
                                    self.n_alts += 1;
                                }
                            } else if a.ep_type == EP_BULK && alt == 0 && self.bulk.is_none() {
                                self.bulk = Some(a);
                                last_ep = Some(usize::MAX);
                            }
                        }
                    }
                }
                DESC_SS_EP_COMPANION if len >= 6 => {
                    let apply = |a: &mut AltSetting| {
                        a.ss_burst = d[2].min(15);
                        a.ss_mult = d[3] & 3;
                        a.ss_bytes_per_interval = le16(d, 4);
                    };
                    match last_ep {
                        Some(usize::MAX) => {
                            if let Some(a) = self.bulk.as_mut() {
                                apply(a);
                            }
                        }
                        Some(k) if k < self.n_alts => apply(&mut self.alts[k]),
                        _ => {}
                    }
                    last_ep = None;
                }
                _ => {}
            }
            i += len;
        }
        // Isochronous alternate settings take precedence over a bulk endpoint
        // (a device with both streams over isoch).
        if self.n_alts > 0 {
            self.bulk = None;
        }
        have_vc && have_vs && self.usable_formats() > 0 && (self.n_alts > 0 || self.bulk.is_some())
    }

    fn parse_vs_cs(&mut self, d: &[u8], cur_fmt: &mut Option<usize>) {
        let len = d.len();
        match d[2] {
            VS_INPUT_HEADER if len >= 7 => self.vs_endpoint = d[6],
            VS_FORMAT_UNCOMPRESSED | VS_FORMAT_MJPEG => {
                let (kind, default_frame) = if d[2] == VS_FORMAT_MJPEG {
                    if len < 11 {
                        *cur_fmt = None;
                        return;
                    }
                    (Some(PixelFormat::Mjpeg), d[6])
                } else {
                    if len < 27 {
                        *cur_fmt = None;
                        return;
                    }
                    let guid = &d[5..21];
                    let kind = if guid[4..] != GUID_SUFFIX {
                        None
                    } else if &guid[..4] == b"YUY2" {
                        Some(PixelFormat::Yuy2)
                    } else if &guid[..4] == b"NV12" {
                        Some(PixelFormat::Nv12)
                    } else {
                        None
                    };
                    (kind, d[22])
                };
                if self.n_formats >= MAX_FORMATS || d[3] == 0 {
                    *cur_fmt = None;
                    return;
                }
                self.formats[self.n_formats] =
                    FormatDesc { index: d[3], kind, default_frame, ..UvcInfo::EMPTY.formats[0] };
                *cur_fmt = Some(self.n_formats);
                self.n_formats += 1;
            }
            VS_FRAME_UNCOMPRESSED | VS_FRAME_MJPEG if len >= 26 => {
                let Some(fi) = *cur_fmt else { return };
                let fmt = &mut self.formats[fi];
                // A frame descriptor must match its format's type.
                let want = if fmt.kind == Some(PixelFormat::Mjpeg) { VS_FRAME_MJPEG } else { VS_FRAME_UNCOMPRESSED };
                if d[2] != want || fmt.n_frames >= MAX_FRAMES {
                    return;
                }
                let (w, h) = (le16(d, 5), le16(d, 7));
                if d[3] == 0 || w == 0 || h == 0 || w > 8192 || h > 8192 {
                    return;
                }
                let mut f = FrameDesc {
                    index: d[3],
                    width: w,
                    height: h,
                    max_frame_bytes: le32(d, 17),
                    default_interval: le32(d, 21),
                    ..Default::default()
                };
                let ty = d[25] as usize;
                if ty == 0 {
                    if len >= 38 {
                        let (mn, mx, st) = (le32(d, 26), le32(d, 30), le32(d, 34));
                        if mn > 0 && mx >= mn {
                            f.continuous = true;
                            f.intervals[0] = mn;
                            f.intervals[1] = mx;
                            f.intervals[2] = st;
                            f.n_intervals = 3;
                        }
                    }
                } else {
                    for k in 0..ty {
                        let o = 26 + 4 * k;
                        if o + 4 > len || (f.n_intervals as usize) >= MAX_INTERVALS {
                            break;
                        }
                        let v = le32(d, o);
                        if v > 0 {
                            f.intervals[f.n_intervals as usize] = v;
                            f.n_intervals += 1;
                        }
                    }
                }
                fmt.frames[fmt.n_frames] = f;
                fmt.n_frames += 1;
            }
            _ => {}
        }
    }

    /// Formats we can decode that have at least one frame.
    pub fn usable_formats(&self) -> usize {
        self.formats[..self.n_formats].iter().filter(|f| f.kind.is_some() && f.n_frames > 0).count()
    }

    pub fn format_by_index(&self, index: u8) -> Option<&FormatDesc> {
        self.formats[..self.n_formats].iter().find(|f| f.index == index)
    }

    /// Frame `frame_index` of format `format_index`.
    pub fn frame(&self, format_index: u8, frame_index: u8) -> Option<(&FormatDesc, &FrameDesc)> {
        let f = self.format_by_index(format_index)?;
        let fr = f.frames[..f.n_frames].iter().find(|fr| fr.index == frame_index)?;
        Some((f, fr))
    }
}

// ── Format selection ────────────────────────────────────────────────────────

/// The format/frame/interval the driver asks the camera for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Choice {
    pub format: PixelFormat,
    pub format_index: u8,
    pub frame_index: u8,
    pub width: u16,
    pub height: u16,
    /// Frame interval, 100 ns units.
    pub interval: u32,
    /// Buffer size for one frame (exact for uncompressed formats).
    pub max_frame_bytes: u32,
}

/// Interval closest to `target` without being faster than it (≤ 30 fps for
/// the default target); else the slowest offered; else the default.
pub fn pick_interval(f: &FrameDesc, target: u32) -> u32 {
    let n = f.n_intervals as usize;
    if f.continuous && n >= 3 {
        let (mn, mx, st) = (f.intervals[0], f.intervals[1], f.intervals[2]);
        let mut v = target.clamp(mn, mx);
        if st > 0 {
            // Round up onto the step grid (slower, never faster), within max.
            let k = (v - mn + st - 1) / st;
            v = mn.saturating_add(k.saturating_mul(st)).min(mx);
        }
        return v;
    }
    let list = &f.intervals[..n];
    if let Some(v) = list.iter().copied().filter(|&v| v >= target).min() {
        return v;
    }
    if let Some(v) = list.iter().copied().max() {
        return v;
    }
    if f.default_interval > 0 { f.default_interval } else { target }
}

fn frame_buffer_bytes(kind: PixelFormat, f: &FrameDesc) -> Option<u32> {
    let (w, h) = (f.width as u32, f.height as u32);
    let n = match kind.frame_bytes(w, h) {
        Some(n) => n,
        None => {
            // MJPEG: the device's own bound, else a generous w*h*2.
            let dev = f.max_frame_bytes as usize;
            let est = (w as usize) * (h as usize) * 2;
            if dev >= 1024 && dev <= MAX_FRAME_BYTES { dev.max(est.min(MAX_FRAME_BYTES)) } else { est }
        }
    };
    if n == 0 || n > MAX_FRAME_BYTES {
        None
    } else {
        Some(n as u32)
    }
}

/// Pick a format and frame: MJPEG with the largest frame ≤ `max_w`×`max_h`,
/// else YUY2, else NV12 the same way; if nothing fits, the smallest frame of
/// the first available kind in that order.
pub fn choose(info: &UvcInfo, max_w: u16, max_h: u16) -> Option<Choice> {
    const ORDER: [PixelFormat; 3] = [PixelFormat::Mjpeg, PixelFormat::Yuy2, PixelFormat::Nv12];
    let mk = |fmt: &FormatDesc, kind: PixelFormat, fr: &FrameDesc| -> Option<Choice> {
        Some(Choice {
            format: kind,
            format_index: fmt.index,
            frame_index: fr.index,
            width: fr.width,
            height: fr.height,
            interval: pick_interval(fr, INTERVAL_30FPS),
            max_frame_bytes: frame_buffer_bytes(kind, fr)?,
        })
    };
    let formats = &info.formats[..info.n_formats];
    for kind in ORDER {
        let mut best: Option<Choice> = None;
        for fmt in formats.iter().filter(|f| f.kind == Some(kind)) {
            for fr in &fmt.frames[..fmt.n_frames] {
                if fr.width > max_w || fr.height > max_h {
                    continue;
                }
                let Some(c) = mk(fmt, kind, fr) else { continue };
                let area = |c: &Choice| c.width as u32 * c.height as u32;
                if best.map_or(true, |b| area(&c) > area(&b)) {
                    best = Some(c);
                }
            }
        }
        if best.is_some() {
            return best;
        }
    }
    for kind in ORDER {
        let mut best: Option<Choice> = None;
        for fmt in formats.iter().filter(|f| f.kind == Some(kind)) {
            for fr in &fmt.frames[..fmt.n_frames] {
                let Some(c) = mk(fmt, kind, fr) else { continue };
                let area = |c: &Choice| c.width as u32 * c.height as u32;
                if best.map_or(true, |b| area(&c) < area(&b)) {
                    best = Some(c);
                }
            }
        }
        if best.is_some() {
            return best;
        }
    }
    None
}

/// The smallest isochronous alternate setting whose per-interval bandwidth
/// carries `need` bytes (and fits `max_esit`); if none is big enough, the
/// largest that fits `max_esit`.
pub fn pick_alt(info: &UvcInfo, speed: Speed, need: u32, max_esit: u32) -> Option<AltSetting> {
    let alts = &info.alts[..info.n_alts];
    let ok = alts.iter().filter(|a| {
        let bw = a.bandwidth(speed);
        bw > 0 && bw <= max_esit
    });
    let mut enough: Option<AltSetting> = None;
    let mut biggest: Option<AltSetting> = None;
    for a in ok {
        let bw = a.bandwidth(speed);
        if bw >= need && enough.map_or(true, |e| bw < e.bandwidth(speed)) {
            enough = Some(*a);
        }
        if biggest.map_or(true, |b| bw > b.bandwidth(speed)) {
            biggest = Some(*a);
        }
    }
    enough.or(biggest)
}

// ── Probe / commit ──────────────────────────────────────────────────────────

/// VS_PROBE_CONTROL / VS_COMMIT_CONTROL block (UVC 1.5 §4.3.1.1).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Probe {
    pub hint: u16,
    pub format_index: u8,
    pub frame_index: u8,
    pub interval: u32,
    pub key_frame_rate: u16,
    pub p_frame_rate: u16,
    pub comp_quality: u16,
    pub comp_window: u16,
    pub delay: u16,
    pub max_frame_size: u32,
    pub max_payload: u32,
    pub clock_freq: u32,
    pub framing: u8,
    pub preferred_version: u8,
    pub min_version: u8,
    pub max_version: u8,
}

/// Probe block length for a device's bcdUVC.
pub fn probe_len(bcd_uvc: u16) -> usize {
    if bcd_uvc < 0x0110 {
        26
    } else if bcd_uvc < 0x0150 {
        34
    } else {
        48
    }
}

impl Probe {
    /// A request for `c` (bmHint: keep the frame interval fixed).
    pub fn request(c: &Choice) -> Probe {
        Probe { hint: 1, format_index: c.format_index, frame_index: c.frame_index, interval: c.interval, ..Default::default() }
    }

    /// Serialise into `out` (its length selects 26/34/48 bytes; longer is
    /// zero-filled). Returns the bytes written.
    pub fn encode(&self, out: &mut [u8]) -> usize {
        let n = out.len().min(48);
        let mut full = [0u8; 48];
        full[0..2].copy_from_slice(&self.hint.to_le_bytes());
        full[2] = self.format_index;
        full[3] = self.frame_index;
        full[4..8].copy_from_slice(&self.interval.to_le_bytes());
        full[8..10].copy_from_slice(&self.key_frame_rate.to_le_bytes());
        full[10..12].copy_from_slice(&self.p_frame_rate.to_le_bytes());
        full[12..14].copy_from_slice(&self.comp_quality.to_le_bytes());
        full[14..16].copy_from_slice(&self.comp_window.to_le_bytes());
        full[16..18].copy_from_slice(&self.delay.to_le_bytes());
        full[18..22].copy_from_slice(&self.max_frame_size.to_le_bytes());
        full[22..26].copy_from_slice(&self.max_payload.to_le_bytes());
        full[26..30].copy_from_slice(&self.clock_freq.to_le_bytes());
        full[30] = self.framing;
        full[31] = self.preferred_version;
        full[32] = self.min_version;
        full[33] = self.max_version;
        out[..n].copy_from_slice(&full[..n]);
        n
    }

    /// Parse a probe block (≥ 26 bytes; UVC 1.1 fields when present).
    pub fn decode(b: &[u8]) -> Option<Probe> {
        if b.len() < 26 {
            return None;
        }
        let mut p = Probe {
            hint: le16(b, 0),
            format_index: b[2],
            frame_index: b[3],
            interval: le32(b, 4),
            key_frame_rate: le16(b, 8),
            p_frame_rate: le16(b, 10),
            comp_quality: le16(b, 12),
            comp_window: le16(b, 14),
            delay: le16(b, 16),
            max_frame_size: le32(b, 18),
            max_payload: le32(b, 22),
            ..Default::default()
        };
        if b.len() >= 34 {
            p.clock_freq = le32(b, 26);
            p.framing = b[30];
            p.preferred_version = b[31];
            p.min_version = b[32];
            p.max_version = b[33];
        }
        Some(p)
    }
}

// ── Payload headers / frame assembly ────────────────────────────────────────

pub const HDR_FID: u8 = 1 << 0;
pub const HDR_EOF: u8 = 1 << 1;
pub const HDR_PTS: u8 = 1 << 2;
pub const HDR_SCR: u8 = 1 << 3;
pub const HDR_STI: u8 = 1 << 5;
pub const HDR_ERR: u8 = 1 << 6;
pub const HDR_EOH: u8 = 1 << 7;

/// A parsed payload header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadHeader {
    pub len: usize,
    pub info: u8,
}

/// Validate the header at the start of a payload: bHeaderLength ≥ 2 and
/// within the payload.
pub fn parse_header(p: &[u8]) -> Option<PayloadHeader> {
    if p.len() < 2 {
        return None;
    }
    let len = p[0] as usize;
    if len < 2 || len > p.len() {
        return None;
    }
    Some(PayloadHeader { len, info: p[1] })
}

/// Where completed frames go: a back buffer to fill and a hand-off.
pub trait Sink {
    /// The buffer the current frame is assembled into.
    fn buffer(&mut self) -> &mut [u8];
    /// `len` bytes of `buffer()` are a complete frame. The sink may swap
    /// buffers; assembly restarts at offset 0 of the next `buffer()`.
    fn complete(&mut self, len: usize);
}

/// Frame assembler state machine (one per stream).
#[derive(Debug, Clone)]
pub struct Assembler {
    /// Exact frame size for uncompressed formats.
    pub expected: Option<usize>,
    /// Require a JPEG SOI at the start of a frame.
    pub mjpeg: bool,
    fid: Option<bool>,
    len: usize,
    bad: bool,
    /// False until a frame boundary was seen (the first partial frame is dropped).
    synced: bool,
    pending_eof: bool,
    // Bulk: bytes of the current payload so far (0 = expecting a header).
    bulk_payload: usize,
    bulk_skip: bool,
    pub frames_ok: u64,
    pub frames_dropped: u64,
    pub bad_headers: u64,
}

impl Assembler {
    pub fn new(format: PixelFormat, w: u32, h: u32) -> Assembler {
        Assembler {
            expected: format.frame_bytes(w, h),
            mjpeg: format == PixelFormat::Mjpeg,
            fid: None,
            len: 0,
            bad: false,
            synced: false,
            pending_eof: false,
            bulk_payload: 0,
            bulk_skip: false,
            frames_ok: 0,
            frames_dropped: 0,
            bad_headers: 0,
        }
    }

    /// Bytes assembled into the current frame so far.
    pub fn pending(&self) -> usize {
        self.len
    }

    /// A transfer was lost (missed service, transaction error): the frame in
    /// progress is corrupt.
    pub fn mark_error(&mut self) {
        if self.len > 0 || self.fid.is_some() {
            self.bad = true;
        }
        self.bulk_payload = 0;
        self.bulk_skip = false;
    }

    fn finish<S: Sink + ?Sized>(&mut self, sink: &mut S) {
        let len = self.len;
        let ok = !self.bad && self.synced && len > 0 && {
            let buf = sink.buffer();
            match self.expected {
                Some(n) => len >= n,
                None => !self.mjpeg || (len >= 4 && buf[0] == 0xFF && buf[1] == 0xD8),
            }
        };
        if ok {
            self.frames_ok += 1;
            sink.complete(self.expected.unwrap_or(len).min(len));
        } else if len > 0 || self.bad {
            self.frames_dropped += 1;
        }
        self.len = 0;
        self.bad = false;
        self.synced = true;
    }

    /// Start of a payload: handle FID toggling and ERR. Returns the data
    /// offset, or None if the header is invalid (payload dropped).
    fn begin<S: Sink + ?Sized>(&mut self, p: &[u8], sink: &mut S) -> Option<usize> {
        let Some(h) = parse_header(p) else {
            self.bad_headers += 1;
            self.mark_error();
            return None;
        };
        let fid = h.info & HDR_FID != 0;
        if let Some(prev) = self.fid {
            if prev != fid {
                // New frame: the previous one ended without EOF.
                if self.len > 0 || self.bad {
                    self.finish(sink);
                } else {
                    self.synced = true;
                }
            }
        }
        self.fid = Some(fid);
        if h.info & HDR_ERR != 0 {
            self.bad = true;
        }
        self.pending_eof = h.info & HDR_EOF != 0;
        Some(h.len)
    }

    fn append<S: Sink + ?Sized>(&mut self, data: &[u8], sink: &mut S) {
        if data.is_empty() {
            return;
        }
        let buf = sink.buffer();
        let end = self.len.saturating_add(data.len());
        if end > buf.len() {
            // Overflow: the frame is corrupt (or bigger than negotiated).
            self.bad = true;
            return;
        }
        if !self.bad {
            buf[self.len..end].copy_from_slice(data);
        }
        self.len = end;
    }

    fn end<S: Sink + ?Sized>(&mut self, sink: &mut S) {
        if self.pending_eof {
            self.pending_eof = false;
            self.finish(sink);
        }
    }

    /// One complete payload (an isochronous service interval's data). Empty
    /// payloads (no data that interval) are ignored.
    pub fn push_payload<S: Sink + ?Sized>(&mut self, p: &[u8], sink: &mut S) {
        if p.is_empty() {
            return;
        }
        let Some(off) = self.begin(p, sink) else { return };
        self.append(&p[off..], sink);
        self.end(sink);
    }

    /// One completed bulk transfer of `chunk.len()` bytes out of `requested`.
    /// A payload (header + data) spans transfers until one is short or the
    /// payload reaches `max_payload` bytes.
    pub fn push_bulk<S: Sink + ?Sized>(&mut self, chunk: &[u8], requested: usize, max_payload: usize, sink: &mut S) {
        let short = chunk.len() < requested;
        if self.bulk_payload == 0 {
            if chunk.is_empty() {
                return; // zero-length packet between payloads
            }
            match self.begin(chunk, sink) {
                Some(off) => {
                    self.bulk_skip = false;
                    self.append(&chunk[off..], sink);
                }
                None => {
                    // Skip the rest of this broken payload.
                    self.bulk_skip = true;
                }
            }
        } else if !self.bulk_skip {
            self.append(chunk, sink);
        }
        self.bulk_payload = self.bulk_payload.saturating_add(chunk.len());
        if short || (max_payload > 0 && self.bulk_payload >= max_payload) {
            self.bulk_payload = 0;
            if !self.bulk_skip {
                self.end(sink);
            }
            self.bulk_skip = false;
        }
    }
}
