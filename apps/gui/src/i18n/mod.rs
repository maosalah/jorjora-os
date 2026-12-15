//! Localization: string catalog, current locale, RTL mirroring, formatting.
//!
//! * [`tr`]`("power.shutdown")` → the string in the current locale (English
//!   fallback; an unknown key returns the key itself so gaps are visible).
//! * [`trf`]`("greeter.locked", "15")` fills the single `{}` placeholder.
//! * The locale comes from `DesktopConfig::locale` (lazily on first use);
//!   Settings → Language calls [`set_locale_id`] so the change is live.
//! * [`is_rtl`] lets layout code mirror itself for Arabic; [`mirror_x`] /
//!   [`mirror_rect`] do the arithmetic.
//! * [`fmt`] returns a locale-aware [`format::Fmt`] (numbers, dates, times).
//!
//! The catalog ([`strings`]), [`locale`] and [`format`] are pure and have
//! host unit tests; this module adds only the process-wide state.

pub mod format;
pub mod locale;
pub mod strings;
pub mod strings_apps;
pub mod strings_files;
pub mod strings_settings;
pub mod strings_accounts;
pub mod strings_camera;
pub mod strings_notes;
pub mod strings_calendar;
pub mod strings_reminders;
pub mod strings_screenshot;
pub mod strings_photos;
pub mod strings_diskutil;
pub mod strings_sysinfo;
pub mod strings_misc;
pub mod strings_notepad;
pub mod strings_paint;
pub mod strings_preview;
pub mod strings_shell;
pub mod strings_sysmon;
pub mod strings_term;
pub mod strings_toolkit;

use core::sync::atomic::{AtomicU8, Ordering};

pub use format::{DateTime, Fmt};
pub use locale::Locale;

use crate::widget::Rect;

const UNSET: u8 = 0xFF;
static LOCALE: AtomicU8 = AtomicU8::new(UNSET);
/// 0 = locale default, 1 = force Western digits, 2 = force Arabic-Indic digits.
static DIGITS: AtomicU8 = AtomicU8::new(0);

/// The current UI locale (loaded from `/etc/system/desktop.conf` on first use).
pub fn locale() -> Locale {
    let v = LOCALE.load(Ordering::Relaxed);
    if v != UNSET {
        return Locale::from_id(v);
    }
    reload()
}

/// Re-read the locale from `DesktopConfig` (e.g. after another process saved it).
pub fn reload() -> Locale {
    let id = crate::desktop_config::DesktopConfig::load().locale;
    LOCALE.store(Locale::from_id(id).id(), Ordering::Relaxed);
    Locale::from_id(id)
}

/// Switch the process's UI locale (does not persist — `DesktopConfig` does).
pub fn set_locale(loc: Locale) {
    LOCALE.store(loc.id(), Ordering::Relaxed);
    crate::text_layout::invalidate();
}

/// [`set_locale`] from a `DesktopConfig::locale` id.
pub fn set_locale_id(id: u8) {
    set_locale(Locale::from_id(id));
}

/// Override the digit shapes (None = locale default: Arabic-Indic for Arabic).
pub fn set_arabic_digits(v: Option<bool>) {
    DIGITS.store(
        match v {
            None => 0,
            Some(false) => 1,
            Some(true) => 2,
        },
        Ordering::Relaxed,
    );
}

/// Is the current locale right-to-left? Layout code consults this to mirror.
#[inline]
pub fn is_rtl() -> bool {
    locale().is_rtl()
}

/// Translate `key` in the current locale.
pub fn tr(key: &'static str) -> &'static str {
    strings::lookup(key, locale()).unwrap_or(key)
}

/// Translate `key` in a specific locale.
pub fn tr_in(key: &'static str, loc: Locale) -> &'static str {
    strings::lookup(key, loc).unwrap_or(key)
}

/// Translate `key` and substitute `arg` for its `{}` placeholder.
pub fn trf(key: &'static str, arg: &str) -> alloc::string::String {
    tr(key).replacen("{}", arg, 1)
}

/// A formatter for the current locale (honours [`set_arabic_digits`]).
pub fn fmt() -> Fmt {
    let mut f = Fmt::new(locale());
    match DIGITS.load(Ordering::Relaxed) {
        1 => f.arabic_digits = false,
        2 => f.arabic_digits = true,
        _ => {}
    }
    f
}

/// Mirror an x span `[x, x+w)` inside the container `[cx, cx+cw)` when the
/// locale is RTL (identity for LTR).
#[inline]
pub fn mirror_x(x: i32, w: i32, cx: i32, cw: i32) -> i32 {
    if is_rtl() {
        cx + cw - (x - cx) - w
    } else {
        x
    }
}

/// Mirror `r` horizontally inside `container` when the locale is RTL.
pub fn mirror_rect(r: Rect, container: Rect) -> Rect {
    Rect::new(mirror_x(r.x, r.w as i32, container.x, container.w as i32), r.y, r.w, r.h)
}

/// Start x for text of width `tw` in a box `[x, x+w)`: left-aligned for LTR,
/// right-aligned for RTL (with the same `pad` on the leading side).
#[inline]
pub fn align_start(x: i32, w: i32, tw: i32, pad: i32) -> i32 {
    if is_rtl() {
        x + w - pad - tw
    } else {
        x + pad
    }
}
