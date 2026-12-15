# Boot configuration, safe mode, ACPI and power

This page covers the boot-time knobs MikroOS has while it still boots through
the `bootloader` 0.9 crate (BIOS only; see `docs/uefi_plan.md` for the
migration). That bootloader passes the kernel **no command line**, so the
"command line" is assembled by `crates/kernel/src/kernel/bootcfg.rs` from three
layers. Later layers win:

| Layer | Where | When it is read |
|---|---|---|
| 1. Built-in defaults | `BootConfig::default()` in `bootcfg.rs` | always |
| 2. Compile-time command line | `MIKRO_BOOT_CMDLINE` env var at build time | always (baked into the kernel) |
| 3. `/etc/boot.conf` | persistent MikroFS root | right after the root is mounted |

Example of a compile-time default:

```sh
MIKRO_BOOT_CMDLINE="loglevel=4 smp=off" cargo bootimage
```

## `/etc/boot.conf`

One `key = value` per line. `#` starts a comment. A bare key means `key = 1`.
Unknown keys and bad values are logged (`[boot] ... ignoring invalid option`)
and skipped. The kernel re-applies `root:root 0644` to the file at every boot,
so only root can change how the machine boots.

```ini
# /etc/boot.conf
loglevel = 6              # 0 emergencies only .. 7 everything (default 7)
smp = off                 # don't start application processors
net = on                  # bring up the NIC and run DHCP
init = /init              # first user process (absolute path; falls back to /init)
services.disable = fstest # comma-separated; don't autostart these
services.enable = fstest  # comma-separated; autostart these too
boot.max_failures = 3     # failed boots before safe mode (1..10 from this file)
safe_mode = off           # force safe mode
shutdown.timeout = 5      # seconds of SIGTERM grace before SIGKILL on shutdown
console.serial = on       # login TTY on COM1 (-serial stdio)
```

| Key | Values | Default | Effect |
|---|---|---|---|
| `loglevel` | 0-7 | 7 | Highest level echoed to the serial console. Every line still goes into the klog ring (`dmesg`). The level is inferred from keywords (ERROR/WARN/...). |
| `smp` | on/off | on | `off` skips AP bring-up (`kernel::smp::init`). It has no effect unless QEMU runs with `-smp N`. |
| `net` | on/off | on | `off` skips the RTL8139 probe and DHCP, and disables `netd`. The in-memory network stack is still initialised, so loopback and socket syscalls keep working. |
| `init` | absolute path | `/init` | First user process. `..` is refused. If the path doesn't exist or isn't an ELF, the kernel logs it and falls back to `/init`. |
| `services.disable` / `services.enable` | names | none | Change autostart for services registered by `serviced::init` (`serviced`, `gfxd`, `fsd`, `fstest`, `netd`, `compositor`). |
| `boot.max_failures` | 1-100 | 3 | Failed-boot threshold for automatic safe mode. `/etc/boot.conf` can't raise it above 10, so a broken config can't switch recovery off. |
| `safe_mode` | on/off | off | Force safe mode (see below). |
| `shutdown.timeout` | 0-120 | 5 | Grace period for processes and services to exit on an orderly shutdown before SIGKILL. |
| `console.serial` | on/off | on | Interactive login console on COM1 (`drivers::serial`): `mikro login:` → shell. Programs run as the logged-in user; Admin/Root also get the kernel-shell builtins. |

You can check the result in the serial log:

```
[boot] applied /etc/boot.conf
[boot] config: loglevel=7 safe_mode=false smp=on net=on init=/init disable=[] enable=[] boot_attempt=1/3
```

User space can read the same state with `SYS_BOOT_INFO` (272); see
`mikro-abi/src/syscall.rs`.

### Init ordering

`kernel::init` runs as before (GDT, IDT, memory, heap, ..., ACPI, APIC).
`main.rs` then mounts the disk (ATA, journal replay, MikroFS, VFS hydration)
and only after that calls `bootcfg::load`. The steps the config controls come
next: SMP bring-up, NIC/DHCP, the `init` path and service autostart. This means
that SMP and DHCP now run *after* the root is mounted. In `test_mode`, SMP is
still started inside `kernel::init`, because there is no disk config in that mode.

## Boot recovery and safe mode

`/etc/boot.state` (MikroFS `etc/boot.state`, a fixed 32-byte record
`attempts=N`) counts boots that started but never reached the **desktop
milestone**:

1. Right after the root is mounted, the kernel reads `N`. If
   `N >= boot.max_failures`, this boot runs in **safe mode**. Then
   `N + 1` is written back to disk at once, before anything risky runs.
2. When the compositor registers the `display` service
   (`syscall/registry.rs`), meaning the desktop and greeter are up, the
   counter is reset to 0:
   `[boot] milestone 'desktop (compositor registered "display")' reached; boot counter cleared`.
3. A shutdown or reboot requested by a user (`sys_power`, shell
   `halt`/`reboot`) also clears it. That boot clearly worked, even in text mode.

In **safe mode**:
- `/etc/boot.conf` is ignored and the built-in defaults are used.
- SMP is off.
- The NIC and DHCP are off.
- `init` is forced to `/init`.
- Optional services (`netd`, `fstest`, plus anything in the built-in
  `services.disable`) are not autostarted.

The log says why:

```
[boot] SAFE MODE: the previous 3 boot(s) never reached the desktop (limit 3); ignoring /etc/boot.conf and starting only essential services
```

Reaching the milestone in safe mode clears the counter, so the next boot is a
normal one. To recover by hand, fix or delete `/etc/boot.conf` from the
safe-mode session.

Limitations:
- The milestone means the compositor has *started*. A greeter that crashes
  after that is not counted as a failed boot.
- With no disk (RAM-only boot), no counter is kept.

## ACPI

`crates/kernel/src/kernel/acpi.rs` parses the firmware tables once at boot,
before APIC and SMP init:

- **RSDP.** The kernel searches the first KiB of the EBDA, then
  0xE0000-0xFFFFF. It checks the v1 checksum and, for revision 2 and later,
  the extended checksum.
- **XSDT or RSDT.** The XSDT (64-bit entries) is used when present and valid.
  Otherwise the RSDT is used, with its length read from header offset 4.
  This fixes audit bug A-4, where the length was read from the signature.
  Every table's checksum is validated. A table that fails is listed but not
  used.
- **MADT.** LAPIC and x2APIC entries, IO-APICs, interrupt source overrides,
  and the LAPIC address override. SMP takes its AP list from here.
- **FADT.** SCI, SMI_CMD, ACPI_ENABLE, PM1a and PM1b control blocks (legacy
  fields or the X_ GAS fields), the reset register, and the DSDT pointer.
- **DSDT.** Only the `\_S5_` package is extracted, by byte-pattern search.
  There is no AML interpreter.
- **HPET.** Presence and base address.

Every table is logged at boot (`[acpi] ...`). Other code reads the results
through `acpi::info()`, `find_table()`, `fadt()`, `s5_sleep_type()` and
`cpu_apic_ids()`. The battery probe uses `has_table(b"SBST")`. User space gets
a summary from `SYS_ACPI_INFO` (273).

## Shutdown and reboot

`crates/kernel/src/kernel/power.rs` handles both. It is called by
`sys_power` (greeter and Settings, gated by `SYS_SHUTDOWN`) and by the
kernel-shell `halt`, `shutdown`, `exit` and `reboot` commands (root only).
Each step is logged as `[power] ...`.

1. **Sync** (`sync_filesystems`). The disk is brought to a consistent state
   in three steps:
   1. Clear the boot counter and persist the quota table.
   2. Take the MikroFS lock (this waits for any in-flight file write) and then
      the journal lock, in the same order as the write path. Commit any open
      journal transaction. Both locks are held until the machine goes down.
   3. Call `ata::quiesce_for_poweroff`, which issues ATA FLUSH CACHE and keeps
      the channel locked. No CPU can write after this, including the Ring-3
      `fsd` through `SYS_BLK_*`. fsd writes each sector through to disk, and
      its own journal covers its multi-block updates.
2. **Power-off.** This uses ACPI S5:
   - If `SCI_EN` is clear, write `ACPI_ENABLE` to `SMI_CMD` and wait for it.
   - Write `SLP_TYPa << 10 | SLP_EN` to PM1a_CNT, and `SLP_TYPb` to PM1b if
     there is one.

   If that doesn't power the machine off, the kernel falls back to the
   QEMU/Bochs/VirtualBox ports (0x604, 0xB004, 0x4004) and then halts with
   interrupts off.
3. **Reboot.** The kernel tries the FADT reset register first (I/O, MMIO or
   PCI-config space). If that has no effect, it uses the 8042 reset (0x64 ←
   0xFE), and finally a triple fault (empty IDT plus `int3`).

Before step 1, `sys_power` (and the `poweroff`/`reboot` commands that call
it) stops userspace in order (`power::shutdown_step`). The syscall re-runs
every tick through SYS_RETRY, so the rest of the system keeps running while
it waits:

1. The service manager stops starting and restarting services.
2. Every ordinary user process (not init, not a service, not the caller)
   gets SIGTERM.
3. Services are stopped in **reverse dependency order** (`after=`/`requires=`):
   a service gets SIGTERM only after the services that depend on it have
   exited or had their 1 s turn. Apps go first; services start once the apps
   are gone or half the grace period has passed.
4. Once everything has exited, or `shutdown.timeout` seconds have passed, the
   survivors get SIGKILL and the sync/power-off steps run.

The direct kernel-shell paths (`halt`, `reboot`) cannot wait, so they send
SIGTERM-and-kill to everything except the current task at once.

## Services

`kernel::serviced` supervises the Ring-3 services. Built-in definitions
(`serviced::init`) can be overridden or extended by unit files in
`/etc/services/*.conf` (root-owned, not group/world-writable; others are
skipped with a log line):

```ini
# /etc/services/logd.conf
exec = /System/Services/logd
autostart = yes
restart = on-failure      # never | on-failure | always
restart_limit = 5
after = fsd               # start once these are ready
requires = fsd            # ...and fail/stop/restart together with them
ready = notify            # started (default) | notify: wait for svc_ready()
ready_timeout = 15        # seconds before a silent notify service counts as ready
watchdog = 60             # svc_heartbeat() at least every N s, else killed
```

Autostart runs in topological order of `after`/`requires` (logged as
`[serviced] autostart order: ...`); a service starts only when its
dependencies are ready. Restarts back off exponentially (0, 100 ms, 200 ms …
5 s) and the counter resets after 60 s of uptime. `logd` drains the kernel log
into `/var/log/kernel.log` (rotated at 48 KiB, `.1`..`.3` kept).

## Stack protector

The kernel is built with `-Z stack-protector=strong` (`.cargo/config.toml`).
Cargo merges config files up the directory tree, so the nested `apps/bin` and
`apps/gui` builds get the flag too.

- **Kernel.** `__stack_chk_guard` and `__stack_chk_fail` (which panics) are in
  `kernel/canary.rs`. The guard is drawn from the ChaCha20 CSPRNG, with its
  low byte zeroed, as the very first statement of `kernel_main`.
  `kernel_main` never returns, so no frame outlives a guard change.
- **User space.** Each runtime (`apps/bin/src/rt.rs`, `apps/gui/src/rt.rs`)
  defines the two symbols. `_start` fills the guard through `getrandom`
  (syscall 235) before calling `rust_main`. A smashed canary prints
  `*** stack smashing detected ***` and exits with status 134.

## KASLR: what is and isn't randomized

`bootloader` 0.9 loads the kernel ELF at its fixed link address and gives no
way to relocate it. Its `package.metadata.bootloader` keys
(`physical-memory-offset`, `kernel-stack-address`, `boot-info-address`) are
build-time constants. When they are not set, the bootloader picks the first
free PML4 slots, which is deterministic.

What this means today:
- **Not randomized:** the kernel image base, the kernel stack, the
  physical-memory window and the kernel heap.
- **Randomized:** the stack-protector guard (per boot for the kernel, per
  process for apps), the user stack slide (`elf.rs`), and the CSPRNG output
  used for salts and TCP ISNs.
- **Not in force:** `aslr::kaslr_offset()` is a random number that is
  recorded only. The log line says
  `[kaslr] candidate offset ... recorded (NOT applied ...)`.

A per-build value for `physical-memory-offset` would be the same for every
machine running that image, so it was not added. Real KASLR needs the
bootloader 0.11 migration: `BootloaderConfig.mappings.aslr = true` plus a
position-independent kernel. See `docs/uefi_plan.md`.
