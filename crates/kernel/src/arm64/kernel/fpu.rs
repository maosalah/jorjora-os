//! aarch64 counterpart of `kernel::fpu`: per-task FP/SIMD state.
//!
//! Same eager-switch model as x86 (see the x86 module's notes): the kernel is
//! built `aarch64-unknown-none-softfloat`, so it never touches v0..v31, and a
//! task's FP state stays live in the registers from `switch_in` until
//! `save_if_live`. The save area holds q0..q31 (512 bytes) then FPCR, FPSR.
//! There is no SMAP; `user_access_begin/end` are no-ops (PAN is not enabled).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use core::sync::atomic::{AtomicU64, Ordering};
use spin::Mutex;

pub const FXSAVE_SIZE: usize = 512;
pub const XSAVE_SIZE: usize = 528;

#[repr(C, align(16))]
pub struct FpuState {
    pub data: [u8; XSAVE_SIZE],
}

core::arch::global_asm!(
    ".arch_extension fp",
    ".arch_extension simd",
    ".global __fpu_save",
    "__fpu_save:",
    "    stp q0, q1, [x0, #0]",
    "    stp q2, q3, [x0, #32]",
    "    stp q4, q5, [x0, #64]",
    "    stp q6, q7, [x0, #96]",
    "    stp q8, q9, [x0, #128]",
    "    stp q10, q11, [x0, #160]",
    "    stp q12, q13, [x0, #192]",
    "    stp q14, q15, [x0, #224]",
    "    stp q16, q17, [x0, #256]",
    "    stp q18, q19, [x0, #288]",
    "    stp q20, q21, [x0, #320]",
    "    stp q22, q23, [x0, #352]",
    "    stp q24, q25, [x0, #384]",
    "    stp q26, q27, [x0, #416]",
    "    stp q28, q29, [x0, #448]",
    "    stp q30, q31, [x0, #480]",
    "    mrs x1, fpcr",
    "    mrs x2, fpsr",
    "    str x1, [x0, #512]",
    "    str x2, [x0, #520]",
    "    ret",
    ".global __fpu_restore",
    "__fpu_restore:",
    "    ldp q0, q1, [x0, #0]",
    "    ldp q2, q3, [x0, #32]",
    "    ldp q4, q5, [x0, #64]",
    "    ldp q6, q7, [x0, #96]",
    "    ldp q8, q9, [x0, #128]",
    "    ldp q10, q11, [x0, #160]",
    "    ldp q12, q13, [x0, #192]",
    "    ldp q14, q15, [x0, #224]",
    "    ldp q16, q17, [x0, #256]",
    "    ldp q18, q19, [x0, #288]",
    "    ldp q20, q21, [x0, #320]",
    "    ldp q22, q23, [x0, #352]",
    "    ldp q24, q25, [x0, #384]",
    "    ldp q26, q27, [x0, #416]",
    "    ldp q28, q29, [x0, #448]",
    "    ldp q30, q31, [x0, #480]",
    "    ldr x1, [x0, #512]",
    "    ldr x2, [x0, #520]",
    "    msr fpcr, x1",
    "    msr fpsr, x2",
    "    ret",
);

extern "C" {
    fn __fpu_save(area: *mut u8);
    fn __fpu_restore(area: *const u8);
}

impl FpuState {
    pub const fn new() -> Self {
        FpuState { data: [0u8; XSAVE_SIZE] }
    }

    #[inline]
    pub fn save(&mut self) {
        unsafe { __fpu_save(self.data.as_mut_ptr()) }
    }

    #[inline]
    pub fn restore(&self) {
        unsafe { __fpu_restore(self.data.as_ptr()) }
    }
}

pub fn set_task_switched() {}
pub fn clear_task_switched() {}
pub fn init() {
    crate::serial_println!("[fpu] aarch64 FP/SIMD: q0-q31 + FPCR/FPSR per task (eager switch)");
}
pub fn init_ap() {}
pub fn context_save(state: &mut FpuState) {
    state.save();
}
pub fn context_restore(state: &FpuState) {
    state.restore();
}
pub fn enable_cpu_protections() {}
pub fn enable_cpu_protections_ap() {}
pub fn user_access_begin() {}
pub fn user_access_end() {}
pub fn supports_avx() -> bool {
    false
}
pub fn supports_xsave() -> bool {
    false
}

// ── Per-thread FP context (same bookkeeping as the x86 module) ───────────────

const NCPU: usize = crate::kernel::gdt::MAX_CPUS;
static FPU_LIVE: [AtomicU64; NCPU] = [const { AtomicU64::new(0) }; NCPU];
static AREAS: Mutex<BTreeMap<u64, Box<FpuState>>> = Mutex::new(BTreeMap::new());

/// Architectural reset state: all-zero registers, FPCR = 0 (round to nearest,
/// no traps), FPSR = 0.
static DEFAULT_STATE: FpuState = FpuState::new();

fn with_areas<R>(f: impl FnOnce(&mut BTreeMap<u64, Box<FpuState>>) -> R) -> R {
    x86_64::instructions::interrupts::without_interrupts(|| f(&mut AREAS.lock()))
}

pub fn alloc_for(tid: u64) {
    if tid == 0 {
        return;
    }
    let area = Box::new(FpuState::new());
    with_areas(|m| {
        m.insert(tid, area);
    });
}

pub fn free(tid: u64) {
    let old = with_areas(|m| m.remove(&tid));
    drop(old);
    for slot in FPU_LIVE.iter() {
        let _ = slot.compare_exchange(tid, 0, Ordering::SeqCst, Ordering::SeqCst);
    }
}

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

pub fn switch_in(cpu: usize, tid: u64) {
    if cpu >= NCPU {
        return;
    }
    if FPU_LIVE[cpu].load(Ordering::SeqCst) == tid && tid != 0 {
        return;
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

pub fn area_count() -> usize {
    with_areas(|m| m.len())
}
