//! YUV → 0xAARRGGBB conversion with integer BT.601 (studio range) math — the
//! GUI target has no SSE, so floats would be soft-float library calls.

#[inline]
fn clamp8(v: i32) -> u32 {
    v.clamp(0, 255) as u32
}

/// One pixel: Y in 16..235, U/V centred on 128.
#[inline]
pub fn yuv_to_argb(y: u8, u: u8, v: u8) -> u32 {
    let c = 298 * (y as i32 - 16);
    let d = u as i32 - 128;
    let e = v as i32 - 128;
    let r = clamp8((c + 409 * e + 128) >> 8);
    let g = clamp8((c - 100 * d - 208 * e + 128) >> 8);
    let b = clamp8((c + 516 * d + 128) >> 8);
    0xFF00_0000 | (r << 16) | (g << 8) | b
}

/// YUY2 (Y0 U Y1 V per pixel pair) `w`×`h` → `dst` (row-major, `w*h`).
/// Returns false (dst untouched) if a buffer is too small or `w` is odd.
pub fn yuy2_to_argb(src: &[u8], w: usize, h: usize, dst: &mut [u32]) -> bool {
    let Some(px) = w.checked_mul(h) else { return false };
    if w % 2 != 0 || src.len() < px * 2 || dst.len() < px {
        return false;
    }
    for y in 0..h {
        let s = &src[y * w * 2..(y + 1) * w * 2];
        let d = &mut dst[y * w..(y + 1) * w];
        for x in 0..w / 2 {
            let q = &s[x * 4..x * 4 + 4];
            d[2 * x] = yuv_to_argb(q[0], q[1], q[3]);
            d[2 * x + 1] = yuv_to_argb(q[2], q[1], q[3]);
        }
    }
    true
}

/// NV12 (Y plane, then interleaved U/V at half resolution) → `dst`.
pub fn nv12_to_argb(src: &[u8], w: usize, h: usize, dst: &mut [u32]) -> bool {
    let Some(px) = w.checked_mul(h) else { return false };
    if w % 2 != 0 || h % 2 != 0 || src.len() < px + px / 2 || dst.len() < px {
        return false;
    }
    let (yp, uv) = src.split_at(px);
    for y in 0..h {
        let uvrow = &uv[(y / 2) * w..(y / 2) * w + w];
        for x in 0..w {
            let u = uvrow[x & !1];
            let v = uvrow[(x & !1) + 1];
            dst[y * w + x] = yuv_to_argb(yp[y * w + x], u, v);
        }
    }
    true
}
