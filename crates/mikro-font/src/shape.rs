//! Text shaping: `shape(text, faces)` → positioned glyphs with clusters.
//!
//! Pipeline (one line / paragraph):
//!  1. UAX #9 bidi levels ([`crate::bidi`]).
//!  2. Arabic joining analysis (isol/init/medi/fina per character).
//!  3. Per-character face selection over a fallback chain (`faces[0]` is the
//!     primary; combining marks stay on their base's face).
//!  4. Itemisation into runs of equal (face, level, script).
//!  5. Per run: cmap (+ L4 mirroring), then GSUB (ccmp/locl, the Arabic form
//!     features, rlig, calt, liga…) and GPOS (kern, mark, mkmk) when the face
//!     has the tables — otherwise the Unicode Presentation Forms fallback for
//!     Arabic (contextual forms + lam-alef ligatures via the cmap).
//!  6. L2 run reordering and absolute positioning.
//!
//! All output positions are in **em units** (multiply by the pixel size), so
//! one shaping result serves every size.

use alloc::vec;
use alloc::vec::Vec;

use crate::bidi::{self, BaseDirection};
use crate::otl::{self, Buffer, Gdef, GlyphInfo, Layout, Tag};
use crate::ttf::Ttf;

/// A positioned glyph. `x`/`y` are the glyph origin in em units from the
/// line's left edge / baseline (y grows upward).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ShapedGlyph {
    /// Index into the `faces` slice passed to [`shape`].
    pub face: u8,
    pub gid: u32,
    pub x: f32,
    pub y: f32,
    pub advance: f32,
    /// Logical index (in chars) of the first character of this glyph's cluster.
    pub cluster: u32,
}

/// The result of [`shape`].
#[derive(Clone, Debug, Default)]
pub struct ShapedText {
    /// Glyphs in visual (left-to-right) order.
    pub glyphs: Vec<ShapedGlyph>,
    /// Total advance in em units.
    pub width: f32,
    /// Paragraph direction is right-to-left.
    pub rtl: bool,
    /// Per logical char: resolved bidi level.
    pub levels: Vec<u8>,
    /// Per logical char: (left, right) extent in em units — for carets and
    /// hit-testing. Ligature components share their glyph's extent equally.
    pub boxes: Vec<(f32, f32)>,
}

impl ShapedText {
    /// Number of logical characters.
    pub fn len(&self) -> usize {
        self.levels.len()
    }
    pub fn is_empty(&self) -> bool {
        self.levels.is_empty()
    }

    /// x (em) of the caret placed before logical char `i` (`i == len()` →
    /// after the last char).
    pub fn caret_x(&self, i: usize) -> f32 {
        let n = self.len();
        if n == 0 {
            return if self.rtl { self.width } else { 0.0 };
        }
        if i < n {
            let (l, r) = self.boxes[i];
            if self.levels[i] & 1 == 1 {
                r
            } else {
                l
            }
        } else {
            let (l, r) = self.boxes[n - 1];
            if self.levels[n - 1] & 1 == 1 {
                l
            } else {
                r
            }
        }
    }

    /// Caret index (0..=len) closest to x (em).
    pub fn hit_test(&self, x: f32) -> usize {
        let mut best = 0;
        let mut bd = f32::MAX;
        for i in 0..=self.len() {
            let d = (self.caret_x(i) - x).abs();
            if d < bd {
                bd = d;
                best = i;
            }
        }
        best
    }
}

// ── Arabic joining ───────────────────────────────────────────────────────────

/// Joining_Type (ArabicShaping.txt, common letters).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JoinType {
    /// Non-joining (U) — also every non-Arabic character.
    U,
    /// Right-joining (joins to the previous letter only).
    R,
    /// Dual-joining.
    D,
    /// Join-causing (tatweel, ZWJ).
    C,
    /// Transparent (marks).
    T,
}

pub fn joining_type(c: u32) -> JoinType {
    use JoinType::*;
    match c {
        0x0640 | 0x07FA | 0x200D => C,
        0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7 | 0x06E8
        | 0x06EA..=0x06ED | 0x0711 | 0x0730..=0x074A | 0x08CA..=0x08E1 | 0x08E3..=0x08FF | 0x0300..=0x036F => T,
        0x0622..=0x0625 | 0x0627 | 0x0629 | 0x062F..=0x0632 | 0x0648 | 0x0671..=0x0673 | 0x0675..=0x0677
        | 0x0688..=0x0699 | 0x06C0 | 0x06C3..=0x06CB | 0x06CD | 0x06CF | 0x06D2 | 0x06D3 | 0x06D5 | 0x06EE
        | 0x06EF | 0x0759..=0x075B | 0x076B | 0x076C | 0x0771 | 0x0773 | 0x0774 | 0x0778 | 0x0779
        | 0x08AA..=0x08AC | 0x08AE | 0x08B9 => R,
        0x0620 | 0x0626 | 0x0628 | 0x062A..=0x062E | 0x0633..=0x063F | 0x0641..=0x0647 | 0x0649 | 0x064A
        | 0x066E | 0x066F | 0x0678..=0x0687 | 0x069A..=0x06BF | 0x06C1 | 0x06C2 | 0x06CC | 0x06CE | 0x06D0
        | 0x06D1 | 0x06FA..=0x06FC | 0x06FF | 0x0750..=0x0758 | 0x075C..=0x076A | 0x076D..=0x0770 | 0x0772
        | 0x0775..=0x0777 | 0x077A..=0x077F | 0x08A0..=0x08A9 | 0x08AF..=0x08B4 | 0x08B6..=0x08B8
        | 0x08BA..=0x08C7 => D,
        _ => U,
    }
}

/// Contextual form of a joining letter.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Form {
    None,
    Isol,
    Fina,
    Medi,
    Init,
}

/// Joining analysis over logical codepoints (transparent marks are skipped;
/// U breaks joining, C causes it).
pub fn joining_forms(cps: &[u32]) -> Vec<Form> {
    use JoinType::*;
    let mut forms = vec![Form::None; cps.len()];
    let mut prev: Option<(usize, JoinType)> = None;
    for (i, &c) in cps.iter().enumerate() {
        let jt = joining_type(c);
        if jt == T {
            continue;
        }
        let joins = matches!(prev, Some((_, D | C))) && matches!(jt, D | R | C);
        if joins {
            let (p, _) = prev.unwrap();
            forms[p] = match forms[p] {
                Form::Isol => Form::Init,
                Form::Fina => Form::Medi,
                f => f,
            };
        }
        forms[i] = match (jt, joins) {
            (D | R, true) => Form::Fina,
            (D | R, false) => Form::Isol,
            _ => Form::None,
        };
        prev = Some((i, jt));
    }
    forms
}

/// (isolated presentation form, number of forms) — the fallback used when a
/// face has Presentation Forms glyphs but no usable GSUB.
fn pres_forms(c: u32) -> Option<(u32, u8)> {
    Some(match c {
        0x0621 => (0xFE80, 1),
        0x0622 => (0xFE81, 2),
        0x0623 => (0xFE83, 2),
        0x0624 => (0xFE85, 2),
        0x0625 => (0xFE87, 2),
        0x0626 => (0xFE89, 4),
        0x0627 => (0xFE8D, 2),
        0x0628 => (0xFE8F, 4),
        0x0629 => (0xFE93, 2),
        0x062A => (0xFE95, 4),
        0x062B => (0xFE99, 4),
        0x062C => (0xFE9D, 4),
        0x062D => (0xFEA1, 4),
        0x062E => (0xFEA5, 4),
        0x062F => (0xFEA9, 2),
        0x0630 => (0xFEAB, 2),
        0x0631 => (0xFEAD, 2),
        0x0632 => (0xFEAF, 2),
        0x0633 => (0xFEB1, 4),
        0x0634 => (0xFEB5, 4),
        0x0635 => (0xFEB9, 4),
        0x0636 => (0xFEBD, 4),
        0x0637 => (0xFEC1, 4),
        0x0638 => (0xFEC5, 4),
        0x0639 => (0xFEC9, 4),
        0x063A => (0xFECD, 4),
        0x0641 => (0xFED1, 4),
        0x0642 => (0xFED5, 4),
        0x0643 => (0xFED9, 4),
        0x0644 => (0xFEDD, 4),
        0x0645 => (0xFEE1, 4),
        0x0646 => (0xFEE5, 4),
        0x0647 => (0xFEE9, 4),
        0x0648 => (0xFEED, 2),
        0x0649 => (0xFEEF, 2),
        0x064A => (0xFEF1, 4),
        0x067E => (0xFB56, 4),
        0x0686 => (0xFB7A, 4),
        0x0698 => (0xFB8A, 2),
        0x06A9 => (0xFB8E, 4),
        0x06AF => (0xFB92, 4),
        0x06CC => (0xFBFC, 4),
        _ => return None,
    })
}

fn lam_alef(alef: u32) -> Option<u32> {
    match alef {
        0x0622 => Some(0xFEF5),
        0x0623 => Some(0xFEF7),
        0x0625 => Some(0xFEF9),
        0x0627 => Some(0xFEFB),
        _ => None,
    }
}

// ── Scripts, ignorables, faces ───────────────────────────────────────────────

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Script {
    Common,
    Latin,
    Greek,
    Cyrillic,
    Hebrew,
    Arabic,
}

fn script_of(c: u32) -> Script {
    match c {
        0x0600..=0x06FF | 0x0750..=0x077F | 0x0870..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFE => {
            // Arabic comma/semicolon/question mark/tatweel and Arabic-Indic digits
            // are Common in Scripts.txt but must stay in the Arabic run.
            Script::Arabic
        }
        0x0590..=0x05FF | 0xFB1D..=0xFB4F => Script::Hebrew,
        0x0370..=0x03FF | 0x1F00..=0x1FFF => Script::Greek,
        0x0400..=0x052F => Script::Cyrillic,
        0x41..=0x5A | 0x61..=0x7A | 0xC0..=0x24F | 0x1E00..=0x1EFF => Script::Latin,
        _ => Script::Common,
    }
}

fn script_tag(s: Script) -> Tag {
    match s {
        Script::Arabic => *b"arab",
        Script::Hebrew => *b"hebr",
        Script::Greek => *b"grek",
        Script::Cyrillic => *b"cyrl",
        Script::Latin => *b"latn",
        Script::Common => *b"DFLT",
    }
}

/// Default-ignorable / bidi control characters: they steer joining and bidi
/// but produce no glyph.
pub fn is_default_ignorable(c: u32) -> bool {
    matches!(c, 0x00AD | 0x034F | 0x061C | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064
        | 0x2066..=0x206F | 0xFE00..=0xFE0F | 0xFEFF)
}

fn is_mark(c: u32) -> bool {
    matches!(bidi::bidi_class(c), bidi::BidiClass::NSM)
}

const M_GLOBAL: u32 = 1;
const M_ISOL: u32 = 2;
const M_FINA: u32 = 4;
const M_MEDI: u32 = 8;
const M_INIT: u32 = 16;

/// Does this face shape Arabic through GSUB (has the joining features)?
pub fn face_shapes_arabic(face: &Ttf) -> bool {
    match Layout::new(face.gsub()) {
        Some(g) => g.has_script(*b"arab") && (g.has_feature(*b"arab", *b"fina") || g.has_feature(*b"arab", *b"init")),
        None => false,
    }
}

/// Pick the face for each char: primary when it has the glyph (or for ASCII),
/// else the first fallback that does; marks follow their base's face.
fn pick_faces(faces: &[&Ttf], cps: &[u32]) -> Vec<u8> {
    let mut out = Vec::with_capacity(cps.len());
    let mut prev_face = 0u8;
    for &c in cps {
        let f = if is_mark(c) && faces.get(prev_face as usize).map(|f| f.has_glyph(c)).unwrap_or(false) {
            prev_face
        } else if c < 0x80 || faces[0].has_glyph(c) {
            0
        } else {
            faces.iter().position(|f| f.has_glyph(c)).unwrap_or(0) as u8
        };
        out.push(f);
        prev_face = f;
    }
    out
}

// ── The pipeline ─────────────────────────────────────────────────────────────

struct Run {
    start: usize, // char range [start, end)
    end: usize,
    face: u8,
    level: u8,
    script: Script,
}

/// Shape one line of `text` with the fallback chain `faces` (`faces[0]` is the
/// primary). Returns glyphs in visual order with em-unit positions.
pub fn shape(faces: &[&Ttf], text: &str, base: BaseDirection) -> ShapedText {
    let cps: Vec<u32> = text.chars().map(|c| c as u32).collect();
    let n = cps.len();
    if faces.is_empty() {
        return ShapedText::default();
    }
    let line = bidi::resolve(&cps, base);
    let forms = joining_forms(&cps);
    let face_of = pick_faces(faces, &cps);

    // Scripts with Common chars inheriting from the previous (or next) char.
    let mut scripts: Vec<Script> = cps.iter().map(|&c| script_of(c)).collect();
    let mut last = Script::Common;
    for s in scripts.iter_mut() {
        if *s == Script::Common {
            *s = last;
        } else {
            last = *s;
        }
    }
    let mut next = Script::Latin;
    for s in scripts.iter_mut().rev() {
        if *s == Script::Common {
            *s = next;
        } else {
            next = *s;
        }
    }

    // Itemise (ignorables are dropped and never split runs).
    let mut runs: Vec<Run> = Vec::new();
    for i in 0..n {
        if is_default_ignorable(cps[i]) {
            continue;
        }
        let (f, l, s) = (face_of[i], line.levels[i], scripts[i]);
        match runs.last_mut() {
            Some(r) if r.face == f && r.level == l && r.script == s => r.end = i + 1,
            _ => runs.push(Run { start: i, end: i + 1, face: f, level: l, script: s }),
        }
    }

    // Shape each run into run-local positions (font units → em).
    struct Out {
        glyphs: Vec<ShapedGlyph>, // x relative to the run's left edge
        width: f32,
        pen: Vec<(u32, f32, f32)>, // (cluster, pen x, advance) per glyph, logical order
    }
    let mut outs: Vec<Out> = Vec::with_capacity(runs.len());
    for r in &runs {
        let face = faces[r.face as usize];
        let upem = face.units_per_em();
        let rtl = r.level & 1 == 1;
        let gdef = Gdef::new(face.gdef());
        let gsub = Layout::new(face.gsub());
        let gpos = Layout::new(face.gpos());
        let tag = script_tag(r.script);
        let otl_arabic = r.script == Script::Arabic && face_shapes_arabic(face);

        // Build the glyph buffer.
        let mut info: Vec<GlyphInfo> = Vec::with_capacity(r.end - r.start);
        let mut i = r.start;
        while i < r.end {
            let mut c = cps[i];
            if is_default_ignorable(c) {
                i += 1;
                continue;
            }
            if rtl {
                let m = bidi::mirror(c);
                if m != c && face.has_glyph(m) {
                    c = m;
                }
            }
            let form_mask = match forms[i] {
                Form::Isol => M_ISOL,
                Form::Fina => M_FINA,
                Form::Medi => M_MEDI,
                Form::Init => M_INIT,
                Form::None => 0,
            };
            let mut consumed = 1;
            if r.script == Script::Arabic && !otl_arabic {
                // Presentation-forms fallback.
                if c == 0x0644 && i + 1 < r.end {
                    if let Some(lig) = lam_alef(cps[i + 1]) {
                        let cp = if matches!(forms[i], Form::Fina | Form::Medi) { lig + 1 } else { lig };
                        if face.has_glyph(cp) {
                            c = cp;
                            consumed = 2;
                        }
                    }
                }
                if consumed == 1 {
                    if let Some((base_cp, nf)) = pres_forms(c) {
                        let off = match forms[i] {
                            Form::Medi if nf == 4 => 3,
                            Form::Init if nf == 4 => 2,
                            Form::Fina | Form::Medi if nf >= 2 => 1,
                            _ => 0,
                        };
                        if face.has_glyph(base_cp + off) {
                            c = base_cp + off;
                        }
                    }
                }
            }
            let gid = face.glyph_index(c);
            let class = if gdef.has_classes() {
                gdef.glyph_class(gid)
            } else if is_mark(c) {
                otl::CLASS_MARK
            } else {
                otl::CLASS_BASE
            };
            info.push(GlyphInfo {
                gid,
                cluster: i as u32,
                mask: M_GLOBAL | form_mask,
                class,
                lig_comp: if consumed == 2 { 2 } else { 0 },
            });
            i += consumed;
        }

        let mut buf = Buffer::new(gdef, info);
        if let Some(gsub) = gsub.as_ref() {
            let stages: &[&[(Tag, u32)]] = if r.script == Script::Arabic {
                &[
                    &[(*b"ccmp", M_GLOBAL), (*b"locl", M_GLOBAL)],
                    &[(*b"isol", M_ISOL)],
                    &[(*b"fina", M_FINA)],
                    &[(*b"fin2", M_FINA)],
                    &[(*b"fin3", M_FINA)],
                    &[(*b"medi", M_MEDI)],
                    &[(*b"med2", M_MEDI)],
                    &[(*b"init", M_INIT)],
                    &[(*b"rlig", M_GLOBAL)],
                    &[(*b"calt", M_GLOBAL)],
                    &[(*b"liga", M_GLOBAL), (*b"clig", M_GLOBAL), (*b"mset", M_GLOBAL)],
                ]
            } else {
                &[
                    &[(*b"ccmp", M_GLOBAL), (*b"locl", M_GLOBAL)],
                    &[(*b"rlig", M_GLOBAL), (*b"calt", M_GLOBAL), (*b"liga", M_GLOBAL), (*b"clig", M_GLOBAL)],
                ]
            };
            for stage in stages {
                let lookups = gsub.lookups_for(tag, stage);
                if !lookups.is_empty() {
                    buf.substitute(gsub, &lookups);
                }
            }
        }
        buf.init_positions(|g| face.advance_units(g));
        if let Some(gpos) = gpos.as_ref() {
            let feats: [(Tag, u32); 6] = [
                (*b"kern", M_GLOBAL),
                (*b"mark", M_GLOBAL),
                (*b"mkmk", M_GLOBAL),
                (*b"dist", M_GLOBAL),
                (*b"abvm", M_GLOBAL),
                (*b"blwm", M_GLOBAL),
            ];
            let lookups = gpos.lookups_for(tag, &feats);
            buf.position(gpos, &lookups);
        }
        // Marks never advance the pen.
        for (g, p) in buf.info.iter().zip(buf.pos.iter_mut()) {
            if g.class == otl::CLASS_MARK && p.attach < 0 {
                p.x_advance = 0;
            }
        }

        // Lay the run out (font units), visually left to right.
        let m = buf.info.len();
        let mut ax = vec![0i32; m];
        let mut ay = vec![0i32; m];
        let mut penx = vec![0i32; m];
        let mut pen = 0i32;
        let order: Vec<usize> = if rtl { (0..m).rev().collect() } else { (0..m).collect() };
        for &k in &order {
            let p = buf.pos[k];
            penx[k] = pen;
            ax[k] = pen + p.x_offset;
            ay[k] = p.y_offset;
            pen += p.x_advance;
        }
        for k in 0..m {
            let a = buf.pos[k].attach;
            if a >= 0 && (a as usize) < k {
                let a = a as usize;
                ax[k] = ax[a] + buf.pos[k].x_offset;
                ay[k] = ay[a] + buf.pos[k].y_offset;
                penx[k] = penx[a];
            }
        }
        let s = 1.0 / upem;
        let mut glyphs = Vec::with_capacity(m);
        let mut pens = Vec::with_capacity(m);
        for k in 0..m {
            let g = buf.info[k];
            glyphs.push(ShapedGlyph {
                face: r.face,
                gid: g.gid,
                x: ax[k] as f32 * s,
                y: ay[k] as f32 * s,
                advance: buf.pos[k].x_advance as f32 * s,
                cluster: g.cluster,
            });
            pens.push((g.cluster, penx[k] as f32 * s, buf.pos[k].x_advance as f32 * s));
        }
        if rtl {
            glyphs.reverse(); // visual order
        }
        outs.push(Out { glyphs, width: pen as f32 * s, pen: pens });
    }

    // L2 over runs, then place them.
    let run_levels: Vec<u8> = runs.iter().map(|r| r.level).collect();
    let vis = bidi::visual_order(&run_levels);
    let mut x = 0.0f32;
    let mut glyphs = Vec::new();
    let mut boxes = vec![(f32::NAN, f32::NAN); n];
    for &ri in &vis {
        let r = &runs[ri];
        let o = &outs[ri];
        for g in &o.glyphs {
            let mut g = *g;
            g.x += x;
            glyphs.push(g);
        }
        // Character extents: each glyph's advance is shared by the chars of its
        // cluster (up to the next glyph's cluster).
        let rtl = r.level & 1 == 1;
        let pens = &o.pen;
        for (k, &(cl, px, adv)) in pens.iter().enumerate() {
            let next_cl = pens[k + 1..].iter().map(|p| p.0).find(|&c| c > cl).unwrap_or(r.end as u32);
            let (cs, ce) = (cl as usize, (next_cl as usize).max(cl as usize + 1).min(n));
            if adv == 0.0 && !boxes[cs].0.is_nan() {
                continue; // mark: its char already has a box via an earlier glyph
            }
            let cnt = (ce - cs) as f32;
            for (j, c) in (cs..ce).enumerate() {
                if !boxes[c].0.is_nan() && adv == 0.0 {
                    continue;
                }
                let slot = if rtl { cnt as usize - 1 - j } else { j } as f32;
                let l = x + px + adv * slot / cnt;
                boxes[c] = (l, l + adv / cnt);
            }
        }
        x += o.width;
    }
    // Chars without a glyph (ignorables): zero-width at the previous char's end.
    let mut prev = if line.is_rtl() { x } else { 0.0 };
    for (i, b) in boxes.iter_mut().enumerate() {
        if b.0.is_nan() {
            *b = (prev, prev);
        } else {
            prev = if line.levels[i] & 1 == 1 { b.0 } else { b.1 };
        }
    }

    ShapedText { glyphs, width: x, rtl: line.is_rtl(), levels: line.levels, boxes }
}

#[cfg(test)]
mod tests {
    use super::*;
    extern crate std;
    use std::string::String;

    fn arabic() -> Ttf {
        let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/gui/assets/fonts/NotoSansArabic-Regular.ttf"))
            .expect("Arabic font asset");
        Ttf::load_owned(bytes).expect("parse Arabic font")
    }
    fn latin() -> Ttf {
        let bytes = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../../apps/gui/assets/fonts/NotoSans-Regular.ttf"))
            .expect("Latin font asset");
        Ttf::load_owned(bytes).expect("parse Latin font")
    }

    fn gids(t: &ShapedText) -> Vec<u32> {
        t.glyphs.iter().map(|g| g.gid).collect()
    }

    #[test]
    fn joining_analysis() {
        // ب ب ب → init medi fina
        let f = joining_forms(&[0x0628, 0x0628, 0x0628]);
        assert_eq!(f, vec![Form::Init, Form::Medi, Form::Fina]);
        // ا ب → alef is right-joining: no join to the following beh.
        let f = joining_forms(&[0x0627, 0x0628]);
        assert_eq!(f, vec![Form::Isol, Form::Isol]);
        // marks are transparent: ب َ ب
        let f = joining_forms(&[0x0628, 0x064E, 0x0628]);
        assert_eq!(f, vec![Form::Init, Form::None, Form::Fina]);
        // ZWNJ (U) breaks joining.
        let f = joining_forms(&[0x0628, 0x200C, 0x0628]);
        assert_eq!(f, vec![Form::Isol, Form::None, Form::Isol]);
    }

    #[test]
    fn gsub_contextual_forms_match_presentation_forms() {
        let ar = arabic();
        // The font's init/medi/fina lookups map to the Presentation Forms glyphs.
        let t = shape(&[&ar], "ببب", BaseDirection::Auto(false));
        assert!(t.rtl);
        let want: Vec<u32> = [0xFE92u32, 0xFE91, 0xFE90].iter().map(|&c| ar.glyph_index(c)).collect();
        // Visual order: final (leftmost), medial, initial (rightmost).
        assert_eq!(gids(&t), vec![ar.glyph_index(0xFE90), ar.glyph_index(0xFE92), ar.glyph_index(0xFE91)]);
        assert_eq!(want.len(), 3);
        // Glyphs are laid out right-to-left: the initial form is rightmost.
        assert!(t.glyphs[0].x < t.glyphs[2].x);
        assert_eq!(t.glyphs[2].cluster, 0);
    }

    #[test]
    fn lam_alef_ligature() {
        let ar = arabic();
        let t = shape(&[&ar], "لا", BaseDirection::Auto(false));
        assert_eq!(gids(&t), vec![ar.glyph_index(0xFEFB)]);
        // Two chars share the one glyph's extent.
        assert_eq!(t.boxes.len(), 2);
        assert!((t.boxes[0].1 - t.boxes[1].0).abs() < 1e-4 || (t.boxes[1].1 - t.boxes[0].0).abs() < 1e-4);
        // Final lam-alef after a joining letter: ب + لا → beh.init + lam_alef.fina
        let t = shape(&[&ar], "بلا", BaseDirection::Auto(false));
        assert_eq!(gids(&t), vec![ar.glyph_index(0xFEFC), ar.glyph_index(0xFE91)]);
    }

    /// (glyph name codepoint, advance, x offset, y offset) in visual order, in
    /// font units, as reported by `hb-shape` for NotoSansArabic-Regular.
    fn assert_matches_hb(ar: &Ttf, text: &str, want: &[(u32, i32)]) {
        let t = shape(&[ar], text, BaseDirection::Auto(false));
        let upem = ar.units_per_em();
        let got: Vec<(u32, i32)> = t.glyphs.iter().map(|g| (g.gid, (g.advance * upem).round() as i32)).collect();
        let want: Vec<(u32, i32)> = want.iter().map(|&(c, a)| (ar.glyph_index(c), a)).collect();
        assert_eq!(got, want, "shaping {text:?}");
    }

    #[test]
    fn matches_harfbuzz_reference() {
        let ar = arabic();
        // hb-shape: [uniFE94=3+486|uniFEDC=2+508|uniFE92=1+343|uniFEB7=0+784]
        assert_matches_hb(&ar, "شبكة", &[(0xFE94, 486), (0xFEDC, 508), (0xFE92, 343), (0xFEB7, 784)]);
        // hb-shape: [uniFE90=2+1093|uniFE92=1+343|uniFE91=0+269]
        assert_matches_hb(&ar, "ببب", &[(0xFE90, 1093), (0xFE92, 343), (0xFE91, 269)]);
    }

    #[test]
    fn harakat_attach_to_base() {
        let ar = arabic();
        // hb-shape "بَ": [uni064E=0@324,-160+0|uni0628=0+993]
        let t = shape(&[&ar], "بَ", BaseDirection::Auto(false));
        assert_eq!(t.glyphs.len(), 2);
        let upem = ar.units_per_em();
        let base = t.glyphs.iter().find(|g| g.cluster == 0).unwrap();
        let mark = t.glyphs.iter().find(|g| g.cluster == 1).unwrap();
        assert_eq!(mark.advance, 0.0);
        assert_eq!(((mark.x - base.x) * upem).round() as i32, 324);
        assert_eq!((mark.y * upem).round() as i32, -160);
        // Width is the base alone.
        assert!((t.width * upem - 993.0).abs() < 0.5);
    }

    #[test]
    fn mixed_latin_arabic_with_fallback() {
        let (la, ar) = (latin(), arabic());
        let faces = [&la, &ar];
        let t = shape(&faces, "Wi-Fi شبكة", BaseDirection::Auto(false));
        assert!(!t.rtl);
        // Latin first (face 0), Arabic after (face 1).
        assert_eq!(t.glyphs[0].face, 0);
        assert_eq!(t.glyphs.last().unwrap().face, 1);
        // Arabic word reversed: last logical char (teh marbuta) leftmost of the Arabic run.
        let ar_glyphs: Vec<&ShapedGlyph> = t.glyphs.iter().filter(|g| g.face == 1).collect();
        assert_eq!(ar_glyphs.first().unwrap().cluster, 9);
        assert_eq!(ar_glyphs.last().unwrap().cluster, 6);
        // Positions are monotonic in visual order.
        for w in t.glyphs.windows(2) {
            assert!(w[1].x + 1e-4 >= w[0].x);
        }
    }

    #[test]
    fn caret_positions_rtl() {
        let ar = arabic();
        let t = shape(&[&ar], "بب", BaseDirection::Auto(false));
        // Caret 0 at the right edge, caret 2 at the left edge.
        assert!((t.caret_x(0) - t.width).abs() < 1e-4);
        assert!(t.caret_x(2).abs() < 1e-4);
        assert_eq!(t.hit_test(t.width + 1.0), 0);
        assert_eq!(t.hit_test(-1.0), 2);
    }

    #[test]
    fn latin_kerning_matches_harfbuzz() {
        let la = latin();
        // hb-shape NotoSans-Regular "AVA To.":
        // [A=0+599|V=1+560|A=2+639|space=3+260|T=4+486|o=5+605|period=6+268]
        let t = shape(&[&la], "AVA To.", BaseDirection::Ltr);
        let upem = la.units_per_em();
        let adv: Vec<i32> = t.glyphs.iter().map(|g| (g.advance * upem).round() as i32).collect();
        assert_eq!(adv, vec![599, 560, 639, 260, 486, 605, 268]);
    }

    #[test]
    fn presentation_form_fallback_without_gsub() {
        // A face without GSUB but with presentation forms in its cmap would
        // use pres_forms(); check the mapping table itself.
        assert_eq!(pres_forms(0x0628), Some((0xFE8F, 4)));
        assert_eq!(lam_alef(0x0627), Some(0xFEFB));
        let _ = String::new();
    }

    #[test]
    fn name_table() {
        let la = latin();
        let (fam, style) = la.family_style();
        assert_eq!(fam, "Noto Sans");
        assert_eq!(style, "Regular");
        let ar = arabic();
        assert_eq!(ar.family_style().0, "Noto Sans Arabic");
        assert_eq!(crate::names::weight_from_style("SemiBold Italic"), 600);
        assert!(crate::names::is_italic_style("Bold Italic"));
    }
}
