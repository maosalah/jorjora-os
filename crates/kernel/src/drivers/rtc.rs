//! CMOS / RTC driver — real wall-clock time from the motherboard RTC.
//!
//! Reads the battery-backed CMOS clock (ports 0x70/0x71), handling the
//! update-in-progress flag, BCD vs binary encoding, and 12/24-hour mode. This
//! replaces the previous "simulated date from uptime ticks" and provides real
//! timestamps for `date`, the time syscall, and file mtimes.

use spin::Mutex;
use x86_64::instructions::port::Port;

const CMOS_ADDR: u16 = 0x70;
const CMOS_DATA: u16 = 0x71;

/// Serializes CMOS port access. The RTC is a single device behind the index/data
/// port pair (0x70/0x71); without this, two CPUs interleave their register selects
/// and read each other's data — yielding garbage like month=13 (which then indexed
/// the 12-entry month table out of bounds). Held with interrupts off so a timer
/// interrupt on the same CPU can't reenter and deadlock.
static RTC_LOCK: Mutex<()> = Mutex::new(());

const REG_SECONDS: u8 = 0x00;
const REG_MINUTES: u8 = 0x02;
const REG_HOURS: u8 = 0x04;
const REG_DAY: u8 = 0x07;
const REG_MONTH: u8 = 0x08;
const REG_YEAR: u8 = 0x09;
const REG_STATUS_A: u8 = 0x0A;
const REG_STATUS_B: u8 = 0x0B;

/// A wall-clock date/time (UTC, as the RTC is configured in QEMU).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DateTime {
    pub year: u16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
}

fn read_register(reg: u8) -> u8 {
    unsafe {
        // Preserve the NMI-disable bit (0x80) cleared; select the register.
        Port::<u8>::new(CMOS_ADDR).write(reg);
        Port::<u8>::new(CMOS_DATA).read()
    }
}

fn update_in_progress() -> bool {
    read_register(REG_STATUS_A) & 0x80 != 0
}

#[inline]
fn bcd_to_bin(v: u8) -> u8 {
    (v & 0x0F) + ((v >> 4) * 10)
}

/// Read the current time, retrying until two consecutive reads agree so we never
/// observe a half-updated clock. CMOS access is serialized across CPUs (see
/// `RTC_LOCK`) and runs with interrupts off to prevent same-CPU reentrancy.
#[cfg(target_arch = "x86_64")]
pub fn now() -> DateTime {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let _guard = RTC_LOCK.lock();
        now_locked()
    })
}

fn now_locked() -> DateTime {
    // Spin (bounded) while an update is in progress.
    let mut guard = 0;
    while update_in_progress() && guard < 1_000_000 {
        guard += 1;
        core::hint::spin_loop();
    }

    let read_once = || DateTime {
        second: read_register(REG_SECONDS),
        minute: read_register(REG_MINUTES),
        hour: read_register(REG_HOURS),
        day: read_register(REG_DAY),
        month: read_register(REG_MONTH),
        year: read_register(REG_YEAR) as u16,
    };

    let mut last = read_once();
    for _ in 0..16 {
        let cur = read_once();
        if cur == last {
            break;
        }
        last = cur;
    }
    let mut dt = last;

    // Decode according to status register B.
    let status_b = read_register(REG_STATUS_B);
    let is_binary = status_b & 0x04 != 0;
    let is_24h = status_b & 0x02 != 0;

    // The high bit of the hour register marks PM in 12-hour mode; strip it
    // before BCD decoding.
    let hour_pm = !is_24h && (dt.hour & 0x80) != 0;
    let hour_raw = (dt.hour & 0x7F) as u8;

    if !is_binary {
        dt.second = bcd_to_bin(dt.second as u8);
        dt.minute = bcd_to_bin(dt.minute as u8);
        dt.day = bcd_to_bin(dt.day as u8);
        dt.month = bcd_to_bin(dt.month as u8);
        dt.year = bcd_to_bin(dt.year as u8) as u16;
        dt.hour = bcd_to_bin(hour_raw);
    } else {
        dt.hour = hour_raw;
    }

    if !is_24h {
        // 12h → 24h: 12am(=12) → 0, PM adds 12 (except 12pm stays 12).
        dt.hour %= 12;
        if hour_pm {
            dt.hour += 12;
        }
    }

    // Two-digit year → full year (assume 2000s).
    dt.year += 2000;
    // Clamp to valid ranges so a still-garbled read can never index out of bounds
    // downstream (defense in depth on top of the RTC_LOCK serialization).
    dt.month = dt.month.clamp(1, 12);
    dt.day = dt.day.clamp(1, 31);
    dt.hour = dt.hour.min(23);
    dt.minute = dt.minute.min(59);
    dt.second = dt.second.min(59);
    dt
}

/// Days since 1970-01-01 for a given (proleptic Gregorian) date.
fn days_from_epoch(year: u16, month: u8, day: u8) -> u64 {
    let is_leap = |y: u16| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let mdays = [31u16, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let month = month.clamp(1, 12); // never index the 12-entry table out of bounds
    let mut days: u64 = 0;
    for y in 1970..year {
        days += if is_leap(y) { 366 } else { 365 };
    }
    for m in 1..month {
        days += mdays[(m - 1) as usize] as u64;
        if m == 2 && is_leap(year) {
            days += 1;
        }
    }
    days + (day.saturating_sub(1)) as u64
}

/// Software adjustment (seconds) applied on top of the hardware CMOS clock, set
/// by the `settime` syscall. Kept as an offset rather than writing CMOS so the
/// change is non-destructive and needs no privileged hardware write path.
static TIME_OFFSET: core::sync::atomic::AtomicI64 = core::sync::atomic::AtomicI64::new(0);

/// aarch64: the PL031 RTC's data register counts Unix seconds. Its address
/// comes from the device tree (`arm,pl031`); without one, there is no clock.
#[cfg(target_arch = "aarch64")]
fn unix_secs_raw() -> u64 {
    match crate::arm64::platform::get().rtc {
        0 => 0,
        pa => unsafe { crate::drivers::mmio::read(crate::arm64::phys_to_virt(pa as usize) as *const u32) as u64 },
    }
}

#[cfg(target_arch = "aarch64")]
pub fn now() -> DateTime {
    from_unix(unix_secs_raw())
}

/// Raw seconds since the Unix epoch from the CMOS hardware (no software offset).
#[cfg(target_arch = "x86_64")]
fn unix_secs_raw() -> u64 {
    let dt = now();
    let days = days_from_epoch(dt.year, dt.month, dt.day);
    days * 86400 + (dt.hour as u64) * 3600 + (dt.minute as u64) * 60 + dt.second as u64
}

/// Seconds since the Unix epoch (UTC), including any `settime` adjustment.
pub fn unix_secs() -> u64 {
    let base = unix_secs_raw() as i64;
    (base + TIME_OFFSET.load(core::sync::atomic::Ordering::Relaxed)).max(0) as u64
}

/// Set the wall clock to `target` Unix seconds by recording the offset from the
/// hardware clock (the `settime` syscall and the SNTP client). Subsequent
/// `unix_secs()` reflect it, and the vDSO time page is re-anchored so Ring-3
/// readers of the fast-path clock see the new time too.
pub fn set_unix_secs(target: u64) {
    let offset = target as i64 - unix_secs_raw() as i64;
    TIME_OFFSET.store(offset, core::sync::atomic::Ordering::Relaxed);
    crate::kernel::vdso::set_unix_now(target);
}

/// Convert Unix seconds back to a `DateTime` (for displaying stored mtimes).
pub fn from_unix(mut secs: u64) -> DateTime {
    let is_leap = |y: u16| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let mdays = [31u16, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    let second = (secs % 60) as u8;
    secs /= 60;
    let minute = (secs % 60) as u8;
    secs /= 60;
    let hour = (secs % 24) as u8;
    let mut days = secs / 24;
    let mut year = 1970u16;
    loop {
        let dy = if is_leap(year) { 366 } else { 365 };
        if days >= dy {
            days -= dy;
            year += 1;
        } else {
            break;
        }
    }
    let mut month = 1u8;
    for m in 0..12 {
        let mut dm = mdays[m] as u64;
        if m == 1 && is_leap(year) {
            dm += 1;
        }
        if days >= dm {
            days -= dm;
            month += 1;
        } else {
            break;
        }
    }
    DateTime { year, month, day: (days + 1) as u8, hour, minute, second }
}

/// Initialise (log the current time). The RTC needs no setup beyond reading.
pub fn init() {
    let t = now();
    crate::serial_println!(
        "[rtc] {:04}-{:02}-{:02} {:02}:{:02}:{:02} UTC (CMOS RTC)",
        t.year, t.month, t.day, t.hour, t.minute, t.second
    );
}
