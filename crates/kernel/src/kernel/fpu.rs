//! FPU / SSE / AVX Context Switching
//!
//! Saves and restores floating-point, SSE and AVX register state on
//! process/thread context switches using FXSAVE/FXRSTOR (SSE) or
//! XSAVE/XRSTOR (AVX+) depending on what the CPU supports.

// CPUID/XCR0 bit definitions are kept for completeness even when not all of
// them are referenced yet.
#![allow(dead_code)]

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;

// ── CPUID feature flags ───────────────────────────────────────────────────
const CPUID_EDX_FPU:  u32 = 1 << 0;
const CPUID_EDX_FXSR: u32 = 1 << 24; // FXSAVE/FXRSTOR
const CPUID_ECX_XSAVE:u32 = 1 << 26; // XSAVE/XRSTOR
const CPUID_ECX_AVX:  u32 = 1 << 28;

// ── CR register bits ──────────────────────────────────────────────────────
const CR0_EM: u64 = 1 << 2;  // emulation – must be clear for FPU
const CR0_MP: u64 = 1 << 1;  // monitor coprocessor
const CR0_NE: u64 = 1 << 5;  // native exception
const CR0_TS: u64 = 1 << 3;  // task switched – triggers #NM when FPU used
const CR0_WP: u64 = 1 << 16; // write-protect: honor RO pages even in ring 0
const CR4_OSFXSR:    u64 = 1 << 9;
const CR4_OSXMMEXCPT:u64 = 1 << 10;
const CR4_UMIP:      u64 = 1 << 11; // user-mode instruction prevention
const CR4_OSXSAVE:   u64 = 1 << 18;
const CR4_SMEP:      u64 = 1 << 20; // supervisor-mode execution prevention
const CR4_SMAP:      u64 = 1 << 21; // supervisor-mode access prevention

// ── XCR0 feature bits (XSAVE component mask) ─────────────────────────────
const XCR0_X87:  u64 = 1 << 0;
const XCR0_SSE:  u64 = 1 << 1;
const XCR0_AVX:  u64 = 1 << 2;
const XCR0_AVX512_OPMASK: u64 = 1 << 5;
const XCR0_AVX512_HI256:  u64 = 1 << 6;
const XCR0_AVX512_ZMM_HI: u64 = 1 << 7;

static HAS_FXSR:  AtomicBool = AtomicBool::new(false);
static HAS_XSAVE: AtomicBool = AtomicBool::new(false);
static HAS_AVX:   AtomicBool = AtomicBool::new(false);
/// True once CR4.SMAP is enabled, so the user-copy helpers know to toggle AC
/// with stac/clac (executing those when SMAP is off would #UD).
static SMAP_ENABLED: AtomicBool = AtomicBool::new(false);

// ── Save area sizes ───────────────────────────────────────────────────────
/// FXSAVE area: 512 bytes, 16-byte aligned
pub const FXSAVE_SIZE: usize = 512;
/// XSAVE area: 2688 bytes covers x87+SSE+AVX; we round up to page alignment
pub const XSAVE_SIZE:  usize = 4096;

/// Unified FPU context buffer (use the larger XSAVE size for safety)
#[repr(C, align(64))]
pub struct FpuState {
    pub data: [u8; XSAVE_SIZE],
}

impl FpuState {
    pub const fn new() -> Self {
        FpuState { data: [0u8; XSAVE_SIZE] }
    }

    /// Save current FPU/SSE/AVX state into this buffer
    #[inline]
    pub fn save(&mut self) {
        if HAS_XSAVE.load(Ordering::Relaxed) {
            unsafe { xsave(&mut self.data); }
        } else if HAS_FXSR.load(Ordering::Relaxed) {
            unsafe { fxsave(&mut self.data); }
        }
        // else: no FPU state to save
    }

    /// Restore FPU/SSE/AVX state from this buffer
    #[inline]
    pub fn restore(&self) {
        if HAS_XSAVE.load(Ordering::Relaxed) {
            unsafe { xrstor(&self.data); }
        } else if HAS_FXSR.load(Ordering::Relaxed) {
            unsafe { fxrstor(&self.data); }
        }
    }
}

// ── CPUID helper ─────────────────────────────────────────────────────────
fn cpuid(leaf: u32) -> (u32, u32, u32, u32) {
    let (eax, ebx, ecx, edx): (u32, u32, u32, u32);
    unsafe {
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "mov {ebx_out:e}, ebx",
            "pop rbx",
            inout("eax") leaf => eax,
            ebx_out = out(reg) ebx,
            out("ecx") ecx,
            out("edx") edx,
            options(nomem, nostack),
        );
    }
    (eax, ebx, ecx, edx)
}

// ── CPUID with explicit subleaf (ECX) ──────────────────────────────────────
fn cpuid_count(leaf: u32, subleaf: u32) -> (u32, u32, u32, u32) {
    let (eax, ebx, ecx, edx): (u32, u32, u32, u32);
    unsafe {
        core::arch::asm!(
            "push rbx",
            "cpuid",
            "mov {ebx_out:e}, ebx",
            "pop rbx",
            inout("eax") leaf => eax,
            ebx_out = out(reg) ebx,
            inout("ecx") subleaf => ecx,
            out("edx") edx,
            options(nomem, nostack),
        );
    }
    (eax, ebx, ecx, edx)
}

// ── CR helpers ────────────────────────────────────────────────────────────
unsafe fn read_cr0() -> u64 {
    let v: u64;
    core::arch::asm!("mov {}, cr0", out(reg) v, options(nomem, nostack));
    v
}
unsafe fn write_cr0(v: u64) {
    core::arch::asm!("mov cr0, {}", in(reg) v, options(nomem, nostack));
}
unsafe fn read_cr4() -> u64 {
    let v: u64;
    core::arch::asm!("mov {}, cr4", out(reg) v, options(nomem, nostack));
    v
}
unsafe fn write_cr4(v: u64) {
    core::arch::asm!("mov cr4, {}", in(reg) v, options(nomem, nostack));
}

unsafe fn write_xcr0(v: u64) {
    let lo = v as u32;
    let hi = (v >> 32) as u32;
    core::arch::asm!(
        "xsetbv",
        in("ecx") 0u32,
        in("eax") lo,
        in("edx") hi,
        options(nomem, nostack),
    );
}

// ── FXSAVE / FXRSTOR ─────────────────────────────────────────────────────
#[inline]
unsafe fn fxsave(buf: &mut [u8]) {
    debug_assert!(buf.len() >= FXSAVE_SIZE);
    debug_assert!(buf.as_ptr() as usize % 16 == 0);
    core::arch::asm!(
        "fxsave [{0}]",
        in(reg) buf.as_mut_ptr(),
        options(nostack),
    );
}

#[inline]
unsafe fn fxrstor(buf: &[u8]) {
    debug_assert!(buf.len() >= FXSAVE_SIZE);
    core::arch::asm!(
        "fxrstor [{0}]",
        in(reg) buf.as_ptr(),
        options(nostack),
    );
}

// ── XSAVE / XRSTOR ───────────────────────────────────────────────────────
#[inline]
unsafe fn xsave(buf: &mut [u8]) {
    debug_assert!(buf.len() >= XSAVE_SIZE);
    debug_assert!(buf.as_ptr() as usize % 64 == 0);
    // Save all enabled components (rfbm = all-ones)
    core::arch::asm!(
        "xsave [{0}]",
        in(reg) buf.as_mut_ptr(),
        in("eax") u32::MAX,
        in("edx") u32::MAX,
        options(nostack),
    );
}

#[inline]
unsafe fn xrstor(buf: &[u8]) {
    debug_assert!(buf.len() >= XSAVE_SIZE);
    core::arch::asm!(
        "xrstor [{0}]",
        in(reg) buf.as_ptr(),
        in("eax") u32::MAX,
        in("edx") u32::MAX,
        options(nostack),
    );
}

// ── Lazy FPU: CR0.TS trick ────────────────────────────────────────────────

/// Set CR0.TS so that next FPU/SSE/AVX instruction causes #NM exception.
/// The #NM handler saves the previous owner's state and restores the current
/// process's state before clearing TS.
pub fn set_task_switched() {
    unsafe {
        let cr0 = read_cr0();
        write_cr0(cr0 | CR0_TS);
    }
}

/// Clear CR0.TS (called from #NM handler after state swap)
pub fn clear_task_switched() {
    unsafe {
        core::arch::asm!("clts", options(nomem, nostack));
    }
}

// ── Initialization ────────────────────────────────────────────────────────

/// Initialise FPU/SSE/AVX on the current CPU.
/// Must be called once per CPU (BSP + each AP).
pub fn init() {
    init_cpu(true);
}

/// Per-AP FPU init (same configuration as the BSP, without the banner).
pub fn init_ap() {
    init_cpu(false);
}

fn init_cpu(log: bool) {
    let (_eax, _ebx, ecx, edx) = cpuid(1);

    let has_fpu  = edx & CPUID_EDX_FPU  != 0;
    let has_fxsr = edx & CPUID_EDX_FXSR != 0;
    let has_xsave = ecx & CPUID_ECX_XSAVE != 0;
    let has_avx   = ecx & CPUID_ECX_AVX  != 0;

    HAS_FXSR.store(has_fxsr, Ordering::SeqCst);
    HAS_XSAVE.store(has_xsave, Ordering::SeqCst);
    HAS_AVX.store(has_avx,   Ordering::SeqCst);

    unsafe {
        // Clear EM (no emulation), set MP and NE
        let mut cr0 = read_cr0();
        cr0 &= !CR0_EM;
        cr0 |=  CR0_MP | CR0_NE;
        write_cr0(cr0);

        if has_fxsr {
            // Enable FXSAVE/FXRSTOR and SSE exceptions
            let mut cr4 = read_cr4();
            cr4 |= CR4_OSFXSR | CR4_OSXMMEXCPT;
            write_cr4(cr4);
        }

        if has_xsave {
            // Enable XSAVE in CR4
            let mut cr4 = read_cr4();
            cr4 |= CR4_OSXSAVE;
            write_cr4(cr4);

            // Enable x87, SSE, AVX (and AVX-512 if present) in XCR0
            let mut xcr0 = XCR0_X87 | XCR0_SSE;
            if has_avx {
                xcr0 |= XCR0_AVX;
            }
            // Check AVX-512 via leaf 7
            let (_a7, _b7, _c7, _d7) = cpuid(7);
            // (Simplified: skip AVX-512 detection for now)
            write_xcr0(xcr0);
        }

        // Initialise FPU state
        if has_fpu {
            core::arch::asm!("fninit", options(nomem, nostack));
        }
    }

    if !log {
        return;
    }
    let mode = if has_xsave {
        if has_avx { "AVX (XSAVE)" } else { "SSE (XSAVE)" }
    } else if has_fxsr {
        "SSE (FXSAVE)"
    } else if has_fpu {
        "x87 only"
    } else {
        "none"
    };

    crate::serial_println!("[fpu] Initialised: {}", mode);
}

// ── Context switch helpers ────────────────────────────────────────────────

/// Save FPU state for the outgoing task into `state`.
#[inline]
pub fn context_save(state: &mut FpuState) {
    state.save();
}

/// Restore FPU state for the incoming task from `state`.
#[inline]
pub fn context_restore(state: &FpuState) {
    state.restore();
    // Clear CR0.TS so the task can execute FP instructions immediately
    clear_task_switched();
}

// ── CPU exploit-mitigation control bits ─────────────────────────────────────

/// Enable CPU-level hardening. Must run once per CPU (BSP + each AP) after the
/// page tables are active.
///
/// - **CR0.WP** (always): the kernel honors read-only page mappings, so it can't
///   silently overwrite its own RO data or page tables — kept even in ring 0.
/// - **CR4.SMEP** (if supported): the CPU faults if ring 0 tries to *execute*
///   user-accessible pages — kills ret2usr / user-shellcode-from-kernel.
/// - **CR4.SMAP** (if supported): the CPU faults if ring 0 *reads/writes*
///   user pages unless AC is set; the user-copy helpers below toggle AC.
/// - **CR4.UMIP** (if supported): blocks SGDT/SIDT/SLDT/SMSW/STR in ring 3,
///   closing a KASLR/info-leak vector.
pub fn enable_cpu_protections() {
    enable_cpu_protections_inner(true);
}

/// Per-AP variant of [`enable_cpu_protections`] (audit A-5: APs used to run user
/// code with CR0.WP/SMEP/SMAP/UMIP all off). Quiet — the BSP already logged.
pub fn enable_cpu_protections_ap() {
    enable_cpu_protections_inner(false);
}

fn enable_cpu_protections_inner(log: bool) {
    // CR0.WP is architectural on all x86_64 — enable unconditionally.
    unsafe {
        let cr0 = read_cr0();
        write_cr0(cr0 | CR0_WP);
    }

    // SMEP/SMAP live in CPUID.(EAX=7,ECX=0):EBX; UMIP in :ECX.
    let (_a, ebx, ecx, _d) = cpuid_count(7, 0);
    let has_smep = ebx & (1 << 7)  != 0;
    let has_smap = ebx & (1 << 20) != 0;
    let has_umip = ecx & (1 << 2)  != 0;

    unsafe {
        let mut cr4 = read_cr4();
        if has_smep { cr4 |= CR4_SMEP; }
        if has_umip { cr4 |= CR4_UMIP; }
        if has_smap { cr4 |= CR4_SMAP; }
        write_cr4(cr4);
    }

    if has_smap {
        SMAP_ENABLED.store(true, Ordering::SeqCst);
    }

    if !log {
        return;
    }
    crate::serial_println!(
        "[cpu] hardening: WP=on SMEP={} SMAP={} UMIP={}",
        has_smep, has_smap, has_umip
    );
}

/// Mark the start of a legitimate kernel access to user memory. When SMAP is
/// active this sets RFLAGS.AC (via `stac`) so the access is permitted; a no-op
/// otherwise. Must be paired with `user_access_end`.
#[inline(always)]
pub fn user_access_begin() {
    if SMAP_ENABLED.load(Ordering::Relaxed) {
        unsafe { core::arch::asm!("stac", options(nomem, nostack)); }
    }
}

/// Mark the end of a kernel access to user memory (clears RFLAGS.AC via `clac`).
#[inline(always)]
pub fn user_access_end() {
    if SMAP_ENABLED.load(Ordering::Relaxed) {
        unsafe { core::arch::asm!("clac", options(nomem, nostack)); }
    }
}

pub fn supports_avx() -> bool {
    HAS_AVX.load(Ordering::Relaxed)
}

pub fn supports_xsave() -> bool {
    HAS_XSAVE.load(Ordering::Relaxed)
}

// ── Per-thread FPU/SSE/AVX context (eager switch) ────────────────────────────
//
// The kernel is built soft-float, so it never touches x87/SSE/AVX registers:
// whatever user state is in them stays intact across any kernel entry. A task's
// state is therefore "live" in exactly one CPU's registers from the moment it is
// dispatched there (`switch_in`) until the scheduler takes it off that CPU
// (`save_if_live`), and it is saved to its per-task area at that point — before
// any other CPU could dispatch it. `FPU_LIVE[cpu]` names the task whose state is
// live in that CPU's registers (0 = none / unknown), so a save can never store
// another task's registers into the wrong area.
//
// Areas live in their own table (not the PCB, which is cloned freely) and are
// allocated at task creation, outside interrupt context; a task without an area
// is dispatched with the architectural default state (never another task's
// leftovers — that was a cross-process information leak).

const NCPU: usize = crate::kernel::gdt::MAX_CPUS;
static FPU_LIVE: [AtomicU64; NCPU] = [const { AtomicU64::new(0) }; NCPU];
static AREAS: Mutex<BTreeMap<u64, Box<FpuState>>> = Mutex::new(BTreeMap::new());

/// Architectural reset state: FCW = 0x037F (all x87 exceptions masked), MXCSR =
/// 0x1F80 (all SSE exceptions masked, round-to-nearest), XSTATE_BV = x87|SSE so
/// XRSTOR loads those legacy fields instead of its own init values.
const fn default_state() -> FpuState {
    let mut d = [0u8; XSAVE_SIZE];
    d[0] = 0x7F;
    d[1] = 0x03;
    d[24] = 0x80;
    d[25] = 0x1F;
    d[512] = 0x03;
    FpuState { data: d }
}
static DEFAULT_STATE: FpuState = default_state();

fn new_default_area() -> Option<Box<FpuState>> {
    use core::alloc::Layout;
    let layout = Layout::new::<FpuState>();
    // Allocate directly on the heap: a 4 KiB temporary would be a large chunk of
    // a 16 KiB AP kernel stack.
    unsafe {
        let ptr = alloc::alloc::alloc(layout) as *mut FpuState;
        if ptr.is_null() {
            return None;
        }
        core::ptr::copy_nonoverlapping(&DEFAULT_STATE as *const FpuState, ptr, 1);
        Some(Box::from_raw(ptr))
    }
}

fn with_areas<R>(f: impl FnOnce(&mut BTreeMap<u64, Box<FpuState>>) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| f(&mut AREAS.lock()))
}

/// Give task `tid` a fresh (default) FPU area. Call outside interrupt context.
pub fn alloc_for(tid: u64) {
    if tid == 0 {
        return;
    }
    if let Some(area) = new_default_area() {
        with_areas(|m| {
            m.insert(tid, area);
        });
    }
}

/// Drop task `tid`'s FPU area (exit / reap).
pub fn free(tid: u64) {
    let old = with_areas(|m| m.remove(&tid));
    drop(old);
    for slot in FPU_LIVE.iter() {
        let _ = slot.compare_exchange(tid, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

/// `tid` is leaving logical CPU `cpu`: if its state is live there, save it.
pub fn save_if_live(cpu: usize, tid: u64) {
    if cpu >= NCPU || tid == 0 {
        return;
    }
    if FPU_LIVE[cpu].load(Ordering::SeqCst) != tid {
        return;
    }
    with_areas(|m| {
        if let Some(area) = m.get_mut(&tid) {
            area.save();
        }
    });
    FPU_LIVE[cpu].store(0, Ordering::SeqCst);
}

/// `tid` is about to run on logical CPU `cpu`: load its saved state (or the
/// default state if it has none yet).
pub fn switch_in(cpu: usize, tid: u64) {
    if cpu >= NCPU {
        return;
    }
    if FPU_LIVE[cpu].load(Ordering::SeqCst) == tid && tid != 0 {
        return; // never left this CPU's registers
    }
    let restored = with_areas(|m| match m.get(&tid) {
        Some(area) => {
            area.restore();
            true
        }
        None => false,
    });
    if !restored {
        DEFAULT_STATE.restore();
    }
    FPU_LIVE[cpu].store(tid, Ordering::SeqCst);
}

/// Number of allocated per-task FPU areas (diagnostics / leak check).
pub fn area_count() -> usize {
    with_areas(|m| m.len())
}
