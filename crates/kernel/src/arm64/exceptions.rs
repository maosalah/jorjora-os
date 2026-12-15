//! Exception entry: vector table install, the Rust-side dispatcher, and
//! entering EL0 from a saved context.
//!
//! `vectors.s` saves a [`TrapFrame`] on the current SP_EL1 and calls
//! [`arm64_exception`] with the vector slot index. Slots 8..11 are traps
//! from EL0 (AArch64): an SVC there is a system call, aborts are page faults
//! resolved like x86 #PF, anything else ends the task.

use core::arch::asm;

use crate::kernel::process::CpuContext;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct TrapFrame {
    pub x: [u64; 31],
    pub sp_el0: u64,
    pub elr: u64,
    pub spsr: u64,
}

const _: () = assert!(core::mem::size_of::<TrapFrame>() == 272);

/// SPSR bits a user context may carry: NZCV. Mode is always EL0t with every
/// exception unmasked, whatever a saved context says.
const SPSR_USER_MASK: u64 = 0xF000_0000;

impl TrapFrame {
    pub fn to_context(&self) -> CpuContext {
        let (cs, ss) = crate::kernel::usermode::user_selectors();
        CpuContext { gpr: self.x, rip: self.elr, rsp: self.sp_el0, rflags: self.spsr, cs, ss }
    }

    pub fn load_context(&mut self, c: &CpuContext) {
        self.x = c.gpr;
        self.elr = c.rip;
        self.sp_el0 = c.rsp;
        self.spsr = c.rflags & SPSR_USER_MASK;
    }
}

extern "C" {
    static __vectors: u8;
    fn __enter_user(frame: *const TrapFrame, kstack_top: u64) -> !;
}

pub fn init() {
    unsafe {
        asm!("msr vbar_el1, {}", "isb", in(reg) &__vectors as *const u8 as u64, options(nostack));
    }
}

/// Per-CPU staging frame: `__enter_user` resets SP to the stack top before
/// copying it, so it must not live on that stack (same reason as x86's
/// `DISPATCH_FRAME`).
static mut STAGING: [TrapFrame; crate::kernel::gdt::MAX_CPUS] =
    [TrapFrame { x: [0; 31], sp_el0: 0, elr: 0, spsr: 0 }; crate::kernel::gdt::MAX_CPUS];

/// Resume `ctx` at EL0 on a fresh `kstack_top` (traps from it land there).
///
/// # Safety
/// The target's address space must already be active (TTBR0).
pub unsafe fn enter_user(ctx: &CpuContext, kstack_top: u64) -> ! {
    let cpu = crate::kernel::smp::cpu_index().min(crate::kernel::gdt::MAX_CPUS - 1);
    let f = unsafe { &mut *core::ptr::addr_of_mut!(STAGING[cpu]) };
    f.load_context(ctx);
    unsafe { __enter_user(f, kstack_top) }
}

// Vector slots: 4 groups (EL1/SP0, EL1/SPx, EL0 AArch64, EL0 AArch32) of
// (sync, irq, fiq, serror).
const KIND_NAMES: [&str; 4] = ["sync", "irq", "fiq", "serror"];
const GROUP_NAMES: [&str; 4] = ["EL1/SP0", "EL1", "EL0", "EL0/AArch32"];

const EC_UNKNOWN: u64 = 0x00;
const EC_SVC64: u64 = 0x15;
const EC_IABT_LOWER: u64 = 0x20;
const EC_PC_ALIGN: u64 = 0x22;
const EC_DABT_LOWER: u64 = 0x24;
const EC_DABT_CUR: u64 = 0x25;
const EC_SP_ALIGN: u64 = 0x26;
const EC_FP: u64 = 0x2C;
const EC_BRK: u64 = 0x3C;

/// Abort ISS: (write, present). WnR is bit 6 (data aborts only); a
/// permission fault (FSC 0b0011xx) means the entry was valid.
fn abort_kind(esr: u64, ec: u64) -> (bool, bool) {
    let fsc = esr & 0x3f;
    let write = ec != EC_IABT_LOWER && esr & (1 << 6) != 0;
    let present = fsc & 0x3c == 0x0c;
    (write, present)
}

#[no_mangle]
extern "C" fn arm64_exception(frame: &mut TrapFrame, kind: u64) {
    let group = kind / 4;
    let from_user = group == 2;
    match kind % 4 {
        1 => super::gic::handle_irq(frame, from_user),
        0 if from_user => {
            let esr = read_esr();
            let ec = esr >> 26;
            match ec {
                EC_SVC64 => crate::kernel::syscall::svc_entry(frame),
                EC_DABT_LOWER | EC_IABT_LOWER => {
                    let (write, present) = abort_kind(esr, ec);
                    crate::kernel::interrupts::user_page_fault(frame, read_far(), write, present);
                }
                EC_UNKNOWN => crate::kernel::interrupts::user_fault(frame, "undefined instruction", esr, -4),
                EC_PC_ALIGN | EC_SP_ALIGN => crate::kernel::interrupts::user_fault(frame, "alignment fault", esr, -7),
                EC_FP => crate::kernel::interrupts::user_fault(frame, "floating-point exception", esr, -8),
                EC_BRK => crate::kernel::interrupts::user_fault(frame, "breakpoint", esr, -5),
                _ => crate::kernel::interrupts::user_fault(frame, "unhandled synchronous exception", esr, -11),
            }
        }
        0 if group == 1 && read_esr() >> 26 == EC_DABT_CUR => {
            let esr = read_esr();
            let (write, _) = abort_kind(esr, EC_DABT_CUR);
            crate::kernel::interrupts::kernel_page_fault(frame, read_far(), write, esr);
        }
        k => panic!(
            "unhandled exception: {} from {} esr={:#x} far={:#x} elr={:#x} spsr={:#x} lr={:#x}",
            KIND_NAMES[k as usize],
            GROUP_NAMES[group as usize],
            read_esr(),
            read_far(),
            frame.elr,
            frame.spsr,
            frame.x[30]
        ),
    }
}

fn read_esr() -> u64 {
    let v: u64;
    unsafe { asm!("mrs {}, esr_el1", out(reg) v, options(nomem, nostack)) };
    v
}

fn read_far() -> u64 {
    let v: u64;
    unsafe { asm!("mrs {}, far_el1", out(reg) v, options(nomem, nostack)) };
    v
}
