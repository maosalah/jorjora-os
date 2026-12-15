//! Host harness for the MikroOS GUI toolkit.
//!
//! The real `apps/gui/src` modules are compiled here verbatim through
//! `#[path]` includes so that `crate::canvas`, `crate::widget`, ... resolve
//! exactly as they do in `mikro_gui`. Only [`sys`] is replaced: a host shim
//! for the syscall layer (`libmikro` is x86-64 inline asm). No syscalls:
//! memory commit zeroes, files map to `apps/gui/assets`, the clipboard is
//! in-memory, presents are captured, config writes are refused.
//!
//! Not included (not needed by the tested modules, and they pull in IPC /
//! process plumbing): wm, terminal_view, filedialog, gfx, rt, settings,
//! animation.
//!
//! The included code keeps process-wide unsynchronised state (text-layout
//! fallback/shaping caches, locale, text scale, the shim clipboard), so every
//! test must hold [`serial`] while touching it.

#![allow(dead_code, unused_imports, unused_variables, unused_mut, unused_unsafe)]
#![allow(clippy::all)]
#![allow(static_mut_refs)]

extern crate alloc;

// ── Real GUI sources ─────────────────────────────────────────────────────────
#[path = "../../../apps/gui/src/canvas/mod.rs"]
pub mod canvas;
#[path = "../../../apps/gui/src/design.rs"]
pub mod design;
// Real config parser: `/etc/system/desktop.conf` is absent on the host, so
// `DesktopConfig::load()` yields the built-in defaults (writes are refused).
#[path = "../../../apps/gui/src/desktop_config.rs"]
pub mod desktop_config;
#[path = "../../../apps/gui/src/icon.rs"]
pub mod icon;
#[path = "../../../apps/gui/src/surface.rs"]
pub mod surface;
#[path = "../../../apps/gui/src/text_layout/mod.rs"]
pub mod text_layout;
#[path = "../../../apps/gui/src/widget/mod.rs"]
pub mod widget;
#[path = "../../../apps/gui/src/wsproto.rs"]
pub mod wsproto;

// Same re-exports as apps/gui/src/lib.rs.
pub use mikro_font::{font, ttf};
pub use mikro_image as image;

// Real localisation module: the locale comes from DesktopConfig (absent on
// the host → English); tests switch it with `i18n::set_locale`.
#[path = "../../../apps/gui/src/i18n/mod.rs"]
pub mod i18n;

// ── Host shim ────────────────────────────────────────────────────────────────
pub mod sys;

// ── Test support ─────────────────────────────────────────────────────────────
pub mod golden;
pub mod ppm;

use std::sync::{Mutex, MutexGuard};

static SERIAL: Mutex<()> = Mutex::new(());

/// Serialise tests that touch the GUI's process-wide state (single-threaded on
/// the real OS). Poison-tolerant so one failing test doesn't cascade.
pub fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// Absolute path of the repository root (two levels above this crate).
pub fn repo_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
}

/// Load the bundled UI font (NotoSans-Regular) as a `Ttf`.
pub fn ui_font() -> ttf::Ttf {
    let p = repo_root().join("apps/gui/assets/fonts/NotoSans-Regular.ttf");
    let bytes = std::fs::read(&p).unwrap_or_else(|e| panic!("read {}: {e}", p.display()));
    ttf::Ttf::load_owned(bytes).expect("parse NotoSans-Regular.ttf")
}

/// Copy the canvas backbuffer out (`0x00RRGGBB` per pixel, row-major).
pub fn pixels(c: &canvas::Canvas) -> Vec<u32> {
    let mut v = Vec::new();
    c.capture_buf(&mut v);
    v
}
