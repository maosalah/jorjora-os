// MikroOS aarch64 entry (QEMU `virt`: `-kernel mikro_os`, or the MikroOS
// UEFI loader).
//
// QEMU jumps here at the image's physical address with the MMU off, at EL1
// under HVF/KVM (or EL2 under TCG with virtualization=on). The UEFI loader
// does the same with x0 = &Handoff (physical) and x1 = HANDOFF_MAGIC; both
// are kept in x19/x20 and handed to kmain(x0, x1). We:
//   1. park every CPU but 0,
//   1b. if entered with the MMU on (a loader that did not turn it off):
//      clean + invalidate the image to the PoC by VA (identity mapping
//      assumed, as UEFI's) and turn the MMU and caches off,
//   2. drop EL2 -> EL1 if needed,
//   3. enable FP/SIMD (Rust's memcpy/memset use NEON),
//   4. zero .bss,
//   5. build two 1 GiB-block L1 tables: TTBR0 = identity (only until we've
//      branched high), TTBR1 = the kernel's linear map (VA = KERNEL_VA_BASE
//      + phys; 48-bit, so boot_l0_hi[256] -> boot_l1_hi). Entry 0 (0..1 GiB:
//      GIC, PL011, fw_cfg, virtio-mmio) is Device-nGnRE; entry 1 (the first
//      GiB of RAM, holding the image) is Normal write-back. mmu::init() adds
//      the rest of RAM and the device windows from the DTB,
//   6. turn the MMU and caches on and jump to kmain at its linked high VA.
//
// Block descriptor bits: [1:0]=01 block, [4:2] AttrIndx, [9:8] SH,
// [10] AF, [53] PXN, [54] UXN. MAIR: attr0 = 0x04 Device-nGnRE,
// attr1 = 0xFF Normal WB RA/WA, attr2 = 0x44 Normal non-cacheable.

.equ DEV_BLOCK, 0x0060000000000401
.equ RAM_BLOCK, 0x0040000000000705
.equ MAIR_VAL,  0x44ff04
// T0SZ=25 (39-bit identity, start at L1), T1SZ=16 (48-bit kernel half,
// start at L0), WB/WB inner-shareable walks, TG0=4K, TG1=4K. IPS is filled
// in from ID_AA64MMFR0_EL1.PARange.
.equ TCR_VAL,   0xb5103519
// SCTLR_EL1: RES1 bits | I | C | M.
.equ SCTLR_VAL, 0x30d01805

.section .text.boot, "ax"
.global _start
_start:
    mov     x19, x0
    mov     x20, x1
    mrs     x1, mpidr_el1
    and     x1, x1, #0xff
    cbnz    x1, .Lpark

    mrs     x1, CurrentEL
    lsr     x1, x1, #2
    cmp     x1, #2
    b.ne    .Lel1
    mrs     x2, sctlr_el2
    tbz     x2, #0, .Lel2_mmu_off
    bl      .Lclean_image
    bic     x2, x2, #1              // M
    bic     x2, x2, #(1 << 2)       // C
    bic     x2, x2, #(1 << 12)      // I
    msr     sctlr_el2, x2
    isb
    ic      iallu
    dsb     sy
    isb
.Lel2_mmu_off:
    ldr     x2, =0x30d00800         // SCTLR_EL1: RES1 only (MMU off) for the eret
    msr     sctlr_el1, x2
    mov     x1, #(1 << 31)          // HCR_EL2.RW: EL1 runs AArch64
    msr     hcr_el2, x1
    mov     x1, #3                  // EL1 may use the physical counter/timer
    msr     cnthctl_el2, x1
    msr     cntvoff_el2, xzr
    mov     x1, #0x3c5              // EL1h, DAIF masked
    msr     spsr_el2, x1
    adr     x1, .Lel1
    msr     elr_el2, x1
    eret

.Lel1:
    mrs     x2, sctlr_el1
    tbz     x2, #0, .Lel1_mmu_off
    bl      .Lclean_image
    bic     x2, x2, #1
    bic     x2, x2, #(1 << 2)
    bic     x2, x2, #(1 << 12)
    msr     sctlr_el1, x2
    isb
    ic      iallu
    dsb     sy
    isb
.Lel1_mmu_off:
    mov     x1, #(3 << 20)          // CPACR_EL1.FPEN: no FP/SIMD traps
    msr     cpacr_el1, x1
    isb

    // Zero .bss. adrp/add are PC-relative, so with the MMU off they yield
    // physical addresses.
    adrp    x1, __bss_start
    add     x1, x1, :lo12:__bss_start
    adrp    x2, __bss_end
    add     x2, x2, :lo12:__bss_end
    mov     x5, x1
1:  cmp     x1, x2
    b.hs    2f
    stp     xzr, xzr, [x1], #16
    b       1b
2:
    adrp    x1, boot_l1_lo
    adrp    x2, boot_l1_hi
    ldr     x3, =DEV_BLOCK
    str     x3, [x1, #0]
    str     x3, [x2, #0]
    ldr     x3, =(RAM_BLOCK | 0x40000000)
    str     x3, [x1, #8]
    str     x3, [x2, #8]
    adrp    x6, boot_l0_hi          // TTBR1 root: L0[256] -> boot_l1_hi
    orr     x3, x2, #3
    str     x3, [x6, #(256 * 8)]

    // Those stores went straight to RAM (MMU off = non-cacheable). Drop any
    // stale cache lines over .bss so the cacheable walker/loads that follow
    // see them; QEMU's loader may have left lines behind from the host side.
    dsb     sy
3:  cmp     x5, x2
    b.hs    4f
    dc      ivac, x5
    add     x5, x5, #64
    b       3b
4:  dsb     sy

    msr     ttbr0_el1, x1
    msr     ttbr1_el1, x6
    ldr     x3, =MAIR_VAL
    msr     mair_el1, x3
    mrs     x4, id_aa64mmfr0_el1
    and     x4, x4, #7
    ldr     x3, =TCR_VAL
    orr     x3, x3, x4, lsl #32
    msr     tcr_el1, x3
    isb
    tlbi    vmalle1
    dsb     nsh
    isb
    ldr     x3, =SCTLR_VAL
    msr     sctlr_el1, x3
    isb

    // MMU on, still executing at the identity address. Move to the high
    // linear-map addresses: stack first, then kmain.
    ldr     x1, =__boot_stack_top
    mov     sp, x1
    mov     x29, xzr
    mov     x30, xzr
    ldr     x2, =kmain
    mov     x0, x19
    mov     x1, x20
    br      x2

.Lpark:
    wfe
    b       .Lpark

// Clean + invalidate [__kernel_start, __kernel_end) by (identity) VA to the
// PoC. PC-relative addressing yields where the image runs. Clobbers x3-x6.
.Lclean_image:
    mrs     x3, ctr_el0
    ubfx    x3, x3, #16, #4         // DminLine: log2(words)
    mov     x4, #4
    lsl     x4, x4, x3
    adrp    x5, __kernel_start
    adrp    x6, __kernel_end
    add     x6, x6, :lo12:__kernel_end
.Lclean_loop:
    dc      civac, x5
    add     x5, x5, x4
    cmp     x5, x6
    b.lo    .Lclean_loop
    dsb     sy
    ret

.section .bss
.balign 4096
.global boot_l1_lo
boot_l1_lo: .space 4096
.global boot_l1_hi
boot_l1_hi: .space 4096
.global boot_l0_hi
boot_l0_hi: .space 4096
.balign 16
__boot_stack: .space 128 * 1024
.global __boot_stack_top
__boot_stack_top:
