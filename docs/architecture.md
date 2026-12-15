# MikroOS architecture (current, as-built)

Baseline for the refactoring in `refactoring.md`. This describes what exists
*today*, so module moves can be checked against a known starting point.

## Crates / build

- **kernel** (`src/`) — `no_std` x86_64 kernel, built by the root `Cargo.toml`,
  imaged via `cargo bootimage` (bootloader 0.9 crate).
- **GUI** (`gui/`) — a separate `no_std` workspace producing flat static ELFs
  (compositor + apps). Built from the kernel's `build.rs`.
- **userland** (`userland/`) — `no_std` coreutils/ELFs (`ls`, `cat`, `edit`, …).
  Also built from `build.rs`.
- `build.rs` builds GUI + userland + NASM bins, stages them into `userspace/bin/`,
  scans them, and generates the embedded-program table the kernel links in. Install
  paths: `/init`, `/services/*`, `/system/*` (GUI services), `/apps/*` (GUI apps),
  `/bin/*` (everything else).

## Rings

- **Ring 0 (kernel, `src/`)**: arch (GDT/IDT/interrupts/paging/FPU), scheduler +
  process/thread managers, memory + address-space protection, the syscall ABI
  boundary (`src/kernel/syscall/`), security/capabilities/sandbox, the VFS +
  on-disk MikroFS + journal (currently under `src/servers/`, kernel-linked despite
  the name), drivers (VGA, keyboard, mouse, RTL8139 network, ATA disk), and the
  kernel **shell** (`src/shell/`).
- **Ring 3 (userland)**: the GUI stack — `compositor` (owns the framebuffer, window
  server), `terminal`, `settings`, `filemanager` — plus `services/` (serviced,
  gfxd) and the `/bin` coreutils.

## GUI model

The compositor owns the linear framebuffer and composes the screen. Apps are
window-server **clients**: they render into a shared-memory surface and register a
window over an IPC protocol (`gui/src/wsproto.rs`). Keyboard/mouse are routed by
the compositor to the focused window. The terminal talks to the kernel shell for
builtins (`ShellExec`/`ShellKey`) and spawns ELF children whose stdout is captured
(`TermSpawn`/`TermPoll`/`TermInput`, backed by `syscall/terminal.rs`).

## Known coupling (refactor targets — see refactoring.md)

- `src/kernel/syscall/` still owns FD table, path/persistence helpers, and every
  `sys_*` body (split underway: `abi.rs`, `copy.rs`, `terminal.rs` extracted).
- `src/servers/` are kernel-linked, not Ring-3 servers (naming is misleading).
- Syscall ABI is duplicated across `src/user/syscall.rs`, `userland/src/sys.rs`,
  `gui/src/sys.rs`, and the kernel — no shared `mikro-abi` crate yet.
- `src/drivers/network.rs` mixes NIC driver + full TCP/UDP/ARP/DNS stack.
- ~~Process-exit cleanup is scattered~~ → **fixed**: `src/kernel/process_lifecycle.rs`
  is now the single owner. The scheduler's termination path calls
  `process_lifecycle::on_process_exit(pid, exit_code, notify_services)`, which
  releases every per-process resource in one ordered sequence (files/sockets, IPC
  mailbox, SHM attachments, sandbox/seccomp, security context, address space, shell
  + GUI-terminal bookkeeping). This also closed real leaks — IPC mailboxes, SHM
  attachments, and sandbox entries previously survived process exit. `debug_counts()`
  exposes the leak-prone counters (verified flat across a spawn/exit loop).

## Verification

Headless QEMU (`-vga std -qmp`), driven by QMP `send-key` + `input-send-event`
mouse + `screendump`, with `sys::debug` (`[dbg]`) serial traces. Smoke set:
GUI boots, `ls` colors render, `edit` round-trips a file, `passwd` masks input,
terminal tabs switch with independent cwd.
