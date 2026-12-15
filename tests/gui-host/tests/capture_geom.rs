//! The compositor's screen-capture geometry (`apps/gui/src/wm/capture_geom.rs`,
//! compiled verbatim): area-selection handles, resizing / moving / clamping,
//! thumbnail sizing, file naming and alpha recovery for window captures.

extern crate alloc;

#[path = "../../../apps/gui/src/wm/capture_geom.rs"]
mod capture_geom;

use capture_geom::*;

const SCREEN: SRect = SRect::new(0, 0, 1000, 800);

#[test]
fn rect_from_points_normalises() {
    assert_eq!(SRect::from_points((50, 60), (10, 20)), SRect::new(10, 20, 40, 40));
    assert_eq!(SRect::from_points((5, 5), (5, 5)), SRect::new(5, 5, 0, 0));
    assert!(SRect::new(5, 5, 0, 3).is_empty());
    assert_eq!(SRect::new(-10, -10, 30, 30).intersect(SCREEN), SRect::new(0, 0, 20, 20));
    assert!(SRect::new(2000, 0, 5, 5).intersect(SCREEN).is_empty());
}

#[test]
fn handles_hit_corners_edges_and_inside() {
    let r = SRect::new(100, 100, 200, 100);
    assert_eq!(handle_at(r, 100, 100, 6), Some(Handle::NW));
    assert_eq!(handle_at(r, 303, 198, 6), Some(Handle::SE));
    assert_eq!(handle_at(r, 300, 100, 6), Some(Handle::NE));
    assert_eq!(handle_at(r, 100, 200, 6), Some(Handle::SW));
    assert_eq!(handle_at(r, 200, 99, 6), Some(Handle::N));
    assert_eq!(handle_at(r, 200, 202, 6), Some(Handle::S));
    // Along an edge away from its midpoint still grabs the edge.
    assert_eq!(handle_at(r, 140, 103, 6), Some(Handle::N));
    assert_eq!(handle_at(r, 298, 130, 6), Some(Handle::E));
    assert_eq!(handle_at(r, 102, 170, 6), Some(Handle::W));
    assert_eq!(handle_at(r, 200, 150, 6), Some(Handle::Move));
    assert_eq!(handle_at(r, 20, 20, 6), None);
    assert_eq!(handle_at(SRect::new(0, 0, 0, 0), 0, 0, 6), None);
}

#[test]
fn tiny_selection_prefers_corners() {
    // Handles overlap on a 6-px selection: the corner wins over the edge.
    let r = SRect::new(10, 10, 6, 6);
    assert_eq!(handle_at(r, 16, 16, 4), Some(Handle::SE));
}

#[test]
fn drag_edges_and_flip() {
    let r = SRect::new(100, 100, 200, 100);
    assert_eq!(drag_handle(r, Handle::E, 50, 999, SCREEN), SRect::new(100, 100, 250, 100));
    assert_eq!(drag_handle(r, Handle::N, 999, -40, SCREEN), SRect::new(100, 60, 200, 140));
    assert_eq!(drag_handle(r, Handle::SE, -10, 20, SCREEN), SRect::new(100, 100, 190, 120));
    // Dragging the west edge past the east one flips (normalised).
    assert_eq!(drag_handle(r, Handle::W, 260, 0, SCREEN), SRect::new(300, 100, 60, 100));
    // Clamped to the screen.
    assert_eq!(drag_handle(r, Handle::NW, -500, -500, SCREEN), SRect::new(0, 0, 300, 200));
    assert_eq!(drag_handle(r, Handle::SE, 5000, 5000, SCREEN), SRect::new(100, 100, 900, 700));
}

#[test]
fn move_keeps_size_and_stays_on_screen() {
    let r = SRect::new(100, 100, 200, 100);
    assert_eq!(drag_handle(r, Handle::Move, 30, -20, SCREEN), SRect::new(130, 80, 200, 100));
    assert_eq!(drag_handle(r, Handle::Move, -500, -500, SCREEN), SRect::new(0, 0, 200, 100));
    assert_eq!(drag_handle(r, Handle::Move, 5000, 5000, SCREEN), SRect::new(800, 700, 200, 100));
}

#[test]
fn handle_points_are_on_the_outline() {
    let r = SRect::new(10, 20, 100, 50);
    for (h, x, y) in handle_points(r) {
        assert!(x == r.x || x == r.x1() || x == r.x + r.w / 2, "{h:?}");
        assert!(y == r.y || y == r.y1() || y == r.y + r.h / 2, "{h:?}");
        assert_eq!(handle_at(r, x, y, 3), Some(h));
    }
}

#[test]
fn thumbnails_keep_aspect() {
    assert_eq!(thumb_size(1920, 1080, 208, 128), (208, 117));
    assert_eq!(thumb_size(400, 1600, 208, 128), (32, 128));
    assert_eq!(thumb_size(100, 50, 208, 128), (100, 50), "never upscaled");
    assert_eq!(thumb_size(0, 50, 208, 128), (1, 1));
    assert_eq!(thumb_size(10000, 1, 208, 128), (208, 1));
}

#[test]
fn file_name_format() {
    assert_eq!(shot_file_name(2026, 10, 3, 9, 5, 7), "Screenshot-2026-10-03-090507.png");
}

#[test]
fn alpha_recovered_from_black_and_white_renders() {
    // Opaque, transparent, and a 50 % red edge pixel.
    let black = [0x00336699u32, 0x00000000, 0x00800000];
    let white = [0x00336699u32, 0x00FFFFFF, 0x00FF7F7F];
    let mut out = Vec::new();
    alpha_from_black_white(&black, &white, &mut out);
    assert_eq!(out[0], 0xFF336699);
    assert_eq!(out[1], 0);
    let a = out[2] >> 24;
    assert!((126..=130).contains(&a), "alpha {a}");
    let r = (out[2] >> 16) & 255;
    assert!(r >= 250, "un-premultiplied red {r}");
    assert!(out[2] & 0xFFFF <= 0x0202);
}
