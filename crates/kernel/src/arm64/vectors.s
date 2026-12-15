// EL1 exception vectors and the trap-frame save/restore shared by every
// exception and by the first entry into EL0.
//
// TrapFrame (exceptions.rs), 272 bytes: x0..x30 at 0..248, sp_el0 at 248,
// elr_el1 at 256, spsr_el1 at 264. Each 0x80-byte vector slot saves x0/x1,
// loads its kind (0..15 = slot index) into x0 and branches to the common
// path, which saves the rest and calls arm64_exception(frame, kind).

.equ FRAME, 272

.macro VENTRY kind
    .balign 0x80
    sub     sp, sp, #FRAME
    stp     x0, x1, [sp, #0]
    mov     x0, #\kind
    b       __exc_common
.endm

.section .text
.balign 0x800
.global __vectors
__vectors:
    VENTRY 0
    VENTRY 1
    VENTRY 2
    VENTRY 3
    VENTRY 4
    VENTRY 5
    VENTRY 6
    VENTRY 7
    VENTRY 8
    VENTRY 9
    VENTRY 10
    VENTRY 11
    VENTRY 12
    VENTRY 13
    VENTRY 14
    VENTRY 15

__exc_common:
    stp     x2, x3, [sp, #16]
    stp     x4, x5, [sp, #32]
    stp     x6, x7, [sp, #48]
    stp     x8, x9, [sp, #64]
    stp     x10, x11, [sp, #80]
    stp     x12, x13, [sp, #96]
    stp     x14, x15, [sp, #112]
    stp     x16, x17, [sp, #128]
    stp     x18, x19, [sp, #144]
    stp     x20, x21, [sp, #160]
    stp     x22, x23, [sp, #176]
    stp     x24, x25, [sp, #192]
    stp     x26, x27, [sp, #208]
    stp     x28, x29, [sp, #224]
    mrs     x1, sp_el0
    stp     x30, x1, [sp, #240]
    mrs     x1, elr_el1
    mrs     x2, spsr_el1
    stp     x1, x2, [sp, #256]
    mov     x1, x0
    mov     x0, sp
    bl      arm64_exception

.global __exc_return
__exc_return:
    ldp     x1, x2, [sp, #256]
    msr     elr_el1, x1
    msr     spsr_el1, x2
    ldp     x30, x1, [sp, #240]
    msr     sp_el0, x1
    ldp     x0, x1, [sp, #0]
    ldp     x2, x3, [sp, #16]
    ldp     x4, x5, [sp, #32]
    ldp     x6, x7, [sp, #48]
    ldp     x8, x9, [sp, #64]
    ldp     x10, x11, [sp, #80]
    ldp     x12, x13, [sp, #96]
    ldp     x14, x15, [sp, #112]
    ldp     x16, x17, [sp, #128]
    ldp     x18, x19, [sp, #144]
    ldp     x20, x21, [sp, #160]
    ldp     x22, x23, [sp, #176]
    ldp     x24, x25, [sp, #192]
    ldp     x26, x27, [sp, #208]
    ldp     x28, x29, [sp, #224]
    add     sp, sp, #FRAME
    eret

// __enter_user(frame: *const TrapFrame, kstack_top: u64) -> !
// Enter EL0 with the register state in `frame` on a reset kernel stack:
// SP_EL1 = kstack_top - FRAME holds a copy of the frame, which
// __exc_return pops before the eret, leaving SP_EL1 = kstack_top for the
// next trap (x86's TSS.rsp0 equivalent). IRQs stay masked until the eret
// restores the user PSTATE.
.global __enter_user
__enter_user:
    msr     daifset, #2
    mov     sp, x1
    sub     sp, sp, #FRAME
    mov     x2, #0
1:  ldr     x3, [x0, x2]
    str     x3, [sp, x2]
    add     x2, x2, #8
    cmp     x2, #FRAME
    b.lo    1b
    b       __exc_return
