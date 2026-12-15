//! Clock / calendar helpers: civil-date math and the analog clock face.

use alloc::string::String;

use crate::canvas::Canvas;


use super::*;

/// The tray clock: "Oct 14  2:05 PM" / "14 oct.  14:05" / "١٤ أكتوبر  ٢:٠٥ م",
/// from LOCAL Unix seconds (the caller has already applied the time-zone
/// offset). Month/weekday names, digits and AM/PM follow the UI locale.
pub(super) fn fmt_clock(secs: i64, h24: bool) -> String {
    let rem = secs.rem_euclid(86400);
    let (_, month, day) = civil_from_days(secs.div_euclid(86400));
    let f = crate::i18n::fmt();
    let mo = f.month_short(month as u8);
    let d = f.digits(&alloc::format!("{}", day));
    let date = match f.loc {
        crate::i18n::Locale::En => alloc::format!("{} {}", mo, d),
        _ => alloc::format!("{} {}", d, mo),
    };
    alloc::format!("{}  {}", date, f.time((rem / 3600) as u8, ((rem % 3600) / 60) as u8, h24))
}

/// "October 14[, 2026]" / "14 octobre[ 2026]" / "١٤ أكتوبر[ ٢٠٢٦]".
pub(super) fn date_text(day: u32, month: u8, year: Option<i64>) -> String {
    let f = crate::i18n::fmt();
    let mo = f.month_name(month);
    let d = f.digits(&alloc::format!("{}", day));
    let en = f.loc == crate::i18n::Locale::En;
    let mut s = if en { alloc::format!("{} {}", mo, d) } else { alloc::format!("{} {}", d, mo) };
    if let Some(y) = year {
        s.push_str(if en { ", " } else { " " });
        s.push_str(&f.digits(&alloc::format!("{}", y)));
    }
    s
}

/// A short "how long ago" string for a notification timestamp — "just now",
/// "5 min ago", "2 h ago", "3 d ago" (translated). `at_secs` in the future
/// (clock skew, or simply not-yet-updated `now`) reads as "just now" rather
/// than a negative duration.
pub(super) fn relative_time(now_secs: i64, at_secs: i64) -> String {
    let dt = (now_secs - at_secs).max(0);
    let n = |v: i64| crate::i18n::fmt().digits(&alloc::format!("{}", v));
    if dt < 60 {
        String::from(crate::i18n::tr("clock.just_now"))
    } else if dt < 3600 {
        crate::i18n::trf("clock.min_ago", &n(dt / 60))
    } else if dt < 86400 {
        crate::i18n::trf("clock.hours_ago", &n(dt / 3600))
    } else {
        crate::i18n::trf("clock.days_ago", &n(dt / 86400))
    }
}

/// Civil date (year, month 1..12, day 1..31) from days since the Unix epoch.
pub(super) fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = (if z >= 0 { z } else { z - 146096 }) / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (y + if m <= 2 { 1 } else { 0 }, m, d)
}

/// Days since the Unix epoch for a civil date (inverse of `civil_from_days`).
pub(super) fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mi = if m > 2 { m - 3 } else { m + 9 } as i64;
    let doy = (153 * mi + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Weekday (0 = Sunday) of a civil date.
pub(super) fn weekday(y: i64, m: u32, d: u32) -> u32 {
    (((days_from_civil(y, m, d) % 7) + 4 + 7) % 7) as u32
}

pub(super) fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 30,
    }
}

/// sin(deg)×1000 via Bhaskara I's approximation (good to ~0.2%).
pub(super) fn isin(deg: i32) -> i32 {
    let d = ((deg % 360) + 360) % 360;
    if d <= 180 {
        let x = d * (180 - d);
        1000 * 4 * x / (40500 - x)
    } else {
        let d2 = d - 180;
        let x = d2 * (180 - d2);
        -(1000 * 4 * x / (40500 - x))
    }
}
pub(super) fn icos(deg: i32) -> i32 {
    isin(deg + 90)
}

/// A smooth, anti-aliased thick line with round caps (overlapping AA discs) —
/// used for clock hands so they don't look blocky.
pub(super) fn line(canvas: &mut Canvas, x0: i32, y0: i32, x1: i32, y1: i32, col: u32, thick: i32) {
    // One anti-aliased stroke (distance-to-segment coverage, round caps) —
    // a chain of small discs left visible gaps and beads on thin hands.
    canvas.stroke_line_aa(x0, y0, x1, y1, thick.max(1) as u32, col);
}

/// A small analog clock in the light flyout style: white face with a hairline
/// ring, radial hour ticks (quarters longer/darker), ink hands, accent hub.
pub(super) fn draw_clock(canvas: &mut Canvas, cx: i32, cy: i32, r: i32, hour: i32, minute: i32) {
    canvas.fill_circle_aa(cx, cy, r as u32, POP_BORDER());
    canvas.fill_circle_aa(cx, cy, (r - 1) as u32, WIN_BODY());
    for t in 0..12 {
        let a = t * 30;
        let quarter = t % 3 == 0;
        let (r0, r1) = (r - if quarter { 10 } else { 7 }, r - 4);
        let col = if quarter { SHELF_TEXT() } else { 0xB4B7C6 };
        canvas.line_aa(cx + r0 * isin(a) / 1000, cy - r0 * icos(a) / 1000, cx + r1 * isin(a) / 1000, cy - r1 * icos(a) / 1000, col);
        if quarter {
            // 2px stroke for the quarter marks.
            canvas.line_aa(cx + r0 * isin(a) / 1000 + 1, cy - r0 * icos(a) / 1000, cx + r1 * isin(a) / 1000 + 1, cy - r1 * icos(a) / 1000, col);
        }
    }
    // Hour hand (short, thicker) then minute hand (long, thinner).
    let ha = (hour % 12) * 30 + minute / 2;
    line(canvas, cx, cy, cx + r * 50 / 100 * isin(ha) / 1000, cy - r * 50 / 100 * icos(ha) / 1000, SHELF_TEXT(), 2);
    let ma = minute * 6;
    line(canvas, cx, cy, cx + r * 74 / 100 * isin(ma) / 1000, cy - r * 74 / 100 * icos(ma) / 1000, SHELF_TEXT(), 1);
    canvas.fill_circle_aa(cx, cy, 4, 0xFFFFFF);
    canvas.fill_circle_aa(cx, cy, 3, accent());
}
