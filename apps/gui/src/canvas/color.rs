//! Pure color math for the canvas: alpha compositing and helpers.
//! No state — just `0xAARRGGBB`/`0x00RRGGBB` pixel arithmetic.

/// Composite a straight-alpha `0xAARRGGBB` source over an opaque `0x00RRGGBB`
/// destination.
#[inline]
pub fn blend(dst: u32, src: u32) -> u32 {
    let a = (src >> 24) & 0xff;
    if a == 0 {
        return dst;
    }
    if a == 0xff {
        return src & 0x00ff_ffff;
    }
    let (sr, sg, sb) = ((src >> 16) & 0xff, (src >> 8) & 0xff, src & 0xff);
    let (dr, dg, db) = ((dst >> 16) & 0xff, (dst >> 8) & 0xff, dst & 0xff);
    let ia = 255 - a;
    let r = (sr * a + dr * ia) / 255;
    let g = (sg * a + dg * ia) / 255;
    let b = (sb * a + db * ia) / 255;
    (r << 16) | (g << 8) | b
}

/// Premultiply a straight-alpha `0xAARRGGBB` pixel — scale RGB by its own alpha,
/// keeping alpha in the high byte. The storage form window [`Surface`]s use so
/// the compositor can layer translucency associatively (see [`over_premul`]).
#[inline]
pub fn premul(argb: u32) -> u32 {
    let a = (argb >> 24) & 0xff;
    if a == 0xff {
        return argb;
    }
    if a == 0 {
        return 0;
    }
    let r = ((argb >> 16) & 0xff) * a / 255;
    let g = ((argb >> 8) & 0xff) * a / 255;
    let b = (argb & 0xff) * a / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}

/// Composite a PREMULTIPLIED `0xAARRGGBB` source over a destination using the
/// Porter-Duff *over* operator: `out = src + dst·(255−a_src)/255`, per channel
/// *including* alpha. Unlike straight-alpha [`blend`], this is associative, so a
/// translucent layer composited onto another translucent layer is correct. Over
/// an opaque destination it reduces to exactly the same RGB as [`blend`] — which
/// is why the surface-format switch to premultiplied is output-identical for the
/// current (always-over-opaque) compositor.
#[inline]
pub fn over_premul(dst: u32, src: u32) -> u32 {
    let a = (src >> 24) & 0xff;
    if a == 0 {
        return dst;
    }
    if a == 0xff {
        return src;
    }
    let ia = 255 - a;
    let da = (dst >> 24) & 0xff;
    let r = ((src >> 16) & 0xff) + ((dst >> 16) & 0xff) * ia / 255;
    let g = ((src >> 8) & 0xff) + ((dst >> 8) & 0xff) * ia / 255;
    let b = (src & 0xff) + (dst & 0xff) * ia / 255;
    let oa = a + da * ia / 255;
    (oa << 24) | (r << 16) | (g << 8) | b
}

/// Scale a premultiplied pixel's coverage by `opacity` (0..255) — all four
/// channels multiply, preserving the premultiplied invariant. Used to fade a
/// whole window surface (open/close/minimize animations).
#[inline]
pub fn scale_premul(p: u32, opacity: u32) -> u32 {
    if opacity >= 255 {
        return p;
    }
    let a = ((p >> 24) & 0xff) * opacity / 255;
    let r = ((p >> 16) & 0xff) * opacity / 255;
    let g = ((p >> 8) & 0xff) * opacity / 255;
    let b = (p & 0xff) * opacity / 255;
    (a << 24) | (r << 16) | (g << 8) | b
}

/// Integer square root (Newton's method).
#[inline]
pub fn isqrt(n: u32) -> u32 {
    if n == 0 {
        return 0;
    }
    let mut x = n;
    // Initial estimate ceil(x/2). NOT `(x + 1) / 2`: for `n` near u32::MAX that
    // addition overflows (wraps to 0 in release), making `y = 0`, then `x = 0`,
    // then `n / x` divides by zero — the exact crash seen in the compositor when
    // a shadow/shape `isqrt((dx*dx+dy*dy) as u32)` argument wrapped high.
    // `x/2 + (x&1)` equals ceil(x/2) without ever overflowing.
    let mut y = x / 2 + (x & 1);
    while y < x {
        x = y;
        // Defensive: `x` is ≥ 1 for all valid states, but never let a bad value
        // hard-crash the whole window manager on a single pixel.
        y = (x + n / x.max(1)) / 2;
    }
    x
}

/// Linear interpolate two `0x00RRGGBB` colors; `t` is 0..255.
#[inline]
pub fn lerp_rgb(a: u32, b: u32, t: u32) -> u32 {
    let t = t.min(255);
    let it = 255 - t;
    let ch = |sh: u32| (((a >> sh) & 0xff) * it + ((b >> sh) & 0xff) * t) / 255;
    (ch(16) << 16) | (ch(8) << 8) | ch(0)
}
