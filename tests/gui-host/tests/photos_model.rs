//! Host tests for the Photos app's pure helpers (`apps/gui/photos/src/model.rs`):
//! file-type checks, header sniffing, thumbnail-cache keys, favorites
//! parsing, grouping by date, grid geometry and the thumbnail resampler.

extern crate alloc;

#[allow(dead_code)]
#[path = "../../../apps/gui/photos/src/model.rs"]
mod model;

use model::*;

#[test]
fn photo_names() {
    assert!(is_photo_name("/a/b/IMG_1.JPG"));
    assert!(is_photo_name("x.jpeg"));
    assert!(is_photo_name("x.png") && is_photo_name("x.gif") && is_photo_name("x.bmp"));
    assert!(!is_photo_name("x.svg"));
    assert!(!is_photo_name(".favorites"));
    assert!(!is_photo_name("/p/.hidden.png"));
    assert!(!is_photo_name("noext"));
    assert_eq!(ext_of("/a.b/c"), "");
    assert_eq!(numbered_name("a.png", 2), "a 2.png");
    assert_eq!(numbered_name("album", 3), "album 3");
    assert!(is_within("/Users/u/Pictures/x.png", "/Users/u/Pictures"));
    assert!(is_within("/Users/u/Pictures/x.png", "/Users/u/Pictures/"));
    assert!(!is_within("/Users/u/PicturesX/x.png", "/Users/u/Pictures"));
    assert!(!is_within("/Users/u/Pictures", "/Users/u/Pictures"));
    assert_eq!(clean_album_name("  Trip/2026  ").as_deref(), Some("Trip2026"));
    assert_eq!(clean_album_name(".."), None);
    assert_eq!(clean_album_name("   "), None);
    assert_eq!(clean_album_name(".hidden"), None);
}

#[test]
fn sniff_headers() {
    let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
    png.extend_from_slice(&640u32.to_be_bytes());
    png.extend_from_slice(&480u32.to_be_bytes());
    assert_eq!(sniff(&png), Some((Format::Png, 640, 480)));

    let gif = b"GIF89a\x40\x01\xF0\x00".to_vec();
    assert_eq!(sniff(&gif), Some((Format::Gif, 320, 240)));

    let mut bmp = vec![0u8; 30];
    bmp[0] = b'B';
    bmp[1] = b'M';
    bmp[18..22].copy_from_slice(&100i32.to_le_bytes());
    bmp[22..26].copy_from_slice(&(-50i32).to_le_bytes());
    assert_eq!(sniff(&bmp), Some((Format::Bmp, 100, 50)));

    // JPEG: SOI, an APP0 segment, then SOF0 (h=300, w=400).
    let mut jpg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00];
    jpg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x11, 0x08, 0x01, 0x2C, 0x01, 0x90, 0x03]);
    jpg.extend_from_slice(&[0; 9]);
    assert_eq!(sniff(&jpg), Some((Format::Jpeg, 400, 300)));
    // DHT (C4) is not a frame header.
    let jpg2 = vec![0xFF, 0xD8, 0xFF, 0xC4, 0x00, 0x02, 0xFF, 0xDA, 0x00, 0x02];
    assert_eq!(sniff(&jpg2), None);
    assert_eq!(sniff(b"hello"), None);
    assert_eq!(sniff(&[0xFF, 0xD8, 0xFF]), None);
}

#[test]
fn thumb_keys() {
    let a = thumb_key("/p/a.png", 100, 5);
    assert_eq!(a, thumb_key("/p/a.png", 100, 5));
    assert_ne!(a, thumb_key("/p/a.png", 101, 5));
    assert_ne!(a, thumb_key("/p/a.png", 100, 6));
    assert_ne!(a, thumb_key("/p/b.png", 100, 5));
    let f = thumb_file_name(0xAB);
    assert_eq!(f, "00000000000000ab.png");
}

#[test]
fn favorites_roundtrip() {
    let text = "# c\n/a/x.png\n\n  /a/y.jpg  \r\n/a/x.png\nrelative.png\n";
    let favs = parse_favorites(text);
    assert_eq!(favs, vec!["/a/x.png".to_string(), "/a/y.jpg".to_string()]);
    assert_eq!(parse_favorites(&serialize_favorites(&favs)), favs);
}

#[test]
fn grouping() {
    // 2026-10-14 12:00 UTC and 2026-10-13 / 2026-09-30.
    let d14 = 1_791_979_200i64;
    let times = [d14 + 3600, d14, d14 - DAY, d14 - 14 * DAY];
    let days = sections(&times, GroupBy::Day);
    assert_eq!(days.len(), 3);
    assert_eq!((days[0].start, days[0].len), (0, 2));
    assert_eq!((days[1].start, days[1].len), (2, 1));
    assert_eq!(civil(days[0].key), (2026, 10, 14));
    let months = sections(&times, GroupBy::Month);
    assert_eq!(months.len(), 2);
    assert_eq!(month_of_key(months[0].key), (2026, 10));
    assert_eq!(month_of_key(months[1].key), (2026, 9));
    assert_eq!((months[0].len, months[1].len), (3, 1));
    assert!(sections(&[], GroupBy::Day).is_empty());
}

#[test]
fn grid_geometry() {
    // Width 500, pad 20 → 460 avail; tiles 100 + gap 4 → 4 columns.
    let g = Grid::new(&[6, 3], 500, 100, 4, 20, 40);
    assert_eq!(g.cols, 4);
    assert_eq!(g.tile, 100);
    assert_eq!(g.count(), 9);
    assert_eq!(g.locate(5), Some((0, 5)));
    assert_eq!(g.locate(6), Some((1, 0)));
    assert_eq!(g.locate(9), None);
    let (x, y, w, _) = g.item_rect(5).unwrap();
    assert_eq!(w, 100);
    assert_eq!(x, g.x0 + 104);
    assert_eq!(y, 10 + 40 + 104);
    // Hit-testing finds the same item at its centre, nothing in gaps.
    assert_eq!(g.hit(x + 50, y + 50), Some(5));
    assert_eq!(g.hit(x + 101, y + 50), None);
    assert_eq!(g.hit(x + 50, 15), None); // header
    // Every item is hit at its own rect.
    for i in 0..9 {
        let (x, y, w, h) = g.item_rect(i).unwrap();
        assert_eq!(g.hit(x + w / 2, y + h / 2), Some(i));
    }
    // Rubber band over the first row of section 0.
    let (x0, y0, _, _) = g.item_rect(0).unwrap();
    let mut got = g.items_in(x0 - 2, y0 + 10, x0 + 210, y0 + 20);
    got.sort();
    assert_eq!(got, vec![0, 1, 2]);
    // Keyboard navigation across rows and sections.
    assert_eq!(g.nav(1, 0, 1), 5);
    assert_eq!(g.nav(2, 0, 1), 5); // row below is short: last item
    assert_eq!(g.nav(5, 0, 1), 7); // into section 1, same column
    assert_eq!(g.nav(7, 0, -1), 5);
    assert_eq!(g.nav(6, 0, -1), 4);
    assert_eq!(g.nav(0, -1, 0), 0);
    assert_eq!(g.nav(8, 1, 0), 8);
    // Total height: two headers + 2 rows + 1 row.
    assert_eq!(g.total_h, 10 + 40 + 2 * 104 + 40 + 104 + 20);
}

#[test]
fn square_thumbnails() {
    // 4×2 image: left half red, right half blue → centre square = cols 1..3.
    let r = 0xFFFF0000u32;
    let b = 0xFF0000FFu32;
    let src = vec![r, r, b, b, r, r, b, b];
    let t = square_thumb(&src, 4, 2, 2);
    assert_eq!(t, vec![r, b, r, b]);
    // Transparent pixels land on the checkerboard (opaque output).
    let t2 = square_thumb(&[0u32; 16], 4, 4, 2);
    assert!(t2.iter().all(|&p| p >> 24 == 0xFF && p & 0xFFFFFF >= 0xE00000));
    // Rotation round trip.
    let px: Vec<u32> = (0..6).collect();
    let cw = rotate90(&px, 3, 2, true);
    assert_eq!(cw, vec![3, 0, 4, 1, 5, 2]);
    assert_eq!(rotate90(&cw, 2, 3, false), px);
}
