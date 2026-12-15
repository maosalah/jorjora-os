// aarch64 twin of gfxd.asm (see ../libc/mikro-aarch64.inc).
.include "../libc/mikro-aarch64.inc"

.text
.global _start

_start:
    movz x0, #(IOCTL_DRIVER_CLAIM & 0xffff)
    movk x0, #(IOCTL_DRIVER_CLAIM >> 16), lsl #16
    adrp x1, gfx_claim
    add  x1, x1, :lo12:gfx_claim
    mov  x2, #0
    mov  x8, #SYS_IOCTL
    svc  #0
    cmp  x0, #0
    b.lt 2f

    adrp x0, online_msg
    add  x0, x0, :lo12:online_msg
    bl   mko_write_cstr
    adrp x0, unicode_msg
    add  x0, x0, :lo12:unicode_msg
    bl   mko_write_cstr
    b    3f

2:  adrp x0, failed_msg
    add  x0, x0, :lo12:failed_msg
    bl   mko_write_err_cstr

    // gfxd has nothing to do after claiming vga0 (the compositor owns the
    // framebuffer). Park with a real sleep instead of busy-yielding so we don't
    // consume a scheduler slice every tick and starve the GUI.
3:  mov  x0, #50              // ~500ms at 100Hz
    mov  x8, #SYS_SLEEP
    svc  #0
    b    3b

.section .rodata
.balign 4
gfx_claim:
    .asciz "vga0"
    .fill 27, 1, 0
    .asciz "gfxd"
    .fill 27, 1, 0
    .word DEV_CLASS_DISPLAY
    .word 0

online_msg:
    .byte 27
    .ascii "[1;36m[gfxd]"
    .byte 27
    .ascii "[0m userspace graphics driver claimed vga0\n"
    .byte 0

unicode_msg:
    .ascii "       UTF-8 console probe: "
    .byte 0xE2, 0x9C, 0x93
    .ascii " "
    .byte 0xE2, 0x94, 0x80, 0xE2, 0x94, 0x82
    .ascii " "
    .byte 0xE2, 0x96, 0x88
    .ascii " "
    .byte 0xE2, 0x86, 0x92
    .ascii " CP437 fallback active\n"
    .byte 0

failed_msg:
    .ascii "[gfxd] cannot claim vga0\n"
    .byte 0
