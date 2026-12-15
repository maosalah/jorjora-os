//! The built-in arrow cursor sprite + its size constants (the default
//! cursor and the fallback when no SVG cursor is set).

use alloc::vec;
use alloc::vec::Vec;

/// Built-in arrow sprite size (matches `CURSOR_ROWS`).
pub(super) const CURSOR_W: u32 = 12;
pub(super) const CURSOR_H: u32 = 19;
/// Max cursor sprite dimension (SVG cursors); sizes the save-under buffer.
pub(super) const CURSOR_MAX: u32 = 40;

/// Rasterize the built-in 12×19 arrow into an 0xAARRGGBB sprite (the default
/// cursor and fallback when no SVG cursor is set).
pub(super) fn arrow_sprite() -> Vec<u32> {
    let mut px = vec![0u32; (CURSOR_W * CURSOR_H) as usize];
    for (row, bytes) in CURSOR_ROWS.iter().enumerate() {
        for (col, &b) in bytes.iter().enumerate() {
            px[row * CURSOR_W as usize + col] = match b {
                b'#' => 0xff00_0000,
                b'.' => 0xffff_ffff,
                _ => 0,
            };
        }
    }
    px
}

// 12×19 arrow: '#' = black outline, '.' = white fill, ' ' = transparent.
// (Mirrors the kernel cursor bitmap so the look is unchanged.)
const CURSOR_ROWS: [&[u8; 12]; 19] = [
    b"#           ",
    b"##          ",
    b"#.#         ",
    b"#..#        ",
    b"#...#       ",
    b"#....#      ",
    b"#.....#     ",
    b"#......#    ",
    b"#.......#   ",
    b"#........#  ",
    b"#.....####  ",
    b"#..#..#     ",
    b"#.# #..#    ",
    b"## #..#     ",
    b"#  #..#     ",
    b"   #..#     ",
    b"    #..#    ",
    b"    #..#    ",
    b"     ##     ",
];
