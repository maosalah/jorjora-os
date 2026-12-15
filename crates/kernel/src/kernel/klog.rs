//! Structured kernel log (`klog`) + the lock-free panic/crash-dump path.
//!
//! # Log ring
//! Every `serial_println!` line is also recorded here as a structured record
//! `{seq, ms, level, subsystem, msg}` in a fixed 64 KiB ring of 256 slots
//! (256 bytes each, message truncated to [`MSG_MAX`]). Writers never take a
//! lock: a writer reserves a sequence number with one `fetch_add`, fills the
//! slot `seq % SLOTS`, then publishes it by storing `seq + 1` into the slot's
//! commit word (a per-slot seqlock). Readers copy a slot and re-check the
//! commit word, discarding records that were overwritten mid-copy. That makes
//! the ring safe from IRQ/NMI context, from any CPU, and from the panic path.
//!
//! The subsystem is the leading `[tag]` of the line (the existing kernel
//! convention, e.g. `[smp]`, `[fsd]`); the level is inferred from keywords
//! unless a caller uses [`klog!`] with an explicit level.
//!
//! User space reads the ring with `SYS_KLOG_READ` (see `syscall/klog.rs`) — the
//! `dmesg` tool.
//!
//! # Panic path
//! [`panic_report`] writes straight to COM1's I/O ports ([`RawSerial`]) without
//! touching the `SERIAL1` mutex, so a panic while another CPU (or the
//! interrupted context) holds the serial lock still produces output. Once
//! [`set_panicking`] has run, `serial_println!` also switches to the raw port.
//! The report is a parseable block delimited by `===MIKROOS-CRASH-BEGIN v1===`
//! / `===MIKROOS-CRASH-END===` holding the message, registers, a frame-pointer
//! backtrace (`BT <n> 0x<ret>` lines — symbolize with `scripts/symbolize.sh`)
//! and the full klog ring. See docs/debugging.md.

use core::cell::UnsafeCell;
use core::fmt::{self, Write};
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

/// Number of record slots (ring capacity in records).
pub const SLOTS: usize = 256;
/// Maximum stored message bytes per record.
pub const MSG_MAX: usize = 224;
/// Maximum stored subsystem-tag bytes per record.
pub const SUBSYS_MAX: usize = 12;

/// Syslog-style severity.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
#[repr(u8)]
pub enum Level {
    Emerg = 0,
    Error = 3,
    Warn = 4,
    Info = 6,
    Debug = 7,
}

impl Level {
    pub fn from_u8(v: u8) -> Level {
        match v {
            0..=2 => Level::Emerg,
            3 => Level::Error,
            4 => Level::Warn,
            5 | 6 => Level::Info,
            _ => Level::Debug,
        }
    }
    pub fn tag(self) -> &'static str {
        match self {
            Level::Emerg => "EMRG",
            Level::Error => "ERR ",
            Level::Warn => "WARN",
            Level::Info => "INFO",
            Level::Debug => "DBG ",
        }
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct SlotData {
    ms: u64,
    level: u8,
    sub_len: u8,
    msg_len: u16,
    subsys: [u8; SUBSYS_MAX],
    msg: [u8; MSG_MAX],
}

impl SlotData {
    const EMPTY: SlotData = SlotData {
        ms: 0,
        level: 0,
        sub_len: 0,
        msg_len: 0,
        subsys: [0; SUBSYS_MAX],
        msg: [0; MSG_MAX],
    };
}

/// A decoded log record (a by-value copy out of the ring).
#[derive(Clone, Copy)]
pub struct Record {
    pub seq: u64,
    pub ms: u64,
    pub level: Level,
    sub_len: u8,
    msg_len: u16,
    subsys: [u8; SUBSYS_MAX],
    msg: [u8; MSG_MAX],
}

impl Record {
    pub fn subsys(&self) -> &[u8] {
        &self.subsys[..self.sub_len as usize]
    }
    pub fn msg(&self) -> &[u8] {
        &self.msg[..self.msg_len as usize]
    }
    /// Render as one text line: `[      ms] LEVL subsys  message\n`.
    pub fn write_line<W: Write>(&self, w: &mut W) -> fmt::Result {
        let sub = core::str::from_utf8(self.subsys()).unwrap_or("?");
        write!(w, "[{:>8}] {} {:<8} ", self.ms, self.level.tag(), sub)?;
        write_lossy(w, self.msg())?;
        w.write_char('\n')
    }
}

struct Ring {
    commit: [AtomicU64; SLOTS],
    data: UnsafeCell<[SlotData; SLOTS]>,
}

// SAFETY: slot data is only accessed under the per-slot seqlock protocol below.
unsafe impl Sync for Ring {}

#[allow(clippy::declare_interior_mutable_const)]
const COMMIT_ZERO: AtomicU64 = AtomicU64::new(0);

static RING: Ring = Ring {
    commit: [COMMIT_ZERO; SLOTS],
    data: UnsafeCell::new([SlotData::EMPTY; SLOTS]),
};

/// Next sequence number to hand out (== total records ever written).
static NEXT_SEQ: AtomicU64 = AtomicU64::new(0);

/// Highest level echoed to the serial console (boot.conf `loglevel`). Records
/// above it are still kept in the ring (dmesg); the panic path ignores it.
static CONSOLE_LEVEL: core::sync::atomic::AtomicU8 = core::sync::atomic::AtomicU8::new(6);

/// Current console log threshold.
pub fn console_level() -> u8 {
    CONSOLE_LEVEL.load(Ordering::Relaxed)
}

/// Set the console log threshold (0 = emergencies only .. 7 = everything).
pub fn set_console_level(level: u8) {
    CONSOLE_LEVEL.store(level.min(7), Ordering::Relaxed);
}

#[inline]
fn console_suppressed(level: Level) -> bool {
    (level as u8) > CONSOLE_LEVEL.load(Ordering::Relaxed) && !is_panicking()
}

/// Append a record. Lock-free; callable from any context (IRQ, NMI, panic).
pub fn log(level: Level, subsys: &[u8], msg: &[u8]) {
    let seq = NEXT_SEQ.fetch_add(1, Ordering::Relaxed);
    let idx = (seq as usize) % SLOTS;
    // Mark the slot as being written (0 never matches a valid `seq + 1`).
    RING.commit[idx].store(0, Ordering::Release);
    core::sync::atomic::fence(Ordering::Release);

    let mut d = SlotData::EMPTY;
    d.ms = crate::kernel::interrupts::get_ms();
    d.level = level as u8;
    let sl = subsys.len().min(SUBSYS_MAX);
    d.subsys[..sl].copy_from_slice(&subsys[..sl]);
    d.sub_len = sl as u8;
    let ml = msg.len().min(MSG_MAX);
    d.msg[..ml].copy_from_slice(&msg[..ml]);
    d.msg_len = ml as u16;

    // SAFETY: slot `idx` is exclusively ours until another writer laps the
    // whole ring (256 records) while we are in this tiny window; readers
    // validate with the commit word so a torn slot is never reported.
    unsafe {
        let base = RING.data.get() as *mut SlotData;
        core::ptr::write_volatile(base.add(idx), d);
    }
    RING.commit[idx].store(seq + 1, Ordering::Release);
}

/// Copy record `seq` out of the ring, or `None` if it was overwritten / torn.
pub fn read(seq: u64) -> Option<Record> {
    let idx = (seq as usize) % SLOTS;
    let c1 = RING.commit[idx].load(Ordering::Acquire);
    if c1 != seq + 1 {
        return None;
    }
    // SAFETY: plain copy; validity is re-checked against the commit word.
    let d = unsafe { core::ptr::read_volatile((RING.data.get() as *const SlotData).add(idx)) };
    core::sync::atomic::fence(Ordering::Acquire);
    if RING.commit[idx].load(Ordering::Relaxed) != c1 {
        return None;
    }
    Some(Record {
        seq,
        ms: d.ms,
        level: Level::from_u8(d.level),
        sub_len: d.sub_len.min(SUBSYS_MAX as u8),
        msg_len: d.msg_len.min(MSG_MAX as u16),
        subsys: d.subsys,
        msg: d.msg,
    })
}

/// `(oldest_available_seq, next_seq)`.
pub fn bounds() -> (u64, u64) {
    let next = NEXT_SEQ.load(Ordering::Acquire);
    (next.saturating_sub(SLOTS as u64), next)
}

/// Infer `(subsystem, level, message-without-tag)` from a free-form line.
fn classify(line: &[u8]) -> (&[u8], Level, &[u8]) {
    let mut sub: &[u8] = b"kernel";
    let mut rest = line;
    if line.first() == Some(&b'[') {
        if let Some(end) = line.iter().take(24).position(|&b| b == b']') {
            sub = &line[1..end];
            rest = &line[end + 1..];
            while rest.first() == Some(&b' ') {
                rest = &rest[1..];
            }
        }
    }
    let lvl = if contains_ci(line, b"panic") || contains_ci(line, b"double fault") {
        Level::Emerg
    } else if contains_ci(line, b"error") || contains_ci(line, b"fail") || contains_ci(line, b"fault") {
        Level::Error
    } else if contains_ci(line, b"warn") || contains_ci(sub, b"oom") {
        Level::Warn
    } else {
        Level::Info
    };
    (sub, lvl, rest)
}

fn contains_ci(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || hay.len() < needle.len() {
        return needle.is_empty();
    }
    hay.windows(needle.len())
        .any(|w| w.iter().zip(needle).all(|(a, b)| a.to_ascii_lowercase() == *b))
}

/// A truncating `fmt::Write` sink over a fixed byte buffer.
pub struct LineBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
    truncated: bool,
}

impl<const N: usize> LineBuf<N> {
    pub const fn new() -> Self {
        LineBuf { buf: [0; N], len: 0, truncated: false }
    }
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf[..self.len]
    }
}

impl<const N: usize> Write for LineBuf<N> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let b = s.as_bytes();
        let n = b.len().min(N - self.len);
        self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
        self.len += n;
        if n < b.len() {
            self.truncated = true;
        }
        Ok(())
    }
}

fn write_lossy<W: Write>(w: &mut W, bytes: &[u8]) -> fmt::Result {
    match core::str::from_utf8(bytes) {
        Ok(s) => w.write_str(s),
        Err(e) => {
            // A truncated multi-byte char at the end: print the valid prefix.
            let ok = &bytes[..e.valid_up_to()];
            w.write_str(core::str::from_utf8(ok).unwrap_or(""))
        }
    }
}

/// Backend of `serial_println!`: record the line in the ring, then emit
/// `[<ms>] <line>\n` on the serial port (raw port once panicking).
#[doc(hidden)]
pub fn _println(args: fmt::Arguments) {
    let mut line: LineBuf<256> = LineBuf::new();
    let _ = line.write_fmt(args);
    let (sub, lvl, msg) = classify(line.as_bytes());
    log(lvl, sub, msg);
    if console_suppressed(lvl) {
        return;
    }

    let ms = crate::kernel::interrupts::get_ms();
    if is_panicking() {
        let mut raw = RawSerial;
        if line.truncated {
            let _ = write!(raw, "[{:>8}] {}\n", ms, args);
        } else {
            let _ = write!(raw, "[{:>8}] ", ms);
            let _ = write_lossy(&mut raw, line.as_bytes());
            let _ = raw.write_char('\n');
        }
        return;
    }
    if line.truncated {
        crate::drivers::serial::_print(format_args!("[{:>8}] {}\n", ms, args));
    } else {
        let s = match core::str::from_utf8(line.as_bytes()) {
            Ok(s) => s,
            Err(_) => "",
        };
        crate::drivers::serial::_print(format_args!("[{:>8}] {}\n", ms, s));
    }
}

/// Log with an explicit level and subsystem; also echoed to serial.
///
/// `klog!(Warn, "fsd", "journal replay took {} ms", t);`
#[macro_export]
macro_rules! klog {
    ($lvl:ident, $sub:expr, $($arg:tt)*) => {
        $crate::kernel::klog::_klog(
            $crate::kernel::klog::Level::$lvl, $sub, format_args!($($arg)*))
    };
}

#[doc(hidden)]
pub fn _klog(level: Level, subsys: &str, args: fmt::Arguments) {
    let mut line: LineBuf<MSG_MAX> = LineBuf::new();
    let _ = line.write_fmt(args);
    log(level, subsys.as_bytes(), line.as_bytes());
    if console_suppressed(level) {
        return;
    }
    let ms = crate::kernel::interrupts::get_ms();
    if is_panicking() {
        let _ = write!(RawSerial, "[{:>8}] [{}] {}\n", ms, subsys, args);
    } else {
        crate::drivers::serial::_print(format_args!("[{:>8}] [{}] {}\n", ms, subsys, args));
    }
}

// ============================================================
// Panic / crash-dump support
// ============================================================

static PANICKING: AtomicBool = AtomicBool::new(false);
static PANIC_DEPTH: AtomicU32 = AtomicU32::new(0);

/// True once any CPU has entered the panic handler. Checked by the NMI handler
/// (halt this CPU) and by `serial_println!` (bypass the serial mutex).
#[inline]
pub fn is_panicking() -> bool {
    PANICKING.load(Ordering::Relaxed)
}

/// Mark the system as panicking; returns the previous panic depth (0 = first).
pub fn set_panicking() -> u32 {
    PANICKING.store(true, Ordering::SeqCst);
    PANIC_DEPTH.fetch_add(1, Ordering::SeqCst)
}

/// COM1 writer that polls the UART directly — no lock, no allocation.
pub struct RawSerial;

impl RawSerial {
    #[cfg(target_arch = "aarch64")]
    fn put(b: u8) {
        crate::arm64::uart::put(b);
    }

    #[cfg(target_arch = "x86_64")]
    fn put(b: u8) {
        use x86_64::instructions::port::Port;
        let mut lsr: Port<u8> = Port::new(0x3F8 + 5);
        let mut thr: Port<u8> = Port::new(0x3F8);
        unsafe {
            // Bounded spin for "transmit holding register empty".
            for _ in 0..100_000 {
                if lsr.read() & 0x20 != 0 {
                    break;
                }
                core::hint::spin_loop();
            }
            thr.write(b);
        }
    }
}

impl Write for RawSerial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                RawSerial::put(b'\r');
            }
            RawSerial::put(b);
        }
        Ok(())
    }
}

/// Stop every other CPU: broadcast an NMI (all-excluding-self). Their NMI
/// handler sees [`is_panicking`] and parks with interrupts disabled. NMIs are
/// used because the other CPUs may be spinning with IF=0 on a lock we hold.
pub fn halt_other_cpus() {
    use crate::kernel::{apic, smp};
    if apic::is_enabled() && smp::cpu_count() > 1 {
        const ICR_DELIVERY_NMI: u32 = 0b100 << 8;
        apic::send_ipi(0, ICR_DELIVERY_NMI | apic::ICR_ALL_EX_SELF, 0);
    }
}

/// Park the current CPU forever with interrupts off (only NMI can wake it, and
/// the NMI handler re-parks while panicking).
pub fn park_cpu() -> ! {
    loop {
        x86_64::instructions::interrupts::disable();
        x86_64::instructions::hlt();
    }
}

#[inline(always)]
fn read_rbp() -> u64 {
    let v: u64;
    unsafe { core::arch::asm!("mov {}, rbp", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

#[inline(always)]
fn read_rsp() -> u64 {
    let v: u64;
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) v, options(nomem, nostack, preserves_flags)) };
    v
}

/// Is `va` mapped in the active page tables? Walks CR3 through the bootloader's
/// physical-memory window, so it never faults. Returns false if the window
/// isn't set up yet.
fn is_mapped(va: u64) -> bool {
    let phys_off = crate::kernel::memory::get_phys_offset();
    if phys_off == 0 {
        return false;
    }
    // Canonical check.
    let top = va >> 47;
    if top != 0 && top != 0x1_ffff {
        return false;
    }
    let (frame, _) = x86_64::registers::control::Cr3::read();
    let mut table = frame.start_address().as_u64();
    let shifts = [39u64, 30, 21, 12];
    for (lvl, sh) in shifts.iter().enumerate() {
        let idx = (va >> sh) & 0x1ff;
        let entry = unsafe { core::ptr::read_volatile((phys_off + table + idx * 8) as *const u64) };
        if entry & 1 == 0 {
            return false;
        }
        // Huge page at PDPT (1 GiB) or PD (2 MiB) level.
        if (lvl == 1 || lvl == 2) && entry & (1 << 7) != 0 {
            return true;
        }
        table = entry & 0x000f_ffff_ffff_f000;
    }
    true
}

fn read_u64_checked(addr: u64) -> Option<u64> {
    if addr & 7 != 0 || !is_mapped(addr) {
        return None;
    }
    Some(unsafe { core::ptr::read_volatile(addr as *const u64) })
}

/// Maximum frames printed by the backtrace.
const MAX_FRAMES: usize = 48;

/// Walk the RBP chain from `rbp`, printing `BT <n> 0x<return address>` lines.
/// Requires `-C force-frame-pointers=yes` (set in .cargo/config.toml).
pub fn write_backtrace<W: Write>(w: &mut W, mut rbp: u64) {
    let _ = writeln!(w, "backtrace (frame-pointer walk, return addresses):");
    for n in 0..MAX_FRAMES {
        if rbp == 0 {
            break;
        }
        let (Some(next), Some(ret)) = (read_u64_checked(rbp), read_u64_checked(rbp.wrapping_add(8)))
        else {
            let _ = writeln!(w, "  (stopped: unreadable frame rbp={:#018x})", rbp);
            break;
        };
        if ret == 0 {
            break;
        }
        let _ = write!(w, "BT {:>2} {:#018x}  rbp={:#018x}", n, ret, rbp);
        // Symbolize the call site (ret - 1 lies inside the calling function
        // even when the call is its last instruction).
        if ksyms::lookup(ret.wrapping_sub(1)).is_some() {
            let _ = w.write_str("  ");
            ksyms::write_symbol(w, ret.wrapping_sub(1));
        }
        let _ = w.write_char('\n');
        // Frames must move strictly up the stack, and not jump absurdly far.
        if next <= rbp || next - rbp > 1024 * 1024 {
            break;
        }
        rbp = next;
    }
}

/// Writes to the raw serial port and, while `disk` is set, also into the
/// on-disk crash buffer.
struct Tee {
    disk: bool,
}

impl Write for Tee {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let _ = RawSerial.write_str(s);
        if self.disk {
            crashdump::append(s.as_bytes());
        }
        Ok(())
    }
}

/// Write the full parseable crash block for `info` to the raw serial port.
/// Never allocates and never takes a lock. The same block — with the klog
/// section trimmed to its newest lines that fit — is then written to the
/// reserved crash area on disk ([`crashdump`]) and recovered on next boot.
pub fn panic_report(info: &core::panic::PanicInfo) {
    use x86_64::registers::control::{Cr0, Cr2, Cr3, Cr4};
    let mut w = Tee { disk: true };
    let rbp = read_rbp();
    let rsp = read_rsp();
    let rflags = x86_64::registers::rflags::read_raw();
    let cr0 = Cr0::read_raw();
    let cr2 = Cr2::read_raw();
    let cr3 = Cr3::read().0.start_address().as_u64();
    let cr4 = Cr4::read_raw();
    let apic_id = crate::kernel::apic::local_apic_id();
    let ms = crate::kernel::interrupts::get_ms();
    crashdump::begin(ms);

    let _ = write!(w, "\n!!! KERNEL PANIC on cpu(apic)={} at {} ms !!!\n", apic_id, ms);
    let _ = writeln!(w, "Panic: {}", info);
    let _ = writeln!(w, "===MIKROOS-CRASH-BEGIN v1===");
    let _ = writeln!(w, "apic_id={} uptime_ms={} cpus_online={}", apic_id, ms, crate::kernel::smp::cpu_count());
    let _ = writeln!(w, "message: {}", info.message());
    if let Some(loc) = info.location() {
        let _ = writeln!(w, "location: {}:{}:{}", loc.file(), loc.line(), loc.column());
    }
    let _ = writeln!(
        w,
        "regs: rsp={:#018x} rbp={:#018x} rflags={:#018x}\nregs: cr0={:#018x} cr2={:#018x} cr3={:#018x} cr4={:#018x}",
        rsp, rbp, rflags, cr0, cr2, cr3, cr4
    );
    write_backtrace(&mut w, rbp);

    let (oldest, next) = bounds();
    // Serial gets the whole ring; the disk copy only the newest lines that fit.
    let disk_first = crashdump::first_seq_that_fits(oldest, next);
    w.disk = false;
    let _ = writeln!(w, "klog-begin first_seq={} next_seq={}", oldest, next);
    crashdump::append_fmt(format_args!("klog-begin first_seq={} next_seq={}\n", disk_first, next));
    for seq in oldest..next {
        if let Some(r) = read(seq) {
            w.disk = seq >= disk_first;
            let _ = r.write_line(&mut w);
        }
    }
    w.disk = true;
    let _ = writeln!(w, "klog-end");
    let _ = writeln!(w, "===MIKROOS-CRASH-END===");
    match crashdump::commit() {
        Ok(n) => {
            let _ = writeln!(
                RawSerial,
                "[crash] crash block ({} bytes) saved to disk sectors {}..{}; recovered to /var/crash on next boot",
                n, crashdump::CRASH_LBA, crashdump::CRASH_LBA + crashdump::CRASH_SECTORS - 1
            );
        }
        Err(e) => {
            let _ = writeln!(RawSerial, "[crash] crash block NOT saved to disk: {}", e);
        }
    }
}

/// Short report for a nested panic (a panic inside the panic handler).
pub fn nested_panic_report(info: &core::panic::PanicInfo) {
    let mut w = RawSerial;
    let _ = writeln!(w, "\n!!! NESTED KERNEL PANIC: {}", info);
}

// ============================================================
// Reader used by SYS_KLOG_READ
// ============================================================

/// Render records with `seq >= since` as text, keeping the NEWEST lines that
/// fit in `max` bytes. Returns `(text, next_seq)`.
pub fn render_since(since: u64, max: usize) -> (alloc::vec::Vec<u8>, u64) {
    struct VecW<'a>(&'a mut alloc::vec::Vec<u8>);
    impl Write for VecW<'_> {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0.extend_from_slice(s.as_bytes());
            Ok(())
        }
    }
    let (oldest, next) = bounds();
    let mut out = alloc::vec::Vec::with_capacity(max.min(SLOTS * 280));
    let mut line_starts = alloc::vec::Vec::new();
    for seq in since.max(oldest)..next {
        if let Some(r) = read(seq) {
            line_starts.push(out.len());
            let _ = r.write_line(&mut VecW(&mut out));
        }
    }
    if out.len() > max {
        // Drop whole lines from the front until it fits.
        let cut = out.len() - max;
        let start = line_starts.iter().copied().find(|&s| s >= cut).unwrap_or(out.len());
        out.drain(..start);
    }
    (out, next)
}

// ============================================================
// In-kernel symbolization (kernel ELF .symtab)
// ============================================================

/// Kernel symbol lookup for backtraces.
///
/// # Approach
/// A second link pass from build.rs is impractical here: build.rs runs before
/// the kernel is compiled and `bootimage` links/packs the final image itself.
/// Instead we use the symbol table that is already shipped: bootloader 0.9
/// embeds the whole kernel ELF file (only `--strip-debug`-ed, so `.symtab` and
/// `.strtab` survive) and loads it to physical 0x400000, marking it
/// `MemoryRegionType::Kernel`; those frames are never handed to our frame
/// allocator. [`init`] finds that region, validates the ELF header and records
/// where `.symtab`/`.strtab` live in the physical-memory window. Lookups are a
/// lock-free, allocation-free linear scan for the closest preceding `FUNC`
/// symbol, so they are safe in the panic handler. Names are Rust v0
/// (`_R...`) mangled; [`write_symbol`] demangles the path (generic arguments
/// elided) — falling back to the raw name — and prints `path+0xoff`.
pub mod ksyms {
    use core::fmt::Write;
    use core::sync::atomic::{AtomicU64, Ordering};

    static SYMTAB: AtomicU64 = AtomicU64::new(0);
    static SYMCOUNT: AtomicU64 = AtomicU64::new(0);
    static STRTAB: AtomicU64 = AtomicU64::new(0);
    static STRSIZE: AtomicU64 = AtomicU64::new(0);

    const SYM_SIZE: u64 = 24;

    unsafe fn rd<T: Copy>(addr: u64) -> T {
        core::ptr::read_unaligned(addr as *const T)
    }

    /// Locate the kernel ELF image left in memory by the bootloader.
    pub fn init(boot_info: &'static bootloader::BootInfo) {
        use bootloader::bootinfo::MemoryRegionType;
        let phys_off = boot_info.physical_memory_offset;
        for region in boot_info.memory_map.iter() {
            if region.region_type != MemoryRegionType::Kernel {
                continue;
            }
            let start = region.range.start_addr();
            let end = region.range.end_addr();
            let base = phys_off + start;
            let len = end - start;
            if len < 64 {
                continue;
            }
            unsafe {
                if rd::<[u8; 4]>(base) != *b"\x7fELF" || rd::<u8>(base + 4) != 2 {
                    continue;
                }
                let shoff: u64 = rd(base + 0x28);
                let shentsize: u16 = rd(base + 0x3A);
                let shnum: u16 = rd(base + 0x3C);
                if shentsize as u64 != 64 || shoff == 0 || shoff + shnum as u64 * 64 > len {
                    crate::serial_println!("[ksyms] kernel ELF at {:#x}: section headers not loaded", start);
                    continue;
                }
                for i in 0..shnum as u64 {
                    let sh = base + shoff + i * 64;
                    let sh_type: u32 = rd(sh + 4);
                    if sh_type != 2 {
                        continue; // SHT_SYMTAB
                    }
                    let off: u64 = rd(sh + 0x18);
                    let size: u64 = rd(sh + 0x20);
                    let link: u32 = rd(sh + 0x28);
                    let str_sh = base + shoff + link as u64 * 64;
                    let str_off: u64 = rd(str_sh + 0x18);
                    let str_size: u64 = rd(str_sh + 0x20);
                    if off + size > len || str_off + str_size > len {
                        crate::serial_println!("[ksyms] .symtab outside the loaded image; no symbolization");
                        return;
                    }
                    SYMTAB.store(base + off, Ordering::Relaxed);
                    STRTAB.store(base + str_off, Ordering::Relaxed);
                    STRSIZE.store(str_size, Ordering::Relaxed);
                    SYMCOUNT.store(size / SYM_SIZE, Ordering::Release);
                    crate::serial_println!(
                        "[ksyms] kernel symbol table: {} symbols (ELF at phys {:#x}, {} KiB)",
                        size / SYM_SIZE, start, len / 1024
                    );
                    return;
                }
            }
        }
        crate::serial_println!("[ksyms] no kernel .symtab found; backtraces stay unsymbolized");
    }

    pub fn available() -> bool {
        SYMCOUNT.load(Ordering::Acquire) != 0
    }

    /// Closest `FUNC` symbol at or below `addr`: (name, offset).
    pub fn lookup(addr: u64) -> Option<(&'static [u8], u64)> {
        let count = SYMCOUNT.load(Ordering::Acquire);
        if count == 0 {
            return None;
        }
        let tab = SYMTAB.load(Ordering::Relaxed);
        let strtab = STRTAB.load(Ordering::Relaxed);
        let strsize = STRSIZE.load(Ordering::Relaxed);
        let mut best: Option<(u64, u64, u32)> = None; // (value, size, name)
        for i in 0..count {
            let e = tab + i * SYM_SIZE;
            let (name, info, value, size) = unsafe {
                (rd::<u32>(e), rd::<u8>(e + 4), rd::<u64>(e + 8), rd::<u64>(e + 16))
            };
            if info & 0xf != 2 || value == 0 || value > addr {
                continue; // not STT_FUNC / above addr
            }
            if size != 0 && addr >= value + size {
                continue;
            }
            if best.map_or(true, |(v, _, _)| value > v) {
                best = Some((value, size, name));
            }
        }
        let (value, _, name) = best?;
        if name as u64 >= strsize {
            return None;
        }
        let p = strtab + name as u64;
        let mut n = 0u64;
        while name as u64 + n < strsize && unsafe { rd::<u8>(p + n) } != 0 && n < 4096 {
            n += 1;
        }
        let bytes = unsafe { core::slice::from_raw_parts(p as *const u8, n as usize) };
        Some((bytes, addr - value))
    }

    /// Print `demangled::path+0xoff` (or `??`) for `addr`.
    pub fn write_symbol<W: Write>(w: &mut W, addr: u64) {
        match lookup(addr) {
            Some((name, off)) => {
                let mut out = Out { buf: [0; 240], len: 0 };
                let ok = name.starts_with(b"_R") && {
                    let mut d = V0 { s: name, pos: 2, out: &mut out, depth: 0 };
                    d.path().is_some()
                };
                if ok && out.len > 0 {
                    let _ = w.write_str(core::str::from_utf8(&out.buf[..out.len]).unwrap_or("?"));
                } else {
                    let _ = w.write_str(core::str::from_utf8(name).unwrap_or("?"));
                }
                let _ = write!(w, "+{:#x}", off);
            }
            None => {
                let _ = w.write_str("??");
            }
        }
    }

    struct Out {
        buf: [u8; 240],
        len: usize,
    }

    impl Out {
        fn push(&mut self, b: &[u8]) {
            let n = b.len().min(self.buf.len() - self.len);
            self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
            self.len += n;
        }
    }

    /// Minimal Rust v0 symbol demangler: paths, crate roots, nested names,
    /// inherent/trait impls (`<Type>` / `<Type as Trait>`), backrefs and the
    /// common types; generic arguments are skipped.
    struct V0<'a> {
        s: &'a [u8],
        pos: usize,
        out: &'a mut Out,
        depth: u32,
    }

    impl V0<'_> {
        fn peek(&self) -> Option<u8> {
            self.s.get(self.pos).copied()
        }
        fn next(&mut self) -> Option<u8> {
            let c = self.peek()?;
            self.pos += 1;
            Some(c)
        }
        fn eat(&mut self, c: u8) -> bool {
            if self.peek() == Some(c) {
                self.pos += 1;
                true
            } else {
                false
            }
        }
        fn base62(&mut self) -> Option<u64> {
            if self.eat(b'_') {
                return Some(0);
            }
            let mut v: u64 = 0;
            loop {
                let c = self.next()?;
                let d = match c {
                    b'0'..=b'9' => c - b'0',
                    b'a'..=b'z' => c - b'a' + 10,
                    b'A'..=b'Z' => c - b'A' + 36,
                    b'_' => return v.checked_add(1),
                    _ => return None,
                };
                v = v.checked_mul(62)?.checked_add(d as u64)?;
            }
        }
        fn disambiguator(&mut self) -> Option<()> {
            if self.eat(b's') {
                self.base62()?;
            }
            Some(())
        }
        fn ident(&mut self) -> Option<(usize, usize)> {
            self.disambiguator()?;
            let _punycode = self.eat(b'u');
            let mut len: usize = 0;
            let mut any = false;
            while let Some(c @ b'0'..=b'9') = self.peek() {
                len = len.checked_mul(10)?.checked_add((c - b'0') as usize)?;
                self.pos += 1;
                any = true;
            }
            if !any {
                return None;
            }
            self.eat(b'_');
            let start = self.pos;
            if start + len > self.s.len() {
                return None;
            }
            self.pos += len;
            Some((start, len))
        }
        fn backref<F: FnOnce(&mut Self) -> Option<()>>(&mut self, f: F) -> Option<()> {
            let target = self.base62()? as usize + 2;
            if target >= self.pos || self.depth > 24 {
                return None;
            }
            let saved = self.pos;
            self.pos = target;
            self.depth += 1;
            let r = f(self);
            self.depth -= 1;
            self.pos = saved;
            r
        }
        fn path(&mut self) -> Option<()> {
            if self.depth > 32 {
                return None;
            }
            self.depth += 1;
            let r = self.path_inner();
            self.depth -= 1;
            r
        }
        fn path_inner(&mut self) -> Option<()> {
            match self.next()? {
                b'C' => {
                    let (st, len) = self.ident()?;
                    let s = self.s;
                    self.out.push(&s[st..st + len]);
                }
                b'N' => {
                    let ns = self.next()?;
                    self.path()?;
                    let (st, len) = self.ident()?;
                    let s = self.s;
                    match ns {
                        b'C' => self.out.push(b"::{closure}"),
                        b'S' => self.out.push(b"::{shim}"),
                        _ => {
                            if len > 0 {
                                self.out.push(b"::");
                                self.out.push(&s[st..st + len]);
                            }
                        }
                    }
                }
                b'M' => {
                    self.disambiguator()?;
                    self.skip_path()?; // impl-path (where the impl lives)
                    self.out.push(b"<");
                    self.ty()?;
                    self.out.push(b">");
                }
                b'X' => {
                    self.disambiguator()?;
                    self.skip_path()?;
                    self.out.push(b"<");
                    self.ty()?;
                    self.out.push(b" as ");
                    self.path()?;
                    self.out.push(b">");
                }
                b'Y' => {
                    self.out.push(b"<");
                    self.ty()?;
                    self.out.push(b" as ");
                    self.path()?;
                    self.out.push(b">");
                }
                b'I' => {
                    self.path()?;
                    self.skip_generic_args()?;
                }
                b'B' => self.backref(|d| d.path())?,
                _ => return None,
            }
            Some(())
        }
        /// Parse a path without printing it.
        fn skip_path(&mut self) -> Option<()> {
            let saved = self.out.len;
            let r = self.path();
            self.out.len = saved;
            r
        }
        fn skip_generic_args(&mut self) -> Option<()> {
            let saved = self.out.len;
            while !self.eat(b'E') {
                self.generic_arg()?;
            }
            self.out.len = saved;
            Some(())
        }
        fn generic_arg(&mut self) -> Option<()> {
            match self.peek()? {
                b'L' => {
                    self.pos += 1;
                    self.base62()?;
                    Some(())
                }
                b'K' => {
                    self.pos += 1;
                    self.konst()
                }
                _ => self.ty(),
            }
        }
        fn konst(&mut self) -> Option<()> {
            if self.eat(b'p') {
                return Some(());
            }
            if self.peek() == Some(b'B') {
                self.pos += 1;
                return self.backref(|d| d.konst());
            }
            self.ty()?;
            self.eat(b'n');
            while let Some(c) = self.peek() {
                self.pos += 1;
                if c == b'_' {
                    return Some(());
                }
            }
            None
        }
        fn ty(&mut self) -> Option<()> {
            if self.depth > 32 {
                return None;
            }
            self.depth += 1;
            let r = self.ty_inner();
            self.depth -= 1;
            r
        }
        fn ty_inner(&mut self) -> Option<()> {
            let c = self.peek()?;
            let basic: Option<&[u8]> = match c {
                b'a' => Some(b"i8"), b'b' => Some(b"bool"), b'c' => Some(b"char"),
                b'd' => Some(b"f64"), b'e' => Some(b"str"), b'f' => Some(b"f32"),
                b'h' => Some(b"u8"), b'i' => Some(b"isize"), b'j' => Some(b"usize"),
                b'l' => Some(b"i32"), b'm' => Some(b"u32"), b'n' => Some(b"i128"),
                b'o' => Some(b"u128"), b's' => Some(b"i16"), b't' => Some(b"u16"),
                b'u' => Some(b"()"), b'v' => Some(b"..."), b'x' => Some(b"i64"),
                b'y' => Some(b"u64"), b'z' => Some(b"!"), b'p' => Some(b"_"),
                _ => None,
            };
            if let Some(b) = basic {
                self.pos += 1;
                self.out.push(b);
                return Some(());
            }
            self.pos += 1;
            match c {
                b'R' | b'Q' => {
                    if self.eat(b'L') {
                        self.base62()?;
                    }
                    self.out.push(if c == b'R' { b"&" } else { b"&mut " });
                    self.ty()
                }
                b'P' | b'O' => {
                    self.out.push(if c == b'P' { b"*const " } else { b"*mut " });
                    self.ty()
                }
                b'A' => {
                    self.out.push(b"[");
                    self.ty()?;
                    self.out.push(b"; _]");
                    self.konst()
                }
                b'S' => {
                    self.out.push(b"[");
                    self.ty()?;
                    self.out.push(b"]");
                    Some(())
                }
                b'T' => {
                    self.out.push(b"(");
                    let mut first = true;
                    while !self.eat(b'E') {
                        if !first {
                            self.out.push(b", ");
                        }
                        first = false;
                        self.ty()?;
                    }
                    self.out.push(b")");
                    Some(())
                }
                b'B' => self.backref(|d| d.ty()),
                b'C' | b'N' | b'M' | b'X' | b'Y' | b'I' => {
                    self.pos -= 1;
                    self.path()
                }
                b'D' => {
                    // dyn Trait: binder, bounds until E, then a lifetime.
                    self.out.push(b"dyn _");
                    let saved = self.out.len;
                    if self.eat(b'G') {
                        self.base62()?;
                    }
                    while !self.eat(b'E') {
                        self.path()?;
                        while self.eat(b'p') {
                            self.ident()?;
                            self.ty()?;
                        }
                    }
                    self.out.len = saved;
                    self.eat(b'L');
                    self.base62().map(|_| ())
                }
                b'F' => {
                    self.out.push(b"fn(..)");
                    let saved = self.out.len;
                    if self.eat(b'G') {
                        self.base62()?;
                    }
                    if self.eat(b'U') {}
                    if self.eat(b'K') {
                        if !self.eat(b'C') {
                            self.ident()?;
                        }
                    }
                    while !self.eat(b'E') {
                        self.ty()?;
                    }
                    self.ty()?;
                    self.out.len = saved;
                    Some(())
                }
                _ => None,
            }
        }
    }
}

// ============================================================
// Crash dump persistence (reserved disk sectors)
// ============================================================

/// Crash dumps on disk.
///
/// # Disk layout
/// The panic handler writes the crash block to **LBA 64..=95** (32 sectors,
/// 16 KiB) of the IDE data disk (primary channel, slave = `hdd.img`, the
/// MikroFS disk). That range is unused by everything else on that disk:
/// the MBR/GPT header + 32-sector entry array occupy LBA 0..33, the quota
/// table is LBA 99, the MikroFS superblock/file table/data start at LBA 100
/// /101/133, the WAL journal is LBA 512..1024 and fsd's raw partition is
/// LBA 16384..32768 (see servers/mikrofs.rs, servers/journal.rs,
/// drivers/ata.rs `fsd_partition`; documented in docs/debugging.md).
///
/// LBA 64 holds the header (`MKCRASH1`, length, uptime, wall-clock time,
/// checksum); LBA 65..95 hold up to 15 872 bytes of crash text. The data
/// sectors are written first and the header last, so a torn write leaves no
/// valid header.
///
/// The write uses polled PIO directly on the ATA ports with **no locks**
/// (another CPU may hold the ATA lock forever): interrupts are masked on the
/// device (nIEN), and if the channel is still busy or mid-transfer it is
/// soft-reset (SRST) first — whatever command was in flight is lost anyway.
///
/// On the next boot [`recover`] copies a valid dump to
/// `/var/crash/<unix-time>.txt` (keeping the 3 newest), logs it, and clears
/// the header.
pub mod crashdump {
    use core::fmt::{self, Write};
    use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use x86_64::instructions::port::Port;

    pub const CRASH_LBA: u64 = 64;
    pub const CRASH_SECTORS: u64 = 32;
    const DATA_BYTES: usize = (CRASH_SECTORS as usize - 1) * 512;
    const MAGIC: &[u8; 8] = b"MKCRASH1";
    /// Keep this many dumps under /var/crash.
    const KEEP: usize = 3;
    /// Primary-channel drive the data disk lives on (drivers::ata uses the slave).
    const ATA_DRIVE: u8 = 1;

    struct Buf(core::cell::UnsafeCell<[u8; DATA_BYTES]>);
    unsafe impl Sync for Buf {}
    static BUF: Buf = Buf(core::cell::UnsafeCell::new([0; DATA_BYTES]));
    static LEN: AtomicUsize = AtomicUsize::new(0);
    static PANIC_MS: AtomicU64 = AtomicU64::new(0);
    /// Wall-clock seconds at boot (set once the RTC is read).
    static BOOT_UNIX: AtomicU64 = AtomicU64::new(0);

    pub fn set_boot_time(unix: u64) {
        BOOT_UNIX.store(unix, Ordering::Relaxed);
    }

    pub(super) fn begin(ms: u64) {
        LEN.store(0, Ordering::Relaxed);
        PANIC_MS.store(ms, Ordering::Relaxed);
    }

    /// Append to the crash buffer (truncates when full). Panic path only:
    /// every other CPU is halted, so the unsynchronised buffer is ours.
    pub(super) fn append(b: &[u8]) {
        let len = LEN.load(Ordering::Relaxed);
        let n = b.len().min(DATA_BYTES - len);
        if n == 0 {
            return;
        }
        unsafe { (&mut *BUF.0.get())[len..len + n].copy_from_slice(&b[..n]) };
        LEN.store(len + n, Ordering::Relaxed);
    }

    struct AppendW;
    impl Write for AppendW {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            append(s.as_bytes());
            Ok(())
        }
    }

    pub(super) fn append_fmt(args: fmt::Arguments) {
        let _ = AppendW.write_fmt(args);
    }

    struct Count(usize);
    impl Write for Count {
        fn write_str(&mut self, s: &str) -> fmt::Result {
            self.0 += s.len();
            Ok(())
        }
    }

    /// Oldest klog sequence whose lines (to `next`) still fit in the space
    /// left after the header part, reserving room for the trailer.
    pub(super) fn first_seq_that_fits(oldest: u64, next: u64) -> u64 {
        let reserve = 96;
        let mut room = DATA_BYTES.saturating_sub(LEN.load(Ordering::Relaxed) + reserve);
        let mut seq = next;
        while seq > oldest {
            let Some(r) = super::read(seq - 1) else { break };
            let mut c = Count(0);
            let _ = r.write_line(&mut c);
            if c.0 > room {
                break;
            }
            room -= c.0;
            seq -= 1;
        }
        seq
    }

    fn checksum(b: &[u8]) -> u32 {
        // FNV-1a.
        let mut h: u32 = 0x811c_9dc5;
        for &x in b {
            h ^= x as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        h
    }

    // ── Lock-free polled ATA (panic only) ───────────────────────────────────
    const DATA: u16 = 0x1F0;
    const SECCOUNT: u16 = 0x1F2;
    const LBA_LO: u16 = 0x1F3;
    const LBA_MID: u16 = 0x1F4;
    const LBA_HI: u16 = 0x1F5;
    const DRIVE: u16 = 0x1F6;
    const STATUS: u16 = 0x1F7;
    const CTRL: u16 = 0x3F6;
    const BSY: u8 = 0x80;
    const DRQ: u8 = 0x08;
    const ERR: u8 = 0x01;
    const DF: u8 = 0x20;

    fn status() -> u8 {
        unsafe { Port::<u8>::new(STATUS).read() }
    }

    fn wait_not_busy() -> bool {
        for _ in 0..2_000_000 {
            if status() & BSY == 0 {
                return true;
            }
        }
        false
    }

    fn wait_drq() -> bool {
        for _ in 0..2_000_000 {
            let s = status();
            if s & (ERR | DF) != 0 {
                return false;
            }
            if s & BSY == 0 && s & DRQ != 0 {
                return true;
            }
        }
        false
    }

    fn soft_reset() {
        unsafe {
            Port::<u8>::new(CTRL).write(0x06); // SRST | nIEN
            for _ in 0..1000 {
                let _ = status();
            }
            Port::<u8>::new(CTRL).write(0x02); // nIEN
        }
        let _ = wait_not_busy();
    }

    fn write_sector(lba: u64, data: &[u8; 512]) -> Result<(), &'static str> {
        if !wait_not_busy() {
            return Err("disk busy");
        }
        unsafe {
            Port::<u8>::new(DRIVE).write(0xE0 | (ATA_DRIVE << 4) | ((lba >> 24) as u8 & 0x0F));
            Port::<u8>::new(SECCOUNT).write(1);
            Port::<u8>::new(LBA_LO).write(lba as u8);
            Port::<u8>::new(LBA_MID).write((lba >> 8) as u8);
            Port::<u8>::new(LBA_HI).write((lba >> 16) as u8);
            Port::<u8>::new(STATUS).write(0x30); // WRITE SECTORS
        }
        if !wait_drq() {
            return Err("no DRQ");
        }
        let mut port = Port::<u16>::new(DATA);
        for i in 0..256 {
            let w = data[i * 2] as u16 | ((data[i * 2 + 1] as u16) << 8);
            unsafe { port.write(w) };
        }
        if !wait_not_busy() || status() & (ERR | DF) != 0 {
            return Err("write error");
        }
        Ok(())
    }

    /// Write the collected crash text + header to the reserved sectors.
    pub(super) fn commit() -> Result<usize, &'static str> {
        if !crate::drivers::ata::is_present() {
            return Err("no ATA data disk");
        }
        let len = LEN.load(Ordering::Relaxed);
        let buf = unsafe { &*BUF.0.get() };
        unsafe { Port::<u8>::new(CTRL).write(0x02) }; // no completion IRQs
        if !wait_not_busy() || status() & DRQ != 0 {
            soft_reset();
        }
        let sectors = (len + 511) / 512;
        let mut sec = [0u8; 512];
        for i in 0..sectors {
            sec.fill(0);
            let end = ((i + 1) * 512).min(len);
            sec[..end - i * 512].copy_from_slice(&buf[i * 512..end]);
            write_sector(CRASH_LBA + 1 + i as u64, &sec)?;
        }
        let ms = PANIC_MS.load(Ordering::Relaxed);
        let boot = BOOT_UNIX.load(Ordering::Relaxed);
        let unix = if boot != 0 { boot + ms / 1000 } else { 0 };
        sec.fill(0);
        sec[..8].copy_from_slice(MAGIC);
        sec[8..12].copy_from_slice(&(len as u32).to_le_bytes());
        sec[12..20].copy_from_slice(&ms.to_le_bytes());
        sec[20..28].copy_from_slice(&unix.to_le_bytes());
        sec[28..32].copy_from_slice(&checksum(&buf[..len]).to_le_bytes());
        write_sector(CRASH_LBA, &sec)?;
        unsafe { Port::<u8>::new(STATUS).write(0xE7) }; // FLUSH CACHE
        let _ = wait_not_busy();
        Ok(len)
    }

    /// Boot-time recovery: copy a crash block left by the previous boot to
    /// `/var/crash/<time>.txt`, log it and clear the header. Call after the
    /// persistent root is mounted (and the RTC read).
    pub fn recover(persistent: bool) {
        use alloc::string::String;
        use alloc::vec::Vec;
        if !crate::drivers::ata::is_present() {
            return;
        }
        let mut hdr = [0u8; 512];
        if crate::drivers::ata::read_sector(CRASH_LBA, &mut hdr).is_err() || &hdr[..8] != MAGIC {
            return;
        }
        let len = (u32::from_le_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize).min(DATA_BYTES);
        let ms = u64::from_le_bytes(hdr[12..20].try_into().unwrap_or([0; 8]));
        let unix = u64::from_le_bytes(hdr[20..28].try_into().unwrap_or([0; 8]));
        let sum = u32::from_le_bytes([hdr[28], hdr[29], hdr[30], hdr[31]]);
        let mut data: Vec<u8> = Vec::with_capacity(len);
        let mut sec = [0u8; 512];
        for i in 0..((len + 511) / 512) {
            if crate::drivers::ata::read_sector(CRASH_LBA + 1 + i as u64, &mut sec).is_err() {
                crate::serial_println!("[crash] previous-boot crash dump unreadable");
                return;
            }
            let take = (len - i * 512).min(512);
            data.extend_from_slice(&sec[..take]);
        }
        let valid = checksum(&data) == sum;
        let message = data
            .split(|&b| b == b'\n')
            .find(|l| l.starts_with(b"message: "))
            .map(|l| String::from_utf8_lossy(&l[9..]).into_owned())
            .unwrap_or_default();
        let stamp = if unix != 0 { unix } else { crate::drivers::rtc::unix_secs() };
        let name = alloc::format!("{}.txt", stamp);
        let path = alloc::format!("/var/crash/{}", name);
        crate::serial_println!(
            "[crash] previous boot PANICKED after {} ms: {}{}",
            ms, message, if valid { "" } else { " (dump checksum mismatch)" }
        );
        if persistent {
            save(&path, &data);
            crate::serial_println!("[crash] crash dump ({} bytes) saved to {}", data.len(), path);
        } else {
            crate::serial_println!("[crash] no persistent root: dump not saved");
        }
        // Clear the header so the dump is reported once.
        let zero = [0u8; 512];
        let _ = crate::drivers::ata::write_sector(CRASH_LBA, &zero);
    }

    /// Write `/var/crash/<name>` to the VFS and mirror it to MikroFS (so it
    /// survives the next boot), pruning to the newest [`KEEP`] dumps.
    fn save(path: &str, data: &[u8]) {
        use alloc::string::String;
        use alloc::vec::Vec;
        use crate::servers::mikrofs;
        {
            let mut fs = crate::servers::filesystem::FILESYSTEM.lock();
            let _ = fs.create_dir_all("/var/crash");
            let _ = fs.set_mode("/var/crash", 0o755);
            let file = &path["/var/crash/".len()..];
            if !fs.exists(path) {
                let _ = fs.create_file("/var/crash", file);
            }
            let _ = fs.write_file(path, data);
            let _ = fs.set_mode(path, 0o640);
            let _ = fs.set_owner(path, 0, 0);
        }
        if !mikrofs::exists("var") {
            let _ = mikrofs::create_dir("var");
        }
        if !mikrofs::exists("var/crash") {
            let _ = mikrofs::create_dir("var/crash");
        }
        let disk = &path[1..];
        if !mikrofs::exists(disk) {
            let _ = mikrofs::create_file(disk);
        }
        if mikrofs::write_file(disk, data).is_ok() {
            let attrs = mikrofs::FileAttributes {
                hidden: false, locked: false,
                read: true, write: true, execute: false,
                tags: Vec::new(),
                owner: Some(mikrofs::FileOwner { mode: 0o640, uid: 0, gid: 0 }),
            };
            let _ = mikrofs::set_attributes(disk, &attrs);
        }
        // Prune: keep the newest KEEP dumps (names are unix times).
        let mut names: Vec<String> = {
            let fs = crate::servers::filesystem::FILESYSTEM.lock();
            fs.read_dir("/var/crash")
                .map(|v| v.into_iter().map(|i| i.name).filter(|n| n.ends_with(".txt")).collect())
                .unwrap_or_default()
        };
        names.sort_by_key(|n| n.trim_end_matches(".txt").parse::<u64>().unwrap_or(0));
        while names.len() > KEEP {
            let old = names.remove(0);
            let p = alloc::format!("/var/crash/{}", old);
            let _ = crate::servers::filesystem::FILESYSTEM.lock().delete(&p);
            let _ = mikrofs::delete_file(&p[1..]);
            crate::serial_println!("[crash] pruned old dump {}", p);
        }
    }
}
