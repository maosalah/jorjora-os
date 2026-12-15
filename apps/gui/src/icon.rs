//! Vector icon set, drawn with the anti-aliased canvas primitives so icons are
//! crisp at any size — no bitmap assets. Each icon fits an `s`×`s` box at (x, y)
//! and is tinted with a primary `col` plus built-in detail inks.

#![allow(dead_code)]

use crate::canvas::Canvas;
use crate::design::{self, radius};

#[derive(Clone, Copy)]
pub enum Icon {
    Folder,
    Terminal,
    Settings,
    Image,
    Window,
    Calculator,
    Document,
    Paint,
    Globe,
    Activity,
    Grid,
    Camera,
    Notes,
    CalendarApp,
    Reminders,
    Photos,
    Disk,
    Info,
    Screenshot,
}

const WHITE: u32 = 0xFFFFFF;
const SCREEN: u32 = 0x0E1422;

/// An app-icon tile: an `s`×`s` rounded square ("squircle") filled with a
/// top-lit vertical gradient of the app's brand colour, with a faint gloss
/// along the top edge. App glyphs are drawn over it in white.
pub fn tile(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    if s <= 0 {
        return;
    }
    let r = (s * 27 / 100).max(3) as u32;
    let top = design::mix(col, WHITE, 64);
    let bot = design::mix(col, 0x000000, 46);
    canvas.fill_round_rect_vgrad_aa(x, y, s as u32, s as u32, r, top, bot);
    // Gloss: a soft white sheen over the upper part.
    let gh = (s * 45 / 100).max(2) as u32;
    let inset = (s / 14).max(1);
    canvas.fill_round_rect_blend(x + inset, y + inset, (s - 2 * inset) as u32, gh, r.saturating_sub(inset as u32).max(2), 0x16FFFFFF);
}

pub fn draw(icon: Icon, canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    match icon {
        Icon::Folder => folder(canvas, x, y, s, col),
        Icon::Terminal => terminal(canvas, x, y, s, col),
        Icon::Settings => settings(canvas, x, y, s, col),
        Icon::Image => image(canvas, x, y, s, col),
        Icon::Window => window(canvas, x, y, s, col),
        Icon::Calculator => calculator(canvas, x, y, s, col),
        // These normally render from their SVG glyph (see `wm::icons::IconSet`);
        // the vector fallback only shows before the icon set has loaded.
        Icon::Document | Icon::Activity | Icon::Grid => window(canvas, x, y, s, col),
        Icon::Paint => image(canvas, x, y, s, col),
        Icon::Globe => settings(canvas, x, y, s, col),
        Icon::Camera => camera(canvas, x, y, s, col),
        Icon::Notes => notes(canvas, x, y, s, col),
        Icon::CalendarApp => calendar(canvas, x, y, s, col),
        Icon::Reminders => reminders(canvas, x, y, s, col),
        Icon::Photos => photos(canvas, x, y, s, col),
        Icon::Disk => disk(canvas, x, y, s, col),
        Icon::Info => info(canvas, x, y, s, col),
        Icon::Screenshot => screenshot(canvas, x, y, s, col),
    }
}

/// Notes: a notepad page with a yellow binding strip and ruled lines.
fn notes(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    let (px, py, pw, ph) = (x + pc(s, 12), y + pc(s, 6), pc(s, 76), pc(s, 88));
    canvas.fill_round_rect_aa(px, py, pw as u32, ph as u32, radius::MD, col);
    canvas.fill_round_top_aa(px, py, pw as u32, pc(s, 20) as u32, radius::MD, design::rgb(0xFFD25A), design::rgb(0xF5B32E));
    // Ruled lines.
    let th = pc(s, 5).max(1) as u32;
    for k in 0..4 {
        let ly = py + pc(s, 36) + k * pc(s, 13);
        let lw = if k == 3 { pc(s, 34) } else { pc(s, 54) };
        canvas.fill_round_rect_aa(px + pc(s, 11), ly, lw as u32, th, th / 2, design::shade(col, 74));
    }
}

/// Calendar: a page with a red header, two binder rings and a day grid with
/// today highlighted.
fn calendar(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    let (px, py, pw, ph) = (x + pc(s, 8), y + pc(s, 12), pc(s, 84), pc(s, 80));
    canvas.fill_round_rect_aa(px, py, pw as u32, ph as u32, radius::MD, col);
    canvas.fill_round_top_aa(px, py, pw as u32, pc(s, 22) as u32, radius::MD, design::rgb(0xFF6B6B), design::rgb(0xE5484D));
    // Binder rings.
    for rx in [px + pc(s, 24), px + pw - pc(s, 24)] {
        canvas.fill_round_rect_aa(rx - pc(s, 4), y + pc(s, 4), pc(s, 8).max(2) as u32, pc(s, 16) as u32, radius::SM, design::shade(col, 70));
    }
    // 4×3 grid of day cells; one is "today".
    let cell = pc(s, 12).max(2);
    for r in 0..3 {
        for c in 0..4 {
            let cx = px + pc(s, 13) + c * pc(s, 17);
            let cy = py + pc(s, 32) + r * pc(s, 15);
            let ink = if r == 1 && c == 2 { 0xE5484D } else { design::shade(col, 72) };
            canvas.fill_round_rect_aa(cx, cy, cell as u32, cell as u32, 2, ink);
        }
    }
}

/// Reminders: three list rows, each a coloured check circle and a text bar;
/// the first one is ticked.
fn reminders(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    let dots = [0xFF9F0A, 0x3B82F6, 0xE5484D];
    let rad = pc(s, 10).max(2);
    let th = pc(s, 9).max(2) as u32;
    for k in 0..3 {
        let cy = y + pc(s, 20) + k * pc(s, 30);
        let cx = x + pc(s, 14);
        canvas.fill_circle_aa(cx, cy, rad as u32, dots[k as usize]);
        if k == 0 {
            // A tick inside.
            let w = (pc(s, 3).max(1)) as u32;
            canvas.stroke_line_aa(cx - rad / 2, cy, cx - rad / 8, cy + rad / 2, w, WHITE);
            canvas.stroke_line_aa(cx - rad / 8, cy + rad / 2, cx + rad / 2, cy - rad / 2, w, WHITE);
        } else {
            canvas.fill_circle_aa(cx, cy, (rad - pc(s, 3).max(1)).max(1) as u32, design::shade(col, 92));
        }
        let lw = if k == 2 { pc(s, 44) } else { pc(s, 62) };
        canvas.fill_round_rect_aa(x + pc(s, 32), cy - th as i32 / 2, lw as u32, th, th / 2, col);
    }
}

/// Photos: a six-petal pinwheel of overlapping colour discs.
fn photos(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    let petals = [0xFF9F0A, 0xFFD60A, 0x34C759, 0x0A84FF, 0xBF5AF2, 0xFF375F];
    let (cx, cy) = (x + s / 2, y + s / 2);
    let d = pc(s, 22);
    // (sin, cos) × 1000 for 0°, 60°, … 300°.
    let dirs = [(0, 1000), (866, 500), (866, -500), (0, -1000), (-866, -500), (-866, 500)];
    for (k, (sn, cs)) in dirs.iter().enumerate() {
        canvas.fill_circle_aa(cx + d * sn / 1000, cy - d * cs / 1000, pc(s, 21).max(2) as u32, petals[k]);
    }
    canvas.fill_circle_aa(cx, cy, pc(s, 10).max(1) as u32, col);
}

/// Disk Utility: a drive body with a split face, an activity LED and screws.
fn disk(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    let (bx, by, bw, bh) = (x + pc(s, 4), y + pc(s, 20), pc(s, 92), pc(s, 60));
    canvas.fill_round_rect_aa(bx, by, bw as u32, bh as u32, radius::MD, col);
    // Lower face.
    let fy = by + pc(s, 34);
    canvas.fill_rect(bx + pc(s, 6), fy, (bw - pc(s, 12)) as u32, pc(s, 3).max(1) as u32, design::shade(col, 70));
    // Slot + LED.
    canvas.fill_round_rect_aa(bx + pc(s, 12), fy + pc(s, 10), pc(s, 40) as u32, pc(s, 6).max(2) as u32, 2, design::shade(col, 60));
    canvas.fill_circle_aa(bx + bw - pc(s, 16), fy + pc(s, 13), pc(s, 5).max(1) as u32, 0x46E6A4);
    // Screws.
    for sx in [bx + pc(s, 10), bx + bw - pc(s, 10)] {
        canvas.fill_circle_aa(sx, by + pc(s, 10), pc(s, 3).max(1) as u32, design::shade(col, 62));
    }
}

/// System Information: an "i" in a disc.
fn info(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    let (cx, cy) = (x + s / 2, y + s / 2);
    canvas.fill_circle_aa(cx, cy, pc(s, 46).max(3) as u32, col);
    let ink = 0x4A5AD8;
    canvas.fill_circle_aa(cx, y + pc(s, 28), pc(s, 7).max(1) as u32, ink);
    let bw = pc(s, 12).max(2);
    canvas.fill_round_rect_aa(cx - bw / 2, y + pc(s, 42), bw as u32, pc(s, 34) as u32, (bw / 2) as u32, ink);
}

/// Screenshot: a capture frame — four viewfinder corner brackets around a
/// picture (sun + hill) with a selection-crosshair dot.
fn screenshot(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    // The captured picture.
    let (px, py, pw, ph) = (x + pc(s, 20), y + pc(s, 24), pc(s, 60), pc(s, 50));
    canvas.fill_round_rect_aa(px, py, pw as u32, ph as u32, radius::SM, col);
    canvas.fill_circle_aa(px + pc(pw, 30), py + pc(ph, 34), pc(s, 7).max(1) as u32, 0xFFD25A);
    canvas.fill_round_rect_aa(px + pc(pw, 8), py + pc(ph, 62), pc(pw, 84) as u32, pc(ph, 28).max(1) as u32, radius::SM, design::shade(col, 70));
    // Corner brackets.
    let t = pc(s, 7).max(2);
    let l = pc(s, 22).max(3);
    let (x0, y0, x1, y1) = (x + pc(s, 6), y + pc(s, 8), x + s - pc(s, 6), y + s - pc(s, 8));
    for (cx, cy, dx, dy) in [(x0, y0, 1, 1), (x1, y0, -1, 1), (x0, y1, 1, -1), (x1, y1, -1, -1)] {
        let hx = if dx > 0 { cx } else { cx - l };
        let vy = if dy > 0 { cy } else { cy - l };
        let hy = if dy > 0 { cy } else { cy - t };
        let vx = if dx > 0 { cx } else { cx - t };
        canvas.fill_round_rect_aa(hx, hy, l as u32, t as u32, (t / 2) as u32, WHITE);
        canvas.fill_round_rect_aa(vx, vy, t as u32, l as u32, (t / 2) as u32, WHITE);
    }
}

/// Camera: a rounded body with a viewfinder bump, a ringed lens and a flash dot.
fn camera(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    // Viewfinder bump, then the body over it.
    canvas.fill_round_rect_aa(x + pc(s, 30), y + pc(s, 14), pc(s, 40) as u32, pc(s, 20) as u32, radius::SM, design::shade(col, 76));
    canvas.fill_round_rect_aa(x, y + pc(s, 24), s as u32, pc(s, 64) as u32, radius::MD, col);
    let (cx, cy) = (x + s / 2, y + pc(s, 56));
    canvas.fill_circle_aa(cx, cy, pc(s, 24).max(3) as u32, WHITE);
    canvas.fill_circle_aa(cx, cy, pc(s, 18).max(2) as u32, SCREEN);
    canvas.fill_circle_aa(cx, cy, pc(s, 9).max(1) as u32, 0x3A5488);
    canvas.fill_circle_aa(cx - pc(s, 6), cy - pc(s, 6), pc(s, 4).max(1) as u32, 0xC8D6F0);
    // Flash.
    canvas.fill_circle_aa(x + pc(s, 84), y + pc(s, 34), pc(s, 4).max(1) as u32, 0xFFC24A);
}

/// Calculator: a rounded body, a display strip, and a 2×2 keypad of dots.
fn calculator(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    canvas.fill_round_rect_aa(x + pc(s, 14), y + pc(s, 4), pc(s, 72) as u32, pc(s, 92) as u32, radius::MD, col);
    // Display.
    canvas.fill_round_rect_aa(x + pc(s, 24), y + pc(s, 14), pc(s, 52) as u32, pc(s, 22) as u32, radius::SM, SCREEN);
    // 2×3 keypad dots.
    let dot = pc(s, 7).max(2) as u32;
    for r in 0..3 {
        for c in 0..3 {
            let dx = x + pc(s, 27) + c * pc(s, 19);
            let dy = y + pc(s, 46) + r * pc(s, 16);
            canvas.fill_round_rect_aa(dx, dy, dot, dot, 1, WHITE);
        }
    }
}

#[inline]
fn pc(s: i32, p: i32) -> i32 {
    s * p / 100
}

fn folder(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    let body_y = y + pc(s, 30);
    let body_h = pc(s, 60) as u32;
    // Back tab.
    canvas.fill_round_rect_aa(x + pc(s, 4), body_y - pc(s, 16), pc(s, 48) as u32, pc(s, 24) as u32, radius::SM, design::shade(col, 76));
    // Body + sheen.
    canvas.fill_round_rect_aa(x, body_y, s as u32, body_h, radius::MD, col);
    canvas.fill_round_top_aa(x, body_y, s as u32, body_h / 2, radius::MD, design::rgb(design::mix(col, WHITE, 38)), design::rgb(col));
}

fn terminal(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    canvas.fill_round_rect_aa(x, y + pc(s, 8), s as u32, pc(s, 82) as u32, radius::MD, col);
    let (ix, iy) = (x + pc(s, 12), y + pc(s, 20));
    let (iw, ih) = (pc(s, 76) as u32, pc(s, 58) as u32);
    canvas.fill_round_rect_aa(ix, iy, iw, ih, radius::SM, SCREEN);
    // Chevron '>' + caret.
    let ink = 0x46E6A4;
    let u = pc(s, 7).max(2);
    let (gx, gy) = (ix + pc(s, 12), iy + pc(s, 14));
    for k in 0..3 {
        canvas.fill_rect(gx + k * u, gy + k * u, u as u32, u as u32, ink);
        canvas.fill_rect(gx + (2 - k) * u, gy + (2 + k) * u, u as u32, u as u32, ink);
    }
    canvas.fill_rect(ix + pc(s, 14), iy + ih as i32 - pc(s, 18), pc(s, 26) as u32, u.max(2) as u32, ink);
}

fn settings(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    let bx = x + pc(s, 9);
    let bw = pc(s, 82) as u32;
    let th = pc(s, 12).max(3) as u32;
    let knob = pc(s, 11).max(3);
    let knob_at = [62, 32, 74];
    for i in 0..3i32 {
        let by = y + pc(s, 18 + i * 30);
        canvas.fill_round_rect_aa(bx, by, bw, th, radius::SM, design::shade(col, 66));
        let kx = bx + pc(s, knob_at[i as usize]);
        let kcy = by + th as i32 / 2;
        canvas.fill_circle_aa(kx, kcy, knob as u32, col);
        canvas.fill_circle_aa(kx, kcy, (knob / 2).max(1) as u32, WHITE);
    }
}

fn image(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    canvas.fill_round_rect_aa(x, y + pc(s, 8), s as u32, pc(s, 82) as u32, radius::MD, col);
    let (ix, iy) = (x + pc(s, 12), y + pc(s, 20));
    let (iw, ih) = (pc(s, 76) as u32, pc(s, 58) as u32);
    canvas.fill_round_rect_aa(ix, iy, iw, ih, radius::SM, 0xF2F4F8);
    // Sun.
    canvas.fill_circle_aa(ix + iw as i32 - pc(s, 18), iy + pc(s, 16), pc(s, 9).max(2) as u32, 0xFFC24A);
    // Mountain.
    let base_y = iy + ih as i32 - pc(s, 6);
    let (th, halfb) = (pc(s, 30), pc(s, 30));
    let cx = ix + iw as i32 / 2;
    for ry in 0..th {
        let half = (th - ry) * halfb / th;
        canvas.fill_rect(cx - half, base_y - ry, (2 * half) as u32, 1, 0x4C82C8);
    }
}

fn window(canvas: &mut Canvas, x: i32, y: i32, s: i32, col: u32) {
    canvas.fill_round_rect_aa(x, y + pc(s, 10), s as u32, pc(s, 78) as u32, radius::MD, 0xF2F4F8);
    canvas.fill_round_top_aa(x, y + pc(s, 10), s as u32, pc(s, 24) as u32, radius::MD, design::rgb(col), design::rgb(design::shade(col, 78)));
}
