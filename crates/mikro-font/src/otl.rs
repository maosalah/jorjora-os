//! OpenType Layout: GSUB / GPOS / GDEF lookups over a glyph buffer.
//!
//! Supported (enough for Arabic and Latin UI text):
//!  * GSUB 1 single, 2 multiple, 4 ligature, 5 context, 6 chained context
//!    (formats 1–3), 7 extension. (3 alternate / 8 reverse-chain: ignored.)
//!  * GPOS 1 single, 2 pair (kerning, formats 1–2), 4 mark-to-base,
//!    5 mark-to-ligature, 6 mark-to-mark, 7/8 (chained) context, 9 extension.
//!    (3 cursive: ignored.)
//!  * LookupFlag IgnoreBaseGlyphs / IgnoreLigatures / IgnoreMarks,
//!    MarkAttachmentType and UseMarkFilteringSet via GDEF.
//! Every read is bounds-checked (a malformed font yields "no match", never a
//! panic): readers return 0 past the end of the table, and loops are capped.

use alloc::vec::Vec;

#[inline]
fn u16_at(d: &[u8], o: usize) -> u16 {
    if o + 2 > d.len() {
        return 0;
    }
    ((d[o] as u16) << 8) | d[o + 1] as u16
}
#[inline]
fn i16_at(d: &[u8], o: usize) -> i16 {
    u16_at(d, o) as i16
}
#[inline]
fn u32_at(d: &[u8], o: usize) -> u32 {
    if o + 4 > d.len() {
        return 0;
    }
    ((d[o] as u32) << 24) | ((d[o + 1] as u32) << 16) | ((d[o + 2] as u32) << 8) | d[o + 3] as u32
}

/// A 4-byte OpenType tag.
pub type Tag = [u8; 4];

/// Coverage table lookup: the coverage index of `gid`, if covered.
pub fn coverage(d: &[u8], off: usize, gid: u32) -> Option<u16> {
    if off == 0 || off >= d.len() || gid > 0xFFFF {
        return None;
    }
    let g = gid as u16;
    match u16_at(d, off) {
        1 => {
            let n = u16_at(d, off + 2) as usize;
            let (mut lo, mut hi) = (0usize, n.min((d.len() - off) / 2));
            while lo < hi {
                let mid = (lo + hi) / 2;
                let v = u16_at(d, off + 4 + mid * 2);
                if v == g {
                    return Some(mid as u16);
                } else if v < g {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            None
        }
        2 => {
            let n = u16_at(d, off + 2) as usize;
            let (mut lo, mut hi) = (0usize, n.min((d.len() - off) / 6));
            while lo < hi {
                let mid = (lo + hi) / 2;
                let r = off + 4 + mid * 6;
                let (s, e) = (u16_at(d, r), u16_at(d, r + 2));
                if g < s {
                    hi = mid;
                } else if g > e {
                    lo = mid + 1;
                } else {
                    return Some(u16_at(d, r + 4).wrapping_add(g - s));
                }
            }
            None
        }
        _ => None,
    }
}

/// ClassDef table lookup (0 when unclassified / no table).
pub fn class_def(d: &[u8], off: usize, gid: u32) -> u16 {
    if off == 0 || off >= d.len() || gid > 0xFFFF {
        return 0;
    }
    let g = gid as u16;
    match u16_at(d, off) {
        1 => {
            let start = u16_at(d, off + 2);
            let n = u16_at(d, off + 4);
            if g >= start && (g - start) < n {
                u16_at(d, off + 6 + (g - start) as usize * 2)
            } else {
                0
            }
        }
        2 => {
            let n = u16_at(d, off + 2) as usize;
            let (mut lo, mut hi) = (0usize, n.min((d.len() - off) / 6));
            while lo < hi {
                let mid = (lo + hi) / 2;
                let r = off + 4 + mid * 6;
                let (s, e) = (u16_at(d, r), u16_at(d, r + 2));
                if g < s {
                    hi = mid;
                } else if g > e {
                    lo = mid + 1;
                } else {
                    return u16_at(d, r + 4);
                }
            }
            0
        }
        _ => 0,
    }
}

/// GDEF glyph classes.
pub const CLASS_BASE: u8 = 1;
pub const CLASS_LIGATURE: u8 = 2;
pub const CLASS_MARK: u8 = 3;
pub const CLASS_COMPONENT: u8 = 4;

/// The `GDEF` table (glyph classes, mark attachment classes, mark sets).
#[derive(Clone, Copy)]
pub struct Gdef<'a> {
    d: &'a [u8],
    glyph_class: usize,
    mark_attach: usize,
    mark_sets: usize,
}

impl<'a> Gdef<'a> {
    pub fn new(d: Option<&'a [u8]>) -> Gdef<'a> {
        let d = d.unwrap_or(&[]);
        if d.len() < 12 {
            return Gdef { d, glyph_class: 0, mark_attach: 0, mark_sets: 0 };
        }
        let minor = u16_at(d, 2);
        Gdef {
            d,
            glyph_class: u16_at(d, 4) as usize,
            mark_attach: u16_at(d, 10) as usize,
            mark_sets: if minor >= 2 { u16_at(d, 12) as usize } else { 0 },
        }
    }
    /// Does the font classify glyphs (so mark handling can trust GDEF)?
    pub fn has_classes(&self) -> bool {
        self.glyph_class != 0
    }
    pub fn glyph_class(&self, gid: u32) -> u8 {
        class_def(self.d, self.glyph_class, gid) as u8
    }
    pub fn mark_attach_class(&self, gid: u32) -> u16 {
        class_def(self.d, self.mark_attach, gid)
    }
    pub fn in_mark_set(&self, set: u16, gid: u32) -> bool {
        if self.mark_sets == 0 {
            return false;
        }
        let ms = self.mark_sets;
        if set >= u16_at(self.d, ms + 2) {
            return false;
        }
        let off = u32_at(self.d, ms + 4 + set as usize * 4) as usize;
        coverage(self.d, ms + off, gid).is_some()
    }
}

/// One glyph in the shaping buffer.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlyphInfo {
    pub gid: u32,
    /// Index of the first source character this glyph came from.
    pub cluster: u32,
    /// Feature bits this glyph participates in (see `Feature` masks).
    pub mask: u32,
    /// GDEF class (0 unknown, 1 base, 2 ligature, 3 mark, 4 component).
    pub class: u8,
    /// For a ligature: its component count. For a mark absorbed into a
    /// ligature: the (1-based) component it follows. 0 otherwise.
    pub lig_comp: u8,
}

/// Positioning adjustments, in font units.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct GlyphPos {
    pub x_advance: i32,
    pub y_advance: i32,
    pub x_offset: i32,
    pub y_offset: i32,
    /// Index of the glyph this mark is attached to (offsets are then relative
    /// to that glyph's origin), or -1.
    pub attach: i32,
}

/// A GSUB or GPOS table.
#[derive(Clone, Copy)]
pub struct Layout<'a> {
    d: &'a [u8],
    scripts: usize,
    features: usize,
    lookups: usize,
}

struct Lookup {
    ty: u16,
    flag: u16,
    mark_set: u16,
    subs: Vec<usize>, // absolute subtable offsets (extensions unwrapped)
}

impl<'a> Layout<'a> {
    pub fn new(d: Option<&'a [u8]>) -> Option<Layout<'a>> {
        let d = d?;
        if d.len() < 10 || u16_at(d, 0) != 1 {
            return None;
        }
        Some(Layout { d, scripts: u16_at(d, 4) as usize, features: u16_at(d, 6) as usize, lookups: u16_at(d, 8) as usize })
    }

    /// Offset of the Script table for `tag` (exact match only).
    fn script_exact(&self, tag: Tag) -> Option<usize> {
        let d = self.d;
        let n = u16_at(d, self.scripts) as usize;
        for i in 0..n.min(512) {
            let r = self.scripts + 2 + i * 6;
            if d.get(r..r + 4) == Some(&tag[..]) {
                return Some(self.scripts + u16_at(d, r + 4) as usize);
            }
        }
        None
    }

    /// Does the table have a script record for `tag`?
    pub fn has_script(&self, tag: Tag) -> bool {
        self.script_exact(tag).is_some()
    }

    /// Script table for `tag`, falling back to DFLT / dflt / latn.
    fn script(&self, tag: Tag) -> Option<usize> {
        self.script_exact(tag)
            .or_else(|| self.script_exact(*b"DFLT"))
            .or_else(|| self.script_exact(*b"dflt"))
            .or_else(|| self.script_exact(*b"latn"))
    }

    /// Feature indices of the default LangSys of `script` (+ required feature).
    fn feature_indices(&self, script: usize) -> Vec<u16> {
        let d = self.d;
        let ls = u16_at(d, script) as usize;
        let mut out = Vec::new();
        if ls == 0 {
            return out;
        }
        let ls = script + ls;
        let req = u16_at(d, ls + 2);
        if req != 0xFFFF {
            out.push(req);
        }
        let n = u16_at(d, ls + 4) as usize;
        for i in 0..n.min(1024) {
            out.push(u16_at(d, ls + 6 + i * 2));
        }
        out
    }

    /// Lookups (index, combined mask) enabled by `features` for `script`,
    /// sorted by lookup index (the order they must be applied in).
    pub fn lookups_for(&self, script: Tag, features: &[(Tag, u32)]) -> Vec<(u16, u32)> {
        let mut out: Vec<(u16, u32)> = Vec::new();
        let Some(s) = self.script(script) else {
            return out;
        };
        let d = self.d;
        let fcount = u16_at(d, self.features);
        for fi in self.feature_indices(s) {
            if fi >= fcount {
                continue;
            }
            let r = self.features + 2 + fi as usize * 6;
            let Some(tag) = d.get(r..r + 4) else { continue };
            let Some(&(_, mask)) = features.iter().find(|(t, _)| &t[..] == tag) else {
                continue;
            };
            let f = self.features + u16_at(d, r + 4) as usize;
            let n = u16_at(d, f + 2) as usize;
            for k in 0..n.min(1024) {
                let li = u16_at(d, f + 4 + k * 2);
                match out.iter_mut().find(|(l, _)| *l == li) {
                    Some(e) => e.1 |= mask,
                    None => out.push((li, mask)),
                }
            }
        }
        out.sort_by_key(|e| e.0);
        out
    }

    /// Does `script` enable feature `tag` at all?
    pub fn has_feature(&self, script: Tag, tag: Tag) -> bool {
        !self.lookups_for(script, &[(tag, 1)]).is_empty()
    }

    fn lookup(&self, li: u16, ext_type: u16) -> Option<Lookup> {
        let d = self.d;
        if li >= u16_at(d, self.lookups) {
            return None;
        }
        let l = self.lookups + u16_at(d, self.lookups + 2 + li as usize * 2) as usize;
        let mut ty = u16_at(d, l);
        let flag = u16_at(d, l + 2);
        let n = u16_at(d, l + 4) as usize;
        let mark_set = if flag & 0x10 != 0 { u16_at(d, l + 6 + n * 2) } else { 0 };
        let mut subs = Vec::with_capacity(n);
        let is_ext = ty == ext_type;
        for k in 0..n.min(256) {
            let st = l + u16_at(d, l + 6 + k * 2) as usize;
            if is_ext {
                // Extension: format, extensionLookupType, offset32.
                ty = u16_at(d, st + 2);
                subs.push(st + u32_at(d, st + 4) as usize);
            } else {
                subs.push(st);
            }
        }
        Some(Lookup { ty, flag, mark_set, subs })
    }
}

/// Matching mode for context rule items.
#[derive(Clone, Copy)]
enum Items {
    Glyphs,          // values are glyph ids
    Classes(usize),  // values are classes in this ClassDef
    Coverages(usize), // values are Coverage offsets relative to this base
}

/// The shaping buffer plus the tables to run lookups from.
pub struct Buffer<'a> {
    pub gdef: Gdef<'a>,
    pub info: Vec<GlyphInfo>,
    pub pos: Vec<GlyphPos>,
}

const MAX_NEST: u32 = 6;
const MAX_OPS: usize = 1 << 16;

impl<'a> Buffer<'a> {
    pub fn new(gdef: Gdef<'a>, info: Vec<GlyphInfo>) -> Buffer<'a> {
        Buffer { gdef, info, pos: Vec::new() }
    }

    #[inline]
    fn skip(&self, flag: u16, mark_set: u16, i: usize) -> bool {
        let g = &self.info[i];
        match g.class {
            CLASS_BASE => flag & 2 != 0,
            CLASS_LIGATURE => flag & 4 != 0,
            CLASS_MARK => {
                if flag & 8 != 0 {
                    true
                } else if flag & 0x10 != 0 {
                    !self.gdef.in_mark_set(mark_set, g.gid)
                } else if flag & 0xFF00 != 0 {
                    self.gdef.mark_attach_class(g.gid) != flag >> 8
                } else {
                    false
                }
            }
            _ => false,
        }
    }

    fn next_unskipped(&self, from: usize, flag: u16, ms: u16) -> Option<usize> {
        (from..self.info.len()).find(|&j| !self.skip(flag, ms, j))
    }
    fn prev_unskipped(&self, before: usize, flag: u16, ms: u16) -> Option<usize> {
        (0..before).rev().find(|&j| !self.skip(flag, ms, j))
    }

    #[inline]
    fn class_after(&self, gid: u32, fallback: u8) -> u8 {
        if self.gdef.has_classes() {
            self.gdef.glyph_class(gid)
        } else {
            fallback
        }
    }

    // ── GSUB ────────────────────────────────────────────────────────────────

    /// Run GSUB `lookups` (from [`Layout::lookups_for`]) over the buffer.
    pub fn substitute(&mut self, gsub: &Layout, lookups: &[(u16, u32)]) {
        for &(li, mask) in lookups {
            let Some(lk) = gsub.lookup(li, 7) else { continue };
            let mut i = 0;
            let mut ops = 0;
            while i < self.info.len() && ops < MAX_OPS {
                ops += 1;
                if self.info[i].mask & mask == 0 || self.skip(lk.flag, lk.mark_set, i) {
                    i += 1;
                    continue;
                }
                i = match self.subst_at(gsub, &lk, i, 0) {
                    Some(next) => next.max(i + 1),
                    None => i + 1,
                };
            }
        }
    }

    /// Try every subtable of `lk` at `i`; on success return the next index.
    fn subst_at(&mut self, t: &Layout, lk: &Lookup, i: usize, depth: u32) -> Option<usize> {
        let d = t.d;
        for &st in &lk.subs {
            let fmt = u16_at(d, st);
            let gid = self.info[i].gid;
            match lk.ty {
                1 => {
                    let Some(ci) = coverage(d, st + u16_at(d, st + 2) as usize, gid) else { continue };
                    let ng = match fmt {
                        1 => (gid as u16).wrapping_add(u16_at(d, st + 4)) as u32,
                        2 => {
                            if ci >= u16_at(d, st + 4) {
                                continue;
                            }
                            u16_at(d, st + 6 + ci as usize * 2) as u32
                        }
                        _ => continue,
                    };
                    self.info[i].gid = ng;
                    let c = self.info[i].class;
                    self.info[i].class = self.class_after(ng, c);
                    return Some(i + 1);
                }
                2 => {
                    let Some(ci) = coverage(d, st + u16_at(d, st + 2) as usize, gid) else { continue };
                    if fmt != 1 || ci >= u16_at(d, st + 4) {
                        continue;
                    }
                    let seq = st + u16_at(d, st + 6 + ci as usize * 2) as usize;
                    let n = u16_at(d, seq) as usize;
                    let tmpl = self.info[i];
                    let mut repl = Vec::with_capacity(n);
                    for k in 0..n.min(64) {
                        let g = u16_at(d, seq + 2 + k * 2) as u32;
                        repl.push(GlyphInfo { gid: g, class: self.class_after(g, tmpl.class), ..tmpl });
                    }
                    let m = repl.len();
                    self.info.splice(i..i + 1, repl);
                    return Some(i + m);
                }
                4 => {
                    let Some(ci) = coverage(d, st + u16_at(d, st + 2) as usize, gid) else { continue };
                    if fmt != 1 || ci >= u16_at(d, st + 4) {
                        continue;
                    }
                    let set = st + u16_at(d, st + 6 + ci as usize * 2) as usize;
                    let nlig = u16_at(d, set) as usize;
                    for k in 0..nlig.min(512) {
                        let lig = set + u16_at(d, set + 2 + k * 2) as usize;
                        let lg = u16_at(d, lig) as u32;
                        let comps = u16_at(d, lig + 2) as usize;
                        if comps == 0 || comps > 16 {
                            continue;
                        }
                        let mut at = Vec::with_capacity(comps);
                        at.push(i);
                        let mut ok = true;
                        for c in 1..comps {
                            let want = u16_at(d, lig + 4 + (c - 1) * 2) as u32;
                            match self.next_unskipped(at[c - 1] + 1, lk.flag, lk.mark_set) {
                                Some(j) if self.info[j].gid == want => at.push(j),
                                _ => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if !ok {
                            continue;
                        }
                        // Marks skipped between components remember which
                        // component they follow (for mark-to-ligature).
                        for c in 0..comps - 1 {
                            for j in at[c] + 1..at[c + 1] {
                                if self.info[j].class == CLASS_MARK {
                                    self.info[j].lig_comp = (c + 1) as u8;
                                }
                            }
                        }
                        self.info[i].gid = lg;
                        self.info[i].class = self.class_after(lg, CLASS_LIGATURE);
                        self.info[i].lig_comp = comps as u8;
                        for &j in at[1..].iter().rev() {
                            self.info.remove(j);
                        }
                        return Some(i + 1);
                    }
                }
                5 | 6 => {
                    if let Some(next) = self.context_at(t, lk, st, lk.ty == 6, i, depth, false) {
                        return Some(next);
                    }
                }
                _ => {}
            }
        }
        None
    }

    // ── Context / chained context (shared by GSUB 5/6 and GPOS 7/8) ─────────

    /// Match `count` items starting AFTER glyph `start` (forward) or BEFORE it
    /// (backward). Returns the matched glyph indices.
    #[allow(clippy::too_many_arguments)]
    fn match_items(
        &self,
        d: &[u8],
        items_at: usize,
        count: usize,
        kind: Items,
        start: usize,
        forward: bool,
        flag: u16,
        ms: u16,
    ) -> Option<Vec<usize>> {
        let mut out = Vec::with_capacity(count);
        let mut cur = start;
        for k in 0..count {
            let j = if forward {
                self.next_unskipped(cur + 1, flag, ms)?
            } else {
                self.prev_unskipped(cur, flag, ms)?
            };
            let v = u16_at(d, items_at + k * 2);
            let g = self.info[j].gid;
            let ok = match kind {
                Items::Glyphs => g == v as u32,
                Items::Classes(cd) => class_def(d, cd, g) == v,
                Items::Coverages(base) => coverage(d, base + v as usize, g).is_some(),
            };
            if !ok {
                return None;
            }
            out.push(j);
            cur = j;
        }
        Some(out)
    }

    /// Context (chain = false) / chained context (chain = true) subtable at
    /// `st`, glyph `i`. Applies nested lookups; returns the next index.
    #[allow(clippy::too_many_arguments)]
    fn context_at(&mut self, t: &Layout, lk: &Lookup, st: usize, chain: bool, i: usize, depth: u32, gpos: bool) -> Option<usize> {
        let d = t.d;
        let fmt = u16_at(d, st);
        let gid = self.info[i].gid;
        let (flag, ms) = (lk.flag, lk.mark_set);
        // Each candidate rule: (backtrack, input, lookahead, records) as
        // (items offset, count, kind); input excludes the first glyph except
        // in format 3.
        let mut rules: Vec<[(usize, usize, Items); 3]> = Vec::new();
        let mut recs: Vec<(usize, usize)> = Vec::new(); // (records offset, count)
        match fmt {
            1 | 2 => {
                let cov = st + u16_at(d, st + 2) as usize;
                let Some(ci) = coverage(d, cov, gid) else { return None };
                let (set_idx, kinds, sets_at) = if fmt == 1 {
                    (ci as usize, [Items::Glyphs; 3], st + 4)
                } else if chain {
                    let bt = st + u16_at(d, st + 4) as usize;
                    let inp = st + u16_at(d, st + 6) as usize;
                    let la = st + u16_at(d, st + 8) as usize;
                    (
                        class_def(d, inp, gid) as usize,
                        [Items::Classes(bt), Items::Classes(inp), Items::Classes(la)],
                        st + 10,
                    )
                } else {
                    let cd = st + u16_at(d, st + 4) as usize;
                    (class_def(d, cd, gid) as usize, [Items::Classes(cd); 3], st + 6)
                };
                if set_idx >= u16_at(d, sets_at) as usize {
                    return None;
                }
                let so = u16_at(d, sets_at + 2 + set_idx * 2) as usize;
                if so == 0 {
                    return None;
                }
                let set = st + so;
                let nr = u16_at(d, set) as usize;
                for r in 0..nr.min(512) {
                    let rule = set + u16_at(d, set + 2 + r * 2) as usize;
                    if chain {
                        let bc = u16_at(d, rule) as usize;
                        let ic_at = rule + 2 + bc * 2;
                        let ic = (u16_at(d, ic_at) as usize).max(1);
                        let lc_at = ic_at + 2 + (ic - 1) * 2;
                        let lc = u16_at(d, lc_at) as usize;
                        let sc_at = lc_at + 2 + lc * 2;
                        rules.push([(rule + 2, bc, kinds[0]), (ic_at + 2, ic - 1, kinds[1]), (lc_at + 2, lc, kinds[2])]);
                        recs.push((sc_at + 2, u16_at(d, sc_at) as usize));
                    } else {
                        let ic = (u16_at(d, rule) as usize).max(1);
                        let sc = u16_at(d, rule + 2) as usize;
                        rules.push([(0, 0, kinds[0]), (rule + 4, ic - 1, kinds[1]), (0, 0, kinds[2])]);
                        recs.push((rule + 4 + (ic - 1) * 2, sc));
                    }
                }
            }
            3 => {
                if chain {
                    let bc = u16_at(d, st + 2) as usize;
                    let ic_at = st + 4 + bc * 2;
                    let ic = u16_at(d, ic_at) as usize;
                    if ic == 0 {
                        return None;
                    }
                    if coverage(d, st + u16_at(d, ic_at + 2) as usize, gid).is_none() {
                        return None;
                    }
                    let lc_at = ic_at + 2 + ic * 2;
                    let lc = u16_at(d, lc_at) as usize;
                    let sc_at = lc_at + 2 + lc * 2;
                    rules.push([
                        (st + 4, bc, Items::Coverages(st)),
                        (ic_at + 4, ic - 1, Items::Coverages(st)),
                        (lc_at + 2, lc, Items::Coverages(st)),
                    ]);
                    recs.push((sc_at + 2, u16_at(d, sc_at) as usize));
                } else {
                    let ic = u16_at(d, st + 2) as usize;
                    let sc = u16_at(d, st + 4) as usize;
                    if ic == 0 || coverage(d, st + u16_at(d, st + 6) as usize, gid).is_none() {
                        return None;
                    }
                    rules.push([(0, 0, Items::Glyphs), (st + 8, ic - 1, Items::Coverages(st)), (0, 0, Items::Glyphs)]);
                    recs.push((st + 6 + ic * 2, sc));
                }
            }
            _ => return None,
        }

        for (rule, &(rec_at, rec_n)) in rules.iter().zip(recs.iter()) {
            let [bt, inp, la] = *rule;
            let Some(mut input) = self.match_items(d, inp.0, inp.1, inp.2, i, true, flag, ms) else { continue };
            input.insert(0, i);
            let last = *input.last().unwrap();
            if self.match_items(d, bt.0, bt.1, bt.2, i, false, flag, ms).is_none() {
                continue;
            }
            if self.match_items(d, la.0, la.1, la.2, last, true, flag, ms).is_none() {
                continue;
            }
            // Apply nested lookups.
            let mut end = last + 1;
            if depth < MAX_NEST {
                for r in 0..rec_n.min(64) {
                    let seq = u16_at(d, rec_at + r * 4) as usize;
                    let nli = u16_at(d, rec_at + r * 4 + 2);
                    if seq >= input.len() {
                        continue;
                    }
                    let at = input[seq];
                    if at >= self.info.len() {
                        continue;
                    }
                    let Some(nl) = t.lookup(nli, if gpos { 9 } else { 7 }) else { continue };
                    let before = self.info.len();
                    if gpos {
                        self.pos_at(t, &nl, at, depth + 1);
                    } else {
                        self.subst_at(t, &nl, at, depth + 1);
                    }
                    let delta = self.info.len() as isize - before as isize;
                    if delta != 0 {
                        for p in input.iter_mut() {
                            if *p > at {
                                *p = (*p as isize + delta).max(at as isize) as usize;
                            }
                        }
                        end = (end as isize + delta).max(at as isize + 1) as usize;
                    }
                }
            }
            return Some(end.min(self.info.len()).max(i + 1));
        }
        None
    }

    // ── GPOS ────────────────────────────────────────────────────────────────

    /// Initialise positions from advances (font units). Call before `position`.
    pub fn init_positions(&mut self, advance: impl Fn(u32) -> i32) {
        self.pos = self
            .info
            .iter()
            .map(|g| GlyphPos { x_advance: advance(g.gid), attach: -1, ..GlyphPos::default() })
            .collect();
    }

    /// Run GPOS `lookups` over the buffer (positions must be initialised).
    pub fn position(&mut self, gpos: &Layout, lookups: &[(u16, u32)]) {
        if self.pos.len() != self.info.len() {
            return;
        }
        for &(li, mask) in lookups {
            let Some(lk) = gpos.lookup(li, 9) else { continue };
            let mut i = 0;
            let mut ops = 0;
            while i < self.info.len() && ops < MAX_OPS {
                ops += 1;
                if self.info[i].mask & mask == 0 || self.skip(lk.flag, lk.mark_set, i) {
                    i += 1;
                    continue;
                }
                i = match self.pos_at(gpos, &lk, i, 0) {
                    Some(next) => next.max(i + 1),
                    None => i + 1,
                };
            }
        }
    }

    fn value_record(d: &[u8], at: usize, fmt: u16) -> ([i32; 4], usize) {
        let mut v = [0i32; 4]; // x placement, y placement, x advance, y advance
        let mut o = at;
        for (bit, slot) in [(1u16, 0usize), (2, 1), (4, 2), (8, 3)] {
            if fmt & bit != 0 {
                v[slot] = i16_at(d, o) as i32;
                o += 2;
            }
        }
        // Device / variation table offsets (ignored).
        o += ((fmt >> 4) & 0xF).count_ones() as usize * 2;
        (v, o - at)
    }

    fn apply_value(&mut self, i: usize, v: [i32; 4]) {
        let p = &mut self.pos[i];
        p.x_offset += v[0];
        p.y_offset += v[1];
        p.x_advance += v[2];
        p.y_advance += v[3];
    }

    fn anchor(d: &[u8], at: usize) -> (i32, i32) {
        (i16_at(d, at + 2) as i32, i16_at(d, at + 4) as i32)
    }

    /// Previous non-mark glyph (the attachment base for mark-to-base/lig).
    fn prev_base(&self, i: usize) -> Option<usize> {
        (0..i).rev().find(|&j| self.info[j].class != CLASS_MARK)
    }

    fn attach(&mut self, mark: usize, base: usize, base_anchor: (i32, i32), mark_anchor: (i32, i32)) {
        let p = &mut self.pos[mark];
        p.x_offset = base_anchor.0 - mark_anchor.0;
        p.y_offset = base_anchor.1 - mark_anchor.1;
        p.x_advance = 0;
        p.y_advance = 0;
        p.attach = base as i32;
    }

    fn pos_at(&mut self, t: &Layout, lk: &Lookup, i: usize, depth: u32) -> Option<usize> {
        let d = t.d;
        for &st in &lk.subs {
            let fmt = u16_at(d, st);
            let gid = self.info[i].gid;
            match lk.ty {
                1 => {
                    let Some(ci) = coverage(d, st + u16_at(d, st + 2) as usize, gid) else { continue };
                    let vf = u16_at(d, st + 4);
                    let v = match fmt {
                        1 => Self::value_record(d, st + 6, vf).0,
                        2 => {
                            if ci >= u16_at(d, st + 6) {
                                continue;
                            }
                            let size = Self::value_record(d, st + 8, vf).1;
                            Self::value_record(d, st + 8 + ci as usize * size, vf).0
                        }
                        _ => continue,
                    };
                    self.apply_value(i, v);
                    return Some(i + 1);
                }
                2 => {
                    let Some(ci) = coverage(d, st + u16_at(d, st + 2) as usize, gid) else { continue };
                    let Some(j) = self.next_unskipped(i + 1, lk.flag, lk.mark_set) else { continue };
                    let (vf1, vf2) = (u16_at(d, st + 4), u16_at(d, st + 6));
                    let s1 = Self::value_record(d, 0, vf1).1;
                    let s2 = Self::value_record(d, 0, vf2).1;
                    let g2 = self.info[j].gid;
                    let found = match fmt {
                        1 => {
                            if ci >= u16_at(d, st + 8) {
                                continue;
                            }
                            let set = st + u16_at(d, st + 10 + ci as usize * 2) as usize;
                            let n = u16_at(d, set) as usize;
                            let rec = 2 + s1 + s2;
                            let (mut lo, mut hi) = (0usize, n);
                            let mut hit = None;
                            while lo < hi {
                                let mid = (lo + hi) / 2;
                                let r = set + 2 + mid * rec;
                                let sg = u16_at(d, r) as u32;
                                if sg == g2 {
                                    hit = Some(r + 2);
                                    break;
                                } else if sg < g2 {
                                    lo = mid + 1;
                                } else {
                                    hi = mid;
                                }
                            }
                            hit
                        }
                        2 => {
                            let cd1 = st + u16_at(d, st + 8) as usize;
                            let cd2 = st + u16_at(d, st + 10) as usize;
                            let (n1, n2) = (u16_at(d, st + 12), u16_at(d, st + 14));
                            let (c1, c2) = (class_def(d, cd1, gid), class_def(d, cd2, g2));
                            if c1 >= n1 || c2 >= n2 {
                                continue;
                            }
                            Some(st + 16 + (c1 as usize * n2 as usize + c2 as usize) * (s1 + s2))
                        }
                        _ => None,
                    };
                    let Some(r) = found else { continue };
                    let v1 = Self::value_record(d, r, vf1).0;
                    let v2 = Self::value_record(d, r + s1, vf2).0;
                    self.apply_value(i, v1);
                    self.apply_value(j, v2);
                    return Some(if vf2 != 0 { j + 1 } else { j });
                }
                4 | 5 => {
                    if fmt != 1 {
                        continue;
                    }
                    let Some(mi) = coverage(d, st + u16_at(d, st + 2) as usize, gid) else { continue };
                    let Some(j) = self.prev_base(i) else { continue };
                    let Some(bi) = coverage(d, st + u16_at(d, st + 4) as usize, self.info[j].gid) else { continue };
                    let ncls = u16_at(d, st + 6) as usize;
                    let ma = st + u16_at(d, st + 8) as usize;
                    let ba = st + u16_at(d, st + 10) as usize;
                    if mi >= u16_at(d, ma) {
                        continue;
                    }
                    let mclass = u16_at(d, ma + 2 + mi as usize * 4) as usize;
                    let manchor = ma + u16_at(d, ma + 2 + mi as usize * 4 + 2) as usize;
                    if mclass >= ncls || bi >= u16_at(d, ba) {
                        continue;
                    }
                    let banchor_off = if lk.ty == 4 {
                        let o = u16_at(d, ba + 2 + (bi as usize * ncls + mclass) * 2) as usize;
                        if o == 0 { 0 } else { ba + o }
                    } else {
                        let la = ba + u16_at(d, ba + 2 + bi as usize * 2) as usize;
                        let comps = u16_at(d, la) as usize;
                        if comps == 0 {
                            continue;
                        }
                        let lc = self.info[i].lig_comp as usize;
                        let comp = if lc >= 1 && lc <= comps { lc - 1 } else { comps - 1 };
                        let o = u16_at(d, la + 2 + (comp * ncls + mclass) * 2) as usize;
                        if o == 0 { 0 } else { la + o }
                    };
                    if banchor_off == 0 {
                        continue;
                    }
                    let (b, m) = (Self::anchor(d, banchor_off), Self::anchor(d, manchor));
                    self.attach(i, j, b, m);
                    return Some(i + 1);
                }
                6 => {
                    if fmt != 1 {
                        continue;
                    }
                    let Some(mi) = coverage(d, st + u16_at(d, st + 2) as usize, gid) else { continue };
                    let Some(j) = self.prev_unskipped(i, lk.flag, lk.mark_set) else { continue };
                    if self.info[j].class != CLASS_MARK {
                        continue;
                    }
                    let Some(bi) = coverage(d, st + u16_at(d, st + 4) as usize, self.info[j].gid) else { continue };
                    let ncls = u16_at(d, st + 6) as usize;
                    let ma = st + u16_at(d, st + 8) as usize;
                    let ba = st + u16_at(d, st + 10) as usize;
                    if mi >= u16_at(d, ma) || bi >= u16_at(d, ba) {
                        continue;
                    }
                    let mclass = u16_at(d, ma + 2 + mi as usize * 4) as usize;
                    let manchor = ma + u16_at(d, ma + 2 + mi as usize * 4 + 2) as usize;
                    if mclass >= ncls {
                        continue;
                    }
                    let o = u16_at(d, ba + 2 + (bi as usize * ncls + mclass) * 2) as usize;
                    if o == 0 {
                        continue;
                    }
                    let (b, m) = (Self::anchor(d, ba + o), Self::anchor(d, manchor));
                    self.attach(i, j, b, m);
                    return Some(i + 1);
                }
                7 | 8 => {
                    if let Some(next) = self.context_at(t, lk, st, lk.ty == 8, i, depth, true) {
                        return Some(next);
                    }
                }
                _ => {}
            }
        }
        None
    }
}

/// Build a tag from a string literal.
pub const fn tag(s: &[u8; 4]) -> Tag {
    *s
}
