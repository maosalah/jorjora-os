# Plan: UEFI boot, Secure Boot and real KASLR (bootloader 0.9 → 0.11)

Status: **evaluation only. Nothing in this plan has been migrated yet.**
Today MikroOS boots through `bootloader = 0.9` and `cargo bootimage`, which is
BIOS-only (see `docs/boot.md`). This page lists what moving to `bootloader`
0.11 (`bootloader_api` in the kernel plus a disk-image builder) involves, the
order to do it in, the risks, and how long it should take.

## Why

| Gap (feature_matrix 1.1 / 1.10) | What 0.11 gives |
|---|---|
| UEFI bootloader: MISSING | UEFI and BIOS disk images from the same kernel ELF |
| Kernel command line: MISSING | Still no free-form cmdline, but a config struct at build time and a **ramdisk**. `bootcfg.rs` keeps `/etc/boot.conf`. |
| KASLR: fake | `BootloaderConfig.mappings.aslr = true` randomizes the dynamic mappings (phys-memory window, kernel stack, boot info, ramdisk), plus the kernel base if the kernel is PIE |
| Secure Boot: MISSING | A UEFI `.efi` loader that can be signed. It does **not** verify the kernel by itself (see step 9). |
| ACPI on UEFI | `BootInfo.rsdp_addr`, so no 0xE0000 scan is needed (UEFI machines often have no RSDP there) |

## What the kernel depends on today

- `bootloader::entry_point!` and `BootInfo` (`main.rs`, `kernel/mod.rs`).
- `boot_info.memory_map` with 0.9's `MemoryRegionType` (`kernel/memory/mod.rs`:
  `BootInfoFrameAllocator`). Owned by the memory subsystem.
- `boot_info.physical_memory_offset` (`map_physical_memory` feature). Every
  driver reaches physical memory through it, and so do `kernel::acpi`,
  `smp`, `virtio_gpu` and the frame allocator.
- **The kernel ELF is linked at 0x200000, in the lower half** (LOAD segments
  0x200000-0x17F4000, static relocation, `-no-pie`). User ELFs load at
  0x0800_0000+ in the same lower half. The kernel half of every process PML4
  is copied from the boot PML4.
- The AP trampoline is fixed at physical 0x8000 (`smp.rs`), which assumes
  BIOS low memory is free.
- The VGA text buffer at 0xB8000 (`drivers/vga.rs`) is the early console and
  the kernel-shell capture. **UEFI has no text mode.**
- Legacy devices (PIT, 8259, 8042, ATA PIO, CMOS RTC) are fine. QEMU's
  i440fx and q35 keep them under OVMF.

## Step list

1. **Build plumbing (S).** Add a `boot/` host crate (a workspace member that is
   not built for the target) that depends on `bootloader = "0.11"`. It
   creates the disk images:
   `bootloader::UefiBoot::new(&kernel).create_disk_image(...)` and
   `BiosBoot::...`. Its input is the kernel ELF (build the kernel first, or use
   an artifact dependency with `-Z bindeps`). Replace `cargo bootimage` in
   `build.sh`, `scripts/boot-smoke.sh` (`MIKRO_IMG`), CI and the
   `package.metadata.bootimage` run-args with a `cargo run -p boot -- {bios|uefi}`
   runner. Keep `test_mode`'s `isa-debug-exit` args.
2. **Kernel entry (S).** Depend on `bootloader_api = "0.11"`. Add
   `entry_point!(kernel_main, config = &BOOTLOADER_CONFIG)` with
   `mappings.physical_memory = Some(Mapping::Dynamic)`. Make
   `kernel_main(&'static mut BootInfo)` read `physical_memory_offset.into_option()`.
   Keep the stack-protector guard install as its first statement.
3. **Memory map (M, memory owner).** Port `BootInfoFrameAllocator` to
   `boot_info.memory_regions` (`MemoryRegionKind::{Usable, Bootloader,
   UnknownUefi(_), UnknownBios(_)}`). Keep the frame bitmap's 4 GiB
   physical-range assumption in mind (audit A-7). UEFI maps a lot of RAM above
   4 GiB.
4. **Higher-half kernel (L, the risky one).** The kernel must stop living in the
   lower half: user space can't keep sharing PML4 entry 0 with it once the
   bootloader places it dynamically.
   - Option A: link at a fixed higher-half address
     (`-C link-arg=--image-base=0xffff_8000_0000_0000` or a linker script).
     This gives no KASLR of the image.
   - Option B: build the kernel PIE (`-C relocation-model=pie`, drop
     `-no-pie`). 0.11 relocates it, and with `aslr = true` the base is
     randomized.

   Either way, audit everything that assumes kernel addresses below 4 GiB or
   identity-mapped:
   - the AP trampoline's `ap_entry64` far jump and its 32-bit `cr3` parameter
     (`set_ap_params` takes `cr3: u32`; the PML4 must be below 4 GiB, or the
     trampoline must load a 64-bit value);
   - `identity_map_trampoline`;
   - IST and RSP0 stack math;
   - `scripts/boot-smoke.sh`'s `KLO`/`KHI` kernel-rip window and
     `scripts/symbolize.sh` (with PIE, symbolize against the runtime base,
     which should be logged at boot);
   - `aslr::kernel_virt()`, which becomes `linked + slide`;
   - the user/kernel split in `elf.rs` and `memory::*` (`USER_TOP` stays at
     `0x0000_8000_0000_0000`).
5. **KASLR (S once step 4 is done).** Set `mappings.aslr = true` and
   `kernel_stack`, `boot_info` and `physical_memory` to `Dynamic`. Replace
   `aslr::init`'s "recorded, NOT applied" offset with the real slide: the
   runtime address of a symbol minus its link address. Update `docs/boot.md`.
   Mask the slide in `klog`/`dmesg` for non-root (`syscall/klog.rs` already
   redacts kernel pointers).
6. **ACPI (S).** Give `acpi::init` an optional RSDP address and pass
   `boot_info.rsdp_addr`. Keep the EBDA/BIOS scan as the BIOS-path fallback.
   On UEFI, prefer XSDT (already supported).
7. **Console (M).** Under UEFI there is no 0xB8000.
   - Use `boot_info.framebuffer` (GOP, linear, pixel format given) as the early
     console until `framebuffer::init()` (virtio-gpu/BGA) takes over.
   - Make `drivers/vga.rs` writes a no-op when text mode is absent. Detect this
     with a `BootInfo` flag, not by probing 0xB8000.
   - Keep the kernel-shell capture path (`capture_begin/take`) working
     without the VGA buffer.
   - The serial console is unchanged.
8. **AP trampoline (S).** Reserve a sub-1 MiB page from the UEFI memory map
   (type Usable, below 0x100000) instead of hard-coding 0x8000, or reserve
   0x8000 explicitly in the frame allocator before anything can allocate it.
9. **Secure Boot (L).** It needs three things:
   - (a) A signed first stage. Sign the 0.11 UEFI loader `.efi` with our own
     key enrolled in OVMF's `db` (`sbsign` plus `virt-fw-vars` or
     `OVMF_VARS.secboot.fd` for tests), or chain through `shim` with a MOK.
   - (b) **Kernel verification.** 0.11 loads the kernel ELF from the FAT
     partition without checking it, so Secure Boot would stop at the loader.
     Either patch or fork the 0.11 UEFI stage to verify an Ed25519 signature
     over the kernel ELF (and ramdisk) before jumping, with the public key
     embedded in the signed loader. Or switch to Limine, whose config can pin
     BLAKE2B hashes of loaded files and which supports enrolling the config
     hash.
   - (c) Measured boot (TPM PCRs) as an optional follow-up.

   Userland signing (`exec_sig.rs`) stays as is; moving it to Ed25519 (1.10)
   makes it chain naturally from the kernel's key.
10. **Tests and CI (S).**
    - Add a UEFI smoke run: `qemu -bios OVMF.fd`, or `-drive
      if=pflash,...OVMF_CODE.fd` plus VARS.
    - Keep the BIOS run.
    - Add `-smp 2` (feature_matrix A-4 recommendation).
    - Add a Secure Boot run with an enrolled key once step 9 lands.
    - `boot-smoke.sh` needs an `MIKRO_FIRMWARE=bios|uefi` switch.

## Risks

- **Higher-half move (step 4)** touches paging, SMP and process creation all
  at once. Kernel addresses become unusable from code that assumed
  `phys == virt` for low memory. Mitigation: do step 4 *first* while still on
  0.9 (0.9 honours a higher-half link address), boot-smoke it, and only then
  switch bootloaders.
- **Memory-map semantics.** 0.11 marks bootloader-used frames as
  `Bootloader`, and that includes page tables the kernel keeps using. Freeing
  them corrupts the kernel. Treat `Bootloader` as reserved.
- **UEFI quirks.** Runtime services are not used, so there is no
  `SetVirtualAddressMap` concern. But OVMF puts ACPI tables and the RSDP above
  the 0xE0000 window, so step 6 is mandatory. On real hardware, ATA PIO and
  8042 may be absent under UEFI (AHCI/USB only), which limits real-hardware
  value until an AHCI driver exists.
- **No text mode under UEFI** silently loses the early console unless step 7
  is done.
- **Toolchain.** 0.11's builder needs a host build with the
  `x86_64-unknown-uefi` target and `llvm-tools`. `-Z bindeps` is nightly-only;
  the repo already pins nightly.
- **Image size.** 0.11 images are FAT-based. The current BIOS image is about
  18 MiB in debug, which is fine.

## Effort estimate

| Step | Size | Estimate |
|---|---|---|
| 1-3 build, entry, memory map | S+S+M | 2-3 days |
| 4 higher-half kernel (BIOS, still 0.9) | L | 4-6 days including SMP/trampoline debugging |
| 5 KASLR | S | 1 day |
| 6-8 ACPI RSDP, console, trampoline | S+M+S | 2-3 days |
| 10 CI (BIOS + UEFI) | S | 1 day |
| **UEFI boot with real KASLR** | | **about 2-3 weeks of focused work** |
| 9 Secure Boot (own key, kernel signature check in a forked loader) | L | about 1-2 more weeks |

Suggested order: 4 (on 0.9) → 1 → 2 → 3 → 6 → 7 → 8 → 10 → 5 → 9.
