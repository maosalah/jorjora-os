//! App appearance follows the system (Settings → Theme / quick settings):
//! light or dark, and the accent colour. Each app calls [`init`] once at
//! startup and [`poll`] from its main loop; `poll` re-reads `desktop.conf`
//! about once a second and reports a change so the app repaints in the new
//! theme (or UI language) without being restarted.

use core::sync::atomic::{AtomicI64, AtomicU32, Ordering};

use crate::desktop_config::DesktopConfig;
use crate::design::color;
use crate::sys;
use crate::widget::Theme;
use crate::wm::palette;

static LAST_POLL: AtomicI64 = AtomicI64::new(0);
/// The applied accent colour (presets and the custom accent alike).
static ACCENT: AtomicU32 = AtomicU32::new(u32::MAX);
static UI_SCALE: AtomicU32 = AtomicU32::new(1);

/// Effective UI scale for this screen: 2 when Settings → Display asks for
/// 200 % AND the screen still leaves at least 960×540 logical pixels (the
/// same rule the shell uses), else 1.
fn effective_scale(cfg: &DesktopConfig) -> u32 {
    if cfg.ui_scale < 200 {
        return 1;
    }
    match sys::fb_info() {
        Some(i) if i.width / 2 >= 960 && i.height / 2 >= 540 => 2,
        _ => 1,
    }
}

/// The UI scale apps lay themselves out with (1 or 2): logical size =
/// window size ÷ scale, pointer coordinates ÷ scale, drawing × scale.
pub fn ui_scale() -> i32 {
    UI_SCALE.load(Ordering::Relaxed).max(1) as i32
}

fn apply(cfg: &DesktopConfig) -> bool {
    let scale = effective_scale(cfg);
    let scale_changed = UI_SCALE.swap(scale, Ordering::Relaxed) != scale;
    // Settings → Language: switch this app's UI language live too (every app
    // polls here, so a language change reaches all of them within ~1 s).
    let locale = crate::i18n::locale::Locale::from_id(cfg.locale);
    let locale_changed = crate::i18n::locale() != locale;
    if locale_changed {
        crate::i18n::set_locale(locale);
    }
    let changed = scale_changed
        || locale_changed
        || palette::is_dark() != cfg.dark_mode
        || ACCENT.load(Ordering::Relaxed) != cfg.accent_color();
    palette::set_dark(cfg.dark_mode);
    color::set_accent(cfg.accent_color());
    ACCENT.store(cfg.accent_color(), Ordering::Relaxed);
    changed
}

/// Load the system appearance (call once at startup).
pub fn init() {
    apply(&DesktopConfig::load());
    LAST_POLL.store(sys::vdso_uptime_ms(), Ordering::Relaxed);
}

/// Re-check the system appearance (rate-limited to ~1/s). True when it
/// changed — the caller should repaint everything.
pub fn poll() -> bool {
    let now = sys::vdso_uptime_ms();
    if now >= 0 && now - LAST_POLL.load(Ordering::Relaxed) < 1000 {
        return false;
    }
    LAST_POLL.store(now, Ordering::Relaxed);
    apply(&DesktopConfig::load())
}

/// Dark appearance is on.
pub fn dark() -> bool {
    palette::is_dark()
}

/// `light` or `dark` depending on the appearance.
#[inline]
pub fn pick(light: u32, dark: u32) -> u32 {
    if palette::is_dark() { dark } else { light }
}

/// Toolkit widget theme matching the appearance.
pub fn theme() -> Theme {
    let mut t = if palette::is_dark() { Theme::dark() } else { Theme::light() };
    t.accent = color::accent();
    t
}
