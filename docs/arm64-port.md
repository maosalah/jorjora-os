# MikroOS on aarch64

On an Apple Silicon host, `qemu-system-x86_64` can only use TCG, which
translates every guest instruction in software. The aarch64 build runs
under HVF on the real CPU.

It is the **same kernel and the same userland**: the desktop, all apps, the
shell, MikroFS, fsd, the network stack and the window server run unchanged.

| (Apple Silicon host) | x86_64 build (TCG) | aarch64 build (HVF) |
|---|---|---|
| Power-on → login screen, blank disk | ~22 s (smoke test) | ~5 s (debug build) |
| 120 full-screen redraws (bring-up benchmark) | 7657 ms | 597 ms debug / 54 ms release |

## Build and run

```sh
cargo build -p mikro_os --target aarch64-unknown-none-softfloat [--release]
scripts/run-arm64.sh target/aarch64-unknown-none-softfloat/debug/mikro_os
# or: cargo run -p mikro_os --target aarch64-unknown-none-softfloat
```

`run-arm64.sh` boots QEMU `virt` (GICv2 by default, HVF on Apple Silicon) with:
- virtio-gpu for the display,
- xHCI with a USB keyboard and tablet for input,
- a virtio-blk system disk,
- an RTL8139 NIC on user networking.

The system disk is `hdd-arm64.img` (gitignored), created blank and
formatted by the OS on first boot; `MIKRO_DISK=` overrides it. It never
touches the x86 `hdd.img`. `MIKRO_HEADLESS=1` gives serial only,
`MIKRO_MACHINE=virt,gic-version=3` (or `virt,highmem=off`, ...) replaces
the `-machine` value and `MIKRO_MEM=4G` the RAM size; extra arguments go to
QEMU (`-append "loglevel=6"` becomes the kernel command line).

`scripts/arm64_vm.py` drives a headless VM for tests (`start --machine M
--mem S --qemu-arg=...`, `login`, `click`, `type`, `shot`, `powerdown`,
`stop`; see its docstring).

The aarch64 `build.rs` path needs Homebrew LLVM (`clang`, `ld.lld`) on PATH
for the asm userland (`userspace/bin`, `ARCH=aarch64`).

The x86_64 build is unchanged: `cargo run`, `cargo bootimage`, and
`scripts/boot-smoke.sh` still pass.

## How the port is structured

The kernel was written against the `x86_64` and `bootloader` crates. Rather
than rewriting its 67 x86-touching files, aarch64 gets stand-ins with the
same APIs; `main.rs` aliases them (`extern crate mikro_x86_shim as x86_64`):

- **`crates/mikro-x86-shim`** is vendored `x86_64` 0.14.13:
  - **Paging:** the mapper, frames and pages are the original code.
    ARMv8's 4 KiB-granule 48-bit tables have exactly x86-64's geometry.
    `PageTableEntry` stores a VMSAv8-64 descriptor and translates
    `PageTableFlags` in and out (W→AP, USER→AP\[1\], NX→UXN/PXN,
    NO_CACHE→Device memory, software bits→55..59).
  - **Instructions and registers:**
    - interrupts are DAIF, `hlt` is `wfi`, and `tlb` is `tlbi`;
    - `Cr3` is TTBR0_EL1, `Cr2` is FAR_EL1, and FS_BASE is TPIDR_EL0;
    - `Port` goes to the PCI I/O window, with 0xCF8/0xCFC config access
      emulated over ECAM.
- **`crates/mikro-bootinfo`:** bootloader 0.9's `BootInfo`. `arm64::kmain`
  builds it from the DTB and calls the shared `run_kernel`.
- **`crates/kernel/src/arm64/`:**
  - boot (EL2→EL1, MMU, high-half linear map), vectors and the trap frame,
    the generic timer, PL011, PL031 (in `drivers::rtc`), PSCI;
  - `fdt` + `platform`: hardware discovery from the device tree (below);
  - `gic`: GICv2 or GICv3, `msi`: MSI-X/MSI through GICv2m or the GICv3
    ITS, INTx through the `interrupt-map`;
  - `pl061`: the power key;
  - PCI BAR assignment (no firmware does it on `virt` with `-kernel`).
- **`crates/kernel/src/arm64/kernel/`** replaces the x86-only modules at the
  same paths: `kernel::{interrupts, gdt, apic, ioapic, smp, fpu}` and
  `drivers::ata`. The ATA replacement adopts the first virtio-blk/NVMe/AHCI
  disk as the system disk. The policy code is the x86 code: tick accounting,
  preemption, fault resolution, dispatch.
- **Small per-arch hooks in shared code:**
  - the CPU context (`process::CpuContext` holds 31 GPRs);
  - the syscall entry, split into an arch adapter plus a shared
    `syscall_common`;
  - RNG (RNDR/CNTVCT), the timer counter, ELF `EM_AARCH64`, `uname`;
  - power off/reset via PSCI;
  - the VGA text console, which renders to a RAM shadow.

The kernel builds **soft-float** (`aarch64-unknown-none-softfloat`), like
x86's kernel, so it never touches user FP/SIMD registers. User q0–q31,
FPCR and FPSR are switched per task by `arm64/kernel/fpu.rs`.

**Userland ABI:** `svc #0` with x8 = number, x0..x5 = args (x86's order),
and the result in x0. The kernel preserves every other register. The initial
stack is identical to x86's. TPIDR_EL0 is the thread pointer, set by syscall
262. The programs are static ELF64 `EM_AARCH64`, linked at the x86 addresses.

## Platform discovery

`arm64::platform::discover` reads the DTB once, before the heap: the one
the UEFI loader hands over (`kernel::handoff`, `.dtb`), else the one QEMU
puts at the base of RAM. Nothing in `arm64/` hard-codes a `virt` address
any more; the QEMU defaults are only the fallback when there is no DTB.
The boot log prints the result (`[platform] ...`).

| What | From the DTB |
|---|---|
| Console | `/chosen/stdout-path` (or the first `arm,pl011`) |
| GIC | `arm,gic-v3`: distributor, redistributor regions, ITS; `arm,cortex-a15-gic` / `arm,gic-400`: distributor, CPU interface, `arm,gic-v2m-frame` |
| Timer | `/timer` `interrupts` (the virtual-timer PPI is the tick) |
| PCIe | `pci-host-ecam-generic`: ECAM `reg`, `bus-range`, I/O + 32-bit + 64-bit windows from `ranges`, `interrupt-map(-mask)`, `msi-map` |
| RTC | `arm,pl031` |
| Power key | `gpio-keys` child with `linux,code` = KEY_POWER on an `arm,pl061` |
| PSCI | `/psci` `method`: `hvc` or `smc` |
| RAM | every `device_type = "memory"` node, all `reg` ranges; minus the image, the DTB, `/memreserve/` and `/reserved-memory` (the UEFI memory map's free ranges when booted by the loader) |
| CPUs | `/cpus/cpu@*` `reg` (MPIDRs, for SMP) |
| Command line | `/chosen/bootargs` (QEMU `-append`), applied by `kernel::bootcfg` after the built-in one |

The kernel half is 48-bit (`KERNEL_VA_BASE` = 0xFFFF_8000_0000_0000):
`mmu::init` maps every RAM bank and every discovered device window as
1 GiB blocks, including QEMU's 64-bit PCIe window at 512 GiB..1 TiB, where
64-bit prefetchable BARs go (virtio-gpu and virtio-blk live there on
`virt` with highmem).

**Interrupts.** Device interrupts go through the GIC: virtio-blk,
virtio-gpu and xHCI use MSI-X (GICv2m SPIs on GICv2, ITS LPIs on GICv3,
INTx through the `interrupt-map` as the fallback), the RTL8139 its INTx,
the power key the PL061's SPI. Completion waits sleep in WFI instead of
spinning (`msi::wait`); xHCI events arrive by interrupt and the tick only
services it for time-based work (key repeat, camera, a 4 Hz safety net).
`devirq=off` on the command line puts every device back to polling.
With the desktop at rest the host CPU is the same either way (3.3 % of one
core for both, measured side by side over 60 s): the remaining cost is the
100 Hz tick itself.

**Power key.** QEMU `system_powerdown` (QMP) pulses the `gpio-keys` line;
the kernel runs the same orderly shutdown as the GUI's power menu
(`power::shutdown_step`: SIGTERM, services in reverse dependency order,
SIGKILL after the grace period), then `power::poweroff` (sync, PSCI
SYSTEM_OFF). With UEFI firmware and ACPI, QEMU signals the power button
through the ACPI GED instead, which is not handled.

Tested under HVF: `-machine virt` (default: GICv2), `gic-version=2`,
`gic-version=3`, `highmem=off`, `-m 1G/2G/4G`: login screen, first-boot
login, desktop, `system_powerdown` → clean power-off.

## Verified (2026-11-22, QEMU 10 + HVF on Apple Silicon)

- Blank-disk boot: MikroFS format, journal, fsd, netd (DHCP, ARP, DNS, NTP),
  compositor, greeter.
- First-boot password via the USB keyboard, then the desktop with terminal,
  widgets, dock and tray.
- Reboot: accounts load from `/etc/shadow` on the virtio disk, and login works.
- Terminal commands (`ls`, `uname`, `uptime`).
- The launcher and apps (Files, Calendar) opened with the USB tablet.
- x86_64 still boots and passes `boot-smoke.sh`.

## Not done yet

- **SMP:** uniprocessor (PSCI CPU_ON for secondaries is the next step;
  `platform` already lists the CPUs, `gic::init_cpu` is the per-CPU part,
  but the GICv3 redistributor pointer and the ITS collection are still
  the boot CPU's only).
- **Device IRQs:** NVMe and AHCI (not on the default `virt` setup) are
  still polled; the system tick is a fixed 100 Hz (no tickless idle).
- **ASIDs:** none, so every address-space switch flushes the whole TLB.
- **Hardware access/dirty flags:** none. ACCESSED always reads set, and
  DIRTY reads set on writable pages, so shared-file writeback is
  conservative.
- **Audio:** none. QEMU `virt` has no AC97; a virtio-sound driver would be
  needed.
- **Panic backtraces:** not symbolized (no kernel symtab in memory).
- **Code generation:** the userland targets stock `aarch64-unknown-none`,
  which has `+strict-align`. A custom target without it would be faster.
