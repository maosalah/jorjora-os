# MikroOS — jorjora-os

**A microkernel operating system written in Rust, with its own desktop.** It
runs on x86_64 and aarch64 (Apple Silicon, under QEMU + HVF).

![MikroOS desktop](docs/screenshots/02-desktop.png)

MikroOS is a from-scratch hobby OS. It has its own microkernel, a
window server and GUI toolkit, about 20 desktop apps, about 65 command-line
tools, a TCP/IP stack with a TLS 1.3 client, a journaled filesystem, users
and permissions, and a UEFI boot loader with verified and measured boot.
All of it is roughly 200k lines of Rust. It currently runs in QEMU; real
hardware support is on the [roadmap](#roadmap).

## Screenshots

| | |
|---|---|
| ![Login screen](docs/screenshots/01-login.png) | ![Terminal](docs/screenshots/03-desktop-terminal.png) |
| Login screen (first boot asks you to create the root password) | Terminal |
| ![App launcher](docs/screenshots/04-launcher.png) | ![Files](docs/screenshots/05-files.png) |
| App launcher | Files |
| ![Settings](docs/screenshots/06-settings.png) | ![Paint](docs/screenshots/07-paint.png) |
| Settings | Paint |
| ![System Monitor](docs/screenshots/08-system-monitor.png) | ![Calendar](docs/screenshots/09-calendar.png) |
| System Monitor | Calendar |
| ![Notes](docs/screenshots/10-notes.png) | ![Calculator](docs/screenshots/11-calculator.png) |
| Notes | Calculator |
| ![UEFI boot menu](docs/screenshots/12-uefi-boot-menu.png) | |
| The MikroOS UEFI boot manager (A/B slots, recovery) | |

*All screenshots are from the aarch64 build running under QEMU with HVF on
an Apple Silicon Mac.*

## Features

### Kernel
- **Microkernel** with Ring-3 system servers: the filesystem (`fsd`),
  networking (`netd`), graphics (`gfxd`), the window server, input, logging
  and a service supervisor that restarts crashed services.
- **Preemptive scheduling** with threads, per-CPU run queues and work
  stealing. x86_64 supports SMP.
- **Virtual memory:**
  - demand paging and copy-on-write `fork`;
  - file-backed `mmap` and shared memory;
  - zram-style compressed swap and an OOM killer.
- **IPC:** synchronous message passing, a service registry, handles, pipes,
  unix sockets, futexes and a clipboard service.
- **System calls:** 200+, from one shared ABI crate (`crates/mikro-abi`).

### Platforms
- **x86_64:**
  - boots from legacy BIOS or from the MikroOS UEFI loader;
  - interrupt controllers: APIC and IO-APIC;
  - devices: IDE, AHCI, NVMe and virtio-blk disks; virtio-gpu and Bochs
    displays; xHCI USB; RTL8139 networking; AC97 audio.
- **aarch64 (QEMU `virt`):**
  - the same kernel and userland;
  - hardware is discovered from the device tree;
  - interrupts: GICv2 or GICv3, with MSI through GICv2m or the ITS;
  - PSCI power control, PL011 serial, PL031 clock, power-button key;
  - on Apple Silicon it boots to the login screen in about 5 seconds under
    HVF.

### Boot, firmware and security
- **Own UEFI boot manager** for x86_64 and aarch64:
  - boot menu with recovery mode and a firmware-setup entry;
  - **A/B kernel slots** with automatic rollback;
  - **Ed25519-verified kernel** images;
  - **TPM measured boot** (PCR 8 and 9);
  - **UEFI Secure Boot** with your own keys (scripts included).
- **Accounts:** users, groups, per-process credentials, PBKDF2 password
  hashes and login lockouts.
- **Access control:** capabilities and roles, sandbox and system-call filters.
- **Signed executables** on system paths.
- **Exploit mitigations:** W^X, SMEP/SMAP/UMIP (x86), user-space ASLR,
  stack canaries.

### Storage
- **MikroFS:** a write-ahead journal, CRC32 checks plus `fsck`, and
  XTS-AES per-file encryption.
- **A user-space filesystem server** for user data.
- **FAT12/16/32 (read-only) and GPT/MBR partition tables.**

### Networking
- **Protocols:** IPv4 (with fragmentation), IPv6 with SLAAC, TCP, UDP and
  ICMP. Hardening includes randomized sequence numbers and ports, plus
  ARP/DNS spoofing defenses.
- **Services:** DHCP, DNS, NTP and an inbound firewall (`fw`).
- **TLS 1.3 client** (X25519/P-256, AES-GCM, ChaCha20-Poly1305, X.509 chain
  checks), used by `curl`, `wget` and `httpget`.

### Desktop
- **Compositor:**
  - a window server protocol with damage tracking;
  - 2× supersampled anti-aliased rendering;
  - TrueType fonts.
- **Arabic and right-to-left:** shaping, bidi, and RTL mirroring of the
  whole interface. English and Arabic are included.
- **Desktop shell:**
  - dock, launcher with search, and tray (network, volume, notifications);
  - desktop widgets, themes, and a clipboard that holds text and images.
- **Apps:**
  - files and documents: Files, Terminal (with tabs), Notepad, Paint,
    Preview (images and PDF);
  - personal: Camera (USB UVC), Notes, Calendar, Reminders, Photos;
  - utilities: Screenshot editor, Disk Utility, System Information,
    Calculator, Settings, System Monitor.
- **About 65 command-line tools:** `ls`, `grep`, `find`, `top`, `ping`,
  `traceroute`, `nslookup`, `curl`, `readelf` and more.

## Building and running

The Rust toolchain is pinned in `rust-toolchain.toml`; rustup installs it
automatically. You also need QEMU.

### aarch64 (fastest on Apple Silicon)

The build needs Homebrew LLVM (`brew install llvm lld`).

```sh
cargo build -p mikro_os --target aarch64-unknown-none-softfloat --release
scripts/run-arm64.sh target/aarch64-unknown-none-softfloat/release/mikro_os
```

`run-arm64.sh` uses HVF on Apple Silicon and falls back to TCG elsewhere. It
creates a blank `hdd-arm64.img`, which MikroOS formats on first boot; the
login screen then asks you to create the root password. Set `MIKRO_HEADLESS=1`
to run with serial only.

### x86_64

The build needs `cargo install bootimage`, `nasm` and `x86_64-elf-binutils`.

```sh
qemu-img create -f raw hdd.img 64M     # blank disk; formatted on first boot
cargo run                              # bootimage + QEMU (see Cargo.toml run-args)
MIKRO_HDD=/nonexistent scripts/boot-smoke.sh   # headless boot test
```

On an Apple Silicon Mac, x86_64 runs under TCG emulation, which is much
slower than the aarch64 build.

### Booting through UEFI

UEFI boot needs `openssl` and `mtools`, plus `swtpm` for the TPM.

```sh
scripts/mkesp.sh aarch64 target/aarch64-unknown-none-softfloat/release/mikro_os esp.img
scripts/run-uefi.sh aarch64 esp.img            # MIKRO_TPM=1 adds a TPM
```

`mkesp.sh` creates the kernel-signing key on first use. For x86_64, use
`x86_64` and the x86 kernel ELF instead. Secure Boot with your own keys is
covered by `scripts/secureboot.sh` (`MIKRO_SB_SIGN=1`, `MIKRO_SECUREBOOT=1`).

### Notes
- **Wallpaper:** the default wallpaper is an original image generated by
  `scripts/make_wallpaper.py`. To use your own, replace
  `apps/gui/assets/wallpaper_bg.bmp` with a 24-bit BMP.
- **OCR models:** the weights for the optional OCR crate are not shipped. You
  can generate them with `crates/mikro-ocr/tools/gen`.
- **GUI test harness:** `scripts/arm64_vm.py` boots, logs in, clicks, types
  and takes screenshots on the aarch64 build.

## Repository layout

| Path | Contents |
|---|---|
| `crates/kernel` | The kernel; `src/arm64/` is the aarch64 architecture layer |
| `crates/mikro-uefi-boot` | The UEFI boot manager |
| `crates/mikro-abi`, `crates/libmikro` | System-call ABI and user-space wrappers |
| `crates/mikro-crypto`, `mikro-tls` | Crypto primitives, TLS 1.3 client |
| `crates/mikro-font`, `mikro-image`, `mikro-audio`, `mikro-uvc`, `mikro-ocr` | Fonts and shaping, image decoders, WAV, USB camera, OCR |
| `crates/mikro-x86-shim`, `mikro-bootinfo`, `mikro-handoff` | Portability layer for aarch64 and the boot handoff contract |
| `apps/gui` | Compositor, toolkit and desktop apps (its own cargo workspace) |
| `apps/bin` | Command-line tools and system services |
| `userspace/` | Assembly init programs and the tiny libc |
| `docs/` | Architecture, boot, aarch64 port, syscalls, testing, debugging |
| `scripts/` | Run, test, ESP and Secure Boot tooling |

## Roadmap

The goal is to move MikroOS from an emulator-only hobby OS to a full,
modern desktop OS.

### Done
- [x] Microkernel, preemptive scheduler, virtual memory, IPC, x86_64 SMP
- [x] Desktop environment, about 20 apps, Arabic/RTL support
- [x] TCP/IP stack with IPv6 and a TLS 1.3 client
- [x] Journaled, checksummed, encrypted filesystem
- [x] Three rounds of security audits and fixes
- [x] **aarch64 port**: the same OS on Apple Silicon at native speed
- [x] **UEFI boot**: verified and measured boot, Secure Boot, A/B slots,
      recovery
- [x] **Device-tree platform discovery**, GICv3, MSI interrupts, power button

### In progress
- [ ] **ACPI:** a full AML interpreter for power and sleep buttons, thermal
      zones, batteries, PCI interrupt routing, suspend-to-idle and S3, and
      MSI/MSI-X
- [ ] **System updates from inside the OS:** install to the inactive slot,
      roll back, restart into recovery, and a Settings "Software Update" page
- [ ] **Kernel execution model:** per-task kernel stacks, sleepable system
      calls, kernel preemption, multi-core on aarch64
- [ ] **Memory:** a page cache shared by `read`/`write` and `mmap`, swap to
      disk, a growable kernel heap
- [ ] **Hardening:** KASLR, PAN, pointer authentication and BTI on aarch64,
      CET on x86
- [ ] **A user-space shell** (`msh`, with pipes, jobs and scripts) and
      pseudo-terminals, replacing the in-kernel shell; restartable user-space
      drivers
- [ ] **Apps:**
  - Files: tabs, split view, thumbnails, ZIP, permissions
  - Paint: vector layers and SVG
  - Notepad: tabs, syntax highlighting, regex, find in files

### Planned
- [ ] **Storage at scale:** an on-disk filesystem that reads on demand, large
      files, and far more files per volume
- [ ] **POSIX compatibility layer** and a ported libc, so existing software
      can be built for MikroOS
- [ ] **Package manager:** signed packages installed outside the boot image,
      with updates
- [ ] **Real hardware:** one physical target first, with drivers for
      virtio-net, e1000, USB mass storage, HD Audio and Wi-Fi
- [ ] **Continuous integration:** boot and GUI tests plus fuzzing of the
      parsers (ELF, filesystem, network, images, TLS)
- [ ] **Accessibility:** a screen reader and accessibility tree
- [ ] **A web browser**
- [ ] **Desktop features:** multiple monitors, more languages and input
      methods, suspend/resume and hibernate

## Status

MikroOS is a personal project under active development. It runs in QEMU
only and is not yet suitable for real data or real hardware.
