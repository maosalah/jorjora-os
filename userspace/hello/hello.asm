; Minimal MikroOS Ring-3 hello-world
; Build (Linux/macOS cross):
;   nasm -f elf64 hello.asm -o hello.o
;   ld -m elf_x86_64 -static -nostdlib -Ttext 0x400000 -o hello hello.o
;      (on macOS use x86_64-elf-ld from cross-binutils)
; Copy the resulting ELF to hdd.img as "hello" in MikroFS root.
;
; Syscall ABI (MikroOS, int 0x80):
;   rax = syscall number
;   rdi, rsi, rdx = arg0, arg1, arg2
;
; Syscall numbers:
;   Write = 43   write(fd, buf_ptr, count)
;   Exit  =  0   exit(status)

BITS 64

section .text
global _start

_start:
    ; write(1, msg, msglen)
    mov rax, 43          ; SyscallNumber::Write
    mov rdi, 1           ; fd = stdout
    lea rsi, [rel msg]   ; buf
    mov rdx, msglen      ; count
    int 0x80

    ; exit(0)
    mov rax, 0           ; SyscallNumber::Exit
    xor rdi, rdi         ; status = 0
    int 0x80

.spin:                   ; should never reach here — loop safely in Ring 3
    jmp .spin

section .data
msg:    db "Hello from Ring 3!", 10
msglen  equ $ - msg
