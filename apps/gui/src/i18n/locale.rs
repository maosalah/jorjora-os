//! The UI locales (pure — no syscalls; host-testable).

/// A UI locale. The numeric ids match `DesktopConfig::locale`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Locale {
    En = 0,
    Fr = 1,
    Ar = 2,
}

impl Locale {
    pub const ALL: [Locale; 3] = [Locale::En, Locale::Fr, Locale::Ar];

    /// From a `DesktopConfig::locale` id (unknown ids → English).
    pub fn from_id(id: u8) -> Locale {
        match id {
            1 => Locale::Fr,
            2 => Locale::Ar,
            _ => Locale::En,
        }
    }
    pub fn id(self) -> u8 {
        self as u8
    }
    /// Index into the per-locale columns of the string table.
    pub fn index(self) -> usize {
        self as usize
    }
    /// Right-to-left script (mirrors the desktop layout).
    pub fn is_rtl(self) -> bool {
        matches!(self, Locale::Ar)
    }
    /// BCP 47 tag.
    pub fn tag(self) -> &'static str {
        match self {
            Locale::En => "en",
            Locale::Fr => "fr",
            Locale::Ar => "ar",
        }
    }
    /// Short code for compact UI (language pills).
    pub fn short(self) -> &'static str {
        match self {
            Locale::En => "EN",
            Locale::Fr => "FR",
            Locale::Ar => "ع",
        }
    }
    /// The language's own name (endonym), for language pickers.
    pub fn endonym(self) -> &'static str {
        match self {
            Locale::En => "English",
            Locale::Fr => "Français",
            Locale::Ar => "العربية",
        }
    }
    /// The next locale in the picker cycle.
    pub fn next(self) -> Locale {
        Locale::from_id((self.id() + 1) % 3)
    }
}
