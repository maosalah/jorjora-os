//! Golden-image comparison with tolerance.
//!
//! Goldens live in `tests/gui-host/goldens/<name>.ppm`. A pixel "differs" when
//! any channel is off by more than `chan_tol`; a check passes when at most
//! `max_diff_frac` of the pixels differ. On failure the actual render and a
//! diff image (differing pixels in red over a dimmed copy of the golden) are
//! written to `$OUT` (or the cargo target tmpdir) and stats are printed.
//!
//! `UPDATE_GOLDENS=1` rewrites the golden from the current render instead.

use std::path::{Path, PathBuf};

use crate::ppm;

#[derive(Clone, Copy, Debug)]
pub struct Tolerance {
    /// Largest per-channel delta that still counts as "same pixel".
    pub chan_tol: u8,
    /// Largest fraction (0..1) of pixels allowed to exceed `chan_tol`.
    pub max_diff_frac: f64,
}

/// Default: per-channel delta <= 2 and <= 0.5% differing pixels.
pub const DEFAULT: Tolerance = Tolerance { chan_tol: 2, max_diff_frac: 0.005 };

#[derive(Debug)]
pub struct Stats {
    pub total: usize,
    pub differing: usize,
    pub max_delta: u8,
    pub first: Option<(u32, u32, u32, u32)>, // (x, y, want, got)
}

pub fn goldens_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("goldens")
}

pub fn updating() -> bool {
    std::env::var("UPDATE_GOLDENS").map_or(false, |v| !v.is_empty() && v != "0")
}

pub fn compare(w: u32, want: &[u32], got: &[u32], tol: Tolerance) -> (Stats, Vec<u32>) {
    let mut s = Stats { total: want.len(), differing: 0, max_delta: 0, first: None };
    let mut diff = Vec::with_capacity(want.len());
    for (i, (&a, &b)) in want.iter().zip(got).enumerate() {
        let d = [16u32, 8, 0]
            .iter()
            .map(|&sh| (((a >> sh) & 0xff) as i32 - ((b >> sh) & 0xff) as i32).unsigned_abs() as u8)
            .max()
            .unwrap();
        s.max_delta = s.max_delta.max(d);
        if d > tol.chan_tol {
            s.differing += 1;
            if s.first.is_none() {
                s.first = Some((i as u32 % w, i as u32 / w, a, b));
            }
            diff.push(0xFF0000);
        } else {
            // dimmed grey of the expected pixel for context
            let l = (((a >> 16) & 0xff) + ((a >> 8) & 0xff) + (a & 0xff)) / 3 / 3 + 40;
            diff.push(l << 16 | l << 8 | l);
        }
    }
    (s, diff)
}

/// Compare `px` (w×h, `0x00RRGGBB`) to golden `name`. `out_dir` receives the
/// actual/diff images on failure. Panics with stats on mismatch.
pub fn check(name: &str, w: u32, h: u32, px: &[u32], tol: Tolerance, out_dir: &Path) {
    let px: Vec<u32> = px.iter().map(|p| p & 0x00ff_ffff).collect();
    let golden = goldens_dir().join(format!("{name}.ppm"));
    if updating() {
        ppm::write(&golden, w, h, &px).expect("write golden");
        eprintln!("[golden] updated {}", golden.display());
        return;
    }
    let want = match ppm::read(&golden) {
        Ok(img) => img,
        Err(e) => {
            let actual = out_dir.join(format!("{name}.actual.ppm"));
            let _ = ppm::write(&actual, w, h, &px);
            panic!(
                "golden {name}: cannot read {} ({e}); actual written to {}. \
                 Run with UPDATE_GOLDENS=1 to create it.",
                golden.display(),
                actual.display()
            );
        }
    };
    assert_eq!((want.w, want.h), (w, h), "golden {name}: size mismatch (golden {}x{}, actual {w}x{h})", want.w, want.h);
    let (s, diff) = compare(w, &want.px, &px, tol);
    let limit = (s.total as f64 * tol.max_diff_frac).floor() as usize;
    if s.differing > limit {
        let actual = out_dir.join(format!("{name}.actual.ppm"));
        let diffp = out_dir.join(format!("{name}.diff.ppm"));
        let _ = ppm::write(&actual, w, h, &px);
        let _ = ppm::write(&diffp, w, h, &diff);
        panic!(
            "golden {name} mismatch: {}/{} pixels ({:.3}%) differ by > {} (limit {} = {:.2}%), max channel delta {}, \
             first at {:?}\n  golden: {}\n  actual: {}\n  diff:   {}\n  (UPDATE_GOLDENS=1 to accept)",
            s.differing,
            s.total,
            100.0 * s.differing as f64 / s.total as f64,
            tol.chan_tol,
            limit,
            100.0 * tol.max_diff_frac,
            s.max_delta,
            s.first.map(|(x, y, a, b)| format!("({x},{y}) want #{a:06X} got #{b:06X}")),
            golden.display(),
            actual.display(),
            diffp.display(),
        );
    } else if s.differing > 0 || s.max_delta > 0 {
        eprintln!("[golden] {name}: within tolerance ({} px differ, max delta {})", s.differing, s.max_delta);
    }
}

/// Where failure artifacts go: `$OUT` if set, else `default` (the test
/// crate's `CARGO_TARGET_TMPDIR`).
pub fn out_dir(default: &str) -> PathBuf {
    let d = std::env::var_os("OUT").map(PathBuf::from).unwrap_or_else(|| Path::new(default).join("gui-goldens"));
    let _ = std::fs::create_dir_all(&d);
    d
}

/// `assert_golden!(name, canvas)` / `assert_golden!(name, canvas, tolerance)`.
#[macro_export]
macro_rules! assert_golden {
    ($name:expr, $canvas:expr) => {
        $crate::assert_golden!($name, $canvas, $crate::golden::DEFAULT)
    };
    ($name:expr, $canvas:expr, $tol:expr) => {{
        let c: &$crate::canvas::Canvas = &$canvas;
        let px = $crate::pixels(c);
        $crate::golden::check($name, c.w, c.h, &px, $tol, &$crate::golden::out_dir(env!("CARGO_TARGET_TMPDIR")));
    }};
}
