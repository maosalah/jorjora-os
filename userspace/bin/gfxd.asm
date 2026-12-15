BITS 64
%include "../libc/mikro.inc"

section .text
global _start

_start:
    mov rax, SYS_IOCTL
    mov rdi, IOCTL_DRIVER_CLAIM
    lea rsi, [rel gfx_claim]
    xor rdx, rdx
    int 0x80
    cmp rax, 0
    jl .claim_failed

    lea rdi, [rel online_msg]
    call mko_write_cstr
    lea rdi, [rel unicode_msg]
    call mko_write_cstr
    jmp .idle

.claim_failed:
    lea rdi, [rel failed_msg]
    call mko_write_err_cstr

.idle:
    ; gfxd has nothing to do after claiming vga0 (the compositor owns the
    ; framebuffer). Park with a real sleep instead of busy-yielding so we don't
    ; consume a scheduler slice every tick and starve the GUI under TCG.
    mov rax, SYS_SLEEP
    mov rdi, 50              ; ~500ms at 100Hz
    int 0x80
    jmp .idle

section .rodata
gfx_claim:
    db "vga0", 0
    times 27 db 0
    db "gfxd", 0
    times 27 db 0
    dd DEV_CLASS_DISPLAY
    dd 0

online_msg:
    db 27, "[1;36m[gfxd]", 27, "[0m userspace graphics driver claimed vga0", 10, 0

unicode_msg:
    db "       UTF-8 console probe: "
    db 0xE2, 0x9C, 0x93, " "
    db 0xE2, 0x94, 0x80, 0xE2, 0x94, 0x82, " "
    db 0xE2, 0x96, 0x88, " "
    db 0xE2, 0x86, 0x92, " CP437 fallback active", 10, 0

failed_msg:
    db "[gfxd] cannot claim vga0", 10, 0
