//! SMP – Symmetric Multi-Processing
//!
//! Discovers Application Processors (APs) via the ACPI MADT,
//! wakes each AP with INIT+STARTUP IPIs, and initialises a
//! per-CPU scheduler run-queue and GDT/IDT/APIC stack.

use alloc::vec::Vec;
use spin::Mutex;
use lazy_static::lazy_static;
use core::sync::atomic::{AtomicU32, AtomicBool, Ordering};

use super::apic;

// ── Maximum supported CPUs ────────────────────────────────────────────────
pub const MAX_CPUS: usize = 64;

// ── AP boot trampoline physical address (must be < 1 MiB, page-aligned) ───
// SIPI delivers the AP to real-mode CS:IP = (vector<<8):0, i.e. physical
// vector<<12. With 0x8000 the vector is 0x08 and the AP starts executing at
// physical 0x8000. This frame is reserved by the frame allocator (see
// memory::AP_TRAMPOLINE_FRAME) so its bytes are never clobbered.
pub const AP_TRAMPOLINE_ADDR: u32 = 0x8000;

// ============================================================
// AP boot trampoline (real mode → protected → long mode)
// ============================================================
//
// The AP starts in 16-bit real mode at physical 0x8000. This stub walks it up to
// 64-bit long mode on the kernel's page tables and jumps to `ap_main`.
//
// Position independence: the blob is linked into the kernel's higher-half .text
// but COPIED to physical 0x8000 and run there. Every absolute address it needs is
// written as `0x8000 + (label - ap_trampoline_start)` — a label *difference* is a
// link-address-independent assemble-time constant, and 0x8000 is the known load
// base. A scratch base register (not RIP-relative addressing) is used for all
// memory operands so the encoding is unambiguous across modes.
//
// Paging: once CR0.PG is set the AP runs on the kernel PML4, so the trampoline
// page MUST be identity-mapped there (see `identity_map_trampoline`) — both the
// post-paging code at 0x80xx and the parameter reads depend on it.
//
// Parameters (filled by the BSP through the phys-offset window before SIPI):
//   ap_param_cr3   (u32)  kernel PML4 physical address
//   ap_param_stack (u64)  top of this AP's kernel stack
//   ap_param_entry (u64)  virtual address of `ap_main`
//   ap_param_cpuid (u32)  logical CPU id passed to `ap_main` in EDI
core::arch::global_asm!(
    r#"
.section .text
.code16
.global ap_trampoline_start
ap_trampoline_start:
    cli
    cld
    xor ax, ax
    mov ds, ax
    mov es, ax
    mov ss, ax
    lgdt [ADDR_GDTPTR]              # DS=0 → absolute linear 0x80xx
    mov eax, cr0
    or  eax, 1                      # CR0.PE
    mov cr0, eax
    # far jump to 32-bit protected mode (0x66 = 32-bit operand size in 16-bit code)
    .byte 0x66, 0xEA
    .long ADDR_PROT32
    .word 0x08                      # selector: 32-bit code

.code32
ap_prot32:
    mov ax, 0x10                    # 32-bit data selector
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    mov eax, cr4
    or  eax, (1 << 5)               # CR4.PAE
    mov cr4, eax
    mov eax, [ADDR_CR3]             # 32-bit [abs] is absolute (paging off)
    mov cr3, eax                    # kernel PML4
    mov ecx, 0xC0000080             # IA32_EFER
    rdmsr
    or  eax, (1 << 8)               # EFER.LME (long mode enable)
    or  eax, (1 << 11)              # EFER.NXE — REQUIRED: kernel data pages set the
                                    # NX bit (W^X); without NXE that bit is reserved
                                    # and every access to an NX page #PFs on the AP.
    wrmsr
    mov eax, cr0
    or  eax, (1 << 31)              # CR0.PG
    mov cr0, eax
    # Paging on, STILL 32-bit. Read the parameters now via absolute [disp32]
    # addressing (works in 32-bit; the trampoline page is identity-mapped). 64-bit
    # immediate/[disp32] addressing is RIP-relative/unreliable, so we stash the
    # values in callee registers that survive the far jump and reassemble them in
    # 64-bit. esi:edi = stack lo:hi, ebp/ebx = entry lo:hi, edx = cpu_id.
    mov esi, [ADDR_STACK]
    mov edi, [ADDR_STACK + 4]
    mov ebp, [ADDR_ENTRY]
    mov ebx, [ADDR_ENTRY + 4]
    mov edx, [ADDR_CPUID]
    # far jump to 64-bit long mode
    .byte 0xEA
    .long ADDR_LONG64
    .word 0x18                      # selector: 64-bit code

.code64
ap_long64:
    mov ax, 0x10
    mov ds, ax
    mov es, ax
    mov ss, ax
    mov fs, ax
    mov gs, ax
    # Enable SSE before running ANY Rust: the compiler emits xmm instructions and
    # the AP has no IDT yet, so a #UD/#NM here would triple-fault. Clear CR0.EM,
    # set CR0.MP; set CR4.OSFXSR | OSXMMEXCPT. (Full AVX/XSAVE is done in ap_main.)
    mov rax, cr0
    and ax, 0xFFFB                  # clear EM (bit 2)
    or  ax, 0x0002                  # set MP (bit 1)
    mov cr0, rax
    mov rax, cr4
    or  ax, 0x0600                  # OSFXSR (9) | OSXMMEXCPT (10)
    mov cr4, rax
    # Reassemble 64-bit values from the 32-bit halves read above.
    shl rdi, 32
    or  rsi, rdi                    # rsi = full stack top
    mov rsp, rsi
    shl rbx, 32
    or  rbp, rbx                    # rbp = ap_main (entry)
    mov edi, edx                   # arg0 = cpu_id (zero-extended)
    jmp rbp

.align 16
ap_gdt:
    .quad 0x0000000000000000       # 0x00 null
    .quad 0x00CF9A000000FFFF       # 0x08 32-bit code (G,DB, exec/read)
    .quad 0x00CF92000000FFFF       # 0x10 32-bit data (G,DB, read/write)
    .quad 0x00AF9A000000FFFF       # 0x18 64-bit code (G,L, exec/read)
    .quad 0x00AF92000000FFFF       # 0x20 64-bit data
ap_gdt_end:
ap_gdt_ptr:
    .word ap_gdt_end - ap_gdt - 1
    .long ADDR_GDT

# u64 fields first so they stay 8-aligned (the BSP writes them with aligned
# volatile stores); u32 fields after.
.align 8
.global ap_param_stack
ap_param_stack: .quad 0
.global ap_param_entry
ap_param_entry: .quad 0
.global ap_param_cr3
ap_param_cr3:   .long 0
.global ap_param_cpuid
ap_param_cpuid: .long 0
.global ap_trampoline_end
ap_trampoline_end:

# Absolute physical addresses within the relocated trampoline (load base 0x8000).
# Defined as single absolute equates so they are usable as instruction operands
# (LLVM rejects a raw label-difference inside an operand).
.set ADDR_GDTPTR, 0x8000 + (ap_gdt_ptr   - ap_trampoline_start)
.set ADDR_GDT,    0x8000 + (ap_gdt        - ap_trampoline_start)
.set ADDR_PROT32, 0x8000 + (ap_prot32     - ap_trampoline_start)
.set ADDR_LONG64, 0x8000 + (ap_long64     - ap_trampoline_start)
.set ADDR_CR3,    0x8000 + (ap_param_cr3   - ap_trampoline_start)
.set ADDR_STACK,  0x8000 + (ap_param_stack - ap_trampoline_start)
.set ADDR_ENTRY,  0x8000 + (ap_param_entry - ap_trampoline_start)
.set ADDR_CPUID,  0x8000 + (ap_param_cpuid - ap_trampoline_start)
.code64
"#
);

extern "C" {
    static ap_trampoline_start: u8;
    static ap_trampoline_end: u8;
    static ap_param_cr3: u8;
    static ap_param_stack: u8;
    static ap_param_entry: u8;
    static ap_param_cpuid: u8;
}

// 64-bit higher-half entry shim the trampoline jumps to (NOT copied to low memory).
// Emits an 'M' marker without depending on a function prologue/stack, then tail-
// calls the Rust `ap_main` with cpu_id already in EDI.
core::arch::global_asm!(
    r#"
.code64
.global ap_entry64
ap_entry64:
    call ap_main
    hlt
"#
);
extern "C" { fn ap_entry64(); }


// ── Per-CPU state ─────────────────────────────────────────────────────────

#[derive(Debug, Clone)]
pub struct CpuInfo {
    pub cpu_id:   u32,   // logical index (0 = BSP)
    pub apic_id:  u32,
    pub online:   bool,
    pub ticks:    u64,
    pub is_bsp:   bool,
}

impl CpuInfo {
    fn new(cpu_id: u32, apic_id: u32) -> Self {
        CpuInfo { cpu_id, apic_id, online: false, ticks: 0, is_bsp: cpu_id == 0 }
    }
}

pub struct SmpState {
    pub cpus:      Vec<CpuInfo>,
    pub bsp_id:    u32,
    pub cpu_count: u32,
}

impl SmpState {
    fn new() -> Self {
        SmpState {
            cpus:      Vec::new(),
            bsp_id:    0,
            cpu_count: 1,
        }
    }
}

lazy_static! {
    pub static ref SMP: Mutex<SmpState> = Mutex::new(SmpState::new());
}

/// Number of CPUs that have come online
static CPUS_ONLINE: AtomicU32 = AtomicU32::new(1); // BSP is already online
static SMP_ENABLED: AtomicBool = AtomicBool::new(false);

/// Per-CPU local-APIC timer tick counters (R1-M3). Proves each AP is taking its
/// own periodic interrupts. Indexed by logical cpu_id.
use core::sync::atomic::AtomicU64;
static AP_TIMER_TICKS: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Lock-free logical-cpu → APIC-id map, populated at discovery. Lets `cpu_index()`
/// resolve "which CPU am I" from the APIC ID register WITHOUT touching the GS base
/// (which ring-3 code can clobber before swapgs exists, R1-M6) or taking the SMP
/// lock on the scheduler hot path. We only ever start `gdt::MAX_CPUS` CPUs.
const SUPPORTED_CPUS: usize = crate::kernel::gdt::MAX_CPUS;
static APIC_OF_LOGICAL: [AtomicU32; SUPPORTED_CPUS] =
    [const { AtomicU32::new(u32::MAX) }; SUPPORTED_CPUS];

/// Logical id (0 = BSP) of the CPU this runs on. Falls back to 0 before discovery
/// (BSP-only early boot) or if unknown.
#[inline]
pub fn cpu_index() -> usize {
    let apic = apic::local_apic_id();
    for i in 0..SUPPORTED_CPUS {
        if APIC_OF_LOGICAL[i].load(Ordering::Relaxed) == apic {
            return i;
        }
    }
    0
}

/// Logical CPUs that are online and dispatching (bit n = cpu n). The BSP is
/// always online; an AP sets its bit once its timer and IDT are live.
static ONLINE_MASK: AtomicU64 = AtomicU64::new(1);

/// Bitmask of online logical CPUs (the scheduler only places work there).
#[inline]
pub fn online_mask() -> u64 {
    ONLINE_MASK.load(Ordering::Relaxed)
}

/// A reschedule/kick IPI is in flight to cpu n (dedupes kick storms).
static KICK_PENDING: [AtomicBool; SUPPORTED_CPUS] = [const { AtomicBool::new(false) }; SUPPORTED_CPUS];
static KICKS_RECEIVED: [AtomicU64; SUPPORTED_CPUS] = [const { AtomicU64::new(0) }; SUPPORTED_CPUS];

/// Send `apic::KICK_VECTOR` to logical `cpu` (reschedule an idle CPU / service
/// the BSP's timer heap). Returns false if one is already pending or the CPU is
/// not online. Safe from any context.
pub fn kick_cpu(cpu: usize) -> bool {
    if cpu >= SUPPORTED_CPUS || online_mask() & (1u64 << cpu) == 0 {
        return false;
    }
    let apic_id = APIC_OF_LOGICAL[cpu].load(Ordering::Relaxed);
    if apic_id == u32::MAX && cpu != 0 {
        return false;
    }
    if KICK_PENDING[cpu].swap(true, Ordering::AcqRel) {
        return false;
    }
    let apic_id = if apic_id == u32::MAX { apic::local_apic_id() } else { apic_id };
    if cpu == cpu_index() {
        // Self-kick: the caller's own return path handles it.
        KICK_PENDING[cpu].store(false, Ordering::Release);
        return false;
    }
    apic::send_ipi(apic_id, 0, apic::KICK_VECTOR);
    true
}

/// Kick handler bookkeeping (clears the pending flag).
pub fn kick_received() {
    let me = cpu_index();
    if me < SUPPORTED_CPUS {
        KICK_PENDING[me].store(false, Ordering::Release);
        KICKS_RECEIVED[me].fetch_add(1, Ordering::Relaxed);
    }
}

/// Kicks received by `cpu` (diagnostics).
pub fn kicks_received(cpu: usize) -> u64 {
    if cpu < SUPPORTED_CPUS { KICKS_RECEIVED[cpu].load(Ordering::Relaxed) } else { 0 }
}

/// Called from the LAPIC timer interrupt handler on each CPU.
pub fn ap_timer_tick(cpu_id: u32) {
    if (cpu_id as usize) < MAX_CPUS {
        AP_TIMER_TICKS[cpu_id as usize].fetch_add(1, Ordering::Relaxed);
    }
}

/// Per-CPU count of user-process dispatches (Ring-3 hand-offs). Proves each CPU —
/// including APs — is actually executing user code (R1-M4b).
static USER_DISPATCHES: [AtomicU64; MAX_CPUS] = [const { AtomicU64::new(0) }; MAX_CPUS];

/// Called on the dispatch-to-Ring-3 path; tallies which CPU ran a user process.
pub fn note_user_dispatch() {
    let cpu = cpu_index();
    if cpu < MAX_CPUS {
        USER_DISPATCHES[cpu].fetch_add(1, Ordering::Relaxed);
    }
}

/// Read a CPU's user-dispatch count (diagnostics).
pub fn user_dispatch_count(cpu: usize) -> u64 {
    if cpu < MAX_CPUS { USER_DISPATCHES[cpu].load(Ordering::Relaxed) } else { 0 }
}

/// Read a CPU's accumulated LAPIC timer ticks (diagnostics).
pub fn ap_ticks(cpu_id: u32) -> u64 {
    if (cpu_id as usize) < MAX_CPUS {
        AP_TIMER_TICKS[cpu_id as usize].load(Ordering::Relaxed)
    } else {
        0
    }
}

// ============================================================
// TLB shootdown (R1-M5)
// ============================================================
//
// When a CPU changes a page mapping that other CPUs might have cached (unmapping
// a shared range, or tearing down an address space once APs can run user code),
// those CPUs must drop the stale TLB entries. We broadcast a fixed IPI; each
// receiver flushes its TLB (CR3 reload — no global pages are used) and acks.

static SHOOTDOWN_ACKS: AtomicU32 = AtomicU32::new(0);
static SHOOTDOWN_REQS: AtomicU64 = AtomicU64::new(0);

/// Flush all OTHER online CPUs' TLBs and block until they acknowledge. No-op on a
/// uniprocessor. Safe to call with interrupts disabled on the caller: the IPI is
/// serviced by the *other* CPUs (which must have interrupts enabled), and we only
/// spin locally on the ack counter.
pub fn shootdown_all_tlbs() {
    // Snapshot the apic ids of every OTHER online CPU. Targeted (not the
    // all-excluding-self shorthand, which QEMU may deliver to self too — a stray
    // self-ack could otherwise satisfy a later shootdown early).
    let self_apic = apic::local_apic_id();
    let mut targets = [0u32; MAX_CPUS];
    let mut n = 0usize;
    {
        let smp = SMP.lock();
        for c in smp.cpus.iter() {
            if c.online && c.apic_id != self_apic && n < MAX_CPUS {
                targets[n] = c.apic_id;
                n += 1;
            }
        }
    }
    if n == 0 {
        return;
    }
    // One shootdown in flight at a time (shared with `shootdown_as`): the ack
    // counter below is global, so a concurrent requester's acks would
    // otherwise satisfy this wait early.
    while SHOOTDOWN_BUSY
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        service_own_pending();
        core::hint::spin_loop();
    }
    SHOOTDOWN_ACKS.store(0, Ordering::SeqCst);
    SHOOTDOWN_REQS.fetch_add(1, Ordering::SeqCst);
    for &apic_id in &targets[..n] {
        apic::send_ipi(apic_id, 0, apic::TLB_SHOOTDOWN_VECTOR); // fixed, physical
    }
    // Bounded wait for acks (don't hang forever if a CPU is wedged).
    for _ in 0..50_000_000u64 {
        if SHOOTDOWN_ACKS.load(Ordering::SeqCst) >= n as u32 {
            SHOOTDOWN_BUSY.store(false, Ordering::Release);
            return;
        }
        service_own_pending();
        unsafe { core::arch::asm!("pause", options(nomem, nostack)); }
    }
    SHOOTDOWN_BUSY.store(false, Ordering::Release);
    crate::serial_println!(
        "[smp] WARN: TLB shootdown timed out ({}/{} acked)",
        SHOOTDOWN_ACKS.load(Ordering::SeqCst), n
    );
}

/// IPI handler body (called from the interrupt stub): flush this CPU's TLB and ack.
pub fn on_tlb_shootdown_ipi() {
    flush_local_tlb();
    SHOOTDOWN_PENDING[cpu_index()].store(false, Ordering::SeqCst);
    SHOOTDOWN_ACKS.fetch_add(1, Ordering::SeqCst);
    apic::eoi();
}

fn flush_local_tlb() {
    use x86_64::registers::control::Cr3;
    unsafe {
        let (frame, flags) = Cr3::read();
        Cr3::write(frame, flags); // reload CR3 → flush non-global TLB entries
    }
}

// ── Targeted, concurrency-safe shootdown for one address space ──────────────
// No PCIDs are used, so a CR3 switch drops every non-global entry: only CPUs
// whose CURRENT address space is the one being changed can hold stale
// translations for it. That makes the target set small (CPUs running threads
// of the process) and lets a lone-threaded process skip the IPI entirely.

/// Physical PML4 currently loaded on each logical CPU (0 = unknown/kernel).
static CPU_ACTIVE_AS: [AtomicU64; SUPPORTED_CPUS] = [const { AtomicU64::new(0) }; SUPPORTED_CPUS];
/// Set by a requester for each target CPU; cleared by that CPU after flushing.
static SHOOTDOWN_PENDING: [AtomicBool; SUPPORTED_CPUS] = [const { AtomicBool::new(false) }; SUPPORTED_CPUS];
/// Serialises requesters (one shootdown in flight at a time).
static SHOOTDOWN_BUSY: AtomicBool = AtomicBool::new(false);

/// Record that this CPU just loaded `pml4` (called from `switch_address_space`).
#[inline]
pub fn note_active_as(pml4: u64) {
    CPU_ACTIVE_AS[cpu_index()].store(pml4, Ordering::SeqCst);
}

/// Service a shootdown aimed at this CPU while it spins with interrupts off
/// (it can't take the IPI): otherwise two CPUs shooting each other down would
/// each wait forever for the other's ack.
fn service_own_pending() {
    let me = cpu_index();
    if SHOOTDOWN_PENDING[me].load(Ordering::SeqCst) {
        flush_local_tlb();
        SHOOTDOWN_PENDING[me].store(false, Ordering::SeqCst);
    }
}

/// Flush the TLB of every OTHER CPU currently running address space `pml4`,
/// and wait until each has done so. Call after changing or removing a present
/// mapping of a (possibly multi-threaded) process, BEFORE freeing or reusing
/// the old frame. No-op when no other CPU runs that address space.
pub fn shootdown_as(pml4: u64) {
    if pml4 == 0 || !is_smp() {
        return;
    }
    let me = cpu_index();
    let mut targets = [false; SUPPORTED_CPUS];
    let mut any = false;
    for i in 0..SUPPORTED_CPUS {
        if i != me
            && APIC_OF_LOGICAL[i].load(Ordering::Relaxed) != u32::MAX
            && CPU_ACTIVE_AS[i].load(Ordering::SeqCst) == pml4
        {
            targets[i] = true;
            any = true;
        }
    }
    if !any {
        return;
    }
    while SHOOTDOWN_BUSY
        .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
        .is_err()
    {
        service_own_pending();
        core::hint::spin_loop();
    }
    for i in 0..SUPPORTED_CPUS {
        if targets[i] {
            SHOOTDOWN_PENDING[i].store(true, Ordering::SeqCst);
            apic::send_ipi(APIC_OF_LOGICAL[i].load(Ordering::Relaxed), 0, apic::TLB_SHOOTDOWN_VECTOR);
        }
    }
    let mut spins = 0u64;
    loop {
        // A target that switched away from `pml4` meanwhile has already
        // dropped its stale entries (CR3 load) — no need to wait for it.
        let waiting = (0..SUPPORTED_CPUS).any(|i| {
            targets[i]
                && SHOOTDOWN_PENDING[i].load(Ordering::SeqCst)
                && CPU_ACTIVE_AS[i].load(Ordering::SeqCst) == pml4
        });
        if !waiting {
            break;
        }
        service_own_pending();
        spins += 1;
        if spins > 50_000_000 {
            crate::serial_println!("[smp] WARN: address-space TLB shootdown timed out");
            break;
        }
        core::hint::spin_loop();
    }
    for i in 0..SUPPORTED_CPUS {
        if targets[i] {
            SHOOTDOWN_PENDING[i].store(false, Ordering::SeqCst);
        }
    }
    SHOOTDOWN_BUSY.store(false, Ordering::Release);
}

/// Total shootdowns requested (diagnostics).
pub fn shootdown_count() -> u64 {
    SHOOTDOWN_REQS.load(Ordering::Relaxed)
}

// ============================================================
// CPU discovery (MADT data from kernel::acpi)
// ============================================================

/// Scan the MADT to discover processors.
/// In a bare-metal environment the firmware passes the RSDP in memory;
/// for QEMU we simulate by adding a known set of AP APIC IDs.
fn discover_cpus(smp: &mut SmpState) {
    let bsp_apic_id = apic::local_apic_id();
    smp.bsp_id = bsp_apic_id;

    // BSP (CPU 0)
    let mut bsp = CpuInfo::new(0, bsp_apic_id);
    bsp.online = true;
    smp.cpus.push(bsp);

    // ── Probe MADT via ACPI if available ─────────────────────────────────
    // The MADT was parsed (and checksum-validated) by `kernel::acpi` at boot.
    // If ACPI is absent we fall back to 1 CPU (BSP only).
    let ap_ids = scan_madt_for_ap_ids(bsp_apic_id);

    for (i, apic_id) in ap_ids.into_iter().enumerate() {
        smp.cpus.push(CpuInfo::new((i + 1) as u32, apic_id));
    }

    smp.cpu_count = smp.cpus.len() as u32;

    // Publish the logical→APIC map for lock-free cpu_index() lookups.
    for c in smp.cpus.iter() {
        if (c.cpu_id as usize) < SUPPORTED_CPUS {
            APIC_OF_LOGICAL[c.cpu_id as usize].store(c.apic_id, Ordering::SeqCst);
        }
    }

    crate::serial_println!("[smp] Discovered {} CPU(s)", smp.cpu_count);
}

/// AP APIC IDs from the parsed ACPI MADT (`kernel::acpi`, which validates the
/// RSDP/XSDT/RSDT/MADT checksums and reads the RSDT length from offset 4 —
/// audit A-4). Returns usable (enabled or online-capable) processors other
/// than the BSP; empty if ACPI was not found.
fn scan_madt_for_ap_ids(bsp_apic_id: u32) -> Vec<u32> {
    let mut ids = crate::kernel::acpi::cpu_apic_ids();
    ids.retain(|&id| id != bsp_apic_id);
    ids.dedup();
    ids
}

// ============================================================
// AP Trampoline
// ============================================================

/// Copy the trampoline blob to physical `AP_TRAMPOLINE_ADDR` (via the phys-offset
/// window). Returns the trampoline's virtual address in that window so the caller
/// can patch the parameter block.
unsafe fn write_ap_trampoline(phys_offset: u64) {
    let start = &ap_trampoline_start as *const u8;
    let end = &ap_trampoline_end as *const u8;
    let len = end as usize - start as usize;
    let dst = (phys_offset + AP_TRAMPOLINE_ADDR as u64) as *mut u8;
    core::ptr::copy_nonoverlapping(start, dst, len);
    crate::serial_println!("[smp] trampoline staged at phys {:#x} ({} bytes)", AP_TRAMPOLINE_ADDR, len);
}

/// Fill the trampoline parameter block for the next AP to start. Writes go through
/// the phys-offset window so they land at physical `AP_TRAMPOLINE_ADDR + offset`,
/// exactly where the trampoline reads them. Offsets are derived from the linked
/// symbol addresses (the blob is contiguous, so symbol − start == on-page offset).
unsafe fn set_ap_params(cr3: u32, stack_top: u64, entry: u64, cpu_id: u32, phys_offset: u64) {
    let base = &ap_trampoline_start as *const u8 as usize;
    let win = (phys_offset + AP_TRAMPOLINE_ADDR as u64) as usize;
    let off = |s: *const u8| (s as usize) - base;
    ((win + off(&ap_param_cr3)) as *mut u32).write_volatile(cr3);
    ((win + off(&ap_param_stack)) as *mut u64).write_volatile(stack_top);
    ((win + off(&ap_param_entry)) as *mut u64).write_volatile(entry);
    ((win + off(&ap_param_cpuid)) as *mut u32).write_volatile(cpu_id);
}

/// Identity-map the trampoline page (virtual 0x8000 → physical 0x8000) in the
/// active (kernel) address space. Once the AP enables paging it runs on the kernel
/// PML4, so the low trampoline code and its parameter block must be reachable at
/// their physical addresses there.
fn identity_map_trampoline() {
    use x86_64::structures::paging::{Mapper, Page, PageTableFlags, PhysFrame, Size4KiB};
    use x86_64::{PhysAddr, VirtAddr};
    let _ = crate::kernel::memory::with_runtime_mapper(|mapper, alloc| {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(AP_TRAMPOLINE_ADDR as u64));
        let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(AP_TRAMPOLINE_ADDR as u64));
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
        unsafe {
            match mapper.map_to(page, frame, flags, alloc) {
                Ok(f) => f.flush(),
                Err(_) => {} // already identity-mapped by the bootloader — fine
            }
        }
        Ok(())
    });
}

/// Per-AP boot stacks live in `gdt`'s per-CPU stack block (.bss, low-mapped
/// so they are reachable on the kernel page table the AP starts on), each above
/// an unmapped guard page.
fn alloc_ap_stack(cpu_id: u32) -> u64 {
    crate::kernel::gdt::ap_boot_stack_top(cpu_id)
}

// ============================================================
// Start APs
// ============================================================

/// Bring one AP online: stage its parameters, send INIT + SIPI×2, and wait for it
/// to signal via `CPUS_ONLINE`. APs are started one at a time so they can share the
/// single trampoline parameter block. Returns true if the AP came online.
fn start_ap(cpu_id: u32, apic_id: u32, phys_offset: u64) -> bool {
    // Use the LIVE CR3 the BSP is running on — it maps EVERYTHING the kernel uses
    // (kernel .text, the heap that backs AP stacks, the phys-offset window, and the
    // trampoline identity page added below). The stored KERNEL_PML4_PHYS can be an
    // earlier/partial boot table that lacks the heap. It is < 4 GiB.
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64() as u32;
    let stack_top = alloc_ap_stack(cpu_id);
    unsafe { set_ap_params(cr3, stack_top, ap_entry64 as *const () as u64, cpu_id, phys_offset); }

    let before = CPUS_ONLINE.load(Ordering::SeqCst);
    crate::serial_println!("[smp] Starting AP cpu={} (APIC {})", cpu_id, apic_id);

    // INIT IPI (assert), then two STARTUP IPIs per the Intel MP boot protocol.
    apic::send_ipi(apic_id, apic::ICR_INIT | apic::ICR_LEVEL_ASSERT, 0);
    for _ in 0..100_000u64 {
        unsafe { core::arch::asm!("pause", options(nomem, nostack)); }
    }
    for _ in 0..2 {
        apic::send_startup_ipi(apic_id, AP_TRAMPOLINE_ADDR);
        for _ in 0..50_000u64 {
            unsafe { core::arch::asm!("pause", options(nomem, nostack)); }
        }
    }

    // Wait (~bounded spin) for this AP to increment CPUS_ONLINE.
    for _ in 0..50_000_000u64 {
        if CPUS_ONLINE.load(Ordering::SeqCst) > before {
            return true;
        }
        unsafe { core::arch::asm!("pause", options(nomem, nostack)); }
    }
    crate::serial_println!("[smp] AP cpu={} did NOT come online (timeout)", cpu_id);
    false
}

/// Entry point each AP reaches (in 64-bit long mode, on its own stack, kernel CR3)
/// after the trampoline. R1-M1: set up this CPU's GDT/IDT + local APIC, announce
/// online, then park. (Per-CPU TSS, LAPIC timer and run-queue arrive in M2–M4.)
#[no_mangle]
pub extern "C" fn ap_main(cpu_id: u32) -> ! {
    apic::init();                         // enable this CPU's local APIC (MSR/MMIO)
    let lapic_id = apic::local_apic_id();
    // Per-CPU GDT + TSS (own RSP0/IST) + GS-base/KPCB, then this CPU's IDT.
    crate::kernel::gdt::init_ap(cpu_id, lapic_id);
    crate::kernel::interrupts::load_idt_ap();
    // Same CPU feature/hardening setup as the BSP (audit A-5): the trampoline only
    // turned on bare SSE, so without this an AP ran user code with no XSAVE/AVX
    // state support and with CR0.WP / SMEP / SMAP / UMIP all off.
    crate::kernel::fpu::init_ap();
    crate::kernel::fpu::enable_cpu_protections_ap();

    // Sanity-check the per-CPU KPCB is reachable via GS on this AP.
    let kp = crate::kernel::gdt::this_cpu();

    if let Some(c) = SMP.lock().cpus.iter_mut().find(|c| c.cpu_id == cpu_id) {
        c.online = true;
    }
    crate::serial_println!(
        "[smp] AP {} online (APIC {}) kpcb.cpu_id={} kpcb.rsp0={:#x}",
        cpu_id, lapic_id, kp.cpu_id, kp.kernel_rsp0
    );

    // Start this CPU's local-APIC timer and take interrupts. With its own TSS/IDT
    // (R1-M2) the AP can safely service periodic timer interrupts on its own
    // stacks. Publish online LAST so the BSP only proceeds once we're fully set up.
    apic::start_periodic_timer();
    if (cpu_id as usize) < 64 {
        ONLINE_MASK.fetch_or(1u64 << cpu_id, Ordering::SeqCst);
    }
    CPUS_ONLINE.fetch_add(1, Ordering::SeqCst);
    x86_64::instructions::interrupts::enable(); // sti — AP now preemptible by its timer
    loop {
        x86_64::instructions::hlt();
    }
}

// ============================================================
// Public init
// ============================================================

/// Initialise SMP: discover APs and bring them online.
pub fn init() {
    if !apic::is_enabled() {
        crate::serial_println!("[smp] APIC not available, staying uniprocessor");
        return;
    }

    let phys_offset = crate::kernel::memory::get_phys_offset();
    identity_map_trampoline();
    unsafe { write_ap_trampoline(phys_offset); }

    // (cpu_id, apic_id) of every discovered AP (everything not already online).
    let aps: Vec<(u32, u32)> = {
        let mut smp = SMP.lock();
        discover_cpus(&mut smp);
        smp.cpus.iter()
            .filter(|c| !c.online)
            .map(|c| (c.cpu_id, c.apic_id))
            .collect()
    };

    // Start APs serially (shared trampoline param block). We can only bring up as
    // many CPUs as we have per-CPU GDT/TSS/stack slots (gdt::MAX_CPUS); any beyond
    // that are left parked by firmware. Starting one would assert in gdt::init_cpu
    // and alias another CPU's stack — so cap explicitly and warn.
    for (cpu_id, apic_id) in aps {
        if (cpu_id as usize) >= crate::kernel::gdt::MAX_CPUS {
            crate::serial_println!(
                "[smp] WARN: AP cpu={} (APIC {}) exceeds per-CPU slot limit ({}); leaving it parked",
                cpu_id, apic_id, crate::kernel::gdt::MAX_CPUS
            );
            continue;
        }
        let _ = start_ap(cpu_id, apic_id, phys_offset);
    }

    let expected = SMP.lock().cpu_count;
    let online = CPUS_ONLINE.load(Ordering::SeqCst);
    crate::serial_println!("[smp] {}/{} CPUs online", online, expected);
    SMP_ENABLED.store(true, Ordering::SeqCst);

    // Verify each AP is actually servicing its own LAPIC timer interrupts: spin
    // briefly, then report per-CPU tick counts (should be non-zero and growing).
    if online > 1 {
        for _ in 0..3_000_000u64 {
            unsafe { core::arch::asm!("pause", options(nomem, nostack)); }
        }
        for cpu in 1..online {
            crate::serial_println!("[smp] AP {} LAPIC timer ticks = {}", cpu, ap_ticks(cpu));
        }
        // Self-test the TLB shootdown IPI: broadcast and confirm all other CPUs ack.
        let acks_before = SHOOTDOWN_ACKS.load(Ordering::SeqCst);
        let _ = acks_before;
        shootdown_all_tlbs();
        crate::serial_println!(
            "[smp] TLB shootdown self-test: {}/{} CPUs acked (reqs={})",
            SHOOTDOWN_ACKS.load(Ordering::SeqCst), online - 1, shootdown_count()
        );
    }
}

// ============================================================
// Helpers
// ============================================================

pub fn cpu_count() -> u32 {
    CPUS_ONLINE.load(Ordering::Relaxed)
}

pub fn is_smp() -> bool {
    cpu_count() > 1
}

pub fn current_cpu_id() -> u32 {
    apic::local_apic_id()
}

/// Return a snapshot of all CPU infos
pub fn cpu_list() -> Vec<CpuInfo> {
    SMP.lock().cpus.clone()
}

// ============================================================
// SMP stress harness (compile-time opt-in)
// ============================================================

/// `MIKRO_SMP_STRESS=<n>` at kernel build time: ~15 s after boot (once the
/// desktop is up) launch `n` copies of `/System/bin/schedtest` (CPU-bound
/// threads, 2 per CPU, plus sleep/pipe/priority checks) and two copies of
/// `/System/bin/threadtest` concurrently, to stress per-CPU run queues, work
/// stealing, wait queues and the futex paths under `-smp N`. Each program
/// prints `<name>: PASS` / `FAIL` on the serial log. Off (no cost but one
/// branch) in normal builds.
const STRESS_COPIES: Option<&str> = option_env!("MIKRO_SMP_STRESS");
static STRESS_STATE: AtomicU32 = AtomicU32::new(0);

/// Called from the syscall exit path (no locks held).
pub fn drive_stress_test() {
    let Some(copies) = STRESS_COPIES else { return };
    if STRESS_STATE.load(Ordering::Relaxed) != 0 {
        drive_stress_stage2();
        return;
    }
    if crate::kernel::interrupts::get_ticks() < 1500 {
        return;
    }
    if STRESS_STATE.compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    let copies: usize = copies.trim().parse().unwrap_or(2).min(8);
    crate::serial_println!(
        "[smp-stress] launching {} x schedtest + 2 x threadtest on {} CPU(s)",
        copies, cpu_count()
    );
    let launch = stress_launch;
    for _ in 0..copies {
        launch("/System/bin/schedtest", alloc::vec![
            alloc::string::String::from("schedtest"),
            alloc::string::String::from("6000"),
        ]);
    }
    // threadtests join ~2 s later, while the schedtests' CPU-bound phase runs.
    STRESS_STATE.store(2, Ordering::SeqCst);
}

/// Second stage of the stress harness (threadtests), from the syscall exit path.
pub fn drive_stress_stage2() {
    if STRESS_COPIES.is_none() || STRESS_STATE.load(Ordering::Relaxed) != 2 {
        return;
    }
    if crate::kernel::interrupts::get_ticks() < 1700 {
        return;
    }
    if STRESS_STATE.compare_exchange(2, 3, Ordering::SeqCst, Ordering::SeqCst).is_err() {
        return;
    }
    for _ in 0..2 {
        stress_launch("/System/bin/threadtest", alloc::vec![alloc::string::String::from("threadtest")]);
    }
}

fn stress_launch(path: &str, args: Vec<alloc::string::String>) {
    let data = {
        let fs = crate::servers::filesystem::FILESYSTEM.lock();
        match fs.read_file(path) {
            Ok(b) => b.to_vec(),
            Err(e) => {
                crate::serial_println!("[smp-stress] cannot read {}: {:?}", path, e);
                return;
            }
        }
    };
    x86_64::instructions::interrupts::without_interrupts(|| {
        match crate::kernel::elf::create_process(path, &data, args) {
            Ok(pid) => {
                crate::kernel::syscall::set_process_cwd(pid, "/");
                crate::serial_println!("[smp-stress] {} -> pid {}", path, pid);
            }
            Err(e) => crate::serial_println!("[smp-stress] {} failed: {}", path, e.as_str()),
        }
    });
}
