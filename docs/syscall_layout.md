# Syscall layer layout

Status: **COMPLETE** (refactoring.md → "Concrete First PR: refactor-syscall-foundation"
plus all per-subsystem bodies).

The syscall interface used to live in one 3619-line `src/kernel/syscall.rs`. It is now
split into a `src/kernel/syscall/` module directory, one responsibility per file,
**without changing behavior**. Each extraction was build- and boot-verified.

## Modules (all extracted & boot-verified)

| File          | Owns                                                                 | Lines |
|---------------|----------------------------------------------------------------------|-------|
| `mod.rs`      | the int-0x80 gate, dispatch table, `SyscallStats`, `init`, and shared helpers (`close_process_files`/`sandbox_check`/`process_uid`/`fill_fixed`/`fixed_to_string`/`fs_error_to_syscall`) | **516** |
| `abi.rs`      | `SyscallNumber` (+`from_u64`), `SyscallError`/`SyscallResult`, limits & `O_*`/`IOCTL_*` flags | 334 |
| `copy.rs`     | user-pointer copy + validation — **the only place that dereferences user pointers** | 159 |
| `fd.rs`       | FD table (`FileState`/`FdKind`/`FileDescriptor`/`ProcessFdTable`/`FD_TABLES`) | 142 |
| `path.rs`     | path normalization + per-process cwd (`normalize_path`/`resolve_path`/`split_parent_name`/`PROCESS_CWDS`) | 88 |
| `process.rs`  | lifecycle/identity/credentials/loading + sysinfo (`exit`/`wait`/`kill`/`spawn`/`exec`/`setuid`/`procinfo`/`uname`/`sysinfo`/…) + `SysProcInfo`/`SysUname`/`SysInfo` | 340 |
| `fs.rs`       | file API (`open`/`read`/`write`/`seek`/`stat`/`readdir`/`mkdir`/`unlink`/`rename`/`link`/`chmod`/…) + `SysStat`/`SysDirEntry` | 825 |
| `persist.rs`  | MikroFS-persistence policy (`is_persistent_path`/`sync_*_to_disk`/`remove_*_from_disk`) — VFS→disk mirroring split out of `fs.rs` | 211 |
| `net.rs`      | BSD socket + net-diagnostic syscalls + `SysNet*` structs | 406 |
| `ipc.rs`      | message passing (`sys_msgsend`/`msgrecv`) | 57 |
| `shm.rs`      | shared memory (`sys_shm_create`/`shm_attach`/`shm_detach`) + `SysShmMap` | 64 |
| `gui.rs`      | framebuffer + input + GUI-terminal bridge + `resolve_program` + `SysFb*`/`SysInputState` | 421 |
| `device.rs`   | `sys_ioctl` (userspace-driver claim/release/list) + `SysDriverClaim`/`SysDriverInfo` | 133 |
| `terminal.rs` | GUI terminal job capture (`TermJob`, `TERM_JOBS`, …) | 125 |
| `tests.rs`    | syscall integration tests (`is_user_range`/`normalize_path` boundary checks) + `TESTS` | 47 |

This is exactly the plan's §1 target file list (`mod`/`abi`/`copy`/`fd`/`path`/`process`/
`fs`/`ipc`/`shm`/`net`/`gui`/`device`/`tests`) plus two justified additions: `terminal.rs`
(GUI-terminal job capture) and `persist.rs` (VFS→disk persistence, heading toward §12's
`kernel/storage`). `mod.rs` went from the original **3619 → 516** lines (**↓86%**) — now
just the syscall gate, dispatch table, and shared infrastructure. Both normal and
`--features test_mode` builds are green. Boot-verified end to end: GUI boot (shm window
surfaces), `ls` colors, `edit` term-spawn round-trip, file persistence (persist.rs),
`cd`/`pwd`/`..`, per-tab cwd, `ifconfig`, `ps`, `gfxd` ioctl claim, `mkdir`/`ls`/`cat`
file lifecycle. Each extraction was
build- and boot-verified (GUI boots — proving SHM window surfaces, IPC window
protocol, and the fb/input/shell/term syscalls; `ls` colors, `edit` term-spawn
round-trip, file persistence, `cd`/`pwd`/`..` normalization, per-tab cwd, `ifconfig`
all confirmed). Tests build under `--features test_mode`.

### Pattern for a subsystem extraction

A subsystem module imports the shared helpers it needs and exports its bodies as
`pub(super)` so the dispatch table in `mod.rs` (`use <group>::*`) keeps working:

```rust
use super::abi::{SyscallError, SyscallResult, ...};
use super::copy::{copy_from_user, copy_to_user, ...};
use super::fd::{FileDescriptor, FD_TABLES, ...};
use super::{fill_fixed, SYS_RETRY};        // generic mod.rs helpers (pub(super))
// crate::kernel::security / interrupts / drivers::* via absolute paths
```

`Sys*` `#[repr(C)]` marshaling structs move with their subsystem and keep private
fields (only that module constructs them).

## Rules (from refactoring.md §1)

- `mod.rs` should dispatch only — business logic moves out over time.
- `copy.rs` is the only module allowed to dereference user pointers.
- Adding a syscall touches `abi.rs` (number) + the dispatch table in `mod.rs` + one
  `sys_*` body.

## Status: COMPLETE

All 15 modules extracted, matching the plan's §1 target file list. Definition-of-done
from refactoring.md:
- ✅ user-pointer ops centralized (`copy.rs`)
- ✅ `mod.rs` is now the gate + dispatch table + shared infra (516 lines)
- ✅ every module owns one thing; persistence policy split into `persist.rs`, SHM split
  into `shm.rs`, tests into `tests.rs`. Only `fs.rs` (825) is over the 700-line *warning*
  threshold — no longer the 1000+ *split-plan* threshold — and it is now a cohesive
  file-syscall body with persistence factored out.

## Next refactoring phases (refactoring.md order)

1. **PR2 — `process_lifecycle.rs`**: one owner for spawn/exec/exit/kill/fault cleanup
   (today `close_process_files` + scheduler termination are the seams).
2. Shared **`mikro-abi`** crate so kernel/userland/GUI stop duplicating syscall constants.
3. Rename kernel "servers" → `kernel/storage` + `kernel/vfs`; split `fs.rs` persistence out.
4. GUI library split (`wm.rs`/`canvas.rs`/`terminal_view.rs`), network-stack split.
