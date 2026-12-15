//! Host tests for the pure UVC logic with synthetic descriptors and payloads
//! (QEMU has no emulated USB camera, so this is where the driver's parsing,
//! negotiation and frame assembly are exercised).

use mikro_uvc::*;

// ── Descriptor builders ─────────────────────────────────────────────────────

fn config(body: &[Vec<u8>]) -> Vec<u8> {
    let mut v: Vec<u8> = body.iter().flatten().copied().collect();
    let total = (v.len() + 9) as u16;
    let mut c = vec![9, 2, total as u8, (total >> 8) as u8, 2, 1, 0, 0x80, 250];
    c.append(&mut v);
    c
}
fn iad(first: u8, count: u8) -> Vec<u8> {
    vec![8, DESC_IAD, first, count, CC_VIDEO, SC_VIDEO_INTERFACE_COLLECTION, 0, 0]
}
fn iface(num: u8, alt: u8, neps: u8, class: u8, sub: u8) -> Vec<u8> {
    vec![9, DESC_INTERFACE, num, alt, neps, class, sub, 0, 0]
}
fn vc_header(bcd: u16) -> Vec<u8> {
    vec![13, CS_INTERFACE, VC_HEADER, bcd as u8, (bcd >> 8) as u8, 0x50, 0, 0x80, 0x8D, 0x5B, 0x00, 1, 1]
}
fn input_terminal() -> Vec<u8> {
    vec![18, CS_INTERFACE, 0x02, 1, 0x01, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 3, 0, 0]
}
fn endpoint(addr: u8, attr: u8, mps: u16, interval: u8) -> Vec<u8> {
    vec![7, DESC_ENDPOINT, addr, attr, mps as u8, (mps >> 8) as u8, interval]
}
fn ss_companion(burst: u8, mult: u8, bpi: u16) -> Vec<u8> {
    vec![6, DESC_SS_EP_COMPANION, burst, mult, bpi as u8, (bpi >> 8) as u8]
}
fn vs_input_header(nformats: u8, ep: u8) -> Vec<u8> {
    let mut v = vec![13 + nformats, CS_INTERFACE, VS_INPUT_HEADER, nformats, 0, 0, ep, 0, 3, 0, 0, 0, 1];
    v.extend(std::iter::repeat(0).take(nformats as usize));
    v
}
fn mjpeg_format(index: u8, nframes: u8, default_frame: u8) -> Vec<u8> {
    vec![11, CS_INTERFACE, VS_FORMAT_MJPEG, index, nframes, 1, default_frame, 0, 0, 0, 0]
}
fn uncompressed_format(index: u8, nframes: u8, fourcc: &[u8; 4], bpp: u8) -> Vec<u8> {
    let mut v = vec![27, CS_INTERFACE, VS_FORMAT_UNCOMPRESSED, index, nframes];
    v.extend_from_slice(fourcc);
    v.extend_from_slice(&[0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71]);
    v.extend_from_slice(&[bpp, 1, 0, 0, 0, 0]);
    v
}
fn frame(subtype: u8, index: u8, w: u16, h: u16, intervals: &[u32]) -> Vec<u8> {
    let mut v = vec![0, CS_INTERFACE, subtype, index, 0];
    v.extend_from_slice(&w.to_le_bytes());
    v.extend_from_slice(&h.to_le_bytes());
    v.extend_from_slice(&1_000_000u32.to_le_bytes()); // min bitrate
    v.extend_from_slice(&100_000_000u32.to_le_bytes()); // max bitrate
    v.extend_from_slice(&(w as u32 * h as u32 * 2).to_le_bytes());
    v.extend_from_slice(&intervals.first().copied().unwrap_or(333_333).to_le_bytes());
    v.push(intervals.len() as u8);
    for i in intervals {
        v.extend_from_slice(&i.to_le_bytes());
    }
    v[0] = v.len() as u8;
    v
}
fn frame_continuous(subtype: u8, index: u8, w: u16, h: u16, min: u32, max: u32, step: u32) -> Vec<u8> {
    let mut v = frame(subtype, index, w, h, &[]);
    v.truncate(26);
    for x in [min, max, step] {
        v.extend_from_slice(&x.to_le_bytes());
    }
    v[0] = v.len() as u8;
    v[21..25].copy_from_slice(&min.to_le_bytes());
    v
}

/// A typical USB 2.0 webcam: IAD, VC (UVC 1.0) with an interrupt endpoint,
/// VS with MJPEG (1280×720, 640×480, 320×240) and YUY2 (640×480, 160×120),
/// and three isochronous alternate settings.
fn webcam() -> Vec<u8> {
    config(&[
        iad(0, 2),
        iface(0, 0, 1, CC_VIDEO, SC_VIDEOCONTROL),
        vc_header(0x0100),
        input_terminal(),
        endpoint(0x83, 3, 16, 8),
        vec![5, 0x25, 3, 16, 0], // CS endpoint
        iface(1, 0, 0, CC_VIDEO, SC_VIDEOSTREAMING),
        vs_input_header(2, 0x81),
        mjpeg_format(1, 3, 2),
        frame(VS_FRAME_MJPEG, 1, 1280, 720, &[333_333, 666_666]),
        frame(VS_FRAME_MJPEG, 2, 640, 480, &[166_666, 333_333, 666_666]),
        frame(VS_FRAME_MJPEG, 3, 320, 240, &[333_333]),
        vec![6, CS_INTERFACE, 0x0D, 1, 1, 4], // colour matching
        uncompressed_format(2, 2, b"YUY2", 16),
        frame(VS_FRAME_UNCOMPRESSED, 1, 640, 480, &[333_333, 666_666]),
        frame(VS_FRAME_UNCOMPRESSED, 2, 160, 120, &[333_333]),
        iface(1, 1, 1, CC_VIDEO, SC_VIDEOSTREAMING),
        endpoint(0x81, 5, 128, 1),
        iface(1, 2, 1, CC_VIDEO, SC_VIDEOSTREAMING),
        endpoint(0x81, 5, 512, 1),
        iface(1, 3, 1, CC_VIDEO, SC_VIDEOSTREAMING),
        endpoint(0x81, 5, 0x1400, 1), // 1024 × 3 transactions
        // An audio function after the camera must not confuse the parser.
        iface(2, 0, 0, 0x01, 0x01),
    ])
}

fn parse(b: &[u8]) -> Option<UvcInfo> {
    let mut u = UvcInfo::EMPTY;
    if u.parse_into(b) {
        Some(u)
    } else {
        None
    }
}

// ── Descriptor parsing ──────────────────────────────────────────────────────

#[test]
fn parses_typical_webcam() {
    let u = parse(&webcam()).expect("webcam recognised");
    assert_eq!(u.vc_interface, 0);
    assert_eq!(u.vs_interface, 1);
    assert_eq!(u.uvc_version, 0x0100);
    assert_eq!(u.vs_endpoint, 0x81);
    assert_eq!(u.n_formats, 2);
    let m = u.format_by_index(1).unwrap();
    assert_eq!(m.kind, Some(PixelFormat::Mjpeg));
    assert_eq!(m.n_frames, 3);
    assert_eq!((m.frames[1].width, m.frames[1].height), (640, 480));
    assert_eq!(&m.frames[1].intervals[..3], &[166_666, 333_333, 666_666]);
    let y = u.format_by_index(2).unwrap();
    assert_eq!(y.kind, Some(PixelFormat::Yuy2));
    assert_eq!(y.n_frames, 2);
    assert_eq!(u.n_alts, 3);
    assert_eq!(u.alts[2].alt, 3);
    assert_eq!(u.alts[2].bandwidth(Speed::High), 3072);
    assert_eq!(u.alts[0].bandwidth(Speed::High), 128);
    assert!(u.bulk.is_none());
}

#[test]
fn rejects_non_video_configs() {
    // HID keyboard only.
    let hid = config(&[iface(0, 0, 1, 0x03, 0x01), vec![9, 0x21, 0x11, 1, 0, 1, 0x22, 63, 0], endpoint(0x81, 3, 8, 10)]);
    assert!(parse(&hid).is_none());
    // VC without VS.
    let vc_only = config(&[iface(0, 0, 0, CC_VIDEO, SC_VIDEOCONTROL), vc_header(0x0110)]);
    assert!(parse(&vc_only).is_none());
    // VS with only an unsupported (H.264 frame-based) format.
    let h264 = config(&[
        iface(0, 0, 0, CC_VIDEO, SC_VIDEOCONTROL),
        vc_header(0x0150),
        iface(1, 0, 0, CC_VIDEO, SC_VIDEOSTREAMING),
        vs_input_header(1, 0x81),
        uncompressed_format(1, 1, b"H264", 16),
        frame(VS_FRAME_UNCOMPRESSED, 1, 640, 480, &[333_333]),
        iface(1, 1, 1, CC_VIDEO, SC_VIDEOSTREAMING),
        endpoint(0x81, 5, 1024, 1),
    ]);
    assert!(parse(&h264).is_none());
    // VS formats but no streaming endpoint at all.
    let no_ep = config(&[
        iface(0, 0, 0, CC_VIDEO, SC_VIDEOCONTROL),
        vc_header(0x0100),
        iface(1, 0, 0, CC_VIDEO, SC_VIDEOSTREAMING),
        vs_input_header(1, 0x81),
        mjpeg_format(1, 1, 1),
        frame(VS_FRAME_MJPEG, 1, 640, 480, &[333_333]),
    ]);
    assert!(parse(&no_ep).is_none());
}

#[test]
fn bulk_camera_and_superspeed_companion() {
    let bulk = config(&[
        iface(0, 0, 0, CC_VIDEO, SC_VIDEOCONTROL),
        vc_header(0x0110),
        iface(1, 0, 1, CC_VIDEO, SC_VIDEOSTREAMING),
        vs_input_header(1, 0x82),
        uncompressed_format(1, 1, b"NV12", 12),
        frame(VS_FRAME_UNCOMPRESSED, 1, 640, 480, &[333_333]),
        endpoint(0x82, 2, 1024, 0),
        ss_companion(15, 0, 0),
    ]);
    let u = parse(&bulk).expect("bulk camera");
    assert_eq!(u.n_alts, 0);
    let b = u.bulk.unwrap();
    assert_eq!((b.ep_addr, b.ep_type, b.ss_burst), (0x82, EP_BULK, 15));
    let p = b.ep_params(Speed::Super);
    assert_eq!((p.max_packet, p.max_burst, p.mult, p.interval, p.esit), (1024, 15, 0, 0, 0));

    let ss = config(&[
        iface(0, 0, 0, CC_VIDEO, SC_VIDEOCONTROL),
        vc_header(0x0150),
        iface(1, 0, 0, CC_VIDEO, SC_VIDEOSTREAMING),
        vs_input_header(1, 0x81),
        mjpeg_format(1, 1, 1),
        frame(VS_FRAME_MJPEG, 1, 640, 480, &[333_333]),
        iface(1, 1, 1, CC_VIDEO, SC_VIDEOSTREAMING),
        endpoint(0x81, 5, 1024, 1),
        ss_companion(1, 0, 2048),
        iface(1, 2, 1, CC_VIDEO, SC_VIDEOSTREAMING),
        endpoint(0x81, 5, 1024, 1),
        ss_companion(3, 2, 0),
    ]);
    let u = parse(&ss).unwrap();
    assert_eq!(u.n_alts, 2);
    assert_eq!(u.alts[0].bandwidth(Speed::Super), 2048);
    assert_eq!(u.alts[1].bandwidth(Speed::Super), 1024 * 4 * 3);
    let p = u.alts[1].ep_params(Speed::Super);
    assert_eq!((p.max_burst, p.mult, p.interval), (3, 2, 0));
    // Only the 2048-byte alt fits a one-page TD.
    assert_eq!(pick_alt(&u, Speed::Super, 100_000, MAX_ISO_ESIT).unwrap().alt, 1);
}

#[test]
fn hostile_descriptors_do_not_panic() {
    let good = webcam();
    // Every truncation.
    for n in 0..good.len() {
        let mut u = UvcInfo::EMPTY;
        let _ = u.parse_into(&good[..n]);
    }
    // Every single-byte corruption to a few nasty values.
    for i in 0..good.len() {
        for v in [0u8, 1, 2, 0x7F, 0xFF] {
            let mut b = good.clone();
            b[i] = v;
            let mut u = UvcInfo::EMPTY;
            if u.parse_into(&b) {
                // Whatever was parsed must stay within the fixed tables and
                // pick a sane choice.
                assert!(u.n_formats <= MAX_FORMATS && u.n_alts <= MAX_ALTS);
                if let Some(c) = choose(&u, 640, 480) {
                    assert!(c.max_frame_bytes as usize <= MAX_FRAME_BYTES && c.width > 0 && c.height > 0);
                }
            }
        }
    }
    // Too many formats / frames / alts are capped, not overflowed.
    let mut body = vec![iface(0, 0, 0, CC_VIDEO, SC_VIDEOCONTROL), vc_header(0x0100), iface(1, 0, 0, CC_VIDEO, SC_VIDEOSTREAMING)];
    for f in 1..=10u8 {
        body.push(mjpeg_format(f, 30, 1));
        for k in 1..=30u8 {
            body.push(frame(VS_FRAME_MJPEG, k, 16 * k as u16, 16, &[333_333; 20]));
        }
    }
    for a in 1..=40u8 {
        body.push(iface(1, a, 1, CC_VIDEO, SC_VIDEOSTREAMING));
        body.push(endpoint(0x81, 5, 1024, 1));
    }
    // Config descriptors are ≤ 64 KiB; the walk is bounded by the slice.
    let u = parse(&config(&body)).unwrap();
    assert_eq!(u.n_formats, MAX_FORMATS);
    assert_eq!(u.formats[0].n_frames, MAX_FRAMES);
    assert_eq!(u.formats[0].frames[0].n_intervals as usize, MAX_INTERVALS);
    assert_eq!(u.n_alts, MAX_ALTS);
}

// ── Selection ───────────────────────────────────────────────────────────────

#[test]
fn chooses_mjpeg_640x480_at_30fps() {
    let u = parse(&webcam()).unwrap();
    let c = choose(&u, 640, 480).unwrap();
    assert_eq!(c.format, PixelFormat::Mjpeg);
    assert_eq!((c.format_index, c.frame_index, c.width, c.height), (1, 2, 640, 480));
    assert_eq!(c.interval, 333_333); // not the faster 60 fps
    assert_eq!(c.max_frame_bytes, 640 * 480 * 2);
}

#[test]
fn falls_back_to_yuy2_then_smallest() {
    let yuy2_only = config(&[
        iface(0, 0, 0, CC_VIDEO, SC_VIDEOCONTROL),
        vc_header(0x0100),
        iface(1, 0, 0, CC_VIDEO, SC_VIDEOSTREAMING),
        vs_input_header(2, 0x81),
        mjpeg_format(1, 1, 1),
        frame(VS_FRAME_MJPEG, 1, 1920, 1080, &[333_333]),
        uncompressed_format(2, 3, b"YUY2", 16),
        frame(VS_FRAME_UNCOMPRESSED, 1, 1280, 720, &[333_333]),
        frame(VS_FRAME_UNCOMPRESSED, 2, 320, 240, &[333_333]),
        frame(VS_FRAME_UNCOMPRESSED, 3, 640, 360, &[500_000, 1_000_000]),
        iface(1, 1, 1, CC_VIDEO, SC_VIDEOSTREAMING),
        endpoint(0x81, 5, 1024, 1),
    ]);
    let u = parse(&yuy2_only).unwrap();
    let c = choose(&u, 640, 480).unwrap();
    assert_eq!((c.format, c.width, c.height, c.interval), (PixelFormat::Yuy2, 640, 360, 500_000));
    assert_eq!(c.max_frame_bytes, 640 * 360 * 2);
    // Nothing fits 100×100: the smallest MJPEG frame is taken.
    let c = choose(&u, 100, 100).unwrap();
    assert_eq!((c.format, c.width), (PixelFormat::Mjpeg, 1920));
}

#[test]
fn interval_selection() {
    let mut f = FrameDesc { n_intervals: 3, ..Default::default() };
    f.intervals[..3].copy_from_slice(&[166_666, 333_333, 666_666]);
    assert_eq!(pick_interval(&f, INTERVAL_30FPS), 333_333);
    f.intervals[..3].copy_from_slice(&[100_000, 166_666, 200_000]);
    assert_eq!(pick_interval(&f, INTERVAL_30FPS), 200_000); // slowest offered
    f.intervals[..3].copy_from_slice(&[400_000, 500_000, 1_000_000]);
    assert_eq!(pick_interval(&f, INTERVAL_30FPS), 400_000);
    let c = FrameDesc { continuous: true, n_intervals: 3, intervals: [100_000, 1_000_000, 100_000, 0, 0, 0, 0, 0], ..Default::default() };
    assert_eq!(pick_interval(&c, INTERVAL_30FPS), 400_000); // rounded up onto the step grid
    let u = parse(&config(&[
        iface(0, 0, 0, CC_VIDEO, SC_VIDEOCONTROL),
        vc_header(0x0100),
        iface(1, 0, 0, CC_VIDEO, SC_VIDEOSTREAMING),
        mjpeg_format(1, 1, 1),
        frame_continuous(VS_FRAME_MJPEG, 1, 640, 480, 333_333, 2_000_000, 0),
        iface(1, 1, 1, CC_VIDEO, SC_VIDEOSTREAMING),
        endpoint(0x81, 5, 1024, 1),
    ]))
    .unwrap();
    let fr = &u.formats[0].frames[0];
    assert!(fr.continuous);
    assert_eq!(choose(&u, 640, 480).unwrap().interval, 333_333);
}

#[test]
fn alt_setting_selection() {
    let u = parse(&webcam()).unwrap();
    assert_eq!(pick_alt(&u, Speed::High, 100, MAX_ISO_ESIT).unwrap().alt, 1);
    assert_eq!(pick_alt(&u, Speed::High, 129, MAX_ISO_ESIT).unwrap().alt, 2);
    assert_eq!(pick_alt(&u, Speed::High, 3000, MAX_ISO_ESIT).unwrap().alt, 3);
    // More than any alt carries: the biggest.
    assert_eq!(pick_alt(&u, Speed::High, 1 << 20, MAX_ISO_ESIT).unwrap().alt, 3);
    // Cap below the 3-transaction alt.
    assert_eq!(pick_alt(&u, Speed::High, 1 << 20, 1024).unwrap().alt, 2);
    let p = u.alts[2].ep_params(Speed::High);
    assert_eq!((p.max_packet, p.max_burst, p.mult, p.interval, p.esit), (1024, 2, 0, 0, 3072));
    // Full speed: bInterval 1 frame = 2^3 × 125 µs.
    assert_eq!(u.alts[0].ep_params(Speed::Full).interval, 3);
}

#[test]
fn iso_td_burst_counts() {
    // 3072 bytes, 1024 mps, burst 2 (3 packets per burst): 1 burst of 3.
    assert_eq!(iso_td_counts(3072, 1024, 2), (0, 2));
    // 2500 bytes: 3 packets → 1 burst, last burst has 3 packets.
    assert_eq!(iso_td_counts(2500, 1024, 2), (0, 2));
    // 1000 bytes: 1 packet.
    assert_eq!(iso_td_counts(1000, 1024, 2), (0, 0));
    // No burst, 3 packets → 3 bursts of 1.
    assert_eq!(iso_td_counts(3000, 1024, 0), (2, 0));
    // SS burst 3 (4 packets): 6 packets → 2 bursts, last has 2.
    assert_eq!(iso_td_counts(6 * 1024, 1024, 3), (1, 1));
    // Zero-length TD counts as one packet.
    assert_eq!(iso_td_counts(0, 1024, 2), (0, 0));
}

// ── Probe / commit ──────────────────────────────────────────────────────────

#[test]
fn probe_roundtrip_and_lengths() {
    assert_eq!(probe_len(0x0100), 26);
    assert_eq!(probe_len(0x0110), 34);
    assert_eq!(probe_len(0x0150), 48);
    let u = parse(&webcam()).unwrap();
    let c = choose(&u, 640, 480).unwrap();
    let mut p = Probe::request(&c);
    p.max_payload = 3072;
    p.max_frame_size = 614_400;
    p.clock_freq = 48_000_000;
    let mut b26 = [0u8; 26];
    assert_eq!(p.encode(&mut b26), 26);
    assert_eq!(&b26[..8], &[1, 0, 1, 2, 0x15, 0x16, 0x05, 0x00]);
    let d = Probe::decode(&b26).unwrap();
    assert_eq!((d.format_index, d.frame_index, d.interval, d.max_payload, d.max_frame_size), (1, 2, 333_333, 3072, 614_400));
    assert_eq!(d.clock_freq, 0); // not in the 1.0 block
    let mut b34 = [0u8; 34];
    p.encode(&mut b34);
    assert_eq!(Probe::decode(&b34).unwrap(), p);
    assert!(Probe::decode(&b34[..25]).is_none());
}

// ── Payload assembly ────────────────────────────────────────────────────────

struct TestSink {
    back: Vec<u8>,
    frames: Vec<Vec<u8>>,
}
impl TestSink {
    fn new(cap: usize) -> Self {
        TestSink { back: vec![0; cap], frames: Vec::new() }
    }
}
impl Sink for TestSink {
    fn buffer(&mut self) -> &mut [u8] {
        &mut self.back
    }
    fn complete(&mut self, len: usize) {
        self.frames.push(self.back[..len].to_vec());
    }
}

fn payload(fid: bool, eof: bool, err: bool, data: &[u8]) -> Vec<u8> {
    let info = HDR_EOH | (fid as u8) | if eof { HDR_EOF } else { 0 } | if err { HDR_ERR } else { 0 } | HDR_PTS;
    let mut v = vec![12, info, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10]; // 12-byte header (PTS + SCR)
    v.extend_from_slice(data);
    v
}

fn jpeg_like(n: usize, seed: u8) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8];
    v.extend((0..n - 4).map(|i| (i as u8).wrapping_add(seed)));
    v.extend_from_slice(&[0xFF, 0xD9]);
    v
}

#[test]
fn assembles_frames_on_eof_and_fid_toggle() {
    let mut a = Assembler::new(PixelFormat::Mjpeg, 640, 480);
    let mut s = TestSink::new(4096);
    // Joined mid-frame: the tail of frame (fid 1) is dropped.
    a.push_payload(&payload(true, false, false, &[9; 100]), &mut s);
    a.push_payload(&payload(true, true, false, &[9; 50]), &mut s);
    assert!(s.frames.is_empty());
    // Frame A (fid 0) split in three, ended by EOF; empty payloads ignored.
    let fa = jpeg_like(1000, 1);
    a.push_payload(&payload(false, false, false, &fa[..400]), &mut s);
    a.push_payload(&[], &mut s);
    a.push_payload(&payload(false, false, false, &fa[400..900]), &mut s);
    a.push_payload(&payload(false, true, false, &fa[900..]), &mut s);
    assert_eq!(s.frames.len(), 1);
    assert_eq!(s.frames[0], fa);
    // Frame B (fid 1) has no EOF: it completes when FID toggles back.
    let fb = jpeg_like(700, 2);
    a.push_payload(&payload(true, false, false, &fb[..300]), &mut s);
    a.push_payload(&payload(true, false, false, &fb[300..]), &mut s);
    assert_eq!(s.frames.len(), 1);
    let fc = jpeg_like(500, 3);
    a.push_payload(&payload(false, false, false, &fc), &mut s);
    assert_eq!(s.frames.len(), 2);
    assert_eq!(s.frames[1], fb);
    // Header-only payload with EOF closes C.
    a.push_payload(&payload(false, true, false, &[]), &mut s);
    assert_eq!(s.frames.len(), 3);
    assert_eq!(s.frames[2], fc);
    assert_eq!(a.frames_ok, 3);
}

#[test]
fn drops_bad_frames() {
    let mut a = Assembler::new(PixelFormat::Mjpeg, 64, 64);
    let mut s = TestSink::new(2048);
    // Sync on a first EOF.
    a.push_payload(&payload(true, true, false, &[]), &mut s);
    // ERR bit → dropped.
    a.push_payload(&payload(false, false, true, &jpeg_like(100, 0)), &mut s);
    a.push_payload(&payload(false, true, false, &[1; 10]), &mut s);
    assert!(s.frames.is_empty());
    // Overflow → dropped, and the next frame still works.
    a.push_payload(&payload(true, false, false, &jpeg_like(1500, 0)), &mut s);
    a.push_payload(&payload(true, true, false, &[0; 1000]), &mut s);
    assert!(s.frames.is_empty());
    // Not a JPEG (no SOI) → dropped.
    a.push_payload(&payload(false, true, false, &[0x12; 64]), &mut s);
    assert!(s.frames.is_empty());
    // A lost transfer mid-frame.
    a.push_payload(&payload(true, false, false, &jpeg_like(100, 0)), &mut s);
    a.mark_error();
    a.push_payload(&payload(true, true, false, &[1; 10]), &mut s);
    assert!(s.frames.is_empty());
    // Malformed headers: length 0/1, longer than the payload.
    for bad in [vec![0u8, 0x8F, 1, 2], vec![1, 0x8F], vec![40, 0x8F, 1, 2, 3], vec![5]] {
        a.push_payload(&bad, &mut s);
    }
    assert!(a.bad_headers >= 3);
    // Good frame afterwards.
    let f = jpeg_like(300, 7);
    a.push_payload(&payload(false, false, false, &f), &mut s);
    a.push_payload(&payload(false, true, false, &[]), &mut s);
    assert_eq!(s.frames, vec![f]);
    assert!(a.frames_dropped >= 4);
}

#[test]
fn uncompressed_frames_need_the_exact_size() {
    let (w, h) = (8u32, 4u32);
    let n = (w * h * 2) as usize;
    let mut a = Assembler::new(PixelFormat::Yuy2, w, h);
    let mut s = TestSink::new(n + 16);
    a.push_payload(&payload(true, true, false, &[]), &mut s); // sync
    // Short frame → dropped.
    a.push_payload(&payload(false, true, false, &vec![0x80; n - 2]), &mut s);
    assert!(s.frames.is_empty());
    // Exact frame.
    let data: Vec<u8> = (0..n as u8).collect();
    a.push_payload(&payload(true, false, false, &data[..10]), &mut s);
    a.push_payload(&payload(true, true, false, &data[10..]), &mut s);
    assert_eq!(s.frames, vec![data.clone()]);
    // Trailing padding is cut to the frame size.
    let mut padded = data.clone();
    padded.extend_from_slice(&[0; 8]);
    a.push_payload(&payload(false, true, false, &padded), &mut s);
    assert_eq!(s.frames.len(), 2);
    assert_eq!(s.frames[1], data);
}

#[test]
fn bulk_payloads_span_transfers() {
    let mut a = Assembler::new(PixelFormat::Mjpeg, 640, 480);
    let mut s = TestSink::new(1 << 16);
    let max_payload = 10_000usize;
    let req = 4096usize;
    // Sync.
    a.push_bulk(&payload(true, true, false, &[]), req, max_payload, &mut s);
    // One frame = one payload of 9000 data bytes + 12 header, short at the end.
    let f = jpeg_like(9000, 5);
    let p = payload(false, true, false, &f);
    for chunk in p.chunks(req) {
        a.push_bulk(chunk, req, max_payload, &mut s);
    }
    assert_eq!(s.frames, vec![f.clone()]);
    // A frame spread over two payloads, the first ending exactly at
    // max_payload (no short transfer), the second carrying EOF.
    let g = jpeg_like(15_000, 9);
    let first = payload(true, false, false, &g[..max_payload - 12]);
    assert_eq!(first.len(), max_payload);
    let mut chunks: Vec<&[u8]> = first.chunks(req).collect();
    // The last chunk of a max-size payload is short only by length, not by
    // definition: emulate a device that fills transfers exactly.
    for c in chunks.drain(..) {
        a.push_bulk(c, req, max_payload, &mut s);
    }
    let second = payload(true, true, false, &g[max_payload - 12..]);
    for c in second.chunks(req) {
        a.push_bulk(c, req, max_payload, &mut s);
    }
    assert_eq!(s.frames.len(), 2);
    assert_eq!(s.frames[1], g);
    // Zero-length packets between payloads are ignored.
    a.push_bulk(&[], req, max_payload, &mut s);
    assert_eq!(s.frames.len(), 2);
}

// ── Pixel conversion ────────────────────────────────────────────────────────

#[test]
fn yuv_conversion() {
    assert_eq!(convert::yuv_to_argb(16, 128, 128), 0xFF000000);
    assert_eq!(convert::yuv_to_argb(235, 128, 128), 0xFFFFFFFF);
    // BT.601 red ≈ (81, 90, 240).
    let r = convert::yuv_to_argb(81, 90, 240);
    assert!(((r >> 16) & 0xFF) >= 250 && ((r >> 8) & 0xFF) < 8 && (r & 0xFF) < 8, "{r:08x}");
    let yuy2 = [16u8, 128, 235, 128, 81, 90, 81, 240];
    let mut out = [0u32; 4];
    assert!(convert::yuy2_to_argb(&yuy2, 4, 1, &mut out));
    assert_eq!(&out[..2], &[0xFF000000, 0xFFFFFFFF]);
    assert_eq!(out[2], r);
    assert!(!convert::yuy2_to_argb(&yuy2[..6], 4, 1, &mut out));
    assert!(!convert::yuy2_to_argb(&yuy2, 3, 1, &mut out));
    // NV12 2×2: Y plane then one U/V pair.
    let nv12 = [16u8, 235, 16, 235, 128, 128];
    let mut o = [0u32; 4];
    assert!(convert::nv12_to_argb(&nv12, 2, 2, &mut o));
    assert_eq!(o, [0xFF000000, 0xFFFFFFFF, 0xFF000000, 0xFFFFFFFF]);
    assert!(!convert::nv12_to_argb(&nv12[..5], 2, 2, &mut o));
    assert!(!convert::yuy2_to_argb(&[], usize::MAX, 2, &mut o));
}

// ── MJPEG Huffman fix-up ────────────────────────────────────────────────────

#[test]
fn standard_tables_are_consistent() {
    for (_, bits, vals) in mjpeg::standard_tables() {
        assert_eq!(bits.iter().map(|&b| b as usize).sum::<usize>(), vals.len());
    }
    let seg = mjpeg::default_dht_segment();
    assert_eq!(&seg[..2], &[0xFF, 0xC4]);
    assert_eq!(u16::from_be_bytes([seg[2], seg[3]]) as usize, seg.len() - 2);
    assert_eq!(seg.len(), 4 + 4 * 17 + 12 + 162 + 12 + 162);
}

/// Remove every DHT segment before SOS (what a UVC camera sends).
fn strip_dht(b: &[u8]) -> Vec<u8> {
    let mut out = b[..2].to_vec();
    let mut i = 2;
    loop {
        let m = b[i + 1];
        if m == 0xDA {
            out.extend_from_slice(&b[i..]);
            return out;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        if m != 0xC4 {
            out.extend_from_slice(&b[i..i + 2 + len]);
        }
        i += 2 + len;
    }
}

#[test]
fn mjpeg_without_dht_decodes_after_fixup() {
    // A real baseline 4:2:0 JPEG encoded with the standard tables.
    let orig = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/gui/assets/pictures/dawn.jpg")).unwrap();
    assert_eq!(mjpeg::has_huffman_tables(&orig), Some(true));
    assert!(mjpeg::with_default_huffman(&orig).is_none());
    let stripped = strip_dht(&orig);
    assert_eq!(mjpeg::has_huffman_tables(&stripped), Some(false));
    assert!(mikro_image::jpeg::decode(&stripped).is_err());
    let fixed = mjpeg::with_default_huffman(&stripped).unwrap();
    let a = mikro_image::jpeg::decode(&orig).unwrap();
    let b = mikro_image::jpeg::decode(&fixed).unwrap();
    assert_eq!((a.w, a.h), (b.w, b.h));
    assert!(a.px == b.px);
    // Garbage is rejected, not "fixed".
    assert_eq!(mjpeg::has_huffman_tables(&[0, 1, 2, 3]), None);
    assert_eq!(mjpeg::has_huffman_tables(&[0xFF, 0xD8, 0xFF, 0xE0, 0x00]), None);
    assert_eq!(mjpeg::has_huffman_tables(&[0xFF, 0xD8, 0xFF, 0xE0, 0xFF, 0xFF]), None);
}
