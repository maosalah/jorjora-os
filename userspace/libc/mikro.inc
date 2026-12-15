; MikroOS libc-lite syscall include for NASM Ring-3 programs.
;
; ABI:
;   rax = syscall number
;   rdi, rsi, rdx, r10, r8, r9 = arguments
;   rax = return value, negative values are errno-style failures

%ifndef MIKRO_LIBC_INC
%define MIKRO_LIBC_INC

%define SYS_EXIT     0
%define SYS_EXEC     2
%define SYS_WAIT     3
%define SYS_GETPID   4
%define SYS_GETPPID  5
%define SYS_KILL     6
%define SYS_YIELD    7
%define SYS_SLEEP    8

%define SYS_OPEN     40
%define SYS_CLOSE    41
%define SYS_READ     42
%define SYS_WRITE    43
%define SYS_SEEK     44
%define SYS_STAT     45
%define SYS_FSTAT    46

%define SYS_MKDIR    47
%define SYS_RMDIR    48
%define SYS_UNLINK   49

%define SYS_READDIR  50
%define SYS_CHDIR    51
%define SYS_GETCWD   52

%define SYS_CHMOD    53
%define SYS_CHOWN    54
%define SYS_RENAME   55

%define SYS_GETUID   112
%define SYS_GETGID   113
%define SYS_PROCINFO 116

%define SYS_IOCTL    140
%define SYS_BLK_INFO  180
%define SYS_BLK_READ  181
%define SYS_BLK_WRITE 182
%define SYS_FS_NEXT_REQ 183
%define SYS_FS_REPLY    184
%define IOCTL_DRIVER_CLAIM   0x44520001
%define IOCTL_DRIVER_RELEASE 0x44520002
%define IOCTL_DRIVER_INFO    0x44520003

%define DEV_CLASS_UNKNOWN 0
%define DEV_CLASS_STORAGE 1
%define DEV_CLASS_INPUT   2
%define DEV_CLASS_DISPLAY 3
%define DEV_CLASS_SERIAL  4
%define DEV_CLASS_NETWORK 5
%define DEV_CLASS_SYSTEM  6

%define STDIN        0
%define STDOUT       1
%define STDERR       2

%define O_RDONLY     0
%define O_WRONLY     1
%define O_RDWR       2
%define O_CREAT      0x40
%define O_TRUNC      0x200
%define O_APPEND     0x400

section .text

mko_strlen:
    xor rax, rax
.loop:
    cmp byte [rdi + rax], 0
    je .done
    inc rax
    jmp .loop
.done:
    ret

; write(fd=rdi, buf=rsi, len=rdx)
mko_write:
    mov rax, SYS_WRITE
    int 0x80
    ret

; write stdout NUL-terminated string at rdi.
mko_write_cstr:
    push rdi
    call mko_strlen
    pop rsi
    mov rdx, rax
    mov rdi, STDOUT
    mov rax, SYS_WRITE
    int 0x80
    ret

; write stderr NUL-terminated string at rdi.
mko_write_err_cstr:
    push rdi
    call mko_strlen
    pop rsi
    mov rdx, rax
    mov rdi, STDERR
    mov rax, SYS_WRITE
    int 0x80
    ret

; print unsigned integer in rax to stdout.
mko_print_u64:
    push rbx
    push rcx
    push rdx
    push rdi
    push rsi

    lea rsi, [rel mko_num_buf + 31]
    mov byte [rsi], 0
    mov rbx, 10
    xor rcx, rcx

    cmp rax, 0
    jne .digits
    dec rsi
    mov byte [rsi], '0'
    jmp .emit

.digits:
    xor rdx, rdx
    div rbx
    add dl, '0'
    dec rsi
    mov [rsi], dl
    inc rcx
    cmp rax, 0
    jne .digits

.emit:
    lea rdx, [rel mko_num_buf + 31]
    sub rdx, rsi
    mov rdi, STDOUT
    mov rax, SYS_WRITE
    int 0x80

    pop rsi
    pop rdi
    pop rdx
    pop rcx
    pop rbx
    ret

mko_exit:
    mov rax, SYS_EXIT
    int 0x80
.halt:
    jmp .halt

section .bss
mko_num_buf: resb 32

%endif
