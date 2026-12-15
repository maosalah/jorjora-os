// aarch64 twin of serviced.asm (see ../libc/mikro-aarch64.inc).
.include "../libc/mikro-aarch64.inc"

.text
.global _start

_start:
    adrp x0, online_msg
    add  x0, x0, :lo12:online_msg
    bl   mko_write_cstr

    // serviced's supervision policy lives in the kernel shim; the Ring-3 stub has
    // no per-tick work, so park with a real sleep instead of busy-yielding.
1:  mov  x0, #50              // ~500ms at 100Hz
    mov  x8, #SYS_SLEEP
    svc  #0
    b    1b

.section .rodata
online_msg:
    .byte 27
    .ascii "[1;32m[serviced]"
    .byte 27
    .ascii "[0m userspace service supervisor online\n"
    .ascii "           kernel shim keeps boot/autostart state; policy now lives in Ring 3\n"
    .byte 0
