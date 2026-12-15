BITS 64
%include "../libc/mikro.inc"

section .text
global _start

_start:
.idle:
    ; init has no per-tick work (the kernel reaps zombies); park with a real
    ; sleep instead of busy-yielding so it never competes for CPU.
    mov rax, SYS_SLEEP
    mov rdi, 50              ; ~500ms at 100Hz
    int 0x80
    jmp .idle
