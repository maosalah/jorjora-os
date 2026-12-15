//! `mikro-ocr` — optical character recognition for MikroOS, in pure Rust.
//!
//! The PaddleOCR PP-OCRv3 networks (DB text detector + SVTR/CTC line
//! recognizer, Apache-2.0) are compiled to Rust by burn-onnx and run on
//! burn's portable CPU backend. Weights are loaded at runtime from `.bpk`
//! bytes (apps/gui/assets/ocr/), so they are not part of the binary.
//!
//! ```ignore
//! let ocr = Ocr::new(&det_bpk, &rec_bpk, en_dict)?;
//! // One shot (blocks):
//! let lines = ocr.run(&img, &mut |_p| true);
//! // Or sliced across GUI event-loop turns:
//! let mut job = OcrJob::new(img);
//! loop {
//!     match job.step(&ocr, 1) { JobState::Running(p) => { /* paint p, poll events */ }
//!                               JobState::Done => break }
//! }
//! for l in job.lines() { /* l.text, l.quad, l.chars[i].quad */ }
//! ```
//!
//! Needs a hard-float (SSE2) target; see the crate README section in
//! Cargo.toml and tools/check-bare.sh.

#![no_std]

extern crate alloc;

mod det;
pub mod geom;
mod model;
pub mod rec;
#[cfg(test)]
mod tests;

use alloc::string::String;
use alloc::vec::Vec;

use burn::tensor::{Tensor, TensorData};
pub use geom::{Point, Quad};
pub use mikro_image::Image;
pub use model::RecArch;
use model::{DetNet, DetRun, Device, RecNet, RecRun};

/// Why an [`Ocr`] could not be built.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// A weights file is not a burnpack for the expected network.
    BadWeights,
    /// The dictionary size matches no supported recognition model.
    UnsupportedDict,
}

/// Tunables. Defaults follow PaddleOCR's `predict_system` defaults except
/// where noted.
#[derive(Clone, Debug)]
pub struct Config {
    /// Detector input: longer side is scaled down to at most this (then both
    /// sides rounded to multiples of 32). PaddleOCR: 960.
    pub max_side: u32,
    /// Probability-map binarization threshold. PaddleOCR: 0.3.
    pub det_thresh: f32,
    /// Minimum mean probability of a detected region. PaddleOCR: 0.6.
    pub box_thresh: f32,
    /// Region expansion ratio. PaddleOCR: 1.5.
    pub unclip_ratio: f32,
    /// Minimum region short side (detector pixels). PaddleOCR: 3.
    pub min_size: f32,
    /// Maximum regions per image. PaddleOCR: 1000.
    pub max_candidates: usize,
    /// Recognizer input height (fixed by the model: 48).
    pub rec_height: usize,
    /// Lines wider than this (at `rec_height`) are recognized in chunks.
    /// 320 = the model's training width; also bounds per-step work.
    pub chunk_width: usize,
    /// Chunks are normally split in a blank gap between glyphs, each side
    /// keeping this much context beyond the cut (≈ one glyph at height 48).
    pub chunk_context: usize,
    /// Overlap between chunks when a line has no usable gap (should exceed
    /// one glyph; the stitch point is chosen inside it).
    pub chunk_overlap: usize,
    /// Hard cap on a warped line's width (very long lines are squeezed).
    pub max_line_width: usize,
    /// Lines whose mean confidence is below this are dropped. PaddleOCR: 0.5.
    pub drop_score: f32,
    /// Emit a word space where a blank run's space-class probability peaks
    /// above this (0 disables). The models often decode word gaps as plain
    /// blanks — Arabic nearly always — while still ranking space second.
    pub space_prob: f32,
    /// Also re-insert spaces after `.,;:!?` from glyph spacing alone. Off by
    /// default: `space_prob` handles these, and the gap test misfires on
    /// monospaced text ("e. g.").
    pub insert_spaces: bool,
    /// Gap between a punctuation mark's centre and the next glyph's centre,
    /// in line heights, above which a space is inserted.
    pub space_gap: f32,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_side: 960,
            det_thresh: 0.3,
            box_thresh: 0.6,
            unclip_ratio: 1.5,
            min_size: 3.0,
            max_candidates: 1000,
            rec_height: 48,
            chunk_width: 320,
            chunk_context: 32,
            chunk_overlap: 96,
            max_line_width: 4096,
            drop_score: 0.5,
            space_prob: 0.03,
            insert_spaces: false,
            space_gap: 0.45,
        }
    }
}

/// One character of a recognized line, in logical order.
#[derive(Clone, Debug, PartialEq)]
pub struct CharBox {
    /// Byte offset of this char in [`TextLine::text`].
    pub byte: u32,
    pub ch: char,
    /// Estimated extent (from CTC timesteps) — good enough to select a
    /// sub-range of a line; not a tight glyph box.
    pub quad: Quad,
}

/// A recognized line of text.
#[derive(Clone, Debug, PartialEq)]
pub struct TextLine {
    /// Logical-order text (RTL scripts already reversed).
    pub text: String,
    /// Mean per-character probability (0..1).
    pub conf: f32,
    /// Line quad in source-image pixels (reading orientation).
    pub quad: Quad,
    /// Predominantly right-to-left script.
    pub rtl: bool,
    /// One entry per `char` of `text`.
    pub chars: Vec<CharBox>,
}

impl TextLine {
    /// Byte range of `text` whose characters overlap the image-space x range
    /// `x0..x1` (for drag-selecting part of an upright line).
    pub fn byte_range_in_x(&self, x0: f32, x1: f32) -> core::ops::Range<usize> {
        let (lo, hi) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
        let mut r: Option<(usize, usize)> = None;
        for c in &self.chars {
            let (bx0, _, bx1, _) = c.quad.bbox();
            let mid = (bx0 + bx1) * 0.5;
            if mid >= lo && mid <= hi {
                let end = c.byte as usize + c.ch.len_utf8();
                r = Some(match r {
                    None => (c.byte as usize, end),
                    Some((a, b)) => (a.min(c.byte as usize), b.max(end)),
                });
            }
        }
        r.map_or(0..0, |(a, b)| a..b)
    }
}

/// What a running job is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Detect,
    Recognize,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Progress {
    pub phase: Phase,
    /// Lines recognized so far / lines found (0 until detection finishes).
    pub lines_done: u32,
    pub lines_total: u32,
    /// Estimated overall completion, 0..1.
    pub fraction: f32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum JobState {
    Running(Progress),
    Done,
}

/// A loaded OCR engine (detector + one recognizer + its dictionary).
pub struct Ocr {
    det: DetNet,
    rec: RecNet,
    arch: RecArch,
    /// Class table: [blank, dict..., " "].
    table: Vec<String>,
    /// Classes that decode to " " (the appended one first).
    spaces: Vec<u32>,
    dev: Device,
    pub config: Config,
}

impl Ocr {
    /// Build from `.bpk` weight bytes and a PaddleOCR dictionary (one symbol
    /// per line). The recognizer architecture (English / Arabic) is chosen
    /// from the dictionary size.
    pub fn new(det_weights: &[u8], rec_weights: &[u8], dict: &str) -> Result<Ocr, Error> {
        Self::from_vecs(det_weights.into(), rec_weights.into(), dict)
    }

    /// Like [`Ocr::new`] but takes ownership of the weight buffers (avoids
    /// one copy of each file).
    pub fn from_vecs(det_weights: Vec<u8>, rec_weights: Vec<u8>, dict: &str) -> Result<Ocr, Error> {
        let table = parse_dict(dict);
        let arch = RecArch::from_classes(table.len()).ok_or(Error::UnsupportedDict)?;
        let dev = Device::default();
        let det = DetNet::load(det_weights, &dev)?;
        let rec = RecNet::load(arch, rec_weights, &dev)?;
        let mut spaces: Vec<u32> = (0..table.len() as u32).rev().filter(|&i| table[i as usize] == " ").collect();
        spaces.dedup();
        let mut config = Config::default();
        if arch == RecArch::Ar {
            // The Arabic model almost never decodes a space outright and its
            // gap evidence is weaker (often 0.005-0.05).
            config.space_prob = 0.005;
        }
        Ok(Ocr { det, rec, arch, table, spaces, dev, config })
    }

    pub fn arch(&self) -> RecArch {
        self.arch
    }

    /// Detect text regions (blocking). Quads are ordered top-to-bottom,
    /// left-to-right.
    pub fn detect(&self, img: &Image) -> Vec<Quad> {
        if img.w == 0 || img.h == 0 {
            return Vec::new();
        }
        let inp = det::preprocess(img, self.config.max_side);
        let x = self.tensor4(inp.data, [1, 3, inp.h, inp.w]);
        let prob = to_vec(self.det.forward(x));
        let mut q = det::boxes_from_prob(&prob, inp.w, inp.h, img.w, img.h, &self.config);
        order_quads(&mut q, |_| false);
        q
    }

    /// Recognize the text in one region (blocking).
    pub fn recognize(&self, img: &Image, quad: &Quad) -> Option<TextLine> {
        let cfg = &self.config;
        let st = rec::crop(img, quad, cfg.rec_height, cfg.max_line_width)?;
        let chunks = rec::plan(&st, cfg.chunk_width, cfg.chunk_overlap, cfg.chunk_context);
        let mut emits = Vec::with_capacity(chunks.len());
        for ci in 0..chunks.len() {
            let (data, pw, x0) = rec::chunk_input(&st, &chunks, ci);
            let out = self.rec.forward(self.tensor4(data, [1, 3, st.h, pw]));
            emits.push(self.decode(out, pw, x0));
        }
        self.finish(&st, &chunks, &emits)
    }

    /// Per-chunk decoded symbols `(chunk, [(symbol, x)])` and the strip height.
    #[doc(hidden)]
    pub fn debug_chunks(&self, img: &Image, quad: &Quad) -> (Vec<(rec::Chunk, Vec<(String, f32)>)>, usize) {
        let cfg = &self.config;
        let Some(st) = rec::crop(img, quad, cfg.rec_height, cfg.max_line_width) else { return (Vec::new(), 0) };
        let chunks = rec::plan(&st, cfg.chunk_width, cfg.chunk_overlap, cfg.chunk_context);
        let mut v = Vec::new();
        for ci in 0..chunks.len() {
            let (data, pw, x0) = rec::chunk_input(&st, &chunks, ci);
            let out = self.rec.forward(self.tensor4(data, [1, 3, st.h, pw]));
            let e = self.decode(out, pw, x0);
            v.push((chunks[ci], e.iter().map(|e| (String::from(rec::class_str(&self.table, e.class)), e.x)).collect()));
        }
        (v, st.h)
    }

    /// Full pipeline (blocking). `progress` is called after every work slice;
    /// returning `false` cancels and returns the lines recognized so far.
    pub fn run(&self, img: &Image, progress: &mut dyn FnMut(Progress) -> bool) -> Vec<TextLine> {
        let mut job = OcrJob::new(img.clone());
        loop {
            match job.step(self, 1) {
                JobState::Done => break,
                JobState::Running(p) => {
                    if !progress(p) {
                        job.finalize();
                        break;
                    }
                }
            }
        }
        job.into_lines()
    }

    fn tensor4(&self, data: Vec<f32>, shape: [usize; 4]) -> Tensor<4> {
        Tensor::<4>::from_data(TensorData::new(data, shape), &self.dev)
    }

    fn decode(&self, out: Tensor<3>, pw: usize, x0: f32) -> Vec<rec::Emit> {
        let [_, t, c] = out.dims();
        let v = to_vec(out);
        if t == 0 || c != self.table.len() {
            return Vec::new();
        }
        let sp: &[u32] = if self.config.space_prob > 0.0 { &self.spaces } else { &[] };
        rec::ctc_greedy(&v, c, pw as f32 / t as f32, x0, sp, self.config.space_prob)
    }

    fn finish(&self, st: &rec::Strip, chunks: &[rec::Chunk], emits: &[Vec<rec::Emit>]) -> Option<TextLine> {
        let h = st.h as f32;
        let merged = rec::merge_chunks(chunks, emits, h * 0.5, h * 0.15, h * 0.25, &self.spaces);
        let mut pieces = rec::assemble(&merged, &self.table, st.w as f32, h, &self.config);
        if self.arch == RecArch::Ar {
            pieces = rec::reverse_rtl(pieces);
        }
        let line = rec::finish_line(pieces, &st.quad, st.w as f32)?;
        (line.conf >= self.config.drop_score && !line.text.trim().is_empty()).then_some(line)
    }
}

fn to_vec<const D: usize>(t: Tensor<D>) -> Vec<f32> {
    t.into_data().try_into_vec::<f32>().unwrap_or_default()
}

fn fcmp(a: f32, b: f32) -> core::cmp::Ordering {
    a.partial_cmp(&b).unwrap_or(core::cmp::Ordering::Equal)
}

/// Dictionary → class table `[blank, lines..., " "]`.
fn parse_dict(dict: &str) -> Vec<String> {
    let mut t = Vec::new();
    t.push(String::new());
    let body = dict.strip_suffix('\n').unwrap_or(dict);
    for l in body.split('\n') {
        t.push(String::from(l.strip_suffix('\r').unwrap_or(l)));
    }
    t.push(String::from(" "));
    t
}

/// Group quads (pre-sorted by centre y) into visual lines and order each
/// line left-to-right, or right-to-left when `rtl(index)` holds for most of
/// its members. Lines go top to bottom.
pub fn order_quads(q: &mut Vec<Quad>, rtl: impl Fn(usize) -> bool) {
    let idx = order_indices(q, &rtl);
    let sorted: Vec<Quad> = idx.into_iter().map(|i| q[i]).collect();
    *q = sorted;
}

/// Reading order of `q` as indices (see [`order_quads`]).
pub fn order_indices(q: &[Quad], rtl: &dyn Fn(usize) -> bool) -> Vec<usize> {
    let mut idx: Vec<usize> = (0..q.len()).collect();
    idx.sort_by(|&a, &b| fcmp(q[a].center().y, q[b].center().y));
    let mut out = Vec::with_capacity(q.len());
    let mut group: Vec<usize> = Vec::new();
    let (mut gy0, mut gy1) = (0f32, 0f32);
    let flush = |group: &mut Vec<usize>, out: &mut Vec<usize>| {
        let r = group.iter().filter(|&&i| rtl(i)).count() * 2 > group.len();
        group.sort_by(|&a, &b| {
            let o = fcmp(q[a].center().x, q[b].center().x);
            if r { o.reverse() } else { o }
        });
        out.append(group);
    };
    for i in idx {
        let (_, y0, _, y1) = q[i].bbox();
        if !group.is_empty() {
            let ov = y1.min(gy1) - y0.max(gy0);
            let hmin = (y1 - y0).min(gy1 - gy0);
            if ov >= 0.5 * hmin {
                group.push(i);
                gy0 = gy0.min(y0);
                gy1 = gy1.max(y1);
                continue;
            }
            flush(&mut group, &mut out);
        }
        group.push(i);
        gy0 = y0;
        gy1 = y1;
    }
    if !group.is_empty() {
        flush(&mut group, &mut out);
    }
    out
}

// ---------------------------------------------------------------------------
// Incremental job
// ---------------------------------------------------------------------------

enum State {
    Prep,
    Det { run: DetRun, w: usize, h: usize },
    Post { prob: Vec<f32>, w: usize, h: usize },
    Rec { idx: usize, line: Option<LineWork> },
    Done,
}

struct LineWork {
    strip: rec::Strip,
    chunks: Vec<rec::Chunk>,
    emits: Vec<Vec<rec::Emit>>,
    run: Option<(RecRun, usize, f32)>, // stage state, padded width, x origin of current chunk
}

/// An OCR run that can be advanced in small slices ([`OcrJob::step`]) so a
/// single-threaded GUI can keep handling events. Owns its image; borrows the
/// engine only during `step`. Dropping it cancels.
pub struct OcrJob {
    img: Image,
    state: State,
    quads: Vec<Quad>,
    lines: Vec<TextLine>,
    /// Work units: done / estimated total.
    done: u32,
    total: u32,
    rec_units: u32,
}

/// Units charged for detection: preprocess + stages + postprocess.
const DET_UNITS: u32 = 1 + 3 + 1;
/// Share of the progress bar given to detection.
const DET_SHARE: f32 = 0.3;

impl OcrJob {
    pub fn new(img: Image) -> OcrJob {
        OcrJob { img, state: State::Prep, quads: Vec::new(), lines: Vec::new(), done: 0, total: DET_UNITS, rec_units: 0 }
    }

    pub fn image(&self) -> &Image {
        &self.img
    }

    /// Detected regions (available once detection has finished).
    pub fn quads(&self) -> &[Quad] {
        &self.quads
    }

    /// Lines recognized so far; in final reading order once done.
    pub fn lines(&self) -> &[TextLine] {
        &self.lines
    }

    pub fn into_lines(self) -> Vec<TextLine> {
        self.lines
    }

    pub fn is_done(&self) -> bool {
        matches!(self.state, State::Done)
    }

    pub fn progress(&self) -> Progress {
        let phase = match self.state {
            State::Prep | State::Det { .. } | State::Post { .. } => Phase::Detect,
            State::Rec { .. } => Phase::Recognize,
            State::Done => Phase::Done,
        };
        // Detection is charged a fixed share; recognition the rest, by units.
        let fraction = match phase {
            Phase::Done => 1.0,
            Phase::Detect => DET_SHARE * self.done as f32 / DET_UNITS as f32,
            Phase::Recognize => {
                DET_SHARE + (1.0 - DET_SHARE) * self.done.saturating_sub(DET_UNITS) as f32 / self.rec_units.max(1) as f32
            }
        };
        Progress {
            phase,
            lines_done: match self.state {
                State::Rec { idx, .. } => idx as u32,
                State::Done => self.quads.len() as u32,
                _ => 0,
            },
            lines_total: self.quads.len() as u32,
            fraction: fraction.min(0.999).max(0.0),
        }
    }

    /// Stop early: keep the lines recognized so far, put them in reading
    /// order and mark the job done.
    pub fn finalize(&mut self) {
        let quads: Vec<Quad> = self.lines.iter().map(|l| l.quad).collect();
        let lines = &self.lines;
        let idx = order_indices(&quads, &|i| lines[i].rtl);
        let mut v: Vec<Option<TextLine>> = core::mem::take(&mut self.lines).into_iter().map(Some).collect();
        self.lines = idx.into_iter().filter_map(|i| v[i].take()).collect();
        self.state = State::Done;
    }

    /// Advance by up to `budget` work units (≥ 1). One unit is one network
    /// stage (a detector stage, or one stage of one ≤ `chunk_width` line
    /// chunk) or one pre/post-processing pass.
    pub fn step(&mut self, ocr: &Ocr, budget: u32) -> JobState {
        for _ in 0..budget.max(1) {
            if self.unit(ocr) {
                return JobState::Done;
            }
        }
        JobState::Running(self.progress())
    }

    /// Advance until `stop()` returns true (checked after every unit, so the
    /// caller can bound wall time) or the job finishes.
    pub fn step_until(&mut self, ocr: &Ocr, stop: &mut dyn FnMut() -> bool) -> JobState {
        loop {
            if self.unit(ocr) {
                return JobState::Done;
            }
            if stop() {
                return JobState::Running(self.progress());
            }
        }
    }

    /// Run one unit; true when the job is done.
    fn unit(&mut self, ocr: &Ocr) -> bool {
        let cfg = &ocr.config;
        let state = core::mem::replace(&mut self.state, State::Done);
        self.state = match state {
            State::Done => {
                self.state = State::Done;
                return true;
            }
            State::Prep if self.img.w == 0 || self.img.h == 0 => State::Done,
            State::Prep => {
                let inp = det::preprocess(&self.img, cfg.max_side);
                let x = ocr.tensor4(inp.data, [1, 3, inp.h, inp.w]);
                State::Det { run: ocr.det.begin(x), w: inp.w, h: inp.h }
            }
            State::Det { run, w, h } => match ocr.det.step(run) {
                Ok(prob) => State::Post { prob: to_vec(prob), w, h },
                Err(run) => State::Det { run, w, h },
            },
            State::Post { prob, w, h } => {
                let mut q = det::boxes_from_prob(&prob, w, h, self.img.w, self.img.h, cfg);
                order_quads(&mut q, |_| false);
                // Estimate recognition work from each line's warped width.
                let stages = ocr.rec.stages();
                self.rec_units = 0;
                for qq in &q {
                    let (mut qw, mut qh) = (qq.width(), qq.height().max(1.0));
                    if qh / qw.max(1.0) >= 1.5 {
                        core::mem::swap(&mut qw, &mut qh);
                    }
                    let w = ((cfg.rec_height as f32 * qw / qh) as usize).clamp(8, cfg.max_line_width.max(8));
                    self.rec_units += 1 + stages * rec::plan_chunks(w, cfg.chunk_width, cfg.chunk_overlap).len() as u32;
                }
                self.total = DET_UNITS + self.rec_units;
                self.quads = q;
                State::Rec { idx: 0, line: None }
            }
            State::Rec { idx, line } => self.rec_unit(ocr, idx, line),
        };
        self.done = (self.done + 1).min(self.total.saturating_sub(1));
        if let State::Done = self.state {
            self.finalize();
            return true;
        }
        false
    }

    fn rec_unit(&mut self, ocr: &Ocr, idx: usize, line: Option<LineWork>) -> State {
        let cfg = &ocr.config;
        if idx >= self.quads.len() {
            return State::Done;
        }
        let mut lw = match line {
            Some(l) => l,
            None => {
                // Unit: warp the line.
                return match rec::crop(&self.img, &self.quads[idx], cfg.rec_height, cfg.max_line_width) {
                    Some(strip) => {
                        let chunks = rec::plan(&strip, cfg.chunk_width, cfg.chunk_overlap, cfg.chunk_context);
                        State::Rec { idx, line: Some(LineWork { strip, chunks, emits: Vec::new(), run: None }) }
                    }
                    None => State::Rec { idx: idx + 1, line: None },
                };
            }
        };
        // Unit: one network stage of the current chunk.
        let (run, pw, x0) = match lw.run.take() {
            Some(r) => r,
            None => {
                let (data, pw, x0) = rec::chunk_input(&lw.strip, &lw.chunks, lw.emits.len());
                (ocr.rec.begin(ocr.tensor4(data, [1, 3, lw.strip.h, pw])), pw, x0)
            }
        };
        match ocr.rec.step(run) {
            Err(run) => {
                lw.run = Some((run, pw, x0));
                State::Rec { idx, line: Some(lw) }
            }
            Ok(out) => {
                lw.emits.push(ocr.decode(out, pw, x0));
                if lw.emits.len() < lw.chunks.len() {
                    return State::Rec { idx, line: Some(lw) };
                }
                if let Some(l) = ocr.finish(&lw.strip, &lw.chunks, &lw.emits) {
                    self.lines.push(l);
                }
                State::Rec { idx: idx + 1, line: None }
            }
        }
    }
}
