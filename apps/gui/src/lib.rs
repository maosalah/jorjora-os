//! MikroOS Ring-3 GUI library (`mikro_gui`).
//!
//! The shared GUI code — syscall wrappers, font/image decoding, the canvas
//! renderer, the widget toolkit, the window manager, the terminal view, and the
//! window-server protocol — lives here as ONE library crate. Each program under
//! `src/bin/` is a thin entrypoint that links this library plus its own
//! per-binary runtime (`rt.rs`: `_start`, panic handler, and a heap sized by the
//! binary's `GUI_HEAP_SIZE`). Before this crate existed, every binary re-included
//! these modules via `#[path = "../*.rs"] mod …`, so ~10k lines (canvas, wm,
//! widget, terminal_view) were recompiled into all nine binaries.
#![no_std]
#![allow(dead_code)]

extern crate alloc;

pub mod animation;
pub mod apptheme;
pub mod canvas;
pub mod design;
pub mod desktop_config;
pub mod filedialog;
// Font rasterizers now live in their own pure crate; re-exported as `crate::font`
// / `crate::ttf` so existing call sites are unchanged.
pub use mikro_font::{font, ttf};
pub mod gfx;
pub mod i18n;
pub mod icon;
pub mod pim;
// Image decoders now live in their own pure crate; re-exported as `crate::image`
// so existing `crate::image::{Image, decode, ...}` call sites are unchanged.
pub use mikro_image as image;
pub mod settings;
pub mod surface;
pub mod sys;
pub mod terminal_view;
pub mod text_layout;
pub mod widget;
pub mod wm;
pub mod wsproto;
