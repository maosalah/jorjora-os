//! Personal information shared by the apps and the desktop widgets: notes
//! (Notes app + desktop notes widget), calendar events (Calendar app +
//! calendar widget) and reminders (Reminders app + widget + due alerts).
//! Everything lives in the session user's home so it follows the account;
//! times are UTC Unix seconds (display code applies the Settings time zone).

pub mod events;
pub mod notes;
pub mod reminders;

use alloc::string::String;

/// The logged-in user's home folder (`/root`, `/Users/<name>`, `/tmp/guest`
/// for the guest session — the same rule as the shell and the desktop agent).
pub fn home() -> String {
    const GUEST_UID: u32 = 65534;
    let si = crate::sys::session_info();
    if si.has_session != 0 && si.uid == GUEST_UID {
        return String::from("/tmp/guest");
    }
    crate::filedialog::home_dir()
}
