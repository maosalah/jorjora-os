BITS 64
%include "../libc/mikro.inc"

section .text
global _start

_start:
    lea rdi, [rel online_msg]
    call mko_write_cstr

.idle:
    ; serviced's supervision policy lives in the kernel shim; the Ring-3 stub has
    ; no per-tick work, so park with a real sleep instead of busy-yielding.
    mov rax, SYS_SLEEP
    mov rdi, 50              ; ~500ms at 100Hz
    int 0x80
    jmp .idle

section .rodata
online_msg:
    db 27, "[1;32m[serviced]", 27, "[0m userspace service supervisor online", 10
    db "           kernel shim keeps boot/autostart state; policy now lives in Ring 3", 10, 0
