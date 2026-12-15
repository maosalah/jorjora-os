// aarch64 twin of init.asm (see ../libc/mikro-aarch64.inc).
.include "../libc/mikro-aarch64.inc"

.text
.global _start

_start:
    // init has no per-tick work (the kernel reaps zombies); park with a real
    // sleep instead of busy-yielding so it never competes for CPU.
1:  mov  x0, #50              // ~500ms at 100Hz
    mov  x8, #SYS_SLEEP
    svc  #0
    b    1b
