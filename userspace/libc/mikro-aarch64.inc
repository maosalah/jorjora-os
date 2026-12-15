// MikroOS libc-lite syscall include for aarch64 Ring-3 assembly programs
// (GNU/LLVM assembler syntax). aarch64 twin of mikro.inc.
//
// ABI:
//   x8 = syscall number, `svc #0`
//   x0..x5 = arguments (same order as rdi, rsi, rdx, r10, r8, r9 on x86_64)
//   x0 = return value, negative values are errno-style failures
//   every other register is preserved by the kernel

.ifndef MIKRO_LIBC_INC
.set MIKRO_LIBC_INC, 1

.equ SYS_EXIT,     0
.equ SYS_EXEC,     2
.equ SYS_WAIT,     3
.equ SYS_GETPID,   4
.equ SYS_GETPPID,  5
.equ SYS_KILL,     6
.equ SYS_YIELD,    7
.equ SYS_SLEEP,    8

.equ SYS_OPEN,     40
.equ SYS_CLOSE,    41
.equ SYS_READ,     42
.equ SYS_WRITE,    43
.equ SYS_SEEK,     44
.equ SYS_STAT,     45
.equ SYS_FSTAT,    46

.equ SYS_MKDIR,    47
.equ SYS_RMDIR,    48
.equ SYS_UNLINK,   49

.equ SYS_READDIR,  50
.equ SYS_CHDIR,    51
.equ SYS_GETCWD,   52

.equ SYS_CHMOD,    53
.equ SYS_CHOWN,    54
.equ SYS_RENAME,   55

.equ SYS_GETUID,   112
.equ SYS_GETGID,   113
.equ SYS_PROCINFO, 116

.equ SYS_IOCTL,    140
.equ SYS_BLK_INFO,  180
.equ SYS_BLK_READ,  181
.equ SYS_BLK_WRITE, 182
.equ SYS_FS_NEXT_REQ, 183
.equ SYS_FS_REPLY,    184
.equ IOCTL_DRIVER_CLAIM,   0x44520001
.equ IOCTL_DRIVER_RELEASE, 0x44520002
.equ IOCTL_DRIVER_INFO,    0x44520003

.equ DEV_CLASS_UNKNOWN, 0
.equ DEV_CLASS_STORAGE, 1
.equ DEV_CLASS_INPUT,   2
.equ DEV_CLASS_DISPLAY, 3
.equ DEV_CLASS_SERIAL,  4
.equ DEV_CLASS_NETWORK, 5
.equ DEV_CLASS_SYSTEM,  6

.equ STDIN,        0
.equ STDOUT,       1
.equ STDERR,       2

.equ O_RDONLY,     0
.equ O_WRONLY,     1
.equ O_RDWR,       2
.equ O_CREAT,      0x40
.equ O_TRUNC,      0x200
.equ O_APPEND,     0x400

.text

// strlen(x0 = NUL-terminated string) -> x0. Clobbers x9, x10 only.
mko_strlen:
    mov  x9, x0
1:  ldrb w10, [x9], #1
    cbnz w10, 1b
    sub  x0, x9, x0
    sub  x0, x0, #1
    ret

// write(fd=x0, buf=x1, len=x2)
mko_write:
    mov  x8, #SYS_WRITE
    svc  #0
    ret

// write stdout NUL-terminated string at x0.
mko_write_cstr:
    stp  x29, x30, [sp, #-16]!
    mov  x29, sp
    mov  x1, x0
    bl   mko_strlen
    mov  x2, x0
    mov  x0, #STDOUT
    mov  x8, #SYS_WRITE
    svc  #0
    ldp  x29, x30, [sp], #16
    ret

// write stderr NUL-terminated string at x0.
mko_write_err_cstr:
    stp  x29, x30, [sp, #-16]!
    mov  x29, sp
    mov  x1, x0
    bl   mko_strlen
    mov  x2, x0
    mov  x0, #STDERR
    mov  x8, #SYS_WRITE
    svc  #0
    ldp  x29, x30, [sp], #16
    ret

// print unsigned integer in x0 to stdout. Clobbers x0-x2, x8-x12.
mko_print_u64:
    adrp x9, mko_num_buf
    add  x9, x9, :lo12:mko_num_buf
    add  x1, x9, #31
    strb wzr, [x1]
    mov  x10, #10
    cbnz x0, 2f
    sub  x1, x1, #1
    mov  w11, #'0'
    strb w11, [x1]
    b    3f
2:  udiv x11, x0, x10
    msub x12, x11, x10, x0
    add  w12, w12, #'0'
    sub  x1, x1, #1
    strb w12, [x1]
    mov  x0, x11
    cbnz x0, 2b
3:  add  x2, x9, #31
    sub  x2, x2, x1
    mov  x0, #STDOUT
    mov  x8, #SYS_WRITE
    svc  #0
    ret

// exit(code = x0). Never returns.
mko_exit:
    mov  x8, #SYS_EXIT
    svc  #0
4:  b    4b

.bss
.balign 16
mko_num_buf: .skip 32

.text

.endif
