//! Thumbnails: a memory-bounded LRU of tiles (opaque square pixel buffers at
//! the exact device size they are drawn at, so drawing one is a row memcpy)
//! in front of an on-disk cache of 256×256 PNG base thumbnails
//! (`~/.cache/thumbs/<key>.png`, keyed by path + size + mtime).
//!
//! Building a tile: the disk cache when present (a small PNG decode), else a
//! decode of the photo (the slow part under emulation — the caller spreads
//! these over frames; JPEGs decode at a reduced DCT scale that still covers
//! the base size), whose centre square is resampled to the base size, written to the disk cache, then scaled to the tile size. Photos too
//! large to decode within the heap are marked failed and drawn as a
//! placeholder.

use alloc::string::String;
use alloc::vec::Vec;

use mikro_gui::image::{self, Image};
use mikro_gui::sys;

use crate::library::{self, cpath, Photo};
use crate::model::{self, THUMB_BASE};

/// Largest photo decoded (pixels): 12 MP is 48 MiB decoded.
pub const MAX_DECODE_PX: u64 = 12_000_000;
/// Largest file read for decoding.
pub const MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
/// Memory for cached tiles.
const TILE_BUDGET: usize = 20 * 1024 * 1024;

struct Tile {
    key: u64,
    size: u32,
    px: Vec<u32>,
    used: u64,
}

pub struct Thumbs {
    dir: String,
    tiles: Vec<Tile>,
    bytes: usize,
    clock: u64,
    failed: Vec<u64>,
}

pub enum Build {
    Ready,
    Failed,
    /// Not in the disk cache; needs a full decode (not allowed this call).
    NeedsDecode,
}

impl Thumbs {
    pub fn new(home: &str) -> Thumbs {
        let cache = model::join(home, ".cache");
        let dir = model::join(&cache, "thumbs");
        let _ = sys::mkdir(&cpath(&cache), 0o700);
        let _ = sys::mkdir(&cpath(&dir), 0o700);
        Thumbs { dir, tiles: Vec::new(), bytes: 0, clock: 0, failed: Vec::new() }
    }

    /// Index of the tile for `key` at exactly `size`, marking it used.
    pub fn exact(&mut self, key: u64, size: u32) -> Option<usize> {
        let i = self.tiles.iter().position(|t| t.key == key && t.size == size)?;
        self.clock += 1;
        self.tiles[i].used = self.clock;
        Some(i)
    }

    /// Any tile for `key` (the closest size) — a stand-in while the exact
    /// size is being built (e.g. right after a zoom).
    pub fn any(&self, key: u64, size: u32) -> Option<usize> {
        self.tiles
            .iter()
            .enumerate()
            .filter(|(_, t)| t.key == key)
            .min_by_key(|(_, t)| (t.size as i64 - size as i64).abs())
            .map(|(i, _)| i)
    }

    pub fn tile(&self, i: usize) -> (&[u32], u32) {
        let t = &self.tiles[i];
        (&t.px, t.size)
    }

    pub fn is_failed(&self, key: u64) -> bool {
        self.failed.contains(&key)
    }

    fn insert(&mut self, key: u64, size: u32, px: Vec<u32>) {
        let need = px.len() * 4;
        while self.bytes + need > TILE_BUDGET && !self.tiles.is_empty() {
            let (i, _) = self.tiles.iter().enumerate().min_by_key(|(_, t)| t.used).unwrap();
            let t = self.tiles.swap_remove(i);
            self.bytes -= t.px.len() * 4;
        }
        self.clock += 1;
        self.bytes += need;
        self.tiles.retain(|t| !(t.key == key && t.size == size));
        self.tiles.push(Tile { key, size, px, used: self.clock });
    }

    fn disk_path(&self, key: u64) -> String {
        model::join(&self.dir, &model::thumb_file_name(key))
    }

    /// Scale an opaque base thumbnail to the tile size and cache it.
    fn insert_from_base(&mut self, key: u64, base: &Image, size: u32) {
        let px = if base.w == size && base.h == size {
            base.px.clone()
        } else {
            image::scale(base, size, size).px
        };
        self.insert(key, size, px);
    }

    /// Make the tile for `p` at `size` (device px).
    pub fn build(&mut self, p: &Photo, size: u32, allow_decode: bool) -> Build {
        if self.is_failed(p.key) {
            return Build::Failed;
        }
        // 1. Another size of this tile already in memory — rescale the
        //    largest one when it is at least as big (no disk access).
        if let Some(i) = self.tiles.iter().enumerate().filter(|(_, t)| t.key == p.key && t.size >= size).max_by_key(|(_, t)| t.size).map(|(i, _)| i) {
            let src = Image { w: self.tiles[i].size, h: self.tiles[i].size, px: self.tiles[i].px.clone() };
            self.insert_from_base(p.key, &src, size);
            return Build::Ready;
        }
        // 2. The disk cache.
        if let Some(bytes) = sys::read_file_all(&cpath(&self.disk_path(p.key))) {
            if let Ok(img) = image::png::decode(&bytes) {
                if img.w > 0 && img.w == img.h {
                    self.insert_from_base(p.key, &img, size);
                    return Build::Ready;
                }
            }
        }
        if !allow_decode {
            return Build::NeedsDecode;
        }
        // 3. Decode the photo itself (JPEGs at the smallest DCT scale whose
        //    short side still covers the base thumbnail).
        match decode_photo_thumb(&p.path, THUMB_BASE) {
            Ok(img) => {
                self.store_from_image(p, &img, size);
                Build::Ready
            }
            Err(_) => {
                self.failed.push(p.key);
                Build::Failed
            }
        }
    }

    /// Cache `p`'s thumbnail from an already decoded image (the viewer's),
    /// writing the disk cache; also caches a tile at `size` when non-zero.
    pub fn store_from_image(&mut self, p: &Photo, img: &Image, size: u32) {
        let side = img.w.min(img.h).max(1);
        let base_side = side.min(THUMB_BASE);
        let px = model::square_thumb(&img.px, img.w, img.h, base_side);
        let base = Image { w: base_side, h: base_side, px };
        let png = image::png::encode(&base);
        let _ = sys::write_file(&cpath(&self.disk_path(p.key)), &png);
        if size > 0 {
            self.insert_from_base(p.key, &base, size);
        }
        self.failed.retain(|&k| k != p.key);
    }

    pub fn has_disk(&self, key: u64) -> bool {
        library::exists(&self.disk_path(key))
    }

    /// Drop every tile (e.g. on low memory before a huge decode).
    pub fn clear(&mut self) {
        self.tiles.clear();
        self.bytes = 0;
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DecodeErr {
    Unreadable,
    TooLarge,
    Corrupt,
}

/// Read + decode a photo for a thumbnail at least `min_side` px on its short
/// side (first frame for GIFs; JPEGs via the reduced-scale decoder), refusing
/// files and images beyond the limits (dimensions come from the header,
/// before decoding).
pub fn decode_photo_thumb(path: &str, min_side: u32) -> Result<Image, DecodeErr> {
    let st = library::stat(path).ok_or(DecodeErr::Unreadable)?;
    if st.size > MAX_FILE_BYTES {
        return Err(DecodeErr::TooLarge);
    }
    let bytes = library::read_limited(path, MAX_FILE_BYTES).ok_or(DecodeErr::Unreadable)?;
    if let Some((_, w, h)) = model::sniff(&bytes) {
        if w as u64 * h as u64 > MAX_DECODE_PX || w == 0 || h == 0 {
            return Err(DecodeErr::TooLarge);
        }
    }
    image::decode_thumbnail(&bytes, min_side, min_side).map_err(|_| DecodeErr::Corrupt)
}
