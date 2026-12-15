//! Boot splash: what the compositor shows from its first frame until the login
//! greeter has painted. The greeter needs several seconds (font + wallpaper
//! decode + supersampled backdrop) before its first COMMIT, and its window is
//! registered — zero-filled, i.e. black — well before that. Instead the screen
//! shows a branded backdrop, the logo and an animated progress bar.
//!
//! The same cover is used while the session is being locked: a just-spawned
//! lock greeter has not drawn yet, and the desktop must not stay visible
//! behind it.

use crate::canvas::Canvas;
use crate::design::color as dc;
use crate::widget::Rect;

use super::*;

const BG_TOP: (u8, u8, u8) = (34, 30, 78);
const BG_BOT: (u8, u8, u8) = (10, 12, 30);
const TRACK: u32 = 0x38FF_FFFF;
const TITLE: u32 = 0xFFFFFF;
const STATUS: u32 = 0xB9BCDA;
/// Animation frame interval (ms) — the bar is the only moving part.
const FRAME_MS: i64 = 80;

struct SplashLayout {
    cx: i32,
    logo: Rect,
    title_y: i32,
    bar: Rect,
    status_y: i32,
    u: i32,
}

impl WindowManager {
    /// A shown login overlay (greeter / lock screen) that has not painted yet.
    fn overlay_pending(&self) -> bool {
        (0..self.windows.len()).any(|i| {
            self.is_login_overlay(i)
                && self.is_shown(i)
                && self.externals.iter().any(|e| e.id == self.windows[i].id && !e.committed)
        })
    }

    fn overlay_ready(&self) -> bool {
        (0..self.windows.len()).any(|i| {
            self.is_login_overlay(i)
                && self.is_shown(i)
                && self.externals.iter().any(|e| e.id == self.windows[i].id && e.committed)
        })
    }

    /// Whether `compose` should draw the splash instead of the scene.
    pub(super) fn splash_active(&self) -> bool {
        self.overlay_pending() || (!self.logged_in && !self.overlay_ready())
    }

    fn splash_layout(&self) -> SplashLayout {
        let u = ui() as i32;
        let (w, h) = (self.screen_w as i32, self.screen_h as i32);
        let cx = w / 2;
        let tile = 88 * u;
        let top = h / 2 - 110 * u;
        let bar_w = 240 * u;
        SplashLayout {
            cx,
            logo: Rect::new(cx - tile / 2, top, tile as u32, tile as u32),
            title_y: top + tile + 22 * u,
            bar: Rect::new(cx - bar_w / 2, top + tile + 86 * u, bar_w as u32, (6 * u) as u32),
            status_y: top + tile + 108 * u,
            u,
        }
    }

    /// Damage for the next animation frame while the splash is up (the bar
    /// and the status line), at most every `FRAME_MS`.
    pub(super) fn splash_tick(&mut self) -> Option<Rect> {
        if !self.splash_active() || self.screen_w == 0 {
            return None;
        }
        let now = sys::vdso_uptime_ms();
        if now - self.splash_last < FRAME_MS {
            return None;
        }
        self.splash_last = now;
        let l = self.splash_layout();
        Some(Rect::new(0, l.bar.y - 8 * l.u, self.screen_w, (l.status_y - l.bar.y + 40 * l.u) as u32))
    }

    pub(super) fn draw_splash(&mut self, canvas: &mut Canvas) {
        let now = sys::vdso_uptime_ms();
        if self.splash_t0 == 0 {
            self.splash_t0 = now.max(1);
        }
        let t = (now - self.splash_t0).max(0);
        let (w, h) = (canvas.width(), canvas.height());
        canvas.gradient_v(0, 0, w, h, BG_TOP, BG_BOT);
        let l = self.splash_layout();
        let u = l.u;

        // Logo: an accent tile holding a 2×2 grid of "windows".
        let accent = dc::accent();
        canvas.fill_round_rect(l.logo.x, l.logo.y, l.logo.w, l.logo.h, (22 * u) as u32, accent);
        let cell = 22 * u;
        let gap = 8 * u;
        let gx = l.logo.x + (l.logo.w as i32 - 2 * cell - gap) / 2;
        let gy = l.logo.y + (l.logo.h as i32 - 2 * cell - gap) / 2;
        for k in 0..4 {
            let (x, y) = (gx + (k % 2) * (cell + gap), gy + (k / 2) * (cell + gap));
            let a = if k == 0 { 0xFF } else { 0xC8 };
            canvas.fill_round_rect_blend(x, y, cell as u32, cell as u32, (6 * u) as u32, (a << 24) | 0xFFFFFF);
        }

        let title = "mikroOS";
        let tpx = (30 * u) as u32;
        let tw = canvas.measure_text_px(title, tpx);
        canvas.draw_text_px(l.cx - tw / 2, l.title_y, title, TITLE, tpx);

        // Progress: real boot progress isn't known, so ease towards the end
        // (50% after 5 s, ~80% after 20 s) with a highlight sweeping across.
        let b = l.bar;
        let r = b.h / 2;
        canvas.fill_round_rect_blend(b.x, b.y, b.w, b.h, r, TRACK);
        let frac = (t * 1000 / (t + 5000)) as u32; // 0..1000
        let fill = (b.w * frac / 1000).max(b.h * 2);
        canvas.fill_round_rect(b.x, b.y, fill, b.h, r, accent);
        let sweep = 48 * u;
        let pos = (t / 3) as i32 % (fill as i32 + sweep) - sweep;
        let (sx0, sx1) = (pos.max(0), (pos + sweep).min(fill as i32));
        if sx1 > sx0 {
            canvas.fill_round_rect_blend(b.x + sx0, b.y, (sx1 - sx0) as u32, b.h, r, 0x50FF_FFFF);
        }

        let status = tr(if self.logged_in {
            "shell.splash_locking"
        } else if self.windows.iter().enumerate().any(|(i, _)| self.is_login_overlay(i)) {
            "shell.splash_signin"
        } else {
            "shell.splash_starting"
        });
        let spx = (14 * u) as u32;
        let sw = canvas.measure_text_px(status, spx);
        canvas.draw_text_px(l.cx - sw / 2, l.status_y, status, STATUS, spx);
    }
}
