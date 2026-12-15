//! Unicode Bidirectional Algorithm (UAX #9) — the core of it, for one line.
//!
//! Implemented:
//!  * P2/P3 paragraph level (first strong char, skipping isolates), or forced.
//!  * X1–X10 explicit embeddings, overrides and isolates (LRE/RLE/LRO/RLO/PDF,
//!    LRI/RLI/FSI/PDI), with isolating run sequences and sos/eos.
//!  * W1–W7 weak types, N0 paired brackets (BD16), N1/N2 neutrals, I1/I2.
//!  * L1 whitespace reset, L2 reordering, L4 mirroring.
//! Not implemented: multiple paragraphs per call (callers lay out one line /
//! paragraph at a time; a B char just resets to the paragraph level), and the
//! Bidi_Class table is a compact approximation of UnicodeData.txt covering
//! Latin, Greek, Cyrillic, Hebrew, Arabic (+ Supplement/Extended/Presentation
//! Forms), Syriac, NKo, common punctuation, symbols and digits.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

/// Bidi_Class values (UAX #9 Table 4).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BidiClass {
    L,
    R,
    AL,
    EN,
    ES,
    ET,
    AN,
    CS,
    NSM,
    BN,
    B,
    S,
    WS,
    ON,
    LRE,
    LRO,
    RLE,
    RLO,
    PDF,
    LRI,
    RLI,
    FSI,
    PDI,
}
use BidiClass::*;

/// Approximate Bidi_Class of `c` (see module docs for coverage).
pub fn bidi_class(c: u32) -> BidiClass {
    match c {
        0x00..=0x08 | 0x0E..=0x1B | 0x7F..=0x84 | 0x86..=0x9F => BN,
        0x09 | 0x0B | 0x1F => S,
        0x0A | 0x0D | 0x1C..=0x1E | 0x85 => B,
        0x0C | 0x20 => WS,
        0x21 | 0x22 | 0x26..=0x2A | 0x3B..=0x40 | 0x5B..=0x60 | 0x7B..=0x7E => ON,
        0x23..=0x25 => ET,
        0x2B | 0x2D => ES,
        0x2C | 0x2E | 0x2F | 0x3A => CS,
        0x30..=0x39 => EN,
        0x41..=0x5A | 0x61..=0x7A => L,
        0xA0 => CS,
        0xA1 | 0xA6..=0xA9 | 0xAB | 0xAC | 0xAE | 0xAF | 0xB4 | 0xB6..=0xB8 | 0xBB..=0xBF | 0xD7 | 0xF7 => ON,
        0xA2..=0xA5 | 0xB0 | 0xB1 => ET,
        0xAD => BN,
        0xB2 | 0xB3 | 0xB9 => EN,
        0xAA | 0xB5 | 0xBA => L,
        0x2B9..=0x2BA | 0x2C2..=0x2CF | 0x2D2..=0x2DF | 0x2E5..=0x2ED | 0x2EF..=0x2FF => ON,
        0x0300..=0x036F | 0x0483..=0x0489 => NSM,
        0x0374 | 0x0375 | 0x037E | 0x0384 | 0x0385 | 0x0387 | 0x03F6 => ON,
        0x058A | 0x058D | 0x058E => ON,
        0x058F => ET,
        // Hebrew
        0x0591..=0x05BD | 0x05BF | 0x05C1 | 0x05C2 | 0x05C4 | 0x05C5 | 0x05C7 => NSM,
        0x0590 | 0x05BE | 0x05C0 | 0x05C3 | 0x05C6 | 0x05C8..=0x05FF => R,
        // Arabic
        0x0600..=0x0605 | 0x0660..=0x0669 | 0x066B | 0x066C | 0x06DD | 0x0890 | 0x0891 | 0x08E2 => AN,
        0x0606 | 0x0607 | 0x060E | 0x060F | 0x06DE | 0x06E9 => ON,
        0x0609 | 0x060A | 0x066A => ET,
        0x060C => CS,
        0x0610..=0x061A | 0x064B..=0x065F | 0x0670 | 0x06D6..=0x06DC | 0x06DF..=0x06E4 | 0x06E7 | 0x06E8
        | 0x06EA..=0x06ED => NSM,
        0x06F0..=0x06F9 => EN,
        0x0608 | 0x060B | 0x060D | 0x061B..=0x064A | 0x066D..=0x066F | 0x0671..=0x06D5 | 0x06E5 | 0x06E6
        | 0x06EE | 0x06EF | 0x06FA..=0x070D | 0x070F | 0x0710 | 0x0712..=0x072F | 0x074D..=0x07A5 | 0x07B1 => AL,
        0x070E => AL,
        // Syriac / Thaana marks
        0x0711 | 0x0730..=0x074A | 0x07A6..=0x07B0 => NSM,
        // NKo, Samaritan, Mandaic
        0x07C0..=0x07EA | 0x07F4 | 0x07F5 | 0x07FA..=0x07FC | 0x07FE..=0x0815 | 0x081A | 0x0824 | 0x0828
        | 0x0830..=0x0858 | 0x085C..=0x085F => R,
        0x07EB..=0x07F3 | 0x07FD | 0x0816..=0x0819 | 0x081B..=0x0823 | 0x0825..=0x0827 | 0x0829..=0x082D
        | 0x0859..=0x085B => NSM,
        0x07F6..=0x07F9 => ON,
        // Arabic Extended
        0x0860..=0x088F | 0x08A0..=0x08C9 => AL,
        0x0898..=0x089F | 0x08CA..=0x08E1 | 0x08E3..=0x08FF => NSM,
        // Combining marks of other scripts (Devanagari etc. — coarse)
        0x0900..=0x0902 | 0x093A | 0x093C | 0x0941..=0x0948 | 0x094D | 0x0951..=0x0957 | 0x0962 | 0x0963 => NSM,
        0x0E31 | 0x0E34..=0x0E3A | 0x0E47..=0x0E4E => NSM,
        0x0E3F => ET,
        0x1AB0..=0x1AFF | 0x1DC0..=0x1DFF => NSM,
        // General punctuation
        0x2000..=0x200A | 0x2028 | 0x205F | 0x3000 => WS,
        0x2029 => B,
        0x200B..=0x200D | 0x2060..=0x2065 | 0x206A..=0x206F | 0xFEFF => BN,
        0x200E => L,
        0x200F => R,
        0x2010..=0x2027 | 0x2035..=0x2043 | 0x2045..=0x205E => ON,
        0x202A => LRE,
        0x202B => RLE,
        0x202C => PDF,
        0x202D => LRO,
        0x202E => RLO,
        0x202F | 0x2044 => CS,
        0x2030..=0x2034 => ET,
        0x2066 => LRI,
        0x2067 => RLI,
        0x2068 => FSI,
        0x2069 => PDI,
        0x2070 | 0x2074..=0x2079 | 0x2080..=0x2089 | 0x2488..=0x249B => EN,
        0x207A | 0x207B | 0x208A | 0x208B | 0x2212 => ES,
        0x207C..=0x207E | 0x208C..=0x208E => ON,
        0x20A0..=0x20CF | 0x2213 | 0x2116 => ET,
        0x20D0..=0x20F0 => NSM,
        0x2100 | 0x2101 | 0x2103..=0x2106 | 0x2108 | 0x2109 | 0x2114 | 0x2117 | 0x2118 | 0x211E..=0x2123
        | 0x2125 | 0x2127 | 0x2129 | 0x213A | 0x213B | 0x2140..=0x2144 | 0x214A..=0x214D | 0x2150..=0x215F
        | 0x2189..=0x2211 | 0x2214..=0x2335 | 0x237B..=0x2394 | 0x2396..=0x2487 | 0x24EA..=0x26AB
        | 0x26AD..=0x27FF | 0x2900..=0x2B73 | 0x2B76..=0x2BFF | 0x2CE5..=0x2CEA | 0x2E00..=0x2E5D
        | 0x2E80..=0x2FFF | 0x3001..=0x3004 | 0x3008..=0x3020 | 0x3030 | 0x303D..=0x303F => ON,
        0x302A..=0x302D | 0x3099 | 0x309A => NSM,
        // Hebrew / Arabic presentation forms
        0xFB1E => NSM,
        0xFB1D | 0xFB1F..=0xFB28 | 0xFB2A..=0xFB4F => R,
        0xFB29 => ES,
        0xFB50..=0xFD3D | 0xFD40..=0xFDCF | 0xFDF0..=0xFDFC | 0xFDFE | 0xFDFF | 0xFE70..=0xFEFE => AL,
        0xFD3E | 0xFD3F | 0xFDFD => ON,
        0xFE00..=0xFE0F | 0xFE20..=0xFE2F => NSM,
        0xFE10..=0xFE19 | 0xFE30..=0xFE4F | 0xFE51 | 0xFE54 | 0xFE56..=0xFE5E | 0xFE60 | 0xFE61 | 0xFE64..=0xFE68
        | 0xFE6B => ON,
        0xFE50 | 0xFE52 | 0xFE55 | 0xFF0C | 0xFF0E | 0xFF0F | 0xFF1A => CS,
        0xFE5F | 0xFE69 | 0xFE6A | 0xFF03..=0xFF05 | 0xFFE0 | 0xFFE1 | 0xFFE5 | 0xFFE6 => ET,
        0xFE62 | 0xFE63 | 0xFF0B | 0xFF0D => ES,
        0xFF10..=0xFF19 => EN,
        0xFF01 | 0xFF02 | 0xFF06..=0xFF0A | 0xFF1B..=0xFF20 | 0xFF3B..=0xFF40 | 0xFF5B..=0xFF65 | 0xFFE2..=0xFFE4
        | 0xFFE8..=0xFFEE | 0xFFF9..=0xFFFD => ON,
        // Supplementary
        0x10800..=0x10CFF | 0x10D40..=0x10E5F | 0x10E7F..=0x10EBF | 0x10F00..=0x10F2F | 0x10F70..=0x10FFF | 0x1E800..=0x1EC6F
        | 0x1ECC0..=0x1ECFF | 0x1ED50..=0x1EDFF | 0x1EF00..=0x1EFFF => R,
        0x10D00..=0x10D23 | 0x10EC0..=0x10EFF | 0x10F30..=0x10F45 | 0x1EC70..=0x1ECBF | 0x1ED00..=0x1ED4F
        | 0x1EE00..=0x1EEFF => AL,
        0x10D30..=0x10D39 | 0x10E60..=0x10E7E => AN,
        0x1D7CE..=0x1D7FF | 0x1F100..=0x1F10A => EN,
        0x1F000..=0x1F0FF | 0x1F10B..=0x1F10F | 0x1F12F | 0x1F16A..=0x1F16F | 0x1F1AD | 0x1F260..=0x1FBFF => ON,
        0xE0001 | 0xE0020..=0xE007F => BN,
        0xE0100..=0xE01EF => NSM,
        _ => L,
    }
}

/// Bidi_Mirroring_Glyph for the common mirrored pairs (L4).
pub fn mirror(c: u32) -> u32 {
    const PAIRS: &[(u32, u32)] = &[
        (0x28, 0x29),
        (0x3C, 0x3E),
        (0x5B, 0x5D),
        (0x7B, 0x7D),
        (0xAB, 0xBB),
        (0x0F3A, 0x0F3B),
        (0x0F3C, 0x0F3D),
        (0x2039, 0x203A),
        (0x2045, 0x2046),
        (0x207D, 0x207E),
        (0x208D, 0x208E),
        (0x2208, 0x220B),
        (0x2209, 0x220C),
        (0x220A, 0x220D),
        (0x2264, 0x2265),
        (0x2266, 0x2267),
        (0x226A, 0x226B),
        (0x2282, 0x2283),
        (0x2286, 0x2287),
        (0x2308, 0x2309),
        (0x230A, 0x230B),
        (0x2329, 0x232A),
        (0x2768, 0x2769),
        (0x276A, 0x276B),
        (0x276C, 0x276D),
        (0x276E, 0x276F),
        (0x2770, 0x2771),
        (0x2772, 0x2773),
        (0x2774, 0x2775),
        (0x27E6, 0x27E7),
        (0x27E8, 0x27E9),
        (0x27EA, 0x27EB),
        (0x2983, 0x2984),
        (0x2985, 0x2986),
        (0x3008, 0x3009),
        (0x300A, 0x300B),
        (0x300C, 0x300D),
        (0x300E, 0x300F),
        (0x3010, 0x3011),
        (0x3014, 0x3015),
        (0x3016, 0x3017),
        (0x3018, 0x3019),
        (0x301A, 0x301B),
        (0xFE59, 0xFE5A),
        (0xFE5B, 0xFE5C),
        (0xFE5D, 0xFE5E),
        (0xFE64, 0xFE65),
        (0xFF08, 0xFF09),
        (0xFF1C, 0xFF1E),
        (0xFF3B, 0xFF3D),
        (0xFF5B, 0xFF5D),
        (0xFF5F, 0xFF60),
        (0xFF62, 0xFF63),
    ];
    for &(a, b) in PAIRS {
        if c == a {
            return b;
        }
        if c == b {
            return a;
        }
    }
    c
}

/// Bidi_Paired_Bracket_Type: Some((pair, is_open)).
fn bracket(c: u32) -> Option<(u32, bool)> {
    const OPEN: &[(u32, u32)] = &[
        (0x28, 0x29),
        (0x5B, 0x5D),
        (0x7B, 0x7D),
        (0x0F3A, 0x0F3B),
        (0x0F3C, 0x0F3D),
        (0x2045, 0x2046),
        (0x207D, 0x207E),
        (0x208D, 0x208E),
        (0x2308, 0x2309),
        (0x230A, 0x230B),
        (0x2329, 0x232A),
        (0x2768, 0x2769),
        (0x276A, 0x276B),
        (0x27E6, 0x27E7),
        (0x27E8, 0x27E9),
        (0x2983, 0x2984),
        (0x3008, 0x3009),
        (0x300A, 0x300B),
        (0x300C, 0x300D),
        (0x300E, 0x300F),
        (0x3010, 0x3011),
        (0x3014, 0x3015),
        (0xFF08, 0xFF09),
        (0xFF3B, 0xFF3D),
        (0xFF5B, 0xFF5D),
        (0xFF5F, 0xFF60),
        (0xFF62, 0xFF63),
    ];
    for &(o, c2) in OPEN {
        if c == o {
            return Some((c2, true));
        }
        if c == c2 {
            return Some((o, false));
        }
    }
    None
}

/// Canonical equivalence for bracket matching (U+2329/232A ≡ U+3008/3009).
#[inline]
fn canon_bracket(c: u32) -> u32 {
    match c {
        0x2329 => 0x3008,
        0x232A => 0x3009,
        _ => c,
    }
}

/// Paragraph base direction request.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BaseDirection {
    Ltr,
    Rtl,
    /// P2/P3: first strong character; the bool is the fallback (true = RTL)
    /// for text with no strong character (e.g. an RTL UI locale).
    Auto(bool),
}

/// A resolved line: one embedding level per input char (removed X9 chars get
/// their neighbour's level) and the paragraph level.
#[derive(Clone, Debug)]
pub struct BidiLine {
    pub base_level: u8,
    pub levels: Vec<u8>,
}

impl BidiLine {
    #[inline]
    pub fn is_rtl(&self) -> bool {
        self.base_level & 1 == 1
    }
    /// L2 visual order (logical indices, left to right).
    pub fn visual_order(&self) -> Vec<usize> {
        visual_order(&self.levels)
    }
}

#[inline]
fn is_removed(c: BidiClass) -> bool {
    matches!(c, RLE | LRE | RLO | LRO | PDF | BN)
}
#[inline]
fn is_isolate_init(c: BidiClass) -> bool {
    matches!(c, LRI | RLI | FSI)
}
#[inline]
fn is_ni(c: BidiClass) -> bool {
    matches!(c, B | S | WS | ON | LRI | RLI | FSI | PDI)
}

/// P2: first strong type in `cls[from..to]`, skipping isolated content.
fn first_strong(cls: &[BidiClass], from: usize, to: usize) -> Option<bool> {
    let mut depth = 0u32;
    for &c in &cls[from..to] {
        match c {
            LRI | RLI | FSI => depth += 1,
            PDI => {
                if depth > 0 {
                    depth -= 1;
                }
            }
            L if depth == 0 => return Some(false),
            R | AL if depth == 0 => return Some(true),
            B => break,
            _ => {}
        }
    }
    None
}

/// Resolve embedding levels for one line/paragraph of codepoints.
pub fn resolve(text: &[u32], base: BaseDirection) -> BidiLine {
    let n = text.len();
    let orig: Vec<BidiClass> = text.iter().map(|&c| bidi_class(c)).collect();

    // BD9: matching PDI for each isolate initiator.
    let mut match_pdi: Vec<Option<usize>> = vec![None; n];
    let mut is_matched_pdi = vec![false; n];
    {
        let mut stack: Vec<usize> = Vec::new();
        for i in 0..n {
            match orig[i] {
                LRI | RLI | FSI => stack.push(i),
                PDI => {
                    if let Some(o) = stack.pop() {
                        match_pdi[o] = Some(i);
                        is_matched_pdi[i] = true;
                    }
                }
                B => stack.clear(),
                _ => {}
            }
        }
    }

    let base_level: u8 = match base {
        BaseDirection::Ltr => 0,
        BaseDirection::Rtl => 1,
        BaseDirection::Auto(fallback_rtl) => match first_strong(&orig, 0, n) {
            Some(true) => 1,
            Some(false) => 0,
            None => fallback_rtl as u8,
        },
    };

    // X1–X8.
    const MAX_DEPTH: u8 = 125;
    #[derive(Clone, Copy)]
    struct Entry {
        level: u8,
        ovr: Option<BidiClass>,
        isolate: bool,
    }
    let mut stack: Vec<Entry> = vec![Entry { level: base_level, ovr: None, isolate: false }];
    let (mut over_iso, mut over_emb, mut valid_iso) = (0u32, 0u32, 0u32);
    let mut levels = vec![base_level; n];
    let mut t = orig.clone();
    let next_odd = |l: u8| if l & 1 == 1 { l + 2 } else { l + 1 };
    let next_even = |l: u8| if l & 1 == 1 { l + 1 } else { l + 2 };
    for i in 0..n {
        let top = *stack.last().unwrap();
        match orig[i] {
            RLE | LRE | RLO | LRO => {
                let rtl = matches!(orig[i], RLE | RLO);
                let nl = if rtl { next_odd(top.level) } else { next_even(top.level) };
                levels[i] = top.level;
                if nl <= MAX_DEPTH && over_iso == 0 && over_emb == 0 {
                    let ovr = match orig[i] {
                        RLO => Some(R),
                        LRO => Some(L),
                        _ => None,
                    };
                    stack.push(Entry { level: nl, ovr, isolate: false });
                } else if over_iso == 0 {
                    over_emb += 1;
                }
            }
            RLI | LRI | FSI => {
                levels[i] = top.level;
                if let Some(o) = top.ovr {
                    t[i] = o;
                }
                let rtl = match orig[i] {
                    RLI => true,
                    LRI => false,
                    _ => first_strong(&orig, i + 1, match_pdi[i].unwrap_or(n)) == Some(true),
                };
                let nl = if rtl { next_odd(top.level) } else { next_even(top.level) };
                if nl <= MAX_DEPTH && over_iso == 0 && over_emb == 0 {
                    valid_iso += 1;
                    stack.push(Entry { level: nl, ovr: None, isolate: true });
                } else {
                    over_iso += 1;
                }
            }
            PDI => {
                if over_iso > 0 {
                    over_iso -= 1;
                } else if valid_iso > 0 {
                    over_emb = 0;
                    while stack.len() > 1 && !stack.last().unwrap().isolate {
                        stack.pop();
                    }
                    if stack.len() > 1 {
                        stack.pop();
                    }
                    valid_iso -= 1;
                }
                let top = *stack.last().unwrap();
                levels[i] = top.level;
                if let Some(o) = top.ovr {
                    t[i] = o;
                }
            }
            PDF => {
                levels[i] = top.level;
                if over_iso > 0 {
                } else if over_emb > 0 {
                    over_emb -= 1;
                } else if !top.isolate && stack.len() >= 2 {
                    stack.pop();
                }
            }
            B => levels[i] = base_level,
            BN => levels[i] = top.level,
            _ => {
                levels[i] = top.level;
                if let Some(o) = top.ovr {
                    t[i] = o;
                }
            }
        }
    }

    // X9: drop explicit formatting + BN.
    let kept: Vec<usize> = (0..n).filter(|&i| !is_removed(orig[i])).collect();

    // X10: level runs (over kept chars), then isolating run sequences.
    let mut runs: Vec<(usize, usize)> = Vec::new(); // [start, end) into `kept`
    let mut run_of = vec![usize::MAX; n];
    {
        let mut s = 0;
        while s < kept.len() {
            let mut e = s + 1;
            while e < kept.len() && levels[kept[e]] == levels[kept[s]] {
                e += 1;
            }
            for k in s..e {
                run_of[kept[k]] = runs.len();
            }
            runs.push((s, e));
            s = e;
        }
    }
    let mut seqs: Vec<Vec<usize>> = Vec::new(); // positions into `kept`
    for (ri, &(s, _)) in runs.iter().enumerate() {
        let first = kept[s];
        if orig[first] == PDI && is_matched_pdi[first] {
            continue; // continues an earlier sequence
        }
        let mut seq: Vec<usize> = Vec::new();
        let mut cur = ri;
        loop {
            let (a, b) = runs[cur];
            seq.extend(a..b);
            let last = kept[b - 1];
            match (is_isolate_init(orig[last]), match_pdi[last]) {
                (true, Some(p)) if run_of[p] != usize::MAX => cur = run_of[p],
                _ => break,
            }
        }
        seqs.push(seq);
    }

    for seq in &seqs {
        resolve_sequence(seq, &kept, text, &orig, &mut t, &mut levels, base_level, &match_pdi);
    }

    // Removed chars take the level of the preceding char (or the base level).
    let mut prev = base_level;
    for i in 0..n {
        if is_removed(orig[i]) {
            levels[i] = prev;
        } else {
            prev = levels[i];
        }
    }

    // L1: separators and trailing whitespace back to the paragraph level.
    let mut trailing = true;
    for i in (0..n).rev() {
        match orig[i] {
            S | B => {
                levels[i] = base_level;
                trailing = true;
            }
            WS | LRI | RLI | FSI | PDI | BN | LRE | RLE | LRO | RLO | PDF => {
                if trailing {
                    levels[i] = base_level;
                }
            }
            _ => trailing = false,
        }
    }

    BidiLine { base_level, levels }
}

#[allow(clippy::too_many_arguments)]
fn resolve_sequence(
    seq: &[usize],
    kept: &[usize],
    text: &[u32],
    orig: &[BidiClass],
    t: &mut [BidiClass],
    levels: &mut [u8],
    base_level: u8,
    match_pdi: &[Option<usize>],
) {
    if seq.is_empty() {
        return;
    }
    let idx: Vec<usize> = seq.iter().map(|&k| kept[k]).collect();
    let level = levels[idx[0]];
    let first_k = seq[0];
    let last_k = *seq.last().unwrap();
    let prev_level = if first_k > 0 { levels[kept[first_k - 1]] } else { base_level };
    let last_i = idx[idx.len() - 1];
    let next_level = if is_isolate_init(orig[last_i]) && match_pdi[last_i].is_none() {
        base_level
    } else if is_isolate_init(orig[last_i]) {
        base_level
    } else if last_k + 1 < kept.len() {
        levels[kept[last_k + 1]]
    } else {
        base_level
    };
    let dir = |l: u8| if l & 1 == 1 { R } else { L };
    let sos = dir(level.max(prev_level));
    let eos = dir(level.max(next_level));
    let e = dir(level);
    let m = idx.len();
    let mut ty: Vec<BidiClass> = idx.iter().map(|&i| t[i]).collect();

    // W1
    for k in 0..m {
        if ty[k] == NSM {
            ty[k] = if k == 0 {
                sos
            } else if is_isolate_init(ty[k - 1]) || ty[k - 1] == PDI {
                ON
            } else {
                ty[k - 1]
            };
        }
    }
    // W2 + W3
    let mut last_strong = sos;
    for k in 0..m {
        match ty[k] {
            L | R => last_strong = ty[k],
            AL => {
                last_strong = AL;
                ty[k] = R;
            }
            EN if last_strong == AL => ty[k] = AN,
            _ => {}
        }
    }
    // W4
    for k in 1..m.saturating_sub(1) {
        if ty[k] == ES && ty[k - 1] == EN && ty[k + 1] == EN {
            ty[k] = EN;
        } else if ty[k] == CS && ty[k - 1] == EN && ty[k + 1] == EN {
            ty[k] = EN;
        } else if ty[k] == CS && ty[k - 1] == AN && ty[k + 1] == AN {
            ty[k] = AN;
        }
    }
    // W5
    let mut k = 0;
    while k < m {
        if ty[k] == ET {
            let s = k;
            while k < m && ty[k] == ET {
                k += 1;
            }
            let touches_en = (s > 0 && ty[s - 1] == EN) || (k < m && ty[k] == EN);
            if touches_en {
                for x in &mut ty[s..k] {
                    *x = EN;
                }
            }
        } else {
            k += 1;
        }
    }
    // W6
    for x in ty.iter_mut() {
        if matches!(*x, ES | ET | CS) {
            *x = ON;
        }
    }
    // W7
    let mut last_strong = sos;
    for x in ty.iter_mut() {
        match *x {
            L | R => last_strong = *x,
            EN if last_strong == L => *x = L,
            _ => {}
        }
    }

    // N0: paired brackets.
    let strong_of = |c: BidiClass| -> Option<BidiClass> {
        match c {
            L => Some(L),
            R | AL | EN | AN => Some(R),
            _ => None,
        }
    };
    let mut pairs: Vec<(usize, usize)> = Vec::new();
    {
        let mut st: Vec<(u32, usize)> = Vec::new();
        for k in 0..m {
            if ty[k] != ON {
                continue;
            }
            let c = text[idx[k]];
            match bracket(c) {
                Some((close, true)) => {
                    if st.len() >= 63 {
                        break;
                    }
                    st.push((canon_bracket(close), k));
                }
                Some((_, false)) => {
                    let cc = canon_bracket(c);
                    if let Some(p) = st.iter().rposition(|&(cl, _)| cl == cc) {
                        pairs.push((st[p].1, k));
                        st.truncate(p);
                    }
                }
                None => {}
            }
        }
        pairs.sort();
    }
    for &(o, c) in &pairs {
        let mut found_e = false;
        let mut found_o = false;
        for x in &ty[o + 1..c] {
            match strong_of(*x) {
                Some(s) if s == e => found_e = true,
                Some(_) => found_o = true,
                None => {}
            }
        }
        let new = if found_e {
            Some(e)
        } else if found_o {
            let mut ctx = sos;
            for x in ty[..o].iter().rev() {
                if let Some(s) = strong_of(*x) {
                    ctx = s;
                    break;
                }
            }
            Some(if ctx != e { ctx } else { e })
        } else {
            None
        };
        if let Some(d) = new {
            for pos in [o, c] {
                ty[pos] = d;
                // NSMs originally following the bracket take its new type.
                let mut q = pos + 1;
                while q < m && orig[idx[q]] == NSM {
                    ty[q] = d;
                    q += 1;
                }
            }
        }
    }

    // N1 + N2
    let mut k = 0;
    while k < m {
        if !is_ni(ty[k]) {
            k += 1;
            continue;
        }
        let s = k;
        while k < m && is_ni(ty[k]) {
            k += 1;
        }
        let before = if s == 0 { sos } else { strong_of(ty[s - 1]).unwrap_or(e) };
        let after = if k == m { eos } else { strong_of(ty[k]).unwrap_or(e) };
        let d = if before == after { before } else { e };
        for x in &mut ty[s..k] {
            *x = d;
        }
    }

    // I1 + I2
    for (k, &i) in idx.iter().enumerate() {
        let l = levels[i];
        levels[i] = if l & 1 == 0 {
            match ty[k] {
                R => l + 1,
                AN | EN => l + 2,
                _ => l,
            }
        } else {
            match ty[k] {
                L | EN | AN => l + 1,
                _ => l,
            }
        };
        t[i] = ty[k];
    }
}

/// L2: visual order (logical indices, left→right) for per-char `levels`.
pub fn visual_order(levels: &[u8]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..levels.len()).collect();
    let max = levels.iter().copied().max().unwrap_or(0);
    let min_odd = levels.iter().copied().filter(|l| l & 1 == 1).min();
    let Some(min_odd) = min_odd else {
        return order;
    };
    let mut lvl = max;
    while lvl >= min_odd {
        let mut i = 0;
        while i < order.len() {
            if levels[order[i]] >= lvl {
                let s = i;
                while i < order.len() && levels[order[i]] >= lvl {
                    i += 1;
                }
                order[s..i].reverse();
            } else {
                i += 1;
            }
        }
        if lvl == 0 {
            break;
        }
        lvl -= 1;
    }
    order
}

/// Convenience: logical `text` → visual string (L2 + L4 mirroring), with the
/// explicit formatting characters removed. For tests and simple displays.
pub fn reorder_line(text: &str, base: BaseDirection) -> String {
    let cps: Vec<u32> = text.chars().map(|c| c as u32).collect();
    let line = resolve(&cps, base);
    let mut out = String::with_capacity(text.len());
    for i in line.visual_order() {
        let c = cps[i];
        if is_removed(bidi_class(c)) || matches!(bidi_class(c), LRI | RLI | FSI | PDI) {
            continue;
        }
        let c = if line.levels[i] & 1 == 1 { mirror(c) } else { c };
        if let Some(ch) = char::from_u32(c) {
            out.push(ch);
        }
    }
    out
}

/// Does `s` contain any character that can make bidi reordering non-trivial?
pub fn needs_bidi(s: &str) -> bool {
    s.chars().any(|c| matches!(bidi_class(c as u32), R | AL | AN | RLE | RLO | RLI | FSI | LRE | LRO | LRI))
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString;

    fn vis(s: &str, b: BaseDirection) -> String {
        reorder_line(s, b)
    }

    #[test]
    fn pure_ltr_unchanged() {
        assert_eq!(vis("Hello, world 123!", BaseDirection::Auto(false)), "Hello, world 123!");
    }

    #[test]
    fn hebrew_reversed() {
        assert_eq!(vis("אבג", BaseDirection::Auto(false)), "גבא");
        let l = resolve(&"אבג".chars().map(|c| c as u32).collect::<Vec<_>>(), BaseDirection::Auto(false));
        assert_eq!(l.base_level, 1);
    }

    #[test]
    fn mixed_ltr_paragraph() {
        assert_eq!(vis("abc אבג def", BaseDirection::Auto(false)), "abc גבא def");
    }

    #[test]
    fn mixed_rtl_paragraph() {
        // RTL paragraph: the Latin run stays LTR, runs ordered right-to-left.
        assert_eq!(vis("אבג abc", BaseDirection::Auto(false)), "abc גבא");
        assert_eq!(vis("אבג abc דהו", BaseDirection::Auto(false)), "והד abc גבא");
    }

    #[test]
    fn numbers_in_rtl() {
        assert_eq!(vis("אבג 123", BaseDirection::Auto(false)), "123 גבא");
        // EN after AL becomes AN; Arabic-Indic digits keep LTR order.
        assert_eq!(vis("سعر ١٢٣", BaseDirection::Auto(false)), "١٢٣ رعس");
        // Number with separators stays one LTR unit.
        assert_eq!(vis("אבג 1,234.50", BaseDirection::Auto(false)), "1,234.50 גבא");
        // Arabic letters then ASCII digits (W2: EN→AN after AL).
        assert_eq!(vis("ب 12", BaseDirection::Auto(false)), "12 ب");
    }

    #[test]
    fn levels_of_numbers() {
        let cps: Vec<u32> = "אב 12".chars().map(|c| c as u32).collect();
        let l = resolve(&cps, BaseDirection::Auto(false));
        assert_eq!(l.levels, vec![1, 1, 1, 2, 2]);
        let cps: Vec<u32> = "ab 12".chars().map(|c| c as u32).collect();
        let l = resolve(&cps, BaseDirection::Rtl);
        assert_eq!(l.levels, vec![2, 2, 2, 2, 2]);
    }

    #[test]
    fn brackets_mirrored() {
        assert_eq!(vis("אב(גד)", BaseDirection::Auto(false)), "(דג)בא");
        // N0: brackets around RTL text in an LTR paragraph take the context.
        assert_eq!(vis("abc (אבג)", BaseDirection::Ltr), "abc (גבא)");
        // Brackets around LTR text in an RTL paragraph.
        assert_eq!(vis("אבג (abc)", BaseDirection::Auto(false)), "(abc) גבא");
        // Mixed: "a(b)א" inside RTL paragraph keeps the Latin group intact.
        assert_eq!(vis("א a(b)c", BaseDirection::Rtl), "a(b)c א");
    }

    #[test]
    fn trailing_whitespace_l1() {
        let cps: Vec<u32> = "אב  ".chars().map(|c| c as u32).collect();
        let l = resolve(&cps, BaseDirection::Ltr);
        assert_eq!(l.levels, vec![1, 1, 0, 0]);
    }

    #[test]
    fn forced_rtl_neutral_only() {
        assert_eq!(vis("...", BaseDirection::Auto(true)), "...");
        assert_eq!(vis("!?", BaseDirection::Rtl), "?!");
    }

    #[test]
    fn explicit_embedding_and_override() {
        // RLO forces LTR letters to display right-to-left.
        assert_eq!(vis("\u{202E}abc\u{202C}", BaseDirection::Ltr), "cba");
        // RLE: Latin words inside an RTL embedding stay together (level 2).
        assert_eq!(vis("x \u{202B}ab cd\u{202C} y", BaseDirection::Ltr), "x ab cd y");
        // ...but the embedding orders runs right-to-left.
        assert_eq!(vis("\u{202B}ab אב\u{202C}", BaseDirection::Ltr), "בא ab");
        assert_eq!(vis("ab אב", BaseDirection::Ltr), "ab בא");
    }

    #[test]
    fn isolates() {
        // An RLI-isolated Hebrew word doesn't influence the outer number.
        assert_eq!(vis("a \u{2067}אב\u{2069} 1", BaseDirection::Ltr), "a בא 1");
        // FSI picks RTL from its content.
        let cps: Vec<u32> = "\u{2068}אב\u{2069}".chars().map(|c| c as u32).collect();
        let l = resolve(&cps, BaseDirection::Ltr);
        assert_eq!(l.levels[1], 1);
        assert_eq!(l.levels[2], 1);
    }

    #[test]
    fn visual_order_basic() {
        assert_eq!(visual_order(&[0, 1, 1, 0]), vec![0, 2, 1, 3]);
        assert_eq!(visual_order(&[1, 2, 2, 1]), vec![3, 1, 2, 0]);
        assert_eq!(visual_order(&[]), Vec::<usize>::new());
    }

    #[test]
    fn mirror_pairs() {
        assert_eq!(mirror('(' as u32), ')' as u32);
        assert_eq!(mirror('»' as u32), '«' as u32);
        assert_eq!(mirror('a' as u32), 'a' as u32);
        assert_eq!("x".to_string(), "x");
    }

    #[test]
    fn needs_bidi_detection() {
        assert!(!needs_bidi("Hello 123"));
        assert!(needs_bidi("مرحبا"));
        assert!(needs_bidi("x\u{202E}y"));
    }
}
