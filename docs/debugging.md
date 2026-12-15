# Debugging MikroOS

This page covers the kernel log, panics and crash dumps, symbolizing addresses,
attaching a debugger, and the automated boot test that CI runs.

## Kernel log (`klog`) and `dmesg`

Every `serial_println!` line goes to COM1 as before (`[<ms>] text`). It is also
stored as a structured record in a 64 KiB lock-free ring in
`crates/kernel/src/kernel/klog.rs`:

| field     | meaning                                                            |
|-----------|--------------------------------------------------------------------|
| seq       | global sequence number (monotonic)                                 |
| ms        | milliseconds since boot (`interrupts::get_ms`)                     |
| level     | EMRG / ERR / WARN / INFO / DBG                                      |
| subsystem | the leading `[tag]` of the line (`smp`, `fsd`, `dhcp`, ...)         |
| msg       | the rest of the line, truncated to 224 bytes                        |

The ring has 256 slots of 256 bytes, which keeps the newest 256 records.
Writers take no lock. Each writer reserves a sequence number with one
`fetch_add` and publishes its slot through a per-slot commit word, so logging
is safe from IRQ handlers, NMI handlers, any CPU, and the panic path.

When no explicit level is given, the level is inferred from keywords: "panic"
or "double fault" gives EMRG, "error", "fail" or "fault" gives ERR, and "warn"
gives WARN. To set the level and subsystem yourself, use the `klog!` macro:

```rust
crate::klog!(Warn, "fsd", "journal replay took {} ms", t);
```

User space reads the ring with `SYS_KLOG_READ` (240):
`klog_read(buf, len, since_seq)` returns the newest text lines with
`seq >= since_seq` that fit in `buf`. With `buf == 0`, it returns the next
sequence number. The syscall is gated by `SYS_AUDIT`, which the admin role and
drivers have, because log lines can contain kernel addresses.

```
dmesg            # whole ring
dmesg -e         # only ERR/WARN/EMRG
dmesg -n 20      # last 20 lines
```

## Panics and crash dumps

The panic handler (`main.rs`) does the following, in order:

1. Runs `cli`.
2. Sets the global *panicking* flag. From then on, every `serial_println!` and
   `serial_print!` writes straight to the UART ports instead of going through
   the `SERIAL1` mutex, so output still appears when a lock holder is stuck.
3. Broadcasts an NMI to all other CPUs. The NMI handler sees the flag and parks
   the CPU with interrupts off.
4. Writes a crash block to the raw serial port.
5. Tries the VGA console with `try_lock` only, then halts.

A panic inside the panic handler prints `NESTED KERNEL PANIC` and halts.

Kernel-heap OOM (`alloc_error_handler`) now logs the failure, releases the
emergency reserve and panics. It used to kill a process and then `hlt`
forever on the allocating path. That path could be holding FILESYSTEM or
SCHEDULER locks, which deadlocked the system silently.

Crash block format (version 1). The block is plain text, so you can
grep for it and parse it:

```
!!! KERNEL PANIC on cpu(apic)=0 at 12345 ms !!!
Panic: panicked at crates/kernel/src/...: <message>
===MIKROOS-CRASH-BEGIN v1===
apic_id=0 uptime_ms=12345 cpus_online=1
message: <message>
location: <file>:<line>:<col>
regs: rsp=0x... rbp=0x... rflags=0x...
regs: cr0=0x... cr2=0x... cr3=0x... cr4=0x...
backtrace (frame-pointer walk, return addresses):
BT  0 0x0000000000a1b2c3  rbp=0x...  mikro_os::kernel::foo::bar+0x4c
BT  1 0x...
klog-begin first_seq=N next_seq=M
[      ms] LEVL subsys   message      (the whole ring, oldest first)
klog-end
===MIKROOS-CRASH-END===
```

For CPU exceptions, the `Panic:` line also includes the `InterruptStackFrame`,
with the faulting `instruction_pointer`. `cr2` holds the faulting address of a
page fault.

The backtrace walks the RBP chain. The kernel is built with
`-C force-frame-pointers=yes` (`.cargo/config.toml`), so every function keeps a
frame record. Each frame is checked against the live page tables before it is
read, so a corrupt chain stops the walk instead of faulting.

### Crash dumps on disk

The same block is also written to a reserved area of the IDE data disk
(primary slave, `hdd.img`) by `klog::crashdump`, using polled PIO directly on
the ATA ports — **no locks, no allocation** (the normal ATA path takes the
channel lock, which a halted CPU may hold). Device interrupts are masked
(nIEN); if the channel is still busy or mid-transfer it is soft-reset first.

| LBA | Use |
|---|---|
| 0..33 | MBR / GPT header + partition entries (when present) |
| **64** | **crash header**: `MKCRASH1`, length, uptime ms, wall-clock time, FNV-1a checksum |
| **65..95** | **crash text** (≤ 15 872 bytes: header, registers, backtrace, newest klog lines that fit) |
| 99 | quota table |
| 100 / 101..132 / 133.. | MikroFS superblock / file table / data |
| 512..1024 | write-ahead journal |
| 16384..32768 | fsd raw partition |

Data sectors are written first and the header last, so a torn write leaves no
valid header. On the next boot `crashdump::recover` (called from `main.rs`
right after the RTC is read) finds the header, copies the text to
`/var/crash/<unix-time>.txt` (mirrored to MikroFS; the 3 newest are kept),
logs `[crash] previous boot PANICKED after N ms: <message>` and clears the
header. Trigger a test crash from the serial console as root with
`sysrq-crash`.

### In-kernel symbolization

Backtrace lines carry `function+0xoffset` (Rust v0 names demangled, generic
arguments elided). A second link pass is impractical with `bootimage`, so the
kernel reuses the symbol table it already ships: bootloader 0.9 keeps the
whole kernel ELF (only `--strip-debug`-ed, so `.symtab`/`.strtab` survive) at
physical 0x400000 in a `MemoryRegionType::Kernel` region that the frame
allocator never reuses. `klog::ksyms::init` finds it at boot through the
physical-memory window (`[ksyms] kernel symbol table: N symbols`); lookups are
a lock-free linear scan for the nearest preceding `FUNC` symbol, safe in the
panic handler. `scripts/symbolize.sh` still gives file:line.

### Symbolizing

```
scripts/symbolize.sh serial.log [target/x86_64-unknown-none/debug/mikro_os]
```

The script resolves `BT` lines (looked up at `ret-1`, which is the call site),
`rip=0x...` in `[fault]` lines, and `instruction_pointer: VirtAddr(0x...)`.
The kernel is statically linked at its run address, so the ELF addresses map
directly. The script uses `llvm-addr2line`, `addr2line` or `llvm-symbolizer`,
whichever it finds first. It also looks in Homebrew's llvm and the rustup
llvm-tools directory. If none is available, it falls back to nearest-symbol
lookup with `nm`.

## Attaching a debugger

```
scripts/gdb.sh              # gdb if installed, else lldb (macOS)
scripts/gdb.sh --lldb
scripts/gdb.sh --qemu-only  # just QEMU waiting on :1234; attach your IDE
scripts/gdb.sh -- -smp 2    # extra QEMU args after --
```

The script boots a temporary copy of the bootimage and `hdd.img` under
single-threaded TCG with `-gdb tcp::1234 -S`, so the CPU is halted at reset.
Serial output goes to `$TMPDIR/mikroos-gdb-serial.log`. The script then starts
the debugger with the kernel ELF loaded and sets hardware breakpoints on
`kernel_main` and `rust_begin_unwind` (the panic handler).

* Use hardware breakpoints (`hbreak`, or `breakpoint set --hardware`) for
  anything that runs before the bootloader has copied the kernel into place. A
  software `int3` that is written too early gets overwritten.
* Manual gdb: `gdb target/x86_64-unknown-none/debug/mikro_os -ex 'target remote :1234'`.
* Manual lldb: `lldb target/x86_64-unknown-none/debug/mikro_os -o 'gdb-remote 1234'`.
* Ring-3 programs are separate ELFs loaded at `0x0800_0000`. To debug one, use
  `add-symbol-file userspace/bin/<prog>` in gdb, or `target modules add` in
  lldb.

## Boot smoke test

```
cargo bootimage
scripts/boot-smoke.sh [timeout_secs=300] [serial_log]
```

The smoke test boots under QEMU TCG with a temporary copy of `hdd.img` (the
repo copy is never written). It exits as follows:

* **0 (PASS)**: all milestones were seen and no crash happened during a short
  settle period afterwards. The milestones are `[compositor] starting`,
  `[greeter] entering main loop`, `fsck: clean` and `[dhcp] lease IP=`.
* **1 (FAIL)**: one of the following happened:
  * A crash marker appeared: `KERNEL PANIC`, `Panic:`, `DOUBLE FAULT`,
    `PAGE FAULT`, `GENERAL PROTECTION FAULT`, a crash block, or kernel heap
    OOM.
  * A `[fault]` line had an `rip` inside the kernel image.
  * The timeout expired, or QEMU exited, with milestones still missing.

  On failure, the script prints the serial tail and a symbolized backtrace.
* **2**: setup error, such as a missing image or no QEMU.

User-mode faults are counted but don't fail the run. QEMU is stopped with
SIGTERM, with SIGKILL as a fallback.

Environment knobs: `SMOKE_ACCEL` (default `tcg,thread=multi,tb-size=1024`; for
example `kvm` on Linux), `SMOKE_MEM`, `SMOKE_SETTLE`,
`SMOKE_MILESTONES="compositor greeter"` (to check only a subset), `MIKRO_IMG`,
`MIKRO_HDD` and `MIKRO_KERNEL_ELF`.

## CI

`.github/workflows/ci.yml` runs on `ubuntu-latest` and does the following:

1. Installs QEMU, nasm and binutils, plus the toolchain pinned by
   `rust-toolchain.toml` (nightly, rust-src, llvm-tools) and `cargo-bootimage`.
2. Runs host unit tests for the pure crates with `cargo +nightly test -p
   mikro-abi -p mikro-audio -p mikro-image -p mikro-font -p mikro-crypto`. It
   runs them from outside the repo so the bare-metal `.cargo/config.toml` does
   not apply. To run them locally:
   `cd /tmp && cargo +nightly test --manifest-path <repo>/Cargo.toml -p mikro-image`.
3. Runs `cargo check` for the kernel (whose `build.rs` also builds `apps/bin`
   and `apps/gui`), then for the `apps/gui` workspace and for `apps/bin`.
4. Runs `cargo bootimage`, then `scripts/boot-smoke.sh`.
5. Uploads the serial log, and the symbolized backtrace if there was a crash,
   as the `serial-log` artifact.
