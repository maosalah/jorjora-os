//! Locale-aware number / date / time formatting (pure — host-testable).
//!
//! English: `1,234.5`, `Wednesday, October 14, 2026`, `2:05 PM`.
//! French:  `1 234,5`, `mercredi 14 octobre 2026`, `14:05`.
//! Arabic:  `١٬٢٣٤٫٥`, `الأربعاء، ١٤ أكتوبر ٢٠٢٦`, `٢:٠٥ م` — Arabic-Indic
//! digits by default, switchable to Western digits (`Fmt::arabic_digits`).

use alloc::string::String;

use super::locale::Locale;

/// A formatter for one locale.
#[derive(Clone, Copy, Debug)]
pub struct Fmt {
    pub loc: Locale,
    /// Render digits as Arabic-Indic (٠١٢…). Defaults to true for Arabic.
    pub arabic_digits: bool,
}

const MONTHS: [[&str; 12]; 3] = [
    ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"],
    ["janvier", "février", "mars", "avril", "mai", "juin", "juillet", "août", "septembre", "octobre", "novembre", "décembre"],
    ["يناير", "فبراير", "مارس", "أبريل", "مايو", "يونيو", "يوليو", "أغسطس", "سبتمبر", "أكتوبر", "نوفمبر", "ديسمبر"],
];
const MONTHS_SHORT: [[&str; 12]; 3] = [
    ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"],
    ["janv.", "févr.", "mars", "avr.", "mai", "juin", "juil.", "août", "sept.", "oct.", "nov.", "déc."],
    ["يناير", "فبراير", "مارس", "أبريل", "مايو", "يونيو", "يوليو", "أغسطس", "سبتمبر", "أكتوبر", "نوفمبر", "ديسمبر"],
];
/// Index 0 = Sunday.
const WEEKDAYS: [[&str; 7]; 3] = [
    ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"],
    ["dimanche", "lundi", "mardi", "mercredi", "jeudi", "vendredi", "samedi"],
    ["الأحد", "الإثنين", "الثلاثاء", "الأربعاء", "الخميس", "الجمعة", "السبت"],
];
/// One- or two-letter weekday initials for narrow calendar columns.
const WEEKDAYS_NARROW: [[&str; 7]; 3] = [
    ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"],
    ["di", "lu", "ma", "me", "je", "ve", "sa"],
    ["ح", "ن", "ث", "ر", "خ", "ج", "س"],
];
const WEEKDAYS_SHORT: [[&str; 7]; 3] = [
    ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"],
    ["dim.", "lun.", "mar.", "mer.", "jeu.", "ven.", "sam."],
    ["أحد", "إثنين", "ثلاثاء", "أربعاء", "خميس", "جمعة", "سبت"],
];

/// A broken-down civil date/time (proleptic Gregorian, no leap seconds).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DateTime {
    pub year: i64,
    pub month: u8,   // 1..=12
    pub day: u8,     // 1..=31
    pub weekday: u8, // 0 = Sunday
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

impl DateTime {
    /// From Unix seconds (UTC; add a time-zone offset first for local time).
    pub fn from_unix(secs: i64) -> DateTime {
        let days = secs.div_euclid(86_400);
        let sod = secs.rem_euclid(86_400);
        // Howard Hinnant's civil_from_days.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
        DateTime {
            year: y,
            month: m as u8,
            day: d as u8,
            weekday: (days + 4).rem_euclid(7) as u8, // 1970-01-01 was a Thursday
            hour: (sod / 3600) as u8,
            minute: ((sod / 60) % 60) as u8,
            second: (sod % 60) as u8,
        }
    }
}

impl Fmt {
    pub fn new(loc: Locale) -> Fmt {
        Fmt { loc, arabic_digits: loc == Locale::Ar }
    }

    fn i(&self) -> usize {
        self.loc.index()
    }

    /// Map ASCII digits in `s` to the locale's digit set.
    pub fn digits(&self, s: &str) -> String {
        if !self.arabic_digits {
            return String::from(s);
        }
        s.chars()
            .map(|c| match c {
                '0'..='9' => char::from_u32(0x0660 + (c as u32 - '0' as u32)).unwrap_or(c),
                _ => c,
            })
            .collect()
    }

    fn group_sep(&self) -> &'static str {
        match self.loc {
            Locale::En => ",",
            Locale::Fr => "\u{A0}", // no-break space (French thousands separator)
            Locale::Ar => {
                if self.arabic_digits {
                    "\u{066C}"
                } else {
                    ","
                }
            }
        }
    }
    fn decimal_sep(&self) -> &'static str {
        match self.loc {
            Locale::En => ".",
            Locale::Fr => ",",
            Locale::Ar => {
                if self.arabic_digits {
                    "\u{066B}"
                } else {
                    "."
                }
            }
        }
    }

    /// Integer with thousands grouping: 1,234,567 / 1 234 567 / ١٬٢٣٤٬٥٦٧.
    pub fn int(&self, n: i64) -> String {
        let mut raw = String::new();
        push_u64(&mut raw, n.unsigned_abs());
        let mut out = String::new();
        if n < 0 {
            out.push('-');
        }
        let len = raw.len();
        for (k, ch) in raw.chars().enumerate() {
            if k > 0 && (len - k) % 3 == 0 {
                out.push_str(self.group_sep());
            }
            out.push(ch);
        }
        self.digits(&out)
    }

    /// Fixed-point decimal: `value / 10^decimals` (e.g. (314, 2) → 3.14 / 3,14).
    pub fn decimal(&self, value: i64, decimals: u32) -> String {
        let p = 10i64.pow(decimals);
        let neg = value < 0;
        let a = value.unsigned_abs() as i64;
        let mut out = String::new();
        if neg {
            out.push('-');
        }
        out.push_str(&self.int(a / p));
        if decimals > 0 {
            out.push_str(self.decimal_sep());
            let mut frac = String::new();
            push_u64(&mut frac, (a % p) as u64);
            for _ in frac.len()..decimals as usize {
                out.push_str(&self.digits("0"));
            }
            out.push_str(&self.digits(&frac));
        }
        out
    }

    /// Percentage: 45% / 45 % / ٤٥٪.
    pub fn percent(&self, p: i64) -> String {
        let n = self.int(p);
        match self.loc {
            Locale::En => n + "%",
            Locale::Fr => n + "\u{A0}%",
            Locale::Ar => n + if self.arabic_digits { "\u{066A}" } else { "%" },
        }
    }

    /// Byte size with one decimal: 1.5 MB / 1,5 Mo / ١٫٥ ميغابايت.
    pub fn bytes(&self, b: u64) -> String {
        const UNITS: [[&str; 5]; 3] = [
            ["B", "KB", "MB", "GB", "TB"],
            ["o", "Ko", "Mo", "Go", "To"],
            ["بايت", "كيلوبايت", "ميغابايت", "غيغابايت", "تيرابايت"],
        ];
        self.bytes_in(b, &UNITS)
    }

    /// Compact byte size for narrow columns: Arabic gets abbreviated units
    /// (١٫٥ م.ب); English / French are the same as [`Fmt::bytes`].
    pub fn bytes_short(&self, b: u64) -> String {
        const UNITS: [[&str; 5]; 3] = [
            ["B", "KB", "MB", "GB", "TB"],
            ["o", "Ko", "Mo", "Go", "To"],
            ["ب", "ك.ب", "م.ب", "غ.ب", "ت.ب"],
        ];
        self.bytes_in(b, &UNITS)
    }

    fn bytes_in(&self, b: u64, units: &[[&str; 5]; 3]) -> String {
        let mut u = 0;
        let mut tenths = b as u128 * 10;
        while tenths >= 10 * 1024 && u < 4 {
            tenths /= 1024;
            u += 1;
        }
        let num = if u == 0 { self.int(b as i64) } else { self.decimal(tenths as i64, 1) };
        let mut s = num;
        s.push(if self.loc == Locale::En { ' ' } else { '\u{A0}' });
        s.push_str(units[self.i()][u]);
        s
    }

    pub fn month_name(&self, month: u8) -> &'static str {
        MONTHS[self.i()][(month.clamp(1, 12) - 1) as usize]
    }
    pub fn month_short(&self, month: u8) -> &'static str {
        MONTHS_SHORT[self.i()][(month.clamp(1, 12) - 1) as usize]
    }
    /// 0 = Sunday.
    pub fn weekday_name(&self, wd: u8) -> &'static str {
        WEEKDAYS[self.i()][(wd % 7) as usize]
    }
    /// Calendar-column initials (0 = Sunday).
    pub fn weekday_narrow(&self, wd: u8) -> &'static str {
        WEEKDAYS_NARROW[self.i()][(wd % 7) as usize]
    }
    pub fn weekday_short(&self, wd: u8) -> &'static str {
        WEEKDAYS_SHORT[self.i()][(wd % 7) as usize]
    }
    /// First day of the week (0 = Sunday): Monday for French, Saturday for Arabic.
    pub fn first_weekday(&self) -> u8 {
        match self.loc {
            Locale::En => 0,
            Locale::Fr => 1,
            Locale::Ar => 6,
        }
    }

    fn num(&self, n: i64) -> String {
        let mut s = String::new();
        if n < 0 {
            s.push('-');
        }
        push_u64(&mut s, n.unsigned_abs());
        self.digits(&s)
    }
    fn num2(&self, n: u8) -> String {
        let mut s = String::new();
        if n < 10 {
            s.push('0');
        }
        push_u64(&mut s, n as u64);
        self.digits(&s)
    }

    /// "Wednesday, October 14, 2026" / "mercredi 14 octobre 2026" /
    /// "الأربعاء، ١٤ أكتوبر ٢٠٢٦".
    pub fn date_long(&self, d: &DateTime) -> String {
        let (wd, mo) = (self.weekday_name(d.weekday), self.month_name(d.month));
        let (day, year) = (self.num(d.day as i64), self.num(d.year));
        match self.loc {
            Locale::En => alloc::format!("{wd}, {mo} {day}, {year}"),
            Locale::Fr => alloc::format!("{wd} {day} {mo} {year}"),
            Locale::Ar => alloc::format!("{wd}، {day} {mo} {year}"),
        }
    }

    /// "Oct 14, 2026" / "14 oct. 2026" / "١٤ أكتوبر ٢٠٢٦".
    pub fn date_medium(&self, d: &DateTime) -> String {
        let mo = self.month_short(d.month);
        let (day, year) = (self.num(d.day as i64), self.num(d.year));
        match self.loc {
            Locale::En => alloc::format!("{mo} {day}, {year}"),
            Locale::Fr | Locale::Ar => alloc::format!("{day} {mo} {year}"),
        }
    }

    /// "10/14/2026" / "14/10/2026" / "١٤/١٠/٢٠٢٦".
    pub fn date_short(&self, d: &DateTime) -> String {
        let (m, day, y) = (self.num2(d.month), self.num2(d.day), self.num(d.year));
        match self.loc {
            Locale::En => alloc::format!("{m}/{day}/{y}"),
            Locale::Fr | Locale::Ar => alloc::format!("{day}/{m}/{y}"),
        }
    }

    /// "2:05 PM" / "14:05" (24 h) — Arabic uses ص / م for AM / PM.
    pub fn time(&self, hour: u8, minute: u8, h24: bool) -> String {
        let mm = self.num2(minute);
        if h24 {
            return alloc::format!("{}:{}", self.num2(hour), mm);
        }
        let h12 = match hour % 12 {
            0 => 12,
            h => h,
        };
        let pm = hour >= 12;
        let ap = match self.loc {
            Locale::Ar => {
                if pm {
                    "م"
                } else {
                    "ص"
                }
            }
            _ => {
                if pm {
                    "PM"
                } else {
                    "AM"
                }
            }
        };
        alloc::format!("{}:{} {}", self.num(h12 as i64), mm, ap)
    }

    /// Time with seconds: "14:05:09" / "2:05:09 PM".
    pub fn time_secs(&self, hour: u8, minute: u8, second: u8, h24: bool) -> String {
        let t = self.time(hour, minute, true);
        if h24 {
            return alloc::format!("{t}:{}", self.num2(second));
        }
        let base = self.time(hour, minute, false);
        // Insert ":ss" before the AM/PM suffix.
        match base.rfind(' ') {
            Some(sp) => alloc::format!("{}:{}{}", &base[..sp], self.num2(second), &base[sp..]),
            None => base,
        }
    }
}

fn push_u64(s: &mut String, mut v: u64) {
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (v % 10) as u8;
        v /= 10;
        if v == 0 {
            break;
        }
    }
    for &b in &buf[i..] {
        s.push(b as char);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_dates() {
        let d = DateTime::from_unix(0);
        assert_eq!((d.year, d.month, d.day, d.weekday), (1970, 1, 1, 4));
        // 2026-10-14 12:34:56 UTC is a Wednesday.
        let d = DateTime::from_unix(1_791_981_296);
        assert_eq!((d.year, d.month, d.day, d.weekday, d.hour, d.minute, d.second), (2026, 10, 14, 3, 12, 34, 56));
        let d = DateTime::from_unix(951_782_400); // 2000-02-29
        assert_eq!((d.year, d.month, d.day), (2000, 2, 29));
        let d = DateTime::from_unix(-86_400);
        assert_eq!((d.year, d.month, d.day, d.weekday), (1969, 12, 31, 3));
    }

    #[test]
    fn numbers() {
        assert_eq!(Fmt::new(Locale::En).int(1_234_567), "1,234,567");
        assert_eq!(Fmt::new(Locale::Fr).int(1_234_567), "1\u{A0}234\u{A0}567");
        assert_eq!(Fmt::new(Locale::Ar).int(1_234_567), "١٬٢٣٤٬٥٦٧");
        assert_eq!(Fmt { loc: Locale::Ar, arabic_digits: false }.int(1234), "1,234");
        assert_eq!(Fmt::new(Locale::En).int(-42), "-42");
        assert_eq!(Fmt::new(Locale::En).int(0), "0");
        assert_eq!(Fmt::new(Locale::En).decimal(314, 2), "3.14");
        assert_eq!(Fmt::new(Locale::Fr).decimal(1_234_505, 2), "12\u{A0}345,05");
        assert_eq!(Fmt::new(Locale::Ar).decimal(15, 1), "١٫٥");
        assert_eq!(Fmt::new(Locale::En).percent(45), "45%");
        assert_eq!(Fmt::new(Locale::Fr).percent(45), "45\u{A0}%");
        assert_eq!(Fmt::new(Locale::Ar).percent(45), "٤٥٪");
    }

    #[test]
    fn byte_sizes() {
        assert_eq!(Fmt::new(Locale::En).bytes(512), "512 B");
        assert_eq!(Fmt::new(Locale::En).bytes(1536 * 1024), "1.5 MB");
        assert_eq!(Fmt::new(Locale::Fr).bytes(1536 * 1024), "1,5\u{A0}Mo");
        assert_eq!(Fmt::new(Locale::Ar).bytes(3 * 1024 * 1024 * 1024), "٣٫٠\u{A0}غيغابايت");
        assert_eq!(Fmt::new(Locale::Ar).bytes_short(3 * 1024 * 1024 * 1024), "٣٫٠\u{A0}غ.ب");
        assert_eq!(Fmt::new(Locale::En).bytes_short(1536), "1.5 KB");
    }

    #[test]
    fn dates_and_times() {
        let d = DateTime::from_unix(1_791_981_296);
        assert_eq!(Fmt::new(Locale::En).date_long(&d), "Wednesday, October 14, 2026");
        assert_eq!(Fmt::new(Locale::Fr).date_long(&d), "mercredi 14 octobre 2026");
        assert_eq!(Fmt::new(Locale::Ar).date_long(&d), "الأربعاء، ١٤ أكتوبر ٢٠٢٦");
        assert_eq!(Fmt::new(Locale::En).date_short(&d), "10/14/2026");
        assert_eq!(Fmt::new(Locale::Fr).date_short(&d), "14/10/2026");
        assert_eq!(Fmt::new(Locale::Ar).date_short(&d), "١٤/١٠/٢٠٢٦");
        assert_eq!(Fmt::new(Locale::En).date_medium(&d), "Oct 14, 2026");
        assert_eq!(Fmt::new(Locale::En).time(14, 5, false), "2:05 PM");
        assert_eq!(Fmt::new(Locale::En).time(0, 0, false), "12:00 AM");
        assert_eq!(Fmt::new(Locale::Fr).time(14, 5, true), "14:05");
        assert_eq!(Fmt::new(Locale::Ar).time(14, 5, false), "٢:٠٥ م");
        assert_eq!(Fmt::new(Locale::En).time_secs(14, 5, 9, false), "2:05:09 PM");
        assert_eq!(Fmt::new(Locale::En).time_secs(14, 5, 9, true), "14:05:09");
    }
}
