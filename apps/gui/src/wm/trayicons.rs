//! Shelf/tray status icons, drawn as vectors around a centre-line `cy`.

use crate::canvas::Canvas;

use super::*;

// ── Shelf status icons (vector, drawn around a centre-line `cy`) ──────────────

/// Search magnifier with a diagonal handle.
pub(super) fn draw_magnifier(canvas: &mut Canvas, x: i32, cy: i32, col: u32) {
    let (lx, ly) = (x - 1, cy - 2);
    canvas.fill_circle_aa(lx, ly, 6, col);
    canvas.fill_circle_aa(lx, ly, 4, SHELF_BG());
    for k in 0..5 {
        canvas.put(lx + 4 + k, ly + 4 + k, col);
        canvas.put(lx + 5 + k, ly + 4 + k, col);
    }
}

/// Microphone (capsule body + cradle + stand).
pub(super) fn draw_mic(canvas: &mut Canvas, x: i32, cy: i32, col: u32) {
    canvas.fill_round_rect_aa(x - 3, cy - 8, 6, 9, 3, col);
    canvas.fill_rect(x - 5, cy - 1, 1, 3, col);
    canvas.fill_rect(x + 4, cy - 1, 1, 3, col);
    canvas.fill_rect(x - 5, cy + 2, 10, 1, col);
    canvas.fill_rect(x, cy + 2, 1, 4, col);
    canvas.fill_rect(x - 3, cy + 6, 7, 1, col);
}

/// Wi-Fi signal fan: three arcs + a base dot, clipped to an upward cone.
pub(super) fn draw_wifi(canvas: &mut Canvas, x: i32, cy: i32, col: u32) {
    let ax = x + 9;
    let ay = cy + 5;
    for dy in -12i32..=0 {
        for dx in -12i32..=12 {
            if dx.abs() * 7 > -dy * 13 {
                continue; // outside the fan
            }
            let d2 = dx * dx + dy * dy;
            // Three 2px-thick arcs (radii ~3..5, 6..8, 9..11).
            let band = |r: i32| d2 >= r * r && d2 < (r + 2) * (r + 2);
            if band(3) || band(6) || band(9) {
                canvas.put(ax + dx, ay + dy, col);
            }
        }
    }
    canvas.fill_circle_aa(ax, ay, 2, col); // base dot
}

/// Speaker with two sound waves (right-half arcs).
pub(super) fn draw_volume(canvas: &mut Canvas, x: i32, cy: i32, col: u32) {
    canvas.fill_rect(x + 1, cy - 2, 3, 5, col); // box
    for i in 0..5 {
        let hh = 2 + i; // flared cone
        canvas.fill_rect(x + 4 + i, cy - hh, 1, (2 * hh + 1) as u32, col);
    }
    let wx = x + 11;
    for (r, n) in [(4i32, 4i32), (7, 6)] {
        for ddy in -n..=n {
            let ddx = crate::canvas::isqrt((r * r - ddy * ddy).max(0) as u32) as i32;
            canvas.put(wx + ddx, cy + ddy, col);
        }
    }
}

/// Notification bell (dome + flared base + clapper).
pub(super) fn draw_bell(canvas: &mut Canvas, x: i32, cy: i32, col: u32) {
    let bx = x + 9;
    canvas.fill_round_rect_aa(bx - 1, cy - 10, 2, 3, 1, col); // top knob
    for j in 0..10 {
        let hw = 3 + j * 4 / 10;
        canvas.fill_rect(bx - hw, cy - 7 + j, (2 * hw) as u32, 1, col);
    }
    canvas.fill_round_rect_aa(bx - 8, cy + 3, 16, 2, 1, col); // base rim
    canvas.fill_circle_aa(bx, cy + 7, 2, col); // clapper
}

/// Battery outline + nub + charge level.
pub(super) fn draw_battery(canvas: &mut Canvas, x: i32, cy: i32, col: u32) {
    canvas.fill_round_rect_aa(x, cy - 4, 16, 9, 2, col);
    canvas.fill_round_rect_aa(x + 1, cy - 3, 14, 7, 1, SHELF_BG());
    canvas.fill_rect(x + 16, cy - 2, 2, 4, col); // positive terminal nub
    canvas.fill_round_rect_aa(x + 2, cy - 2, 10, 5, 1, design::mix(col, 0x4FD17A, 70)); // ~70% charge
}

// ── Date / time helpers (integer only) ───────────────────────────────────────

