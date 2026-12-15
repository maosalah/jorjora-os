//! `mikro-font` — MikroOS font rasterizers and text layout.
//!
//! Pure (`#![no_std]` + `alloc`) code with no dependency on the kernel,
//! syscalls, or the renderer:
//!   * [`font`]  — the compact bitmap font format.
//!   * [`ttf`]   — a minimal TrueType glyph rasterizer.
//!   * [`bidi`]  — the Unicode Bidirectional Algorithm (UAX #9) core.
//!   * [`otl`]   — OpenType layout (GSUB/GPOS/GDEF) lookups.
//!   * [`shape`] — the text shaping pipeline (bidi + Arabic joining + OTL).
//!   * [`names`] — `name` table (family/style) reader for the font manager.
//! The GUI re-exports these as `crate::font` / `crate::ttf` / ….
//!
//! Host tests: run from outside the repo so the bare-metal `.cargo/config.toml`
//! does not apply, e.g.
//! `cd /tmp && cargo test --manifest-path <repo>/Cargo.toml -p mikro-font`.
#![cfg_attr(not(test), no_std)]
#![allow(dead_code)]

extern crate alloc;

pub mod bidi;
pub mod font;
pub mod names;
pub mod otl;
pub mod shape;
pub mod ttf;
