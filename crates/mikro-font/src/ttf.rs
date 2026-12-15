//! Minimal TrueType (`.ttf`) loader + anti-aliased outline rasterizer.
//!
//! Parses the tables needed for text (`head`, `maxp`, `cmap` fmt 4/12, `loca`,
//! `glyf`, `hhea`, `hmtx`), extracts quadratic glyph outlines (simple +
//! composite), flattens the curves, and rasterizes a glyph to an 8-bit coverage
//! bitmap at a requested pixel height via 2×2 supersampled non-zero-winding fill
//! (non-zero, so overlapping composite components — common in Arabic fonts —
//! don't punch holes; identical to even-odd for non-overlapping outlines).
//! Rasterized glyphs are cached (the runtime allocator never frees), so repeated
//! UI text is cheap after the first frame.
//!
//! This is real-world vector font support: drop any `.ttf` into `gui/assets/`,
//! `Ttf::load(bytes)`, and `Canvas::set_ttf`. Untested against a specific font in
//! this environment — verify rendering once a font asset is added.

#![allow(dead_code)]

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

// Bounds-safe big-endian readers: return 0 past the end of the buffer so a
// malformed/truncated table can never panic the compositor.
#[inline]
fn be16(d: &[u8], o: usize) -> u16 {
    if o + 2 > d.len() {
        return 0;
    }
    ((d[o] as u16) << 8) | d[o + 1] as u16
}
#[inline]
fn bei16(d: &[u8], o: usize) -> i16 {
    be16(d, o) as i16
}
#[inline]
fn be32(d: &[u8], o: usize) -> u32 {
    if o + 4 > d.len() {
        return 0;
    }
    ((d[o] as u32) << 24) | ((d[o + 1] as u32) << 16) | ((d[o + 2] as u32) << 8) | d[o + 3] as u32
}
#[inline]
fn byte_at(d: &[u8], o: usize) -> u8 {
    if o < d.len() {
        d[o]
    } else {
        0
    }
}

// no_std f32 has no floor/ceil/round (those live in std/libm) — provide them.
#[inline]
fn ffloor(x: f32) -> f32 {
    let i = x as i32 as f32;
    if i > x { i - 1.0 } else { i }
}
#[inline]
fn fceil(x: f32) -> f32 {
    let i = x as i32 as f32;
    if i < x { i + 1.0 } else { i }
}
#[inline]
fn fround(x: f32) -> f32 {
    ffloor(x + 0.5)
}

#[derive(Clone, Copy)]
struct Pt {
    x: f32,
    y: f32,
    on: bool,
}

/// A rasterized glyph: `w`×`h` coverage plus placement relative to the pen.
pub struct RasterGlyph {
    pub w: u32,
    pub h: u32,
    pub left: i32,      // x offset from pen to bitmap left
    pub top: i32,       // y offset from baseline up to bitmap top
    pub advance: i32,   // pen advance in pixels (rounded — for quick measuring)
    pub advance_f: f32, // exact pen advance in pixels (sub-pixel, for even spacing)
    pub cov: Vec<u8>,   // w*h coverage, 0..255
}

pub struct Ttf {
    data: Vec<u8>, // owns the font bytes (loaded from /etc/system/assets at runtime)
    units_per_em: f32,
    num_glyphs: u32,
    loca: Vec<u32>,
    glyf: usize,
    cmap4: usize,  // format-4 subtable offset (0 = none)
    cmap12: usize, // format-12 subtable offset (0 = none) — preferred when present
    hmtx: usize,
    num_hmetrics: u32,
    pub ascent: i32,
    pub descent: i32,
    cache: BTreeMap<(u32, u32), RasterGlyph>, // (codepoint, px) -> glyph
    gcache: BTreeMap<(u32, u32), RasterGlyph>, // (glyph id, px) -> glyph (shaped text)
    // OpenType layout / naming tables as (offset, length); (0, 0) = absent.
    gsub: (usize, usize),
    gpos: (usize, usize),
    gdef: (usize, usize),
    name: (usize, usize),
}

impl Ttf {
    pub fn load(bytes: &[u8]) -> Option<Ttf> {
        Self::load_owned(bytes.to_vec())
    }

    /// Like [`Ttf::load`], but takes ownership of the font bytes (no copy) —
    /// e.g. straight from `sys::read_file_all`.
    pub fn load_owned(bytes: Vec<u8>) -> Option<Ttf> {
        let d = &bytes[..];
        if d.len() < 12 {
            return None;
        }
        let ver = be32(d, 0);
        if ver != 0x0001_0000 && ver != 0x7472_7565 {
            return None; // not TrueType outlines (OTTO/CFF unsupported)
        }
        let num_tables = be16(d, 4) as usize;
        let (mut head, mut maxp, mut loca_o, mut glyf, mut cmap, mut hhea, mut hmtx) = (0, 0, 0, 0, 0, 0, 0);
        let (mut gsub, mut gpos, mut gdef, mut name) = ((0, 0), (0, 0), (0, 0), (0, 0));
        for i in 0..num_tables {
            let o = 12 + i * 16;
            if o + 16 > d.len() {
                return None;
            }
            let tag = &d[o..o + 4];
            let off = be32(d, o + 8) as usize;
            let len = be32(d, o + 12) as usize;
            // Optional tables are only recorded when they lie fully in the file.
            let span = if off.checked_add(len).map(|e| e <= d.len()).unwrap_or(false) { (off, len) } else { (0, 0) };
            match tag {
                b"GSUB" => gsub = span,
                b"GPOS" => gpos = span,
                b"GDEF" => gdef = span,
                b"name" => name = span,
                b"head" => head = off,
                b"maxp" => maxp = off,
                b"loca" => loca_o = off,
                b"glyf" => glyf = off,
                b"cmap" => cmap = off,
                b"hhea" => hhea = off,
                b"hmtx" => hmtx = off,
                _ => {}
            }
        }
        if head == 0 || maxp == 0 || loca_o == 0 || glyf == 0 || cmap == 0 || hhea == 0 || hmtx == 0 {
            return None;
        }
        let units_per_em = be16(d, head + 18) as f32;
        let loc_fmt = bei16(d, head + 50);
        let num_glyphs = be16(d, maxp + 4) as u32;
        let ascent = bei16(d, hhea + 4) as i32;
        let descent = bei16(d, hhea + 6) as i32;
        let num_hmetrics = be16(d, hhea + 34) as u32;

        // loca: glyph offsets (num_glyphs + 1 entries).
        let mut loca = Vec::with_capacity(num_glyphs as usize + 1);
        for i in 0..=num_glyphs as usize {
            let v = if loc_fmt == 0 {
                be16(d, loca_o + i * 2) as u32 * 2
            } else {
                be32(d, loca_o + i * 4)
            };
            loca.push(v);
        }

        // cmap: pick a Unicode format-12 (full repertoire) and/or format-4 (BMP)
        // subtable. Format 12 wins lookups when present; format 4 is the fallback.
        let mut cmap4 = 0usize;
        let mut cmap12 = 0usize;
        let nt = be16(d, cmap + 2) as usize;
        for i in 0..nt {
            let o = cmap + 4 + i * 8;
            let plat = be16(d, o);
            let enc = be16(d, o + 2);
            let sub = cmap + be32(d, o + 4) as usize;
            if sub + 2 > d.len() {
                continue;
            }
            let unicode = plat == 0 || (plat == 3 && (enc == 0 || enc == 1 || enc == 10));
            if !unicode {
                continue;
            }
            match be16(d, sub) {
                4 if cmap4 == 0 => cmap4 = sub,
                12 if cmap12 == 0 => cmap12 = sub,
                _ => {}
            }
        }
        if cmap4 == 0 && cmap12 == 0 {
            return None;
        }

        Some(Ttf {
            data: bytes,
            units_per_em: if units_per_em == 0.0 { 1000.0 } else { units_per_em },
            num_glyphs,
            loca,
            glyf,
            cmap4,
            cmap12,
            hmtx,
            num_hmetrics,
            ascent,
            descent,
            cache: BTreeMap::new(),
            gcache: BTreeMap::new(),
            gsub,
            gpos,
            gdef,
            name,
        })
    }

    #[inline]
    fn span(&self, t: (usize, usize)) -> Option<&[u8]> {
        if t.1 == 0 {
            None
        } else {
            self.data.get(t.0..t.0 + t.1)
        }
    }

    /// The raw `GSUB` table, if the font has one.
    pub fn gsub(&self) -> Option<&[u8]> {
        self.span(self.gsub)
    }
    /// The raw `GPOS` table, if the font has one.
    pub fn gpos(&self) -> Option<&[u8]> {
        self.span(self.gpos)
    }
    /// The raw `GDEF` table, if the font has one.
    pub fn gdef(&self) -> Option<&[u8]> {
        self.span(self.gdef)
    }
    /// The raw `name` table, if the font has one.
    pub fn name_table(&self) -> Option<&[u8]> {
        self.span(self.name)
    }

    /// Font design units per em (the scale of every metric and outline).
    #[inline]
    pub fn units_per_em(&self) -> f32 {
        self.units_per_em
    }

    /// Number of glyphs in the font.
    #[inline]
    pub fn num_glyphs(&self) -> u32 {
        self.num_glyphs
    }

    /// A stable identity for this face (address of its owned bytes) — used to
    /// key layout caches that must not mix faces.
    #[inline]
    pub fn id(&self) -> usize {
        self.data.as_ptr() as usize
    }

    /// (family, subfamily) from the `name` table (see [`crate::names`]).
    pub fn family_style(&self) -> (alloc::string::String, alloc::string::String) {
        crate::names::family_style(self.name_table().unwrap_or(&[]))
    }

    /// Map a codepoint to a glyph id (0 = no glyph / `.notdef`).
    pub fn glyph_index(&self, ch: u32) -> u32 {
        if self.cmap12 != 0 {
            return self.glyph_index12(ch);
        }
        self.glyph_index4(ch)
    }

    /// True if the font's cmap maps `ch` to a real glyph (not `.notdef`).
    #[inline]
    pub fn has_glyph(&self, ch: u32) -> bool {
        self.glyph_index(ch) != 0
    }

    /// Format-12 lookup: binary search the sequential map groups.
    fn glyph_index12(&self, ch: u32) -> u32 {
        let d = &self.data;
        let c = self.cmap12;
        let n = be32(d, c + 12) as usize;
        let groups = c + 16;
        // Clamp the group count to what's actually in the buffer.
        let n = n.min(d.len().saturating_sub(groups) / 12);
        let (mut lo, mut hi) = (0usize, n);
        while lo < hi {
            let mid = (lo + hi) / 2;
            let g = groups + mid * 12;
            let start = be32(d, g);
            let end = be32(d, g + 4);
            if ch < start {
                hi = mid;
            } else if ch > end {
                lo = mid + 1;
            } else {
                let gid = be32(d, g + 8).wrapping_add(ch - start);
                return if gid < self.num_glyphs { gid } else { 0 };
            }
        }
        0
    }

    /// Format-4 (BMP) lookup.
    fn glyph_index4(&self, ch: u32) -> u32 {
        let d = &self.data;
        let c = self.cmap4;
        if c == 0 || ch > 0xffff {
            return 0;
        }
        let ch = ch as u16;
        let seg2 = be16(d, c + 6) as usize;
        let end = c + 14;
        let start = end + seg2 + 2;
        let delta = start + seg2;
        let range = delta + seg2;
        let seg_count = seg2 / 2;
        for i in 0..seg_count {
            let end_code = be16(d, end + i * 2);
            if ch <= end_code {
                let start_code = be16(d, start + i * 2);
                if ch < start_code {
                    return 0;
                }
                let id_delta = be16(d, delta + i * 2);
                let id_range = be16(d, range + i * 2) as usize;
                if id_range == 0 {
                    return (ch.wrapping_add(id_delta)) as u32;
                }
                let addr = range + i * 2 + id_range + (ch - start_code) as usize * 2;
                if addr + 2 > d.len() {
                    return 0;
                }
                let g = be16(d, addr);
                if g == 0 {
                    return 0;
                }
                return (g.wrapping_add(id_delta)) as u32;
            }
        }
        0
    }

    /// Pixels from the top of an `px`-tall line down to the baseline.
    pub fn baseline_offset(&self, px: u32) -> i32 {
        fround(self.ascent as f32 * px as f32 / self.units_per_em) as i32
    }

    /// Horizontal advance of glyph `gid` in font units.
    pub fn advance_units(&self, gid: u32) -> i32 {
        let n = self.num_hmetrics;
        let idx = if gid < n { gid } else { n.saturating_sub(1) };
        be16(&self.data, self.hmtx + idx as usize * 4) as i32
    }

    /// Append a glyph's contours (in font units) to `out`. Handles simple and
    /// composite glyphs (composite: translation offsets only — the common case).
    fn collect_contours(&self, gid: u32, out: &mut Vec<Vec<Pt>>, dx: f32, dy: f32, depth: u32) {
        if depth > 5 || gid as usize + 1 >= self.loca.len() {
            return;
        }
        let d = &self.data;
        let start = self.glyf + self.loca[gid as usize] as usize;
        let end = self.glyf + self.loca[gid as usize + 1] as usize;
        if end <= start || end > d.len() {
            return; // empty glyph (e.g. space)
        }
        let nc = bei16(d, start);
        if nc < 0 {
            // Composite glyph.
            let mut o = start + 10;
            loop {
                if o + 4 > d.len() {
                    break;
                }
                let flags = be16(d, o);
                let comp_gid = be16(d, o + 2) as u32;
                o += 4;
                let (a1, a2) = if flags & 0x0001 != 0 {
                    let v = (bei16(d, o) as f32, bei16(d, o + 2) as f32);
                    o += 4;
                    v
                } else {
                    let v = (byte_at(d, o) as i8 as f32, byte_at(d, o + 1) as i8 as f32);
                    o += 2;
                    v
                };
                // Skip scale/2x2 data (we apply translation only).
                if flags & 0x0008 != 0 {
                    o += 2;
                } else if flags & 0x0040 != 0 {
                    o += 4;
                } else if flags & 0x0080 != 0 {
                    o += 8;
                }
                // ARGS_ARE_XY_VALUES → a1,a2 are offsets.
                let (ox, oy) = if flags & 0x0002 != 0 { (a1, a2) } else { (0.0, 0.0) };
                self.collect_contours(comp_gid, out, dx + ox, dy + oy, depth + 1);
                if flags & 0x0020 == 0 {
                    break; // no MORE_COMPONENTS
                }
            }
            return;
        }

        let nc = nc as usize;
        let mut ends = Vec::with_capacity(nc);
        for i in 0..nc {
            ends.push(be16(d, start + 10 + i * 2) as usize);
        }
        let n_pts = *ends.last().unwrap_or(&0) + 1;
        let instr_len = be16(d, start + 10 + nc * 2) as usize;
        let mut o = start + 10 + nc * 2 + 2 + instr_len;

        // Flags (run-length via repeat).
        let mut flags = Vec::with_capacity(n_pts);
        while flags.len() < n_pts {
            if o >= d.len() {
                return;
            }
            let f = byte_at(d, o);
            o += 1;
            flags.push(f);
            if f & 0x08 != 0 {
                if o >= d.len() {
                    return;
                }
                let r = byte_at(d, o);
                o += 1;
                for _ in 0..r {
                    if flags.len() < n_pts {
                        flags.push(f);
                    }
                }
            }
        }
        // X coords (delta-encoded).
        let mut xs = Vec::with_capacity(n_pts);
        let mut x = 0i32;
        for &f in &flags {
            if f & 0x02 != 0 {
                let v = byte_at(d, o) as i32;
                o += 1;
                x += if f & 0x10 != 0 { v } else { -v };
            } else if f & 0x10 == 0 {
                x += bei16(d, o) as i32;
                o += 2;
            }
            xs.push(x);
        }
        // Y coords.
        let mut ys = Vec::with_capacity(n_pts);
        let mut y = 0i32;
        for &f in &flags {
            if f & 0x04 != 0 {
                let v = byte_at(d, o) as i32;
                o += 1;
                y += if f & 0x20 != 0 { v } else { -v };
            } else if f & 0x20 == 0 {
                y += bei16(d, o) as i32;
                o += 2;
            }
            ys.push(y);
        }

        let mut s = 0usize;
        for &e in &ends {
            let mut c = Vec::new();
            for i in s..=e {
                if i >= xs.len() {
                    break;
                }
                c.push(Pt { x: xs[i] as f32 + dx, y: ys[i] as f32 + dy, on: flags[i] & 0x01 != 0 });
            }
            out.push(c);
            s = e + 1;
        }
    }

    /// Rasterize `ch` at `px` pixels tall (cached). Returns a coverage glyph.
    pub fn raster(&mut self, ch: u32, px: u32) -> Option<&RasterGlyph> {
        // O(log n) cache lookup (was a linear scan over every cached glyph, run
        // per glyph per frame — costly on text-dense screens like the terminal).
        if self.cache.contains_key(&(ch, px)) {
            return self.cache.get(&(ch, px));
        }
        let g = self.rasterize(ch, px)?;
        self.cache.insert((ch, px), g);
        self.cache.get(&(ch, px))
    }

    /// Rasterize glyph id `gid` at `px` pixels tall (cached) — the entry point
    /// for shaped text, where GSUB may have produced glyphs with no codepoint.
    pub fn raster_glyph(&mut self, gid: u32, px: u32) -> Option<&RasterGlyph> {
        if gid >= self.num_glyphs {
            return None;
        }
        if self.gcache.contains_key(&(gid, px)) {
            return self.gcache.get(&(gid, px));
        }
        let g = self.rasterize_gid(gid, px)?;
        self.gcache.insert((gid, px), g);
        self.gcache.get(&(gid, px))
    }

    fn rasterize(&self, ch: u32, px: u32) -> Option<RasterGlyph> {
        self.rasterize_gid(self.glyph_index(ch), px)
    }

    fn rasterize_gid(&self, gid: u32, px: u32) -> Option<RasterGlyph> {
        let scale = px as f32 / self.units_per_em;
        let advance_f = self.advance_units(gid) as f32 * scale;
        let advance = fround(advance_f) as i32;

        let mut contours: Vec<Vec<Pt>> = Vec::new();
        self.collect_contours(gid, &mut contours, 0.0, 0.0, 0);

        // Flatten quadratics into edges (in pixel space, y-down).
        let mut edges: Vec<(f32, f32, f32, f32)> = Vec::new(); // (x0,y0,x1,y1)
        let (mut minx, mut miny, mut maxx, mut maxy) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        let push_line = |x0: f32, y0: f32, x1: f32, y1: f32, edges: &mut Vec<(f32, f32, f32, f32)>| {
            edges.push((x0, y0, x1, y1));
        };
        for c in &contours {
            if c.is_empty() {
                continue;
            }
            // Build a list of points with implied on-curve points inserted.
            let n = c.len();
            let mut pts: Vec<Pt> = Vec::with_capacity(n + 4);
            for i in 0..n {
                let p = c[i];
                if !p.on {
                    let prev = pts.last().copied();
                    if let Some(pp) = prev {
                        if !pp.on {
                            // implied midpoint between two off-curve points
                            pts.push(Pt { x: (pp.x + p.x) * 0.5, y: (pp.y + p.y) * 0.5, on: true });
                        }
                    }
                }
                pts.push(p);
            }
            // Ensure it starts on-curve.
            if !pts[0].on {
                if let Some(last) = pts.iter().rev().find(|q| q.on).copied() {
                    pts.insert(0, last);
                } else {
                    continue;
                }
            }
            let m = pts.len();
            let mut i = 0usize;
            let mut cur = pts[0];
            // Scale + flip Y (font Y is up, raster Y is down) with the BASELINE at
            // raster Y = 0, so a glyph's `top` is measured from the baseline.
            let tx = |x: f32| x * scale;
            let ty = |y: f32| -y * scale;
            let (mut cx, mut cy) = (tx(cur.x), ty(cur.y));
            let start = (cx, cy);
            i += 1;
            while i <= m {
                let p = pts[i % m];
                if p.on {
                    let (nx, ny) = (tx(p.x), ty(p.y));
                    push_line(cx, cy, nx, ny, &mut edges);
                    cx = nx;
                    cy = ny;
                    cur = p;
                    i += 1;
                } else {
                    // quadratic: control p, end = next on-curve
                    let ctrl = p;
                    let next = pts[(i + 1) % m];
                    let (ex, ey) = (tx(next.x), ty(next.y));
                    let (qx, qy) = (tx(ctrl.x), ty(ctrl.y));
                    let steps = 8;
                    let (mut px0, mut py0) = (cx, cy);
                    for s in 1..=steps {
                        let t = s as f32 / steps as f32;
                        let mt = 1.0 - t;
                        let bx = mt * mt * cx + 2.0 * mt * t * qx + t * t * ex;
                        let by = mt * mt * cy + 2.0 * mt * t * qy + t * t * ey;
                        push_line(px0, py0, bx, by, &mut edges);
                        px0 = bx;
                        py0 = by;
                    }
                    cx = ex;
                    cy = ey;
                    cur = next;
                    i += 2;
                }
                let _ = cur;
            }
            push_line(cx, cy, start.0, start.1, &mut edges);
        }
        for &(x0, y0, x1, y1) in &edges {
            minx = minx.min(x0).min(x1);
            miny = miny.min(y0).min(y1);
            maxx = maxx.max(x0).max(x1);
            maxy = maxy.max(y0).max(y1);
        }
        if edges.is_empty() || !minx.is_finite() {
            // Whitespace glyph: zero-size bitmap but valid advance.
            return Some(RasterGlyph { w: 0, h: 0, left: 0, top: 0, advance, advance_f, cov: Vec::new() });
        }
        let ox = ffloor(minx);
        let oy = ffloor(miny);
        let w = (fceil(maxx) - ox).max(1.0) as u32;
        let h = (fceil(maxy) - oy).max(1.0) as u32;
        let left = ox as i32;
        let top = -(oy as i32); // distance from baseline up to bitmap top

        // 2×2 supersampled non-zero-winding scanline fill.
        const SS: i32 = 2;
        let mut cov = vec![0u8; (w * h) as usize];
        let mut xs: Vec<(f32, i32)> = Vec::new(); // (crossing x, winding dir)
        for row in 0..h as i32 {
            for sy in 0..SS {
                let yc = oy + row as f32 + (sy as f32 + 0.5) / SS as f32;
                xs.clear();
                for &(x0, y0, x1, y1) in &edges {
                    let (ya, yb, xa, xb, dir) = if y0 < y1 { (y0, y1, x0, x1, 1) } else { (y1, y0, x1, x0, -1) };
                    if yc >= ya && yc < yb {
                        let t = (yc - ya) / (yb - ya);
                        xs.push((xa + t * (xb - xa), dir));
                    }
                }
                if xs.len() < 2 {
                    continue;
                }
                xs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(core::cmp::Ordering::Equal));
                let mut wind = 0i32;
                let mut k = 0;
                while k + 1 < xs.len() {
                    wind += xs[k].1;
                    if wind == 0 {
                        k += 1;
                        continue;
                    }
                    let xl = xs[k].0 - ox;
                    let xr = xs[k + 1].0 - ox;
                    let mut col = ffloor(xl).max(0.0) as i32;
                    let end = (fceil(xr) as i32).min(w as i32);
                    while col < end {
                        // horizontal coverage of this subscanline over pixel `col`
                        let cl = (col as f32).max(xl);
                        let cr = ((col + 1) as f32).min(xr);
                        let frac = (cr - cl).max(0.0); // 0..1
                        if frac > 0.0 {
                            let idx = (row as u32 * w + col as u32) as usize;
                            let add = (frac * 255.0 / SS as f32) as i32;
                            let v = cov[idx] as i32 + add;
                            cov[idx] = v.min(255) as u8;
                        }
                        col += 1;
                    }
                    k += 1;
                }
            }
        }
        Some(RasterGlyph { w, h, left, top, advance, advance_f, cov })
    }
}
