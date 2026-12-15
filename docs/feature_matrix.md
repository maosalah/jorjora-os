# mikroOS Feature Matrix (Phase 1 + Phase 2)

Status of every roadmap item, verified against the source (not the docs). Rule
carried over from `features.md`: nothing simulated, stubbed or decorative counts as
DONE.

**Audit date:** 2026-10-14 · **Re-audited:** 2026-10-14 at `c30ab5d` (after waves 1-2) · **Branch:** `security-gui-hardening`

**Legend:**
- **DONE**: real, wired up and used.
- **PARTIAL**: exists, with gaps (see the Gap column).
- **BUGGY**: exists, with a concrete defect.
- **MISSING**: not present.
- **N/A-ENV**: cannot exist on this platform (BIOS boot, QEMU TCG, no such
  emulated hardware).

Evidence paths are relative to `crates/kernel/src/` for the kernel and to `apps/`
for the GUI and userland, unless shown in full.

## Summary

| Section | DONE | PARTIAL | BUGGY | MISSING | N/A | P0 done |
|---|---|---|---|---|---|---|
| 1.1 Boot and initialization | 10 | 6 | 0 | 2 | 0 | 9/13 |
| 1.2 Memory management | 12 | 6 | 0 | 2 | 0 | 8/11 |
| 1.3 Process and thread management | 14 | 5 | 0 | 1 | 0 | 11/13 |
| 1.4 IPC | 6 | 7 | 1 | 1 | 0 | 5/9 |
| 1.5 Synchronization and scheduling | 7 | 5 | 0 | 1 | 0 | 5/8 |
| 1.6 Core system services | 6 | 5 | 0 | 5 | 0 | 6/10 |
| 1.7 Storage and filesystem | 7 | 10 | 2 | 2 | 0 | 5/12 |
| 1.8 Basic hardware drivers | 5 | 12 | 0 | 2 | 0 | 5/12 |
| 1.9 Networking | 19 | 1 | 0 | 0 | 0 | 13/13 |
| 1.10 Security foundations | 8 | 6 | 0 | 1 | 0 | 6/8 |
| 1.11 Command-line environment | 13 | 5 | 0 | 0 | 0 | 10/12 |
| 1.12 Diagnostics and development infrastructure | 8 | 6 | 0 | 4 | 0 | 8/10 |
| 2.1 Graphics infrastructure | 8 | 1 | 0 | 6 | 3 | 8/11 |
| 2.2 Window management | 13 | 4 | 0 | 5 | 0 | 8/12 |
| 2.3 Desktop shell | 13 | 4 | 0 | 6 | 0 | 9/12 |
| 2.4 Input and interaction | 3 | 8 | 0 | 6 | 1 | 3/11 |
| 2.5 Native UI toolkit | 16 | 9 | 0 | 3 | 0 | 13/19 |
| 2.6 Typography and localization | 5 | 8 | 0 | 0 | 0 | 5/7 |
| 2.7 File manager | 12 | 5 | 0 | 6 | 0 | 10/13 |
| 2.8 System settings | 7 | 9 | 0 | 5 | 1 | 5/13 |
| 2.9 Notifications and quick controls | 9 | 2 | 0 | 1 | 3 | 5/5 |
| 2.10 Login and session management | 7 | 3 | 0 | 2 | 0 | 5/7 |
| 2.11 Essential desktop utilities | 8 | 1 | 0 | 3 | 0 | 5/6 |
| 2.12 Desktop testing and quality | 0 | 3 | 0 | 11 | 0 | 0/8 |
| **Total** | **212** | **135** | **3** | **75** | **8** | **163/255** |

Before waves 1-2 (original audit): DONE 128, PARTIAL 117, BUGGY 26, MISSING 154, N/A 8; P0 done 109/255.

## Progress log

Post-wave-2 fixes (this commit): lock-screen input bypass (hidden shell chrome and global shortcuts were live behind the lock); cross-CPU TLB shootdown before freeing on munmap and after mprotect/SHM detach.

Pre-wave audit fixes:
- `fa04694` storage: ATA IDENTIFY and ERR/DF checks, bounded MikroFS allocator with COW commit, journal before MikroFS, fsd partition pinning (C-1/2/3/4/7/8/11).
- `aa5c92f` kernel: all exception vectors, TF masked on syscall, scheduler/kill queue fixes, COW-safe mprotect, VMA-tracked mmap/brk (A-1/2/3, B-1/3).
- `5861e69` session: real lock screen overlay, `logout` syscall (225), reaper fix (E-2, F-1).

Wave 1:
- `03ab801` kernel: wait/zombies, msg_call/msg_reply, signals, process groups, pipes/dup2, ChaCha20 DRBG + getrandom, real loopback, LPM routing, firewall, SNTP, klog ring, hardened panic, PCI enumerator, xHCI + USB HID, keycode events, keyboard layouts.
- `ce804f6` userland: pipe-friendly tools, dmesg, fw, ntpdate, route add/del, fsd v3 bitmap.
- `09715f3` gui: resize fix, Alt+Tab, shortcuts, snapping, fullscreen, always-on-top, virtual desktops, terminal pipelines, Files rewrite, toolkit widgets, new Settings pages, font fallback and Arabic font.
- `9520d98` ci: pass/fail boot smoke test, GitHub Actions, gdb/symbolize tooling.

Wave 2:
- `4f03679` crypto+tls: mikro-crypto, TLS 1.3 client with X.509 validation, https tools, real AES-256-XTS.
- `3c41413` net: TCP server sockets and full state machine, IPv6 + SLAAC, ICMPv6, nc/ping6.
- `d553764` storage: BlockDevice layer, AHCI/NVMe/virtio-blk, GPT/MBR, read-only FAT, real mount, flock.
- `3501bf7` memory: >4 GiB RAM, file mmap, page cache, rlimits, OOM killer, zram.
- `320b6fb` kernel: Ring-3 threads, futex with PI, affinity, per-thread FPU state, AP hardening, ACPI power, boot.conf + safe mode, stack protector.
- `721ade1` gui: notifications, quick settings, dark mode, screenshots, System Monitor, guest session, bidi + OpenType shaping, EN/FR/AR i18n.
- `c30ab5d` scripts: storage milestones in boot-smoke.sh.

## 1.1 Boot and initialization

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | UEFI bootloader | MISSING | `bootloader = 0.9` (Cargo.toml:37), `entry_point!` main.rs:28; BIOS-only | Migrate to bootloader 0.11 or Limine; boot under OVMF (docs/uefi_plan.md is only a plan). |
| P0 | Kernel binary loading | DONE | bootloader 0.9 loads ELF, `kernel_main(boot_info)` main.rs:31 | — |
| P0 | Memory map retrieval | DONE | `BootInfoFrameAllocator::init(&boot_info.memory_map)` kernel/mod.rs:67 | — |
| P0 | CPU initialization | DONE | BSP fpu::init + enable_cpu_protections kernel/mod.rs:120-123; APs fpu::init_ap smp.rs:651-652 | — |
| P0 | GDT | DONE | Per-CPU GDT+TSS+KPCB, RSP0/IST stacks gdt.rs:36-135 | No guard page between rsp0_stack/df_stack and TSS/GDT; overflow corrupts silently. |
| P0 | IDT | DONE | All CPU exception vectors installed interrupts.rs:328-354 | — |
| P0 | Exception handling | DONE | user_or_panic_handler kills Ring-3 faulter interrupts.rs:470-477; FMASK 0x700 gdt.rs:104 | — |
| P0 | APIC interrupt controller support | PARTIAL | LAPIC/x2APIC enable, IPIs, shootdown vector apic.rs:226; PIC kept for IRQs | No IO-APIC; devices still on 8259; LAPIC timer uncalibrated (apic.rs:207). |
| P0 | Timer initialization | DONE | PIT programmed to 100 Hz interrupts.rs:243-262 | APs use an uncalibrated LAPIC timer (apic.rs:204-208); calibrate against PIT/HPET. |
| P0 | Kernel command-line parameters | PARTIAL | Compile-time MIKRO_BOOT_CMDLINE key=value parser kernel/bootcfg.rs:1-16, 110 | No runtime cmdline; bootloader 0.9 passes none, so changes need a rebuild or boot.conf. |
| P0 | Early serial/debug console | DONE | uart_16550 COM1 0x3F8, IRQ-safe `_print` drivers/serial.rs:13-33 | — |
| P0 | Boot diagnostics and error reporting | DONE | Panic: cli, lock-free serial, NMI halts CPUs, crash block main.rs:440-462 | — |
| P0 | Safe shutdown and reboot | PARTIAL | power.rs `sync_filesystems`, ACPI S5, FADT reset; shell halt/reboot system.rs:256-276 | Services and processes are not signalled/stopped before sync and power-off. |
| P1 | ACPI table parsing | DONE | acpi.rs `init`: RSDP/XSDT/RSDT, checksums, MADT, FADT, HPET acpi.rs:355-460 | No AML interpreter; DSDT only scanned for \_S5. |
| P1 | Multicore boot initialization | PARTIAL | INIT/SIPI, per-CPU GDT/IDT, FPU+SMEP/SMAP on APs smp.rs:640-670 | Cap of 8 CPUs; no `-smp` in default run-args; LAPIC timer uncalibrated. |
| P1 | Boot configuration management | PARTIAL | /etc/boot.conf parsed and applied kernel/bootcfg.rs `load`; called main.rs:121-130 | No interactive boot menu or bootloader-level option editing. |
| P1 | Boot recovery and fallback | PARTIAL | Boot counter → safe mode after 3 failures kernel/bootcfg.rs:17-24, 279 | No alternate kernel or rootfs fallback. |
| P1 | Secure Boot verification | MISSING | BIOS bootloader; only userland exec signing (kernel/exec_sig.rs) | Requires UEFI first; then signed loader plus kernel-image signature check (swtpm available). |

## 1.2 Memory management

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Physical memory allocator | DONE | Bitmap+refcount metadata over all usable RAM incl. above 4 GiB memory/mod.rs:156-162, 316-570 | — |
| P0 | Virtual memory manager | DONE | OffsetPageTable + `AddressSpace` API memory/mod.rs:137; memory/protection.rs | — |
| P0 | Page-table management | DONE | Private PML4 per process; munmap clears leaves, `smp::shootdown_as` flushes CPUs running the AS, then frees (memory/mod.rs unmap_and_reclaim_user_range); mprotect/SHM detach also shoot down | — |
| P0 | Kernel heap allocator | DONE | 96 MiB NX linked-list heap + OOM reserve memory/allocator.rs:18-27 | Fixed size, not growable; comment still says 512 MiB RAM (stale). |
| P0 | User-space address spaces | DONE | `AddressSpace::new()` per process, elf.rs; kernel half supervisor-only | — |
| P0 | Memory mapping and unmapping | DONE | sys_mmap add_region syscall/mem.rs:271; brk grows Heap VMA mem.rs:184-186 | No cross-CPU TLB shootdown on munmap (see page-table row). |
| P0 | Page fault handling | DONE | page_fault_handler interrupts.rs:547; memory/fault.rs `resolve`, `kernel_prefault` | Kernel-mode fault resolves non-blocking; can fail and panic under lock contention. |
| P0 | Kernel/user isolation | PARTIAL | SMEP/SMAP/UMIP/WP on BSP and APs smp.rs:651-652; FPU saved per thread | No KPTI. |
| P0 | Memory protection flags | DONE | NX/W^X enforced; mprotect reprotect_range syscall/mem.rs:311-346 | — |
| P0 | Guard pages | PARTIAL | Unmapped region below 8 MiB stack-grow area (elf.rs:1052); NULL guard | `enforce_guard_page` (protection.rs:489) never called; no kernel-stack guard pages (gdt.rs PerCpu). |
| P0 | Shared memory | PARTIAL | SHM create/attach/detach, quotas, refcount kernel/shm.rs:131-158; used by GUI | SHM ranges not in VMA list, so syscalls on SHM buffers EFAULT; detach flushes TLB locally only. |
| P1 | Copy-on-write memory | DONE | fork COW + resolve with shootdown_as memory/fault.rs:245-253; mprotect keeps PTE_COW mod.rs:1530-1540 | — |
| P1 | Demand paging | PARTIAL | Demand-zero anon pages; file-backed mmap faults via page cache memory/fault.rs:334-338 | ELF segments still copied eagerly at exec, not paged from file. |
| P1 | Memory-mapped files | DONE | MAP_PRIVATE/MAP_SHARED file mmap + msync syscall/mem.rs:199-271, 353 | Existing mappings do not see later write() changes (documented in pagecache.rs). |
| P1 | Page cache | PARTIAL | Bounded LRU page cache memory/pagecache.rs; get_page from fault.rs:338 | Backs mmap only; read/write still use whole-file RAM VFS; fsd has no block cache. |
| P1 | Swap or compressed memory | DONE | zram LZ77 compressed swap memory/zram.rs `reclaim`/`swap_in`; called fault.rs:132, 276 | No disk-backed swap. |
| P1 | Out-of-memory handling | PARTIAL | memory/oom.rs `recover`: reclaim cache/zram then kill largest; interrupts.rs:563-573 | Kernel-heap OOM still panics (main.rs:473) instead of returning errors. |
| P1 | Memory accounting and limits | DONE | memory/acct.rs `charge` RSS at fault; RLIMIT_RSS/AS; sandbox max_memory acct.rs:108 | — |
| P2 | Huge pages | MISSING | Only 4 KiB mappings created by the kernel | Optional: 2 MiB pages for kernel heap/phys map and framebuffer. |
| P2 | NUMA-aware allocation | MISSING | No SRAT/SLIT parsing; single global frame pool | Low value; QEMU can emulate NUMA nodes (-numa) if wanted. |

## 1.3 Process and thread management

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Process creation and termination | PARTIAL | syscall/process.rs:704 spawn (fsd-capable), :771 fork, :800 exec, :69 exit, :221 kill | exec still creates a new pid and reads only the in-kernel VFS. spawn takes no argv (term_spawn_ex does). |
| P0 | Thread creation and termination | DONE | syscall/thread.rs:83 thread_create, :109 exit, :122 join; libmikro sync.rs | Fine. |
| P0 | Process identifiers | DONE | kernel/process.rs monotonic u64 pids; getpid/getppid syscalls | Pids are never reused, which is fine. |
| P0 | Thread identifiers | DONE | syscall/thread.rs:155 sys_gettid; tids are schedulable PCBs | Fine. |
| P0 | Context switching | DONE | kernel/scheduler.rs:246 preempt_switch; fpu::save_if_live per thread (:268) | Fine. |
| P0 | Preemptive scheduler | DONE | kernel/scheduler.rs:246 preempt_switch, :292 pick with affinity; timer on all CPUs | Strict priority with no aging, so Low tasks can starve. |
| P0 | Thread priorities | PARTIAL | kernel/process.rs:28 four levels; elf.rs:1125 every user process is Normal | No setpriority/nice syscall and no aging. Futex priority inheritance only. |
| P0 | Blocking and wake-up | DONE | kernel/process.rs:389 terminate scrubs wait queues; scheduler.rs:105 enqueue_ready skips dead | Blocking still via SYS_RETRY re-run, woken early by events. |
| P0 | Process lifecycle states | DONE | kernel/process.rs:17 Ready/Running/Waiting/Sleeping/Blocked/Terminated | Fine. |
| P0 | Process isolation | DONE | kernel/elf.rs per-process PML4; fork copies memory (fstest R5) | Fine. |
| P0 | User-mode execution | DONE | kernel/usermode.rs iretq to Ring 3; int 0x80 gate | Fine. |
| P0 | Executable loader (ELF) | DONE | kernel/elf.rs:1098 create_process, PT_LOAD mapping, signature policy | Static ELF only (no PT_INTERP/dynamic linking), which is acceptable. |
| P0 | System call dispatch | DONE | kernel/syscall/mod.rs:491-691 dispatcher with seccomp and sandbox gates | Fine. |
| P1 | CPU affinity | DONE | syscall/thread.rs:253 sched_setaffinity; scheduler.rs:298 affinity-filtered pick | No per-CPU run queues; single global queue filtered by mask. |
| P1 | Process groups and sessions | PARTIAL | syscall/process.rs:281 setpgid; :221 kill(-pgid) group kill | No sessions (sid/setsid) or controlling terminal for job control. |
| P1 | Signals or equivalent event mechanism | PARTIAL | syscall/process.rs:221 kill SIGHUP/INT/KILL/TERM; :268 sig_pending polled mask | No user handlers or trampoline; no SIGCHLD/SIGSTOP. Processes must poll sig_pending. |
| P1 | Resource quotas | PARTIAL | memory/acct.rs:223 RLIMIT_RSS/AS enforced; sandbox.rs:253 CPU via cpu_ticks | Sandbox max_open_files/max_children/max_file_size never enforced. No RLIMIT_NOFILE/NPROC. |
| P1 | Process supervision | DONE | kernel/serviced.rs:347 on_process_exit restart policy; drive_pending_restarts :495 | Supervision lives in the kernel. Ring-3 serviced.asm is a sleep-loop stub. |
| P1 | Zombie/orphan cleanup | DONE | kernel/process.rs:454 reap_orphan_zombies; syscall/process.rs:99 blocking wait | Fine. |
| P2 | Real-time scheduling classes | MISSING | only the Priority enum; no FIFO/RR/deadline class | Low value for now. |

## 1.4 IPC

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | IPC endpoint abstraction | PARTIAL | kernel/handles.rs:24 Endpoint(pid) = one mailbox per process; ipc.rs:68 Channel shell-only | No multiple ports per process and no badge. Channel API used only by a shell command. |
| P0 | Synchronous message passing | PARTIAL | syscall/ipc.rs:202 msg_call, :296 msg_reply; libmikro lib.rs:399 wrapper | No in-tree caller; fsd, compositor and services still use async or fsd-specific paths. |
| P0 | Asynchronous messaging | DONE | syscall/ipc.rs msgsend, :130 msgrecv; GUI wsproto uses them | Fine. |
| P0 | IPC queues | DONE | kernel/ipc.rs per-pid VecDeque mailbox, FIFO | Fine. |
| P0 | Shared-memory IPC | DONE | syscall/shm.rs create/attach/detach; GUI window surfaces | Fine. |
| P0 | Handle/capability passing | PARTIAL | syscall/registry.rs:118 handle_grant, IPC_SEND check; handles.rs:115 grant quotas | Out-of-band rather than carried in a message. |
| P0 | IPC access control | DONE | syscall/ipc.rs uid/cap/handle ACL; registry.rs reserved names | svc_lookup_h gives anyone an endpoint to any registered service (by design). |
| P0 | Timeout handling | PARTIAL | syscall/ipc.rs:143 msgrecv_timeout; msg_call timeout arg | fsd RPC (syscall/fsd.rs:104 fs_rpc) has no deadline; caller hangs if fsd stalls. |
| P0 | Service registration and discovery | DONE | kernel/registry.rs; used by fsd, netd and the compositor | Fine. |
| P1 | Event notification mechanism | PARTIAL | kernel/irq_msg.rs IRQ→message; syscall/net.rs:447 socket poll op | Socket-only poll; no generic event objects or poll/select over fds and mailboxes. |
| P1 | RPC framework | PARTIAL | msg_call call-id transport (syscall/ipc.rs:202); hand-rolled apps/gui/src/wsproto.rs | No generic RPC layer in libmikro on top of msg_call; no users. |
| P1 | Interface definition language | MISSING | mikro-abi has hand-written shared structs only | Consider macro-generated message enums/serde in mikro-abi. |
| P1 | IPC tracing and diagnostics | PARTIAL | ipc.rs:266 total_messages, :279 mailbox_count; audit.rs denial ring | No per-message trace or ipcstat tool. |
| P1 | Backpressure and queue limits | DONE | kernel/ipc.rs:19 MAX_MAILBOX_MESSAGES=64, EAGAIN at syscall/ipc.rs:70 | No blocking send or space-available wakeup. |
| P1 | Service reconnection after restart | BUGGY | apps/gui/src/sys.rs:395 DISPLAY_H, :469 display_server_pid cached forever | After compositor restart clients hit a dead endpoint and drop new server's messages. Invalidate on ESRCH. |

## 1.5 Synchronization and scheduling

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Mutexes | DONE | libmikro futex Mutex (libmikro/src/sync.rs:81-171); kernel spin::Mutex; used by bin/threadtest.rs | Kernel has no sleeping mutex (spin only). |
| P0 | Spinlocks | DONE | `spin` crate throughout; IRQ-safe use via without_interrupts (serial.rs:30) | Not IRQ-safe by type; lock discipline is manual. |
| P0 | Semaphores | DONE | libmikro `Semaphore` on futex libmikro/src/sync.rs:248-285 | Userspace only. |
| P0 | Condition variables | DONE | libmikro `Condvar` with timed wait libmikro/src/sync.rs:199-241 | Userspace only. |
| P0 | Atomic operations | DONE | core atomics widely used (frame refcounts, smp counters, futex words) | — |
| P0 | Wait queues | PARTIAL | futex queues syscall/thread.rs:190-233; named io_wait_queues process.rs:243 | No generic kernel wait-queue; many blocking syscalls still poll via SYS_RETRY (52 uses). |
| P0 | High-resolution timers | MISSING | Only 10 ms PIT tick; HPET address parsed but unused (acpi.rs:446) | Add TSC/HPET clocksource and one-shot LAPIC timer with a timer wheel/heap. |
| P0 | SMP-safe scheduling | PARTIAL | Global runqueue, per-CPU current[], affinity scheduler.rs:20-45, 292-320 | Kernel non-preemptible; no `-smp` by default; munmap lacks remote TLB shootdown. |
| P1 | Read/write locks | DONE | Kernel `spin::RwLock`; libmikro futex `RwLock` libmikro/src/sync.rs:300-337 | — |
| P1 | Priority inheritance | PARTIAL | futex PI boost/restore syscall/thread.rs:210-216; scheduler.rs `pi_boost` :488 | Single-level only (no chain); restore drops all boosts; no aging. |
| P1 | Deadlock diagnostics | PARTIAL | 5 s heartbeat with try_lock "(locks busy)" interrupts.rs:859-880 | No lock owner tracking, lockdep ordering or spin timeout. |
| P1 | Scheduler load balancing | PARTIAL | Shared global queue gives implicit balancing, affinity-aware pick scheduler.rs:292-320 | No per-CPU queues or work stealing; one SCHEDULER lock contended by all CPUs. |
| P1 | Per-CPU data structures | DONE | Per-CPU KPCB via GS, TSS, GDT gdt.rs:24-55; kill slots scheduler.rs:810-812 | cpu_index() is a linear APIC-ID scan (smp.rs:257). |

## 1.6 Core system services

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Init/service manager | PARTIAL | kernel/serviced.rs:507 hardcoded table; bootcfg.rs:121 services.disable, init= | No unit/config files. Ring-3 init.asm and serviced.asm are sleep-loop stubs. |
| P0 | Service startup ordering | MISSING | serviced.rs:329 starts in BTreeMap (alphabetical) order | Clients spin on svc_lookup. Add explicit ordering or readiness notification. |
| P0 | Service lifecycle management | DONE | serviced.rs:191 start/stop/restart/enable/disable; syscall/process.rs:602 SvcCtl | Runtime enable/disable is not persisted (only boot.conf overrides). |
| P0 | Device manager | PARTIAL | drivers/pci.rs:296 real PCI scan used by drivers; framework.rs:603 probe_all | Framework has no registered drivers; hotplug device_arrived never called. |
| P0 | Logging service | PARTIAL | kernel/klog.rs:157 ring buffer; syscall/klog.rs:19 klog_read; bin/dmesg.rs | No userspace logd and nothing written to /var/log; no persistence. |
| P0 | Time service | DONE | drivers/rtc.rs, vdso.rs, NanoSleep; syscall/net.rs:862 SNTP ntp_sync | Fine. |
| P0 | Filesystem service | DONE | in-kernel VFS + Ring-3 fsd via syscall/fsd.rs; fsd registers "fs" | Fine. |
| P0 | Network service | DONE | drivers/network.rs in-kernel stack; socket syscalls; netd raw transport | netd is still only a raw NIC transport, and the stack is in the kernel. |
| P0 | Console service | DONE | console.rs, gfxd, GUI terminal (TermSpawn/TermPoll) | Fine. |
| P0 | User authentication foundation | DONE | kernel/users.rs salted SHA-256 KDF, /etc/shadow, sys_login | Fine. |
| P1 | Service health checks | MISSING | only exit detection in serviced.rs:347 | Add watchdog/heartbeat messages and liveness timeouts. |
| P1 | Service restart policies | PARTIAL | serviced.rs:49 Never/OnFailure/Always plus limit (:357) | No backoff, and restart_count never resets, so lifetime crashes leave the service permanently down. |
| P1 | Dependency management | MISSING | no dependency fields in ServiceRecord (serviced.rs:78) | Add requires/after and restart dependents. |
| P1 | Configuration service | MISSING | apps read /etc/*.conf directly (apps/gui/src/desktop_config.rs:13) | No config daemon or change notifications. |
| P1 | System event bus | MISSING | hotplug listener queue (drivers/hotplug.rs:74) is unwired | Add pub/sub topics over the registry and mailboxes. |
| P1 | Service resource accounting | PARTIAL | process.rs:99 per-pid cpu_ticks/disk/net exposed via procinfo | Not aggregated per service, and the counters reset on restart. |

## 1.7 Storage and filesystem

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Block device abstraction | PARTIAL | BlockDevice trait+registry (drivers/blockdev.rs:69,184); ATA/AHCI/NVMe/virtio-blk register | MikroFS, journal and fsd blk syscalls still call ata:: directly; route them through BlockDevice. |
| P0 | GPT partition parsing | DONE | protective MBR, header+entries CRC, backup header, MBR fallback (drivers/gpt.rs:147) | — |
| P0 | EFI FAT filesystem reading | DONE | read-only FAT12/16/32 with LFN (servers/fat.rs:143); mounted via vol_mount | No write support; eager materialization into VFS within per-mount budget. |
| P0 | Native filesystem read/write | PARTIAL | bounded first-fit alloc_extent with space reuse (servers/mikrofs.rs:674) | Still 64-entry file table (mikrofs.rs:55) and LBA28 cap; raise entry limits. |
| P0 | Directory and file operations | DONE | mkdir/rmdir/unlink/rename/readdir/link/symlink persisted (kernel/syscall/fs.rs) | Add parent-existence checks in MikroFS create_entry (mikrofs.rs:605). |
| P0 | Virtual filesystem interface | PARTIAL | in-RAM BTreeMap nodes; fsd routed by path prefix (syscall/fs.rs:583) | Add vnode/FileSystem trait with per-mount ops; stop caching entire files in RAM. |
| P0 | Mount and unmount | PARTIAL | real FAT mount from blockdev (servers/filesystem.rs:922); sys_vol_mount (syscall/storage.rs:64) | FAT-only, read-only, copied into RAM with budget; large files show size 0. |
| P0 | File descriptors or handles | DONE | per-pid fd tables, MAX_FDS_PER_PROCESS limit (syscall/fd.rs:132); dup2 (pipe.rs:128) | No O_CLOEXEC. |
| P0 | File permissions | BUGGY | fsd paths return before sandbox_check (syscall/fs.rs:136 vs 151, 803-870) | Run sandbox_check and DAC before fsd RPC; store uid/gid/mode in FSD2 inodes. |
| P0 | File metadata | DONE | atime/ctime/mtime, mode, uid/gid persisted (servers/mikrofs.rs:102-104) | fsd stat lacks times and ownership (syscall/fs.rs:803). |
| P0 | Crash-consistent writes | PARTIAL | MikroFS COW write, journaled entry commit, rollback (servers/mikrofs.rs:701-764) | fsd write_raw ignores blk_write errors (fsd.rs:198); VFS updated before disk (fs.rs:463). |
| P0 | Storage error handling | PARTIAL | ATA checks ERR/DF after write and flush (drivers/ata.rs:197-203, 384-392) | VFS updated before disk without rollback on EIO (fs.rs:463); no retry or SRST recovery. |
| P1 | Filesystem journaling or equivalent | BUGGY | WAL replayed before MikroFS loads (main.rs:101 vs 106) | log_kernel_event corrupts log (journal.rs:532); tail misalignment (journal.rs:277); single-sector transactions. |
| P1 | Filesystem check/repair | PARTIAL | fsck checks CRC/geometry only (servers/mikrofs.rs:480-530) | Detect overlapping extents, extents past disk/journal, orphan children; fsck for FSD2. |
| P1 | File locking | DONE | flock_fd for all VFS paths (syscall/storage.rs:98); released on exit (syscall/mod.rs:135) | Legacy path-based sys_flock is a no-op for non-fsd paths (fs.rs:930). |
| P1 | Symbolic links | DONE | sys_symlink/readlink persisted; realpath with 40-hop guard (servers/filesystem.rs:581) | Loops silently stop instead of returning ELOOP; no lstat. |
| P1 | File cache | PARTIAL | bounded LRU page cache for mmap (kernel/memory/pagecache.rs); VFS whole-file RAM | read/write still served from whole-file RAM VFS; no block cache or eviction of file contents. |
| P1 | External volume detection | PARTIAL | boot-time blockdev probe identifies FAT volumes (drivers/blockdev.rs:240) | No hot-plug arrival events or auto-mount under /Volumes; xHCI port changes only logged. |
| P1 | Storage health reporting | MISSING | IDENTIFY for capacity/model only; no SMART or NVMe log page | Issue SMART READ DATA (ATA/AHCI) or NVMe SMART log; expose via sysinfo. |
| P2 | Snapshots | MISSING | no snapshot code (filesystem.rs `snapshot_for_write` is just a content copy) | Defer; needs COW allocation in FSD2 first. |
| P2 | Quotas | PARTIAL | per-uid quota.rs check_alloc in write (syscall/fs.rs:458), persisted sector 99 | fsd quota is one global 6 MiB budget (fsd.rs:64); pass uid over RPC. |

## 1.8 Basic hardware drivers

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | PCI/PCIe enumeration | PARTIAL | generic enumerator: all buses, functions, bridges, BAR sizes, caps (drivers/pci.rs:279,321) | No ECAM/MCFG; rtl8139, ac97, virtio-gpu still use private bus-0 scans. |
| P0 | ACPI integration | PARTIAL | RSDP, XSDT/RSDT checksums, MADT, FADT, HPET, S5 (kernel/acpi.rs:355) | No MCFG, no AML interpreter (S5 via byte search); IOAPIC/ISO entries parsed but unused. |
| P0 | NVMe driver | DONE | admin+I/O queue, identify, read/write/flush, registered blockdev (drivers/nvme.rs:353) | Polled only, one queue pair; no MSI-X. |
| P0 | SATA/AHCI driver | DONE | HBA reset, ports, PRDT DMA, LBA48 READ/WRITE DMA EXT (drivers/ahci.rs:325) | Polled, one command slot; no IRQ or NCQ. |
| P0 | USB host controller (xHCI) | PARTIAL | xHCI bring-up, rings, port reset, polled from tick (drivers/xhci.rs:1001,1044) | No interrupts/MSI, no hot-plug (port changes only logged), DMA never freed. |
| P0 | USB device enumeration | PARTIAL | Enable Slot, Address Device, descriptors, SET_CONFIGURATION (drivers/xhci.rs:667) | Boot-time root ports only; no hub driver, no hot-plug, HID-only class binding. |
| P0 | USB HID keyboard | DONE | boot-protocol reports diffed to scancodes (drivers/usb/hid.rs; keyboard.rs:558) | — |
| P0 | USB HID mouse | DONE | boot mouse relative and usb-tablet absolute (drivers/mouse.rs:417,439) | — |
| P0 | Basic framebuffer display | DONE | BGA LFB (framebuffer.rs:1-120) and virtio-gpu (virtio_gpu.rs) used by GUI | No UEFI GOP path; add one if moving to a UEFI bootloader. |
| P0 | Serial console | PARTIAL | COM1 output only via uart_16550 (drivers/serial.rs:21-33); no RX/login | Add RX IRQ (IRQ4) and attach the shell/login TTY to COM1. |
| P0 | Hardware timers | PARTIAL | PIT programmed; LAPIC timer fixed count 100000 (kernel/apic.rs:204-210) | Calibrate LAPIC/TSC against PIT or HPET; HPET only detected, never programmed; no one-shot. |
| P0 | Interrupt routing | PARTIAL | 8259 PIC for device IRQs (kernel/interrupts.rs:290); IOAPICs parsed only (acpi.rs:225) | Program IOAPIC using MADT ISOs, then MSI/MSI-X for PCI devices. |
| P1 | DMA management | PARTIAL | `alloc_dma`/`alloc_dma32` (kernel/memory/mod.rs:983,1024) used by NVMe/AHCI/xHCI/virtio | No free_dma, scatter-gather API, coherent/streaming split, or HW_DMA enforcement for user drivers. |
| P1 | IOMMU support | MISSING | no VT-d/DMAR code | Parse the DMAR table; VT-d page tables per user driver (QEMU `-device intel-iommu`). |
| P1 | Device hot-plugging | MISSING | event plumbing only; all sources stubbed (drivers/hotplug.rs:7-9) | Wire real sources: xHCI port-change, PCIe hot-plug or ACPI GPE. |
| P1 | Device reset/recovery | PARTIAL | bus-master quiesce on release (drivers/framework.rs); controller reset at init only | Add ATA SRST on timeout, runtime per-driver reset hooks, a re-probe path. |
| P1 | User-mode driver hosting | PARTIAL | claim_user_driver, IO/MMIO grants, IRQ→message (drivers/framework.rs:353,627) | netd is a skeleton; the real NIC driver is still in-kernel. Move a full driver out. |
| P1 | Driver crash isolation | PARTIAL | dead pid releases device, revokes IO (kernel/syscall/mod.rs:131) | In-kernel drivers still panic the kernel; add restart-and-rebind for user drivers via serviced. |
| P1 | VirtIO drivers for virtualization | PARTIAL | virtio-gpu (virtio_gpu.rs) and virtio-blk modern PCI (drivers/virtio_blk.rs:332) | No virtio-net or virtio-input; virtio-blk polled, one request in flight. |

## 1.9 Networking

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Network device interface | DONE | drivers/rtl8139.rs; drivers/network.rs:1141 nic_tx; :1214 netd_take_rx RX ownership | Only RTL8139; no virtio-net. netd (bin/netd.rs) still a skeleton; stack remains in kernel. |
| P0 | Ethernet framing | DONE | drivers/network.rs:240 EthernetHeader, :3016 build_eth_frame | — |
| P0 | ARP | DONE | drivers/network.rs:1997 arp_handle, :2055 arp_resolve; :1229 netd-tick background poll | Background pumping depends on netd's per-tick IRQ wait; no kernel timer fallback when netd absent. |
| P0 | IPv4 | DONE | drivers/net/ipv4frag.rs:57 fragment (eth0 MTU 1500), :106 reassemble (16 datagrams, 256 KiB, 30 s, overlap drops) | No IP options; no forwarding (so no TTL-exceeded generation); no PMTUD. |
| P0 | ICMP | DONE | drivers/net/icmp.rs:37 send_error (port/protocol unreachable, reassembly time exceeded), :89 handle_error → socket errors | Errors only for IPv4; no redirect/source-quench handling; closed ephemeral (49152+) UDP ports stay silent. |
| P0 | UDP | DONE | drivers/network.rs:3554 udp_sendto, :3609 udp_recv_from (sender, MSG_PEEK, ICMP error first); syscalls 306/307 | IPv6 datagrams limited to one MTU (no IPv6 fragmentation). |
| P0 | TCP | DONE | drivers/net/tcp.rs:1-30 full state machine, OOO reassembly, cwnd, RTO, RST, :1132 keepalive, Nagle opt-in | No window scaling, SACK or timestamps. |
| P0 | DHCP client | DONE | drivers/network.rs:2461 dhcp_configure DORA at boot; :3558 dhcp_renew via ifconfig | lease_secs only logged: no T1/T2 renewal timer, no RELEASE. |
| P0 | DNS resolver | DONE | drivers/network.rs:2725 parse_dns_response A/AAAA, CNAME skip; :2917 dns_step_q | No TCP fallback; CNAME followed only within one answer. |
| P0 | Socket API | DONE | syscall/net.rs sendto/recvfrom (306/307), sockopt (308), poll (309), AF_UNIX stream+dgram+socketpair (310, drivers/net/unix.rs) | AF_UNIX names are an abstract kernel namespace (no VFS node/permissions); poll treats pipe ends as always ready. |
| P0 | Routing table | DONE | drivers/network.rs:1525 route_output longest-prefix; :1583 route_add, :1623 route_del | — |
| P0 | Loopback interface | DONE | drivers/network.rs:1490 lo_deliver into RX demux; route_output marks local destinations | — |
| P0 | Network configuration commands | DONE | bin/ifconfig.rs:178 `eth0 <ip> netmask gw dns`, `dns`, `dhcp`, up/down; ifctl ops 4/7/8 persist to desktop.conf net_* keys | Persisted config is re-applied by the compositor (Settings) at boot; headless boots keep DHCP. |
| P1 | IPv6 | DONE | drivers/net/ipv6.rs:397 ipv6_input; link-local, SLAAC, UDP/TCP over AF_INET6 | No DAD, MLD, PMTUD, privacy addresses; fragments dropped; no DHCPv6. |
| P1 | ICMPv6 and neighbor discovery | DONE | drivers/net/ipv6.rs:478 icmp6_input; :341 solicit NS/NA; :565 handle_ra | No DAD or MLD reports. |
| P1 | DNS caching | DONE | drivers/network.rs:949 dns_add_ttl capped DNS_MAX_TTL_SECS; AAAA negative cache 30s | Negative caching only for AAAA misses. |
| P1 | Firewall primitives | PARTIAL | drivers/network.rs:1722 firewall_accept on ipv4_input; :1756 fw_add; bin/fw.rs | Inbound only; no egress filtering or connection tracking; IPv6 rules ignore source. |
| P1 | TLS client library integration | DONE | crates/mikro-tls client.rs TLS 1.3, x509.rs validation; used by curl/wget/httpget | No session resumption, client certs or TLS 1.2 fallback. |
| P1 | Network diagnostics | DONE | apps/bin: ping, ping6, arp, netstat (-s stats, -e per-socket counters, -x unix), traceroute, nslookup, route, ifconfig, nc (-u/-U), fw; kernel `nc -l` really listens | No packet capture. traceroute through QEMU SLIRP shows `*` (SLIRP sends no time-exceeded). |
| P1 | NTP time synchronization | DONE | drivers/network.rs:2621 ntp_sync sets RTC; :2637 boot sync; bin/ntpdate.rs | One-shot only; no periodic resync or drift correction. |

## 1.10 Security foundations

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Kernel/user privilege separation | DONE | usermode.rs Ring-3 entry; /bin tools and GUI apps run as Ring-3 ELFs | Shell builtins still run in Ring 0 (shell/; GUI terminal falls back via shell_exec). |
| P0 | Process memory isolation | DONE | kernel/memory/mod.rs:2534 switch_address_space per-process CR3; :1790 fork_copy_address_space | — |
| P0 | Capability/permission model | DONE | kernel/security.rs:47 Capability bitset; 114 check_permission/check_capability calls in syscall/ | Caps are coarse bits, not object handles (apart from handles.rs). |
| P0 | Secure random number generation | DONE | kernel/rng.rs ChaCha20 DRBG, RDSEED/RDRAND reseed; syscall/net.rs:769 sys_getrandom | — |
| P0 | Executable memory protections | DONE | kernel/elf.rs:672 W^X segments; syscall/mem.rs:204,315 PROT_EXEC refusals; NXE | — |
| P0 | Kernel address-space protections | PARTIAL | kernel/fpu.rs:332-357 SMEP/SMAP/UMIP/WP on BSP and APs; heap NX | No KPTI; KASLR offset recorded only, not applied (aslr.rs:46). |
| P0 | Authentication primitives | DONE | kernel/users.rs:75 PBKDF2-HMAC-SHA256 16-byte salt; :452 lockout after 3 failures | Only 4096 PBKDF2 iterations; hard lock needs root unlock (DoS risk); no backoff delay. |
| P0 | Secure credential storage foundation | PARTIAL | users.rs /etc/shadow mode 0600; apps/bin/src/keychain.rs:28 fixed MASTER XOR keystream | Keychain is obfuscation only. Derive per-user key from login password, use ChaCha20-Poly1305. |
| P1 | ASLR | PARTIAL | kernel/elf.rs:770 stack slide only 256 pages (8 bits) | aslr_load_base/mmap_base/stack_top never called; no KASLR (aslr.rs:46 offset not applied). |
| P1 | Stack protection | DONE | .cargo/config.toml -Z stack-protector=strong; kernel/canary.rs, apps rt.rs guards seeded | — |
| P1 | Auditing framework | PARTIAL | kernel/audit.rs:55 record() to serial/klog plus 128-entry RAM ring | Not persisted; denials only; no dedicated audit reader beyond dmesg. |
| P1 | Signed executable verification | PARTIAL | kernel/exec_sig.rs HMAC-SHA256 manifest enforced on /System and /Applications | Symmetric key in kernel; other paths warn only. Use Ed25519 (now in mikro-crypto). |
| P1 | Cryptographic library integration | DONE | crates/mikro-crypto: SHA2, HKDF, ChaCha20-Poly1305, bitsliced AES/GCM/XTS, X25519, Ed25519, RSA | Ed25519/ECDSA/RSA verify only; no signing. |
| P1 | Security policy service | PARTIAL | syscall/mod.rs:483 seccomp check; sandbox only via kernel-shell sandbox (kernel_cmds.rs:76) | servers/security.rs:63 SecurityServer never instantiated. No policy files or service. |
| P1 | TPM support | MISSING | No TPM code | QEMU swtpm available; needs TIS/CRB driver plus PCR measurement of signed binaries. |

## 1.11 Command-line environment

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Interactive shell | DONE | shell/mod.rs (Ring-0 shell); gui/src/terminal_view drives it plus pipeline.rs | No Ring-3 shell binary; SHELL=/System/bin/msh (shell/mod.rs:163) doesn't exist. |
| P0 | Terminal/console I/O | DONE | gui/src/terminal_view/vt.rs ANSI parser; syscall/terminal.rs stdin/stdout capture | — |
| P0 | Command execution | DONE | shell/commands/mod.rs:770 try_run_as_program; gui/src/terminal_view/child.rs:92 term_spawn | — |
| P0 | Environment variables | PARTIAL | shell/mod.rs:937 expand_variables; export/unset in environment.rs | Variables stay in the shell. No envp passed to processes, no getenv. |
| P0 | Working directory handling | DONE | syscall/mod.rs:515 Chdir/Getcwd; navigation.rs cd/pushd/popd; pwd binary | — |
| P0 | Standard input/output/error | DONE | syscall/pipe.rs:128 sys_dup2; syscall/gui.rs:509 term_spawn_ex passes fds 0-2 | Kernel-shell builtins still merge stdout/stderr. |
| P0 | Pipes | DONE | syscall/pipe.rs:96 sys_pipe; gui/src/terminal_view/pipeline.rs splits and spawns stages | Kernel shell has no pipes; builtin output into a pipe capped to one buffer. |
| P0 | I/O redirection | DONE | gui/src/terminal_view/pipeline.rs handles <, >, >>, 2>, 2>>, 2>&1 | Kernel shell supports only > and >> (shell/mod.rs:906 split_redirect). |
| P0 | Basic file commands | DONE | apps/bin: ls cat cp mv rm mkdir rmdir touch stat ln find tree chmod | No chown binary (Chown syscall exists). |
| P0 | Process listing and termination commands | DONE | apps/bin: ps, top, htop, kill; syscall/process.rs:221 sys_kill honours signals | kill binary always sends 9 (bin/kill.rs); add -TERM/-INT/-HUP options. |
| P0 | Network configuration tools | PARTIAL | bin/ifconfig.rs:113 up/down/renew; bin/route.rs:128 add/del; bin/fw.rs | No CLI static IP or DNS set. Kernel-shell nc/wget are stubs (network.rs:95,143). |
| P0 | System information commands | DONE | apps/bin: uname, sysinfo, uptime, version, about, date, whoami, dmesg | — |
| P1 | Shell scripting | PARTIAL | kernel/executor.rs:278 runs lines in order, with VAR= and $ expansion | No if/for/while, functions, exit-status tests or quoting. |
| P1 | Command history | DONE | shell/mod.rs history + arrow keys; gui/src/terminal_view/mod.rs:536 history_prev | History isn't kept across sessions. |
| P1 | Autocompletion | DONE | shell/commands/mod.rs:298 autocomplete; gui/src/terminal_view/mod.rs:641 complete | — |
| P1 | Job control | PARTIAL | shell/commands/execution.rs:38 jobs; process groups + group kill (syscall/process.rs:240) | fg is a stub (execution.rs:73). No SIGTSTP/SIGCONT, no stop/resume, no Ctrl+Z. |
| P1 | Text utilities | PARTIAL | apps/bin: grep (stdin), head, tail, wc, cat, hexdump, edit | No sort, uniq, cut, tr or sed, despite pipes now working. |
| P1 | System administration commands | DONE | kernel shell useradd/userdel/usermod/passwd/su/sudo, service, mount, fsck, quota | Only in Ring-0 kernel shell; no Ring-3 equivalents. |

## 1.12 Diagnostics and development infrastructure

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Kernel panic handler | DONE | main.rs:441 panic: halt_other_cpus NMI, klog.rs:504 panic_report registers+backtrace | — |
| P0 | Structured logging | DONE | kernel/klog.rs 64 KiB ring, Level enum :44, klog! :326; syscall/klog.rs:19; bin/dmesg.rs | Levels mostly inferred from keywords; ad-hoc tags remain at most call sites. |
| P0 | Serial debugging | DONE | drivers/serial.rs; -serial stdio in Cargo.toml run-args | — |
| P0 | Symbolized stack traces | PARTIAL | kernel/klog.rs:479 write_backtrace RBP walk; scripts/symbolize.sh host-side | Kernel prints raw addresses only; no in-kernel symbolization; user-mode traces unsymbolized. |
| P0 | Crash dump generation | PARTIAL | kernel/klog.rs:504 MIKROOS-CRASH block: message, registers, backtrace, klog ring | Serial only; not saved to disk or shown on next boot. |
| P0 | Kernel debugger support | DONE | scripts/gdb.sh qemu -s -S plus gdb/lldb with kernel ELF; docs/debugging.md | — |
| P0 | Automated boot tests | DONE | scripts/boot-smoke.sh asserts milestones, faults, exits 1 on failure; run in CI | test_mode suite (testing.rs:47, 4 suites) not run in CI; exit 33 not mapped. |
| P0 | Emulator/VM test environment | DONE | crates/kernel/Cargo.toml:88 bootimage run-args; scripts/boot-smoke.sh | -audiodev coreaudio still ties cargo run to macOS. |
| P0 | CI build pipeline | DONE | .github/workflows/ci.yml: host tests, cargo check all workspaces, bootimage, boot smoke | test_mode kernel tests not executed in CI. |
| P0 | Cross-compilation toolchain | DONE | rust-toolchain.toml nightly plus x86_64-unknown-none; .cargo/config.toml build-std | — |
| P1 | Kernel tracing | MISSING | No tracepoints or trace buffer | Add a static tracepoint ring (syscall enter/exit, sched switch) and dump it over serial. |
| P1 | CPU profiling | MISSING | Nothing found | Sample RIP from the timer IRQ into a histogram, then symbolize. |
| P1 | Memory diagnostics | PARTIAL | syscall/mem.rs:450 sys_meminfo, proc_meminfo per-process RSS; libmikro wrappers | No userland tool calls meminfo; no allocator usage stats or leak tracking. |
| P1 | IPC performance tracing | MISSING | Nothing in kernel/ipc.rs | Add per-channel message/latency counters. |
| P1 | Driver fault injection | MISSING | Nothing found | Add a failure-rate knob in block-device and NIC TX/RX paths. |
| P1 | Filesystem corruption tests | PARTIAL | servers/mikrofs.rs:263 corrupt-entry detection; bin/fstest.rs persistence and encryption | No test that corrupts the image and then checks fsck or journal replay. |
| P1 | Concurrency stress tests | PARTIAL | bin/threadtest.rs 4-thread futex mutex hammer, condvar, rwlock checks | No SMP spawn/exit, IPC or allocator stress harness in test_mode. |
| P1 | Reproducible builds | PARTIAL | Cargo.lock committed; rust-toolchain.toml channel is floating "nightly" | Pin a dated nightly. build.rs:58-77 random signing key per clone, so output differs. |

## 2.1 Graphics infrastructure

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Display server | DONE | gui/compositor/src/main.rs registers "display" service; gui/src/wsproto.rs client protocol | — |
| P0 | Compositor | DONE | gui/compositor/src/main.rs frame loop; gui/src/wm/render.rs `compose` | — |
| P0 | Graphics buffer allocation | DONE | SHM per client sized to screen once (gui/notepad/src/main.rs:726-736); wm/external.rs REGISTER validates stride | No SHM reallocation; every client maps a full-screen buffer up front. |
| P0 | Surface creation and destruction | DONE | REGISTER/CLOSE in gui/src/wm/external.rs; dead clients reaped (`reap_dead_externals`) | — |
| P0 | Window surface composition | DONE | gui/src/wm/render.rs two-pass z-order; glass alpha, rounded corners, cached Surfaces | Window drop shadows still disabled (gui/src/wm/render.rs:61). |
| P0 | Damage tracking and redraw | DONE | COMMIT rects in gui/src/wm/external.rs; clipped recompose plus `present_rect` in compositor | — |
| P0 | Display mode selection | MISSING | Hardcoded DEFAULT_W/H drivers/framebuffer.rs:68; virtio_gpu.rs:749 uses it | No GET_DISPLAY_INFO, mode syscall or compositor re-layout; Settings Display is read-only. |
| P0 | VSync/frame presentation | PARTIAL | Mapped FB plus `fb_flush` (gui/src/canvas/present.rs); IPC-timeout pacing (compositor main.rs:420) | No vblank or flush-fence pacing; tearing possible. |
| P0 | Basic 2D drawing | DONE | gui/src/canvas/shapes.rs, blit.rs, shadow.rs; AA, blends, 2x supersampling (wm/pen.rs) | — |
| P0 | Text and font rendering | DONE | Noto Sans TTF (compositor main.rs:237); fallback chain gui/src/text_layout/mod.rs `load_fallback_fonts` | — |
| P0 | GPU acceleration on target hardware | N/A-ENV | drivers/virtio_gpu.rs is 2D only, no VIRGL; host is TCG on Apple Silicon | Host GPU unreachable under TCG; software rendering only. |
| P1 | Hardware cursor | MISSING | Software cursor stamped by `draw_cursor` (gui/src/canvas/present.rs:12); no cursorq in virtio_gpu.rs | Use virtio-gpu cursorq (UPDATE_CURSOR/MOVE_CURSOR), which QEMU emulates. |
| P1 | Multi-monitor composition | MISSING | Single `SCANOUT_ID: u32 = 0` (drivers/virtio_gpu.rs:93) | QEMU virtio-gpu supports max_outputs >1; needs per-scanout resources. |
| P1 | Display scaling | MISSING | `DesktopConfig::ui_scale` persisted only, "not yet applied" (gui/src/desktop_config.rs:56) | Apply a global UI scale in design tokens and canvas. |
| P1 | Fractional scaling | MISSING | 125/150 percent choices stored but unused (gui/src/desktop_config.rs:196) | Depends on display scaling. |
| P1 | Color profiles | N/A-ENV | QEMU exposes no EDID/ICC data (drivers/virtio_gpu.rs header) | No real panel to calibrate under QEMU. |
| P1 | HDR | N/A-ENV | 32-bit B8G8R8X8 scanout only (drivers/virtio_gpu.rs:90) | virtio-gpu 2D and BGA have no HDR formats. |
| P1 | Rendering performance diagnostics | MISSING | No FPS or frame-time counters in compositor or System Monitor (taskmanager/src) | Add frame-time and damage overlay or a System Monitor tab. |

## 2.2 Window management

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Create/close windows | DONE | REGISTER (gui/src/wm/external.rs); close button sends CLOSEREQ; Alt+F4 `close_focused` (wm/keys.rs) | — |
| P0 | Move and resize windows | PARTIAL | Drag/resize grabs gui/src/wm/input.rs; `set_content_size` clamps w to stride (wm/mod.rs:70) | Files ignores RESIZE (content padded, not re-laid out). No top-edge resize. |
| P0 | Minimize and maximize | DONE | Minimize anim; `toggle_max` (gui/src/wm/input.rs:34); Super+Up/Down (wm/keys.rs) | Files content does not grow when maximized. |
| P0 | Fullscreen mode | DONE | F11 / window menu `toggle_fullscreen` (gui/src/wm/keys.rs:180): chromeless, whole screen, shelf hidden | No client-side fullscreen request in wsproto. |
| P0 | Window focus | DONE | `focused_idx` topmost visible (gui/src/wm/layout.rs); FOCUS msgs (external.rs `sync_focus`) | — |
| P0 | Window stacking | DONE | `raise` on click/taskbar; `paint_order` honours topmost/fullscreen (gui/src/wm/keys.rs:66) | — |
| P0 | Window decorations | DONE | Title bar, icon, close/max/min, tabs (gui/src/wm/window.rs) | — |
| P0 | Window activation | DONE | Click raises (gui/src/wm/input.rs); taskbar focus/restore/cycle; switcher commit | No focus-stealing prevention for new REGISTERs. |
| P0 | Keyboard window switching (Alt+Tab?) | DONE | `feed_key_event` Alt+Tab `open_switcher`, overlay `draw_switcher` (gui/src/wm/keys.rs) | — |
| P0 | Window placement rules | PARTIAL | Cascade with wrap and on-screen clamp (gui/src/wm/external.rs:147-158) | No centering, per-app remembered geometry or rules. |
| P0 | Multi-window application support | PARTIAL | Up to 16 windows per client (gui/src/wm/external.rs:14); every app registers once | No parent/child relation; no app opens a second window. |
| P0 | Modal dialogs | PARTIAL | Toolkit `Dialog` window-modal (gui/src/widget/dialog.rs); filedialog.rs used by Notepad | No WM-level modal or transient windows that block the parent. |
| P1 | Window snapping | DONE | Drag-to-edge `snap_target` (gui/src/wm/input.rs:178); Super+Left/Right `half_rect` (wm/keys.rs) | Halves and maximize only; no quarter snapping. |
| P1 | Tiling layouts | MISSING | Only half-screen snapping (gui/src/wm/keys.rs `half_rect`) | No automatic tiling layout. |
| P1 | Virtual desktops | DONE | 4 workspaces, `switch_workspace` (gui/src/wm/keys.rs:212); Super+1..4, Ctrl+Alt+arrows | — |
| P1 | Workspace-specific windows | DONE | Per-window `workspace` (wm/window.rs:97); `move_to_workspace`, window menu "Move to Desktop N" | — |
| P1 | Window grouping | DONE | `taskbar_groups` keys on window title (gui/src/wm/layout.rs:48) | Grouping by title, not pid/app id; retitled windows split. |
| P1 | Window previews | MISSING | Taskbar tiles show icons only (gui/src/wm/render.rs dock loop); switcher lists icons | Use cached Surfaces as hover thumbnails. |
| P1 | Session/window restoration | MISSING | No saved apps or geometry in gui/src/desktop_config.rs | Save open apps and geometry to desktop.conf. |
| P1 | Picture-in-picture | MISSING | — | — |
| P1 | Always-on-top | DONE | `topmost` flag (gui/src/wm/window.rs:96); window menu WinTopmost; `paint_order` | — |
| P1 | Per-display window management | MISSING | Single display (see multi-monitor) | Depends on multi-monitor. |

## 2.3 Desktop shell

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Desktop surface | DONE | Wallpaper (live wallpaper) plus right-click menu (gui/src/wm/render.rs; wm/mod.rs `open_desktop_menu`) | No desktop icons. |
| P0 | Main menu / Start menu | DONE | Start button toggles launcher; system menu (gui/src/wm/mod.rs:796-805) | — |
| P0 | Application launcher | DONE | Grid with search, Pinned/Recent rows (gui/src/wm/shell_ext.rs `launcher_layout`) | App list is the hardcoded `DOCK` array (wm/mod.rs:246); no app registry. |
| P0 | Taskbar or dock | DONE | Floating shelf: launcher, system button, desktop dots, app groups (gui/src/wm/render.rs) | — |
| P0 | Running application indicators | DONE | Focus bar / dot / count badge (gui/src/wm/render.rs dock loop) | — |
| P0 | System status area | DONE | Tray: notifications, network, volume, battery-if-present, clock (gui/src/wm/layout.rs; wm/input.rs) | — |
| P0 | Clock and date | DONE | Tray clock and calendar honour 12/24h and UTC offset (gui/src/wm/clock.rs `fmt_clock`) | RTC stays UTC; offset is display-only. |
| P0 | Power menu | PARTIAL | Lock `show_login_overlay` records greeter pid; Log Out calls `sys::logout` (gui/src/wm/mod.rs:813-915) | Log Out and Shut Down kill apps without an unsaved-work prompt. |
| P0 | Desktop context menu | DONE | Terminal, Files, System Monitor, Wallpaper, Display, Dark/Light, Screenshot, Settings (wm/mod.rs `open_desktop_menu`) | — |
| P0 | Application shortcuts | PARTIAL | Launcher grid, pinned row and three desktop-menu entries | No desktop icons and no user-created shortcuts. |
| P0 | Desktop wallpaper | DONE | `DesktopConfig::wallpaper_path` decoded, cover-scaled, reloaded live (gui/src/wm/shell_ext.rs `load_wallpaper`) | — |
| P0 | Basic search | PARTIAL | Launcher filters app titles only (gui/src/wm/layout.rs:94 `launcher_apps`) | No file or settings search. Launcher input ASCII only (wm/input.rs:28). |
| P1 | Pinned applications | DONE | Launcher Pinned row; right-click tile to pin; persisted `DesktopConfig::pinned` (wm/shell_ext.rs) | Dock shows running groups only. |
| P1 | Recent applications | DONE | Launcher Recent row from `note_launch`, `DesktopConfig::recent` (gui/src/wm/shell_ext.rs) | — |
| P1 | Recent documents | MISSING | No recent-files tracking in gui/src or filemanager | — |
| P1 | Favorites | MISSING | No favorites/bookmarks in Files sidebar or shell | — |
| P1 | Notification center | DONE | History, per-item dismiss, Clear all, DND (gui/src/wm/shell_ext.rs `draw_notif_center`) | Capped at 50 (wm/mod.rs:279); no actions; not persisted. |
| P1 | Quick settings panel | DONE | Ethernet, DND, dark mode, screenshot tiles plus volume (gui/src/wm/shell_ext.rs `draw_quick`) | No brightness (no backlight in QEMU). |
| P1 | Workspace switcher | PARTIAL | Desktop dots in shelf (gui/src/wm/render.rs:160-176); Super+N; `draw_ws_toast` | Dots are not clickable; no workspace overview. |
| P1 | Desktop widgets | MISSING | The "Widgets" app is a toolkit showcase window (gui/src/wm/appbuilders.rs) | — |
| P1 | Customizable dock/taskbar | MISSING | Shelf geometry is consts (gui/src/wm/mod.rs:140-156) | — |
| P1 | Universal command launcher | MISSING | Launcher matches app names only (gui/src/wm/layout.rs `launcher_apps`) | Add commands, files and settings to the search. |
| P1 | Activity-based desktop organization | MISSING | — | — |

## 2.4 Input and interaction

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Keyboard event handling | PARTIAL | Keycode down/up plus modifiers `sys_kbd_events` (kernel/syscall/gui.rs:343); WM `feed_key_event` | Clients still receive only text bytes (wsproto KEY); no key-up or keycodes for apps. |
| P0 | Mouse event handling | PARTIAL | Level-state poll (compositor main.rs:355); left, right, middle forwarded (wm/input.rs `forward_aux_button`) | Idle hover moves are not sent to decorated windows (wm/input.rs:597-607). |
| P0 | Pointer movement and buttons | PARTIAL | PS/2 wheel, speed, swap, natural scroll (drivers/mouse.rs); USB HID via xhci.rs | Button state is polled; clicks shorter than one frame are lost. |
| P0 | Keyboard focus management | DONE | Keys go to focused window or launcher (gui/src/wm/keys.rs `feed_bytes`); FOCUS gained/lost | — |
| P0 | Key repeat | DONE | PS/2 typematic `set_typematic` (drivers/keyboard.rs:257); Settings Keyboard tab | — |
| P0 | Keyboard layouts | PARTIAL | Runtime `DynLayout` US/UK/FR/DE/Dvorak/Colemak (drivers/keyboard.rs:431-475); applied from desktop.conf | No Settings picker or CLI; only editable by hand in desktop.conf. |
| P0 | Pointer cursors | PARTIAL | SVG cursors chosen by hover context (gui/src/wm/mod.rs:1278 `cursor_kind`) | Clients cannot request a shape (no I-beam over text). |
| P0 | Drag-and-drop | MISSING | No DnD messages in gui/src/wsproto.rs; no drag code in Files | Needs offer/enter/drop protocol with MIME payload via SHM. |
| P0 | Clipboard copy/paste | PARTIAL | Kernel text clipboard with history (kernel/syscall/clipboard.rs); Notepad full-size paste | Text only. Terminal copies input line only. TextInput paste capped at 4 KiB. |
| P0 | Text selection | PARTIAL | Notepad mouse/Shift selection; TextInput selection (gui/src/widget/text.rs) | Terminal output/scrollback cannot be selected (terminal_view/mod.rs:743). |
| P0 | Shortcut dispatch | DONE | Global shortcuts Alt+Tab, Alt+F4, Super, F11, Print (gui/src/wm/keys.rs `feed_key_event`) | Bindings are hardcoded. |
| P1 | Touchpad gestures | N/A-ENV | PS/2 mouse only. QEMU on macOS gives no gesture-capable touchpad device | — |
| P1 | Touchscreen input | MISSING | Only usb-tablet absolute pointer as mouse (drivers/xhci.rs:867); no virtio-input driver | Add virtio-input/multitouch driver and touch events. |
| P1 | Multi-touch | MISSING | — | Same as touchscreen. |
| P1 | On-screen keyboard | MISSING | — | — |
| P1 | Input method framework | MISSING | No IME/compose; launcher accepts ASCII 0x20-0x7e only (gui/src/wm/input.rs:28) | — |
| P1 | Custom shortcut configuration | MISSING | No shortcut table in gui/src/desktop_config.rs; bindings fixed in wm/keys.rs | — |
| P1 | Accessibility input features | PARTIAL | Ctrl+click as right-click, button swap, repeat delay (gui/src/desktop_config.rs:24-31) | No sticky, slow or mouse keys. |

## 2.5 Native UI toolkit

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | UI layout engine | PARTIAL | `gui/src/widget/basic.rs:188-310` Vertical/Horizontal/Absolute; Absolute drift fixed via cached `rel` rects | No measure/flex/grid constraints, min/max sizing or RTL mirroring in Panel |
| P0 | Component rendering | DONE | `gui/src/widget/mod.rs:130` Widget trait draw/draw_overlay; `gui/src/wm/window.rs` cached surfaces | — |
| P0 | Event handling | DONE | `gui/src/widget/mod.rs:97-115` EventCtx pointer, right-press, wheel; `on_key` byte routing | Widgets get raw VT/UTF-8 bytes; no key-up or modifier-state events |
| P0 | Focus management | DONE | `gui/src/widget/basic.rs:238` Panel focus_step Tab/Shift+Tab; `widget/mod.rs:255` focus rings | No window-level focus chain across nested surfaces; dropdowns not keyboard-operable |
| P0 | Buttons | DONE | `gui/src/widget/basic.rs:40-150` Button, icon variant, primary, hover/press, focus ring | — |
| P0 | Text fields | DONE | `gui/src/widget/text.rs:11` TextInput caret, selection, undo, clipboard, UTF-8, RTL fields | No horizontal scroll for long text; paste buffer 4096 below MAX_CLIP 8192 |
| P0 | Multiline text editors | PARTIAL | Notepad editor is app-local (`gui/notepad/src/main.rs`); no toolkit TextArea widget | Extract Notepad buffer into reusable `TextArea` widget |
| P0 | Labels | DONE | `gui/src/widget/basic.rs:11-37` Label with color/scale, set_text | No wrapping / multi-line labels |
| P0 | Checkboxes and radio buttons | DONE | `gui/src/widget/text.rs:540,606` Checkbox, RadioGroup, Switch; used in Widgets gallery | — |
| P0 | Dropdowns and menus | DONE | `gui/src/widget/pickers.rs:13` Dropdown overlay; `gui/src/wm/menu.rs` ContextMenu | No keyboard navigation in toolkit dropdowns or WM menus |
| P0 | Tabs | PARTIAL | Ad-hoc: Settings sidebar `wm/settings_panel.rs`, Monitor tabs, terminal title-bar `TabInfo` | Add reusable TabView widget |
| P0 | Scrollbars and scroll views | DONE | `gui/src/widget/scrollview.rs:19` clipping ScrollView, wheel + thumb; used in Settings About | Only Settings adopts it; apps hand-roll scrolling |
| P0 | Lists and tables | DONE | `gui/src/widget/list.rs:32` virtualized ListView with columns; used in Settings Wallpaper/Users | No column sorting; Files/Monitor still hand-draw tables |
| P0 | Dialogs | PARTIAL | `gui/src/widget/dialog.rs:43` Dialog new/message exists but no caller; FileDialog in Notepad | Adopt Dialog in apps; add input dialog and WM window-modal support |
| P0 | Tooltips | PARTIAL | `gui/src/widget/tooltip.rs:30` Tooltip hover wrapper exists; never instantiated anywhere | Use tooltips on toolbar/dock buttons |
| P0 | Progress indicators | DONE | `gui/src/widget/progress.rs:19-22` determinate + indeterminate ProgressBar; Settings Storage disk bar | No standalone Spinner widget |
| P0 | Icons and images | DONE | `gui/src/icon.rs`, ImageView `widget/basic.rs:151`; SVG/PNG/JPG/BMP/ICO decoders | — |
| P0 | Responsive layouts | PARTIAL | Notepad/Paint/Preview/Settings/Monitor handle RESIZE (`notepad/src/main.rs:916`); WM clamps stride | Files stays fixed 960x600 (`filemanager/src/ui.rs:15`); no toolkit reflow primitives |
| P0 | Theme tokens | DONE | `gui/src/design.rs` tokens + accent; `wm/palette.rs` dark mode; `widget/mod.rs:56` Theme | Client apps hardcode own palettes; dark mode covers shell + Settings only |
| P1 | Tree views | MISSING | None | TreeView widget (Files sidebar would use it) |
| P1 | Split panes | MISSING | None (Files panes are fixed widths) | Draggable Splitter container |
| P1 | Context menus | PARTIAL | WM desktop/window menus `wm/menu.rs`; right clicks forwarded; Files draws own menus | No wsproto menu request; each client hand-rolls popups |
| P1 | Notifications/toasts | DONE | `gui/src/wm/shell_ext.rs:443` timed toasts; notification center, DND, per-app blocking | — |
| P1 | Date/time pickers | DONE | `gui/src/widget/pickers.rs:107,225` DatePicker calendar, TimePicker steppers | Only used in Widgets gallery |
| P1 | Charts | PARTIAL | App-local `graph`/`sparkline` in `gui/taskmanager/src/main.rs:149-187` | No reusable toolkit chart widget |
| P1 | Animations | DONE | `gui/src/animation.rs` easing; window open/close/minimize; reduce-motion setting | No widget-level transitions |
| P1 | Accessibility semantics | MISSING | No roles/names/tree on Widget trait (`widget/mod.rs:130`) | Add role/label/state accessors and an accessibility tree |
| P1 | RTL layout support | PARTIAL | `gui/src/i18n/mod.rs:72` is_rtl; Settings/greeter mirrored manually; RTL TextInput | Panel Horizontal not mirrored; no direction flag in toolkit layout |

## 2.6 Typography and localization

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Unicode text rendering | PARTIAL | `gui/src/canvas/text.rs:34` non-ASCII shaped path; Noto Sans + Noto Sans Arabic, cmap12 | No Hebrew, CJK, symbol or emoji fonts shipped |
| P0 | Font loading and fallback | DONE | `gui/src/text_layout/mod.rs:43` per-glyph fallback chain loaded lazily process-wide | Chain holds only the Arabic face |
| P0 | Text shaping | DONE | `crates/mikro-font/src/otl.rs` GSUB/GPOS/GDEF; `shape.rs:333` cluster shaping; 24 tests | No Indic or other complex-script shaping |
| P0 | UTF-8 handling | DONE | TextInput UTF-8 accumulation `gui/src/widget/text.rs:411`; Notepad `utf8_complete_len` | Files search pushes raw bytes as chars, breaking non-ASCII queries |
| P0 | Bidirectional text | DONE | `crates/mikro-font/src/bidi.rs:787` UAX#9 reorder_line; used by text_layout | — |
| P0 | Arabic shaping | DONE | `crates/mikro-font/src/shape.rs` joining isol/init/medi/fina, lam-alef; Noto Sans Arabic | — |
| P0 | Font size scaling | PARTIAL | Terminal S/M/L/XL; "Larger text" scoped to Settings (`wm/settings_panel.rs:210`) | System-wide text scale token applied by all apps |
| P1 | Font manager | PARTIAL | `gui/src/text_layout/fonts.rs:85,129` list_fonts/find by family-weight; no callers | Apps still hardcode `NotoSans-Regular.ttf`; adopt `fonts::find` and add font settings UI |
| P1 | Arabic, English and French UI translations | PARTIAL | `gui/src/i18n/strings.rs:164` EN/FR/AR catalog; used by shell, Settings, greeter | Files, Notepad, Paint, Monitor, Terminal etc. remain English literals |
| P1 | Locale-aware formatting | PARTIAL | `gui/src/i18n/format.rs` numbers/dates/digits; only greeter calls `i18n::fmt()` | Taskbar clock and Files dates use hardcoded English formatting |
| P1 | Multilingual input methods | PARTIAL | Runtime layouts US/UK/FR/DE/Dvorak/Colemak/AR `crates/kernel/src/drivers/keyboard.rs:476` | No IME, compose or dead-key support |
| P1 | RTL desktop mirroring | PARTIAL | Greeter and Settings mirror for RTL (`wm/settings_panel.rs:647`) | Dock, tray, launcher and menus remain LTR-only |
| P1 | Text accessibility features | PARTIAL | Larger text (Settings only), reduce motion, dark mode (`desktop_config.rs:35-62`) | High-contrast theme, global text scale |

## 2.7 File manager

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Directory navigation | DONE | `gui/filemanager/src/app.rs:266` navigate; double-click, Enter, Backspace, Ctrl+Up | — |
| P0 | File listing | DONE | `gui/filemanager/src/fsops.rs:137` load_dir readdir+stat, dirs first; wheel scroll | No column sort |
| P0 | File/folder creation | PARTIAL | New Folder via `fsops.rs:213` make_dir, Ctrl+N, toolbar, menu | No New File / empty document action |
| P0 | Copy, move, rename and delete | DONE | `fsops.rs:218-269` rename/copy_tree/remove_tree; cut-paste, confirm dialogs `app.rs:561-662` | — |
| P0 | File properties | PARTIAL | Properties modal `gui/filemanager/src/app.rs:709` size, owner, mode, times | Mode/owner read-only; no editing |
| P0 | File icons and type detection | DONE | `gui/filemanager/src/ui.rs:415` classify + SVG icons; ELF magic check `fsops.rs:117` | Otherwise extension-only; no general magic-byte sniffing |
| P0 | Open with application | DONE | `gui/filemanager/src/app.rs:428` opens text in Notepad, images in Preview, runs ELF | No user-selectable app list beyond "Open with Notepad" |
| P0 | Breadcrumb navigation | DONE | `gui/filemanager/src/ui.rs:198` crumb_at hit-test; clicked in `app.rs:1007` | — |
| P0 | Address/location bar | MISSING | No editable path field; only clickable breadcrumb | TextInput path bar with Enter-to-navigate |
| P0 | File selection | DONE | `filemanager/src/keys.rs` VT KeyParser; multi-select, Shift-range, Ctrl+A `app.rs:372-396` | — |
| P0 | List and grid views | DONE | `gui/filemanager/src/app.rs:821` set_view List/Grid; toolbar + menu toggles | No columns view |
| P0 | Search within directories | DONE | `gui/filemanager/src/app.rs:323` refilter by query; type-to-search, Ctrl+F | Current folder only, ASCII-only query input |
| P0 | Trash | DONE | `gui/filemanager/src/fsops.rs:334` per-user `<home>/.Trash` with restore info, Empty Trash | — |
| P1 | Thumbnails | MISSING | Images get generic picture icon | Decode-and-cache small previews (Preview already decodes) |
| P1 | Favorites and bookmarks | PARTIAL | Hardcoded places list `gui/filemanager/src/app.rs:196-206` | User-editable, persisted bookmarks |
| P1 | Recent files | MISSING | None | Track opens in a recents file |
| P1 | Hidden files toggle | DONE | `gui/filemanager/src/app.rs:809` ToggleHidden; dotfiles filtered in refilter | — |
| P1 | File permissions UI | PARTIAL | Mode string shown read-only `gui/filemanager/src/app.rs:729` | chmod UI using kernel chmod |
| P1 | External drive sidebar | PARTIAL | Static /Volumes, /dev places `gui/filemanager/src/app.rs:205` | Enumerate mounts dynamically from kernel mount table |
| P1 | Archive extraction | MISSING | None | — |
| P1 | Bulk operations | DONE | Multi-select copy/cut/paste/trash/delete over `selected_paths` `app.rs:361` | — |
| P1 | File previews | MISSING | Detail pane shows metadata only | Inline text/image preview in detail pane |
| P1 | Network locations | MISSING | None | — |

## 2.8 System settings

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Settings application | DONE | gui/src/wm/settings_panel.rs:90-104 15 real tabs; single-instance `spawn_app_window` | — |
| P0 | Display settings | PARTIAL | Display tab settings_panel.rs:1274 real fb_info res, idle lock; scale saved only | No mode change; UI scale persisted but never applied |
| P0 | Resolution and scaling | MISSING | No mode-set syscall; `ui_scale` stored in desktop_config.rs:56, read nowhere | virtio-gpu resize syscall; apply ui_scale in toolkit/compositor |
| P0 | Keyboard settings | PARTIAL | Repeat rate/delay tab; `kbd_layout` applied from config desktop_config.rs:280 | No layout picker in Settings (layout only settable by editing desktop.conf) |
| P0 | Mouse settings | DONE | Speed, swap, ctrl-click, double-click, scroll settings_panel.rs:1213,1466 | — |
| P0 | Appearance settings | PARTIAL | Theme tab: accent + light/dark (`wm/palette.rs`); Appearance = terminal theme | No system font choice; UI scale not applied |
| P0 | Wallpaper selection | DONE | Wallpaper tab `refresh_wallpapers`/`apply_wallpaper`; compositor reloads gui/src/wm/shell_ext.rs:758 | — |
| P0 | Date/time settings | PARTIAL | Date & Time tab settings_panel.rs:1294: live clock, 12/24h, UTC offset | Cannot set clock/RTC; fixed offset, no tz database or DST |
| P0 | Language/region settings | PARTIAL | Language tab sets locale (`i18n::set_locale_id`) EN/FR/AR, RTL mirroring | Only shell/greeter/Settings translated; apps and many Settings strings English |
| P0 | Network settings | DONE | eth0 up/down, DHCP/static `refresh_net`/`apply_net_edit` settings_panel.rs:659-745 | — |
| P0 | Storage information | PARTIAL | Storage tab `refresh_storage` statfs(248) disk usage + RAM | Root MikroFS only; mounted FAT/NVMe/virtio volumes not listed |
| P0 | Power controls | PARTIAL | Restart/Shut Down/Sleep in system menu gui/src/wm/mod.rs:801-805 | No Settings power page; Sleep is only a blank overlay |
| P0 | About system | DONE | `open_about` mod.rs:841 real fb_info, sysinfo memory/heap/uptime; Settings About too | — |
| P1 | Sound settings | DONE | Volume, mute, alert/click sounds, test `draw_sound`/`sound_event` settings_panel.rs:930 | — |
| P1 | Bluetooth settings | N/A-ENV | No Bluetooth controller in QEMU config or kernel drivers | — |
| P1 | Notification settings | DONE | Notifications tab: sound, DND, per-app block (`notif_seen`/`notif_muted`) settings_panel.rs:1173 | — |
| P1 | Privacy settings | MISSING | None | — |
| P1 | Default applications | MISSING | Extension→app map hardcoded in gui/filemanager/src/app.rs:449 | Configurable type→app defaults |
| P1 | Startup applications | MISSING | Terminal autostart hardcoded gui/compositor/src/main.rs:349 | Configurable autostart list |
| P1 | Accessibility settings | PARTIAL | Reduce motion global; larger text Settings-only settings_panel.rs:1248 | Global text scale, high contrast, sticky keys |
| P1 | Update settings | MISSING | None | — |
| P1 | Account management | PARTIAL | Users tab lists accounts `refresh_users` settings_panel.rs:530 (read-only) | No add/remove user or GUI password change |

## 2.9 Notifications and quick controls

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | System notification API | DONE | `sys::notify` → `notify_from_pid` gui/src/wm/shell_ext.rs:266 sender pid → name | No urgency/icon fields |
| P0 | Notification display | DONE | Toasts `draw_toasts` shell_ext.rs:443 + notification center | — |
| P0 | Notification dismissal | DONE | Per-item × in center and on toasts; Clear all (shell_ext.rs) | — |
| P0 | Clock/calendar popup | DONE | `draw_panel` gui/src/wm/render.rs:426 clock + month grid with offset | — |
| P0 | Power/shutdown controls | DONE | System menu gui/src/wm/mod.rs:919-920 + greeter main.rs:885 → `sys::power` | No confirm dialog |
| P1 | Notification history | PARTIAL | In-memory 50 max (mod.rs:279); center scrolls `notif_center_scroll` | Not persisted across restart/logout (cleared at logout) |
| P1 | Per-app notification permissions | DONE | `post_notification_ex` checks `notif_muted` shell_ext.rs:286; Settings per-app block | — |
| P1 | Do Not Disturb | DONE | `set_dnd` shell_ext.rs:327; quick settings, center, Settings; suppresses toast+chime | — |
| P1 | Wi-Fi quick control | N/A-ENV | No wireless NIC; quick-settings Ethernet tile shell_ext.rs:613 | Ethernet toggle works; label honestly says Ethernet |
| P1 | Bluetooth quick control | N/A-ENV | No Bluetooth hardware/driver | — |
| P1 | Volume slider | DONE | Tray slider `set_volume_track` gui/src/wm/mod.rs:986 → `sys::set_volume` | — |
| P1 | Brightness slider | N/A-ENV | No backlight in QEMU virtio-gpu | — |
| P1 | Battery indicator | PARTIAL | Presence only via SBST drivers/battery.rs `present`; tray icon layout.rs:127 | No charge level; needs AML interpreter for _BST |
| P1 | Focus mode | MISSING | None | — |
| P1 | Dark/light mode toggle | DONE | `toggle_dark` shell_ext.rs:341, `wm/palette.rs`; quick settings, menu, Settings | External apps keep their own palettes |

## 2.10 Login and session management

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Graphical login screen | DONE | gui/greeter/src/main.rs full-screen greeter, user selector, password field | — |
| P0 | User authentication integration | DONE | greeter/src/main.rs:685 `sys::login`; lockout after 3 fails (:702) | — |
| P0 | Desktop session creation | DONE | gui/compositor/src/main.rs:258-310 waits on `session_info`, loads desktop | — |
| P0 | Lock screen | DONE | `show_login_overlay` records the greeter pid; while it is shown `on_mouse`/`on_aux_button` route all pointer input to it and `feed_key_event` sends every key to it (no shortcuts) — verified in QEMU: hidden dock, launcher, Super, Alt+Tab inert while locked | — |
| P0 | Logout | DONE | Log Out mod.rs:901 → kernel `sys_logout` kernel/syscall/process.rs:438 kills apps, ends session | Kills by /Applications/ ancestry only; no save prompt |
| P0 | Session shutdown | PARTIAL | `sys::power(0)` → kernel/power.rs syncs FS then ACPI S5 | No CLOSEREQ to clients or unsaved-work prompt |
| P0 | Shell restart after crash | PARTIAL | serviced restarts compositor OnFailure limit 8 kernel/serviced.rs:129-135 | Clients other than terminal orphaned; add reconnect protocol |
| P1 | Multi-user switching | MISSING | Single global `USER_MANAGER` session; `sys_login` refuses second user | Per-session kernel state and switch UI |
| P1 | Session restoration | MISSING | None | — |
| P1 | Idle locking | DONE | `idle_tick` gui/src/wm/shell_ext.rs:931, Settings → Display | Inherits lock-screen shelf-click bug |
| P1 | Guest session | DONE | `sys_guest_login` kernel/syscall/gui.rs:690 uid 65534; `guest_wipe` at logout | Runs with the User role (Guest role is read-only) |
| P1 | Login accessibility | PARTIAL | Greeter keyboard nav (arrows/Tab/Enter) greeter/src/main.rs:824; language pill | No text scale, high contrast or screen reader |

## 2.11 Essential desktop utilities

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | Graphical terminal | DONE | gui/terminal/src/main.rs + gui/src/terminal_view VT, scrollback, settings | — |
| P0 | Basic text editor | DONE | gui/notepad/src/main.rs caret, selection, undo, clipboard, Open/Save, UTF-8 input | — |
| P0 | File picker dialogs | PARTIAL | gui/src/filedialog.rs Open/Save used only by Notepad (main.rs:1017) | Paint saves fixed /tmp/painting.bmp (paint/src/main.rs:181); Preview lacks Open |
| P0 | Screenshot utility | DONE | KEY_PRINT keys.rs:376, `request_screenshot` shell_ext.rs:816 → ~/Pictures BMP + toast | No region capture |
| P0 | Task manager | DONE | gui/taskmanager/src/main.rs processes, End Process confirm, services start/stop | — |
| P0 | System monitor | DONE | taskmanager/src/main.rs sortable procs, CPU sparklines, CPU/mem history graphs | — |
| P1 | Image viewer | DONE | gui/preview/src/main.rs zoom, rotate, filmstrip | — |
| P1 | Calculator | DONE | gui/calculator/src/main.rs mouse + keyboard | — |
| P1 | Archive manager | MISSING | None (no tar/zip tool in bin either) | — |
| P1 | Clipboard history | DONE | gui/src/widget/clipboard.rs list; system menu `open_clipboard` mod.rs:880 | — |
| P1 | Disk utility | MISSING | None | — |
| P1 | Help viewer | MISSING | None | — |

## 2.12 Desktop testing and quality

| Pri | Item | Status | Evidence (file:line, ≤15 words) | Gap / next step (≤20 words) |
|---|---|---|---|---|
| P0 | UI component tests | MISSING | Only i18n tests in apps/gui (gui/src/i18n/format.rs, strings.rs); no widget tests | Host-side unit tests for widgets with a headless Canvas |
| P0 | Window management tests | MISSING | None | Unit-test WindowManager grab/raise/resize logic headless |
| P0 | Multi-application stress tests | MISSING | None | Scripted spawn of all apps under QEMU |
| P0 | Input latency tests | MISSING | None | — |
| P0 | Rendering correctness tests | MISSING | No golden images; only shaping unit tests crates/mikro-font/src/shape.rs | Golden-image tests of Canvas primitives/text on host |
| P0 | Compositor crash recovery | PARTIAL | Restart policy exists kernel/serviced.rs:129-135; never tested | Test that kills compositor and checks recovery |
| P0 | Display resolution switching tests | MISSING | No resolution switching exists | — |
| P0 | Keyboard navigation tests | MISSING | None | — |
| P1 | Multi-monitor testing | MISSING | Single framebuffer only | — |
| P1 | High-DPI testing | MISSING | Supersampling exists; ui_scale never applied, no scale tests | — |
| P1 | Accessibility testing | MISSING | — | — |
| P1 | RTL interface testing | PARTIAL | Bidi (14) and RTL shaping/caret tests crates/mikro-font/src/bidi.rs, shape.rs | No UI-level RTL layout tests (greeter/Settings mirroring) |
| P1 | Memory/GPU usage profiling | PARTIAL | System Monitor per-process mem + memory history (taskmanager/src/main.rs) | No profiling tool, allocation tracing, or GPU stats |
| P1 | Long-running desktop stability tests | MISSING | scripts/boot-smoke.sh only checks boot milestones | Extend smoke script to long soak with app churn |

## Bugs found by the audit

IDs are `<audit>-<n>`. Audit A covers 1.1, 1.2 and 1.5; B covers 1.3, 1.4 and 1.6; C covers 1.7 and 1.8; D covers 1.9 to 1.12; E covers 2.1 to 2.4; F covers 2.5 to 2.12.

### Audit A

1. **FIXED (`aa5c92f`)** **interrupts.rs:322-375 / 421-426.** Only 6 exception vectors are installed. Ring 3 can escalate to a double fault and kernel panic in two ways: set EFLAGS.TF with `popfq` (→ #DB), or touch the stack at a non-canonical RSP (→ #SS). Each goes not-present → #NP → #DF. The SYSCALL FMASK (gdt.rs:105, 0x600) also leaves TF set on entry.
2. **FIXED (`aa5c92f`)** **memory/mod.rs:1325-1335 (`protect_user_range`).** `mprotect(PROT_READ|PROT_WRITE)` sets WRITABLE on a COW-shared frame and keeps BIT_10, so writes after fork leak into the parent or child.
3. **FIXED (`aa5c92f`)** **syscall/mem.rs:73-92, 41-66.** `sys_mmap` never calls `add_region`, and the heap VMA is fixed at 64 KiB (elf.rs:975-981). Any syscall given a pointer into mmap'd memory, or brk-grown heap past 64 KiB, fails with EFAULT (copy.rs:85).
4. **FIXED (`320b6fb`)** **smp.rs:441-443.** The RSDT length is read from offset 0 (the "RSDT" signature, ~1.4e9), not offset 4. The scan then reads up to 4 KiB past the table and dereferences garbage u32s as table addresses.
5. **FIXED (`320b6fb`)** **smp.rs:604-630 (`ap_main`).** APs never call `fpu::init()` or `fpu::enable_cpu_protections()`, so they run Ring-3 code without SMEP/SMAP/WP/UMIP and without OSXSAVE.
6. **FIXED (`03ab801`)** **main.rs:382-389.** The panic handler takes `WRITER.lock()` before serial output, without try_lock or cli. A panic while WRITER is held deadlocks with no output. Other CPUs keep running.
7. **FIXED (`3501bf7`)** **memory/mod.rs:142, 318-321.** The frame bitmap covers 4 GiB of *physical address space*. With `-m 4G`, QEMU maps about 1 GiB at 0x1_0000_0000+, and those frames are handed out but silently leaked on free, with no refcount (low severity).
8. **FIXED (`03ab801`)** **main.rs:441-466.** On kernel-heap OOM, the handler kills a process and then sits in hlt forever on the faulting kernel path. Any locks that path held (FILESYSTEM, PROCESS_MANAGER...) are never released, so the system can deadlock.

### Audit B

1. **FIXED (`aa5c92f`)** **A killed sleeping or blocked process leaves a stale pid in the wait queues.** `kernel/process.rs:253` (`terminate`) never removes the pid from `sleep_queue` or `io_wait_queues`. Every blocked syscall sleeps through `SYS_RETRY`, so this is the common case. After the reap, `kernel/process.rs:541` returns the dead pid and `kernel/scheduler.rs:68-75` enqueues it (`unwrap_or(0)`). When `preempt_switch` then picks it, `kernel/interrupts.rs:881` (`None => return`) resumes the current process even though it has already been re-queued as Ready. On SMP another CPU can then dispatch the same process at the same time.
2. **FIXED (`03ab801`)** **`wait()` can never return a child's exit status.** `kernel/scheduler.rs:602,614` call `reap_all_zombies()` after every termination, which removes every zombie whatever its parent. `sys_wait` (`syscall/process.rs:93`) therefore always gets ECHILD. It is also non-blocking: a live child also returns ECHILD.
3. **FIXED (`aa5c92f`)** **The kernel shell `spawn` command can crash the kernel.** It creates a process with cs=0 and rip=0 and enqueues it (`kernel/scheduler.rs:96-101`, `shell/commands/system.rs:59`), and the GUI terminal can run it through `sys_shell_exec`. The timer preempt path at `kernel/interrupts.rs:879-887` writes a cs=0 frame without the cs check that `usermode.rs:194` has, so the iretq faults with a #GP in the kernel and the kernel panics.
4. **OPEN** **GUI clients never reconnect after a compositor restart.** `apps/gui/src/sys.rs:366-382` (`DISPLAY_H`) and `:441-452` (`display_server_pid`) cache the display handle and pid permanently. After serviced restarts the compositor, sends fail with ESRCH and `msgrecv_from_server` drops every message from the new pid.
5. **FIXED (`03ab801`)** **The sandbox CPU limit measures wall-clock time.** `kernel/sandbox.rs:244-246` compares elapsed ticks since sandbox creation instead of the process's `cpu_ticks`, so it kills idle processes.
6. **FIXED (`03ab801`)** **A failed receive loses the message.** `kernel/syscall/ipc.rs:85-91` pops the message before `copy_to_user`, so an EFAULT discards it. A short buffer silently truncates the payload.
7. **FIXED (`03ab801`)** **`handle_grant` can exhaust a service's handle table.** `kernel/syscall/registry.rs:108-119` has no IPC_SEND/ACL check and no rate limit, so any process holding a looked-up endpoint can fill the target's 256 handle slots (DoS).

### Audit C

1. **FIXED (`fa04694`)** **mikrofs.rs:656-660**: The bump allocator has no upper bound and no check against `JOURNAL_START=512` (journal.rs:21), the fsd region or the end of the disk. Space is never reclaimed on delete or rewrite. About 190 KiB of cumulative growth makes file data overwrite the journal, and later the fsd region.
2. **FIXED (`fa04694`)** **mikrofs.rs:688-689**: The file entry is persisted before the superblock (`next_data_sector`). A crash in between leaves a stale allocator, so after reboot new files are allocated over live data.
3. **FIXED (`fa04694`)** **mikrofs.rs:665-684**: When a file does not grow, it is overwritten in place, sector by sector, before the entry update. A crash leaves a torn mix of old and new data. The in-memory entry (size, sector) is also changed before I/O and never rolled back on error.
4. **FIXED (`fa04694`)** **main.rs:112 vs main.rs:140**: MikroFS loads its superblock and file table before `journal::init()` replays the log, so the replayed sectors are not in the RAM copy. Writes before journal init, including `format()`, skip the WAL.
5. **OPEN** **journal.rs:532-548**: `log_kernel_event` writes a seq-0 Nop record with no checksum and does not persist `head`. Recovery then hits "checksum mismatch" and calls `reset_log`, which throws away any committed transactions after it.
6. **OPEN** **journal.rs:277-283**: `reserve_log_sectors` moves `tail` one sector at a time when the log wraps, so `tail` can land on a payload sector. Recovery then misreads that payload as a header and resets the log.
7. **FIXED (`fa04694`)** **ata.rs:136-137**: IDENTIFY is skipped and capacity is hard-coded to 32768 sectors (16 MiB), but hdd.img is 64 MiB. Addressing is LBA28 only.
8. **FIXED (`fa04694`)** **ata.rs:319-327**: After `WRITE SECTORS` and `FLUSH CACHE` the driver waits only for BSY to clear. It never checks ERR or DF, so failed writes and flushes report success.
9. **OPEN** **syscall/fs.rs:446**: The VFS content is updated before `sync_content_to_disk` (fs.rs:453). On EIO, RAM and disk disagree, and quota accounting is skipped.
10. **OPEN** **syscall/fs.rs:824-842 and 1024-1026**: fsd-served trees (`/Library`, `/Developer`, `/Recovery`, `/fsd`) skip `sandbox_check` and all uid/mode checks. FSD2 inodes have no owner or mode. Unlink is routed to fsd before the sandbox check.
11. **FIXED (`fa04694`)** **apps/bin/src/bin/fsd.rs:351-358 with :237**: `alloc_block` loops over `data_blocks` (about 16302), but the bitmap is a single 512-byte sector (4096 bits). Once 2 MiB is used, `bitmap[b/8]` indexes out of bounds and fsd panics.
12. **OPEN** **apps/bin/src/bin/fsd.rs:184-186 and :492-520**: `write_raw` ignores the `blk_write` result. If ENOSPC or a full transaction buffer hits partway through a write, blocks and extents already allocated in memory are leaked and never committed.
13. **FIXED (`d553764`)** **servers/filesystem.rs:382-398 and 930-935**: `detect_disks` invents "1GB/2GB" disks, and `mount()` inserts a fake `MOUNTED.txt` and `data/`. The mount is fiction.
14. **OPEN** **syscall/persist.rs:24-34 with fs.rs:440**: The comment says `/tmp` is ephemeral, but `is_persistent_path("/tmp/x")` is true. Temp files are persisted and use up slots in the 64-entry MikroFS table and the 190 KiB data area.

### Audit D

1. **FIXED (`03ab801`)** `crates/kernel/src/drivers/network.rs:2419` and `:2907`: traffic to 127.0.0.1 or to our own IP is never handled locally. TCP connect and UDP send to 127.0.0.1 go out the wire to the default gateway, so loopback sockets can't work.
2. **FIXED (`03ab801`)** `crates/kernel/src/drivers/network.rs:1351` and `:1536`: pinging 127.0.0.1 or our own address returns a made-up 0 ms reply without sending anything. The output looks like a real ping.
3. **FIXED (`03ab801`)** `crates/kernel/src/drivers/network.rs:138-152`: `parse_validated` doesn't reject IP fragments (MF or offset ≠ 0). A non-first fragment's payload is parsed as a UDP/TCP/ICMP header, and only the L4 checksum stops it.
4. **FIXED (`4f03679`)** `crates/kernel/src/servers/encrypt.rs:202-203` (and the decrypt function): the cipher labelled "AES-256-XTS" uses only `key[..16]` with AES-128, so the effective cipher is AES-128-XTS. The S-box is table-based (`SBOX` lookups), so the header's "constant-time" claim at :11 is false.
5. **FIXED (`320b6fb`)** `crates/kernel/src/kernel/aslr.rs:169`: the KASLR offset is random but never applied to the kernel mapping. It is logged as if it were in force, and `kernel_virt()` (aslr.rs:189) would return wrong addresses if anyone called it.
6. **OPEN** `crates/kernel/src/kernel/aslr.rs:204-228`: `aslr_load_base`, `aslr_mmap_base` and `aslr_stack_top` are dead code. The real stack slide (elf.rs:770) has only 8 bits of entropy.
7. **FIXED (`320b6fb`)** `crates/kernel/src/kernel/canary.rs:4-21`: stack canaries are documented and `__stack_chk_guard` is seeded, but no build sets `-Z stack-protector`, so no checks are ever emitted.
8. **OPEN** `crates/kernel/src/kernel/syscall/net.rs:252-271`: listen/accept are exposed, but no inbound SYN handling exists, so `accept` always returns EAGAIN. The kernel-shell `nc -l` (shell/commands/network.rs:67) reports that it is listening while it isn't.
9. **FIXED (`03ab801`)** `crates/kernel/src/kernel/syscall/process.rs:135`: `sys_kill` ignores `_signal`, so every signal kills the process.
10. **OPEN** `crates/kernel/src/shell/commands/execution.rs:74`: `fg` only prints "not yet implemented".
11. **FIXED (`9520d98`)** `scripts/boot-smoke.sh:32-40`: always exits 0. It only greps for milestones, so it can't fail a regression.

### Audit E

1. **FIXED (`09715f3`)** **`src/wm/mod.rs:64-70` and `src/wm/external.rs:196`: resizing or maximizing a client window skews its content.** `ExternalContent::set_content_size` clamps `h` to `cap/stride` but never clamps `w` to `stride`. Every client except the terminal registers `stride = W` (for example notepad/src/main.rs:657,669) and ignores RESIZE (only terminal/src/main.rs:365 handles it). When Notepad, Paint, Preview, Files, Task Manager or Settings is resized wider or maximized, each blitted row runs into the next row's pixels, and the area below `H` is never drawn. Only Calculator is marked `fixed_size`.
2. **FIXED (`5861e69`)** **`src/wm/mod.rs:758`: Lock Screen and Log Out don't actually lock.** They call `sys::spawn("/System/greeter")` and discard the pid, so `login_pid` is stale. The new greeter fails the `sender == self.login_pid` check (external.rs:135), and its "Login" window opens as an ordinary decorated window that can be minimized, moved or closed. Log Out also never ends the kernel session, so the apps keep running.
3. **FIXED (`09715f3`)** **`src/wm/layout.rs:48`: the taskbar groups windows by accent colour.** Paint and Task Manager both use `0xE0584F` (mod.rs:256,261), so their windows merge into one tile showing the first one's icon. The About and Clipboard windows (`design::color::ACCENT`) can merge in the same way.
4. **FIXED (`09715f3`)** **`notepad/src/main.rs:383-389` and `src/widget/text.rs:221-228`: paste fails on large clips.** The paste buffers (4096 and 1024 bytes) are smaller than the kernel's `MAX_CLIP` of 8192. A larger clip is silently truncated. If the cut lands inside a multi-byte UTF-8 character, `from_utf8` fails and the whole paste is dropped.
5. **FIXED (`09715f3`)** **`src/wm/input.rs:222-240,524`: client apps never see right or middle clicks.** Every right-press over a window is taken by the WM window menu, and the forwarded `buttons` field is always `left_down ? 1 : 0`.
6. **FIXED (`721ade1`)** **`src/wm/mod.rs:726-727`: "About This Device" shows fixed text.** It always says "Memory 4 GiB" and "Graphics 1024 x 768" instead of querying the system. The Settings About tab does query it.

### Audit F

1. **FIXED (`5861e69`)** `apps/gui/src/wm/mod.rs:757-758`: Lock Screen and Log Out respawn the greeter without calling `set_login_pid`. `wm/external.rs:135` then refuses it the borderless overlay, so the "lock screen" opens as an ordinary chromed window. The dock and other windows stay usable, so the lock can be bypassed. Log Out also never ends the session.
2. **FIXED (`09715f3`)** `apps/gui/filemanager/src/main.rs:702-713`: arrow-key navigation can never fire. The compositor sends one key byte per KEY message (`compositor/src/main.rs:342-346` → `wm/mod.rs:1086`), but this code looks for `ESC [ A` inside a single message.
3. **FIXED (`09715f3`)** `apps/gui/src/widget/basic.rs:205-211`: `Layout::Absolute` adds the panel origin to each child's current bounds on every `set_bounds`. `wm/window.rs:354` calls `set_bounds` on every surface re-render, so children drift further each redraw. This hits the Widgets gallery.
4. **FIXED (`721ade1`)** `apps/gui/src/wm/render.rs:573`: notification body is drawn without truncation or wrapping. Bodies of up to 160 bytes overflow the 320px flyout card.
5. **FIXED (`721ade1`)** `apps/gui/src/wm/mod.rs:726-727`: "About This Device" shows hardcoded "Memory 4 GiB" and "Graphics 1024 x 768" (fabricated data). The Settings About tab reads the real `fb_info` instead.
6. **FIXED (`09715f3`)** `apps/gui/filemanager/src/main.rs:247`: the sidebar "Trash" entry just navigates to `/tmp`, which is misleading. Home is also hardcoded to `/Users/user` (`:241`) and ignores the logged-in user.
7. **FIXED (`09715f3`)** `apps/gui/src/widget/text.rs:443`: TextInput drops every non-ASCII byte. The kernel encodes keys as UTF-8 (`crates/kernel/src/drivers/keyboard.rs:75-88`), so typing non-ASCII text is impossible.

## Recommended next work (per audit)

Historical: these are the original audit recommendations, many now done. See "Remaining work, prioritised" for the current list.

### Audit A

1. **(S)** Populate every exception vector (#DB, #NMI, #NM, #TS, #NP, #SS, #AC, #XM, #MF, #MC...). Route user-mode faults to `finish_user_fault`. Add TF (0x100) to the SYSCALL FMASK. This fixes the user-triggerable kernel panic.
2. **(S)** Register mmap/brk/SHM ranges as VMAs (add_region; grow the heap region in sys_brk; remove on munmap). This makes mmap'd memory usable from syscalls.
3. **(S)** Fix mprotect on COW pages: never set WRITABLE on a BIT_10 leaf; break COW first, or keep it RO+COW.
4. **(S)** In `ap_main`, call `fpu::init()` and `enable_cpu_protections()`. In the same change, fix the RSDT length offset and add XSDT/checksum validation. Add `-smp 2` to the boot-smoke test.
5. **(S)** Harden the panic path: cli, write to serial first (force-unlock or try_lock), halt other CPUs via IPI, then try the console.
6. **(M)** Safe shutdown: stop services, sync fsd/journal, then power off via FADT PM1a S5 with the QEMU ports as fallback. Make shell `halt` power off.
7. **(M)** Blocking sync: a generic kernel WaitQueue plus a futex syscall. Build a sleeping Mutex, Semaphore and CondVar on it, and replace the SYS_RETRY 1-tick polling.
8. **(M→L)** Timers/interrupts: IO-APIC routing, LAPIC timer calibrated against the PIT, and a TSC high-res clock with one-shot timers. Later, migrate to bootloader 0.11 for UEFI and a kernel cmdline (L).

### Audit B

1. **Fix the scheduler queue hygiene (S).** Scrub `sleep_queue` and `io_wait_queues` in `terminate`. Ignore missing or Terminated pids in `enqueue_ready` and `on_timer_tick`. Reject cs=0 processes in `preempt_switch` and drop the kernel-task `spawn`.
2. **Fix wait/zombie semantics (S).** Reap only orphans (parent dead or parent is init). Make `wait` block through SYS_RETRY until a child exits. Return ECHILD only when the caller has no children.
3. **Make GUI clients reconnect after a restart (S).** On ESRCH or EPERM, clear `DISPLAY_H` and the cached pid and re-run `svc_lookup`. Have the compositor broadcast or re-register so clients re-send REGISTER.
4. **Add synchronous IPC call/reply (M).** Add `msg_call(handle, req, reply_buf, timeout)` with a kernel reply slot and a deadline, and reuse the fsd slot logic. Give the fsd RPC a timeout too.
5. **Add a kernel log ring and a read syscall/logd (S/M).** Keep a ring buffer behind `serial_println`, add `SYS_LOG_READ`, and write a small logd that persists to /var/log.
6. **Add service ordering and readiness (M).** Add `after`/`requires` to ServiceRecord, a `svc_ready` notification, start in topological order, and reset restart_count after a stable uptime.
7. **Add user-mode threads (L).** Split the PCB into a process plus a TCB (shared PML4, per-thread context and kernel stack), add `thread_create`/`thread_exit`/`gettid`, and schedule threads instead of pids.
8. **Add a priority syscall with aging (S).** Add `setpriority` (gated for High/Critical) plus simple aging so Low processes cannot be starved.

### Audit C

1. **(S) ATA correctness.** Issue IDENTIFY for the real capacity, add LBA48, check ERR/DF after write and flush, and do an SRST retry on timeout. This fixes bugs 7 and 8.
2. **(S) MikroFS safety bounds and ordering.**
   - Cap allocation below `JOURNAL_START` and the fsd base, or move the journal.
   - Init the journal before MikroFS.
   - Write the superblock before or with the entry.
   - Roll back in-memory state on error, and fix the VFS-before-disk order.

   This fixes bugs 1, 2, 4 and 9.
3. **(S) Close the fsd permission and sandbox bypass.** Call `sandbox_check` and DAC before fsd RPCs, and fix the fsd bitmap out-of-bounds. This fixes bugs 10 and 11.
4. **(M) Real crash consistency.** Use one multi-sector journal transaction per file write (copy-on-write data, then commit the entry and superblock), fix the tail and kernel-event handling, and add a free-space bitmap. This fixes bugs 3, 5 and 6.
5. **(M) Generic PCI enumerator, IOAPIC and MADT ISO routing.** This is the foundation every new driver (AHCI, NVMe, xHCI, virtio-blk) needs.
6. **(M) BlockDevice trait plus GPT parsing, then virtio-blk or AHCI.** This gives a real disk path that does not rely on IDE PIO.
7. **(M) Real VFS mount layer.** Add a FileSystem trait, mount real devices (MikroFS, FSD2, later FAT), and remove the fake disks.
8. **(L) xHCI, USB enumeration and HID keyboard/mouse.** These are the largest P0 gaps, all implementable on QEMU qemu-xhci with usb-kbd/usb-mouse. Add NVMe and a read-only FAT32 reader afterwards.

### Audit D

1. **S** – Make `boot-smoke.sh` assert milestones (e.g. "Network ready", greeter/compositor up, no "panic|PAGE FAULT") and exit non-zero on failure. Wire `test_mode` exit code 33 as a pass.
2. **S** – Add a CI pipeline (GitHub Actions on Linux with QEMU TCG). Build the kernel and the apps/gui workspace, then run `test_mode` and the smoke script.
3. **S** – Add `scripts/debug.sh` (qemu `-s -S` plus gdb loading the kernel ELF) and document it. While there, force frame pointers and print an RBP-walk backtrace in the panic handler.
4. **M** – Real loopback: in the TX paths, short-circuit packets for 127/8 and our own IP into the RX demux. Then remove the faked ping replies.
5. **M** – Pipes and redirection: add pipe and dup2 syscalls, inherit fds 0-2 on spawn/term_spawn, and parse `|`, `>`, `>>`, `<` in the kernel shell and the terminal launcher.
6. **M** – Secure RNG: replace xoshiro with a ChaCha20 DRBG that reseeds from RDSEED, and expose a `getrandom` syscall.
7. **M** – Network configuration CLI plus routing: let `ifconfig` set a static IP/mask/gw/DNS (kernel op 4 exists), add `route add/del`, and make next-hop selection consult the route table.
8. **L** – TCP server side: SYN_RCVD and an accept queue so `listen`/`accept` work. Fix the IPv4 fragment drop and add an ICMP echo responder.

### Audit E

1. **(S)** Fix bug 1 right away: clamp content `w` to `stride`, and mark clients that don't handle RESIZE as `fixed_size`. **(M)** Then implement RESIZE in each client by re-creating the SHM at the new size and re-registering it.
2. **(S)** Fix the lock screen: record the pid of the re-spawned greeter as `login_pid`. **(M)** Add a real logout syscall that ends the session and closes the user's clients.
3. **(S)** Group taskbar windows by app identity (title or pid) instead of accent colour.
4. **(M)** Add a keycode event path: a kernel queue of `{keycode, modifiers, down/up}` events alongside the byte stream. Use it in the WM for Alt+Tab with a switcher overlay, Alt+F4 and a Super key that opens the launcher. This also enables global shortcut dispatch.
5. **(S–M)** Keyboard layouts: make the pc-keyboard layout runtime-selectable (Us104, Uk105, De105, Azerty, Dvorak) through a syscall plus a Settings → Keyboard picker that is saved in desktop.conf.
6. **(S–M)** Mouse fixes: queue button press/release edges in the kernel so quick clicks aren't lost, forward right and middle buttons to clients, and open the WM window menu only from the title bar.
7. **(M)** Fullscreen: add a protocol request plus a WM state that removes the chrome, covers the whole screen and hides the shelf.
8. **(M)** Display mode selection: virtio-gpu GET_DISPLAY_INFO with re-creation of the resource and scanout, a mode syscall, and compositor and wallpaper re-layout. Hardcoded 1024×768 assumptions (`DEFAULT_W/H`, About) need to be removed. Drag-and-drop **(L)** comes after these.

### Audit F

1. **Fix the lock screen and logout (S).** Call `set_login_pid` on respawn, put the greeter at the top of the z-order and block shell input while it is up. Make Log Out kill session clients and call kernel logout.
2. **Fix the Files arrow keys and `Layout::Absolute` drift (S).** Use a VT state machine across messages, and store original child offsets.
3. **File operations in Files (M).** Add mkdir/rename/unlink/copy syscall wrappers. Then add New Folder, Rename, Delete with confirm, and Open-with by extension (spawn with a path argument). Wire the existing decorative detail-pane buttons and search field.
4. **Notifications (S).** Add a transient toast on push, per-item dismiss, clip the body text, and record the sender pid.
5. **Toolkit gaps (M).** Add ScrollView, List/Table, a generic message/confirm Dialog, Tooltip, ProgressBar and Tab-key focus traversal, then use them in the apps.
6. **Settings gaps (M).** Add wallpaper picker, Date/Time (needs an RTC-set syscall), Storage info and a real About. Display/resolution needs a virtio-gpu mode-set syscall (L).
7. **Unicode input and fonts (M).** Accept UTF-8 in TextInput and Notepad, add a font fallback chain, ship Noto Sans Arabic, and parse cmap format 12. Arabic shaping and bidi come after this (L).
8. **Desktop test harness (M).** Host-side unit and golden-image tests for Canvas, widgets and WindowManager, plus a QEMU soak/stress script built on `boot-smoke.sh`.

## New issues found in the re-audit

1. **OPEN** `apps/gui/src/wm/input.rs:383-385`: the shelf band is hit-tested before any window and without a lock/login check. While the greeter is up (lock screen, idle lock, pre-login), clicks on the hidden shelf still open the launcher and system menu, so apps can be spawned and Log Out/Shut Down triggered behind the lock.
2. **OPEN** Page-table management: munmap/mprotect flush only the local TLB. Now that threads exist, sibling threads on other CPUs can keep stale translations to freed frames (the targeted shootdown is used only after COW breaks).
3. **OPEN** `apps/gui/src/widget/text.rs`: the TextInput paste buffer is 4 KiB, below the kernel's 8 KiB `MAX_CLIP`, so larger pastes are still truncated (leftover from E-4).
4. **OPEN** `kill` binary always sends signal 9, although `sys_kill` now honours SIGTERM/SIGINT/SIGHUP.

## Remaining work, prioritised

Every P0 item that is not DONE (93 items, plus the N/A-ENV "GPU acceleration"), grouped by estimated effort.

### S (hours to a day)

- 2.10 Lock screen: block shelf/launcher/system-menu hit-testing while `lock_active()` or not logged in.
- 1.2 Page-table management: use the targeted TLB shootdown on munmap/mprotect for multi-threaded address spaces.
- 1.2 Guard pages: call `enforce_guard_page`; add unmapped guard pages below per-CPU kernel stacks.
- 1.2 Shared memory: register SHM attachments as VMAs; shoot down remote TLBs on detach.
- 1.3 Thread priorities: add setpriority/nice syscall (gated above Normal) plus aging.
- 1.4 Timeout handling: give the fsd RPC a deadline (reuse msg_call timeout logic).
- 1.4 Synchronous message passing: move one real client/server pair (e.g. fsd or a service) onto msg_call/msg_reply.
- 1.7 File permissions: run sandbox_check and DAC before fsd RPCs (C-10); store owner/mode in FSD2 inodes.
- 1.7 Storage error handling: write disk before VFS and roll back on EIO (C-9); SRST retry on ATA timeout.
- 1.7 Crash-consistent writes: propagate fsd `write_raw` errors and free partial allocations (C-12); fix C-5/C-6.
- 1.8 Serial console: enable COM1 RX IRQ4 and attach a login TTY.
- 1.11 Environment variables: pass envp on spawn/term_spawn_ex and add getenv in libmikro.
- 1.12 Crash dump generation: write the crash block to a reserved sector; print it on next boot.
- 1.12 Symbolized stack traces: embed a symbol table and symbolize kernel backtraces in the panic handler.
- 1.1 Kernel command-line parameters: accept a cmdline from boot.conf override or the bootloader once migrated.
- 1.1 Safe shutdown and reboot: send SIGTERM to processes and stop services before sync and S5.
- 1.6 Logging service: small logd that drains klog_read into /var/log with rotation.
- 1.6 Service startup ordering: `after`/`requires` fields plus a readiness notification; start in topological order.
- 2.2 Window placement rules: center new windows; remember per-app geometry in desktop.conf.
- 2.2 Move and resize windows: make Files re-layout on RESIZE; add top-edge resize.
- 2.3 Power menu / 2.10 Session shutdown: send CLOSEREQ to clients and wait (save prompt) before Log Out/Shut Down.
- 2.3 Basic search: accept UTF-8 in the launcher; search Settings pages.
- 2.3 Application shortcuts: desktop icons or user-pinned shortcuts from the launcher.
- 2.4 Keyboard layouts / 2.8 Keyboard settings: Settings → Keyboard layout picker over syscalls 245/246.
- 2.4 Pointer movement and buttons: queue button edges in the kernel so short clicks are not lost.
- 2.4 Mouse event handling: forward hover moves to decorated client windows.
- 2.4 Clipboard copy/paste: raise TextInput paste buffer to MAX_CLIP; copy terminal output.
- 2.5 Tooltips: use the Tooltip widget on dock, toolbar and title-bar buttons.
- 2.5 Dialogs: adopt the Dialog widget in apps (confirm/message/input).
- 2.5 Tabs: extract a reusable TabView widget from Settings.
- 2.7 File/folder creation: New File action in Files.
- 2.7 File properties: editable mode (chmod) and owner in the properties dialog.
- 2.7 Address/location bar: editable path TextInput with Enter-to-navigate.
- 2.8 Date/time settings: set the clock/RTC from Settings (SetTime syscall exists).
- 2.8 Storage information: list mounted FAT/NVMe/virtio volumes via statfs.
- 2.8 Power controls: Settings power page; real idle Sleep (blank + low-power HLT).
- 2.11 File picker dialogs: use the Save dialog in Paint and Open in Preview.
- 2.12 Compositor crash recovery: test that kills the compositor and checks recovery (after B-4).
- 2.12 Keyboard navigation tests: scripted key sequences against greeter/Settings/Files under QEMU.

### M (days)

- 1.1 APIC interrupt controller support / 1.8 Interrupt routing: program the IO-APIC from MADT ISOs; then MSI/MSI-X.
- 1.8 Hardware timers / 1.5 High-resolution timers: calibrate LAPIC/TSC against PIT/HPET; one-shot timers with a timer heap.
- 1.5 Wait queues: generic kernel WaitQueue; replace SYS_RETRY polling in blocking syscalls.
- 1.5 SMP-safe scheduling: per-CPU run queues, `-smp` in default run args and CI, SMP stress test.
- 1.3 Process creation and termination: in-place exec (same pid) and exec from fsd paths.
- 1.4 IPC endpoint abstraction: multiple badged ports per process.
- 1.4 Handle/capability passing: carry handles inside messages.
- 2.10 Shell restart after crash: GUI clients reconnect on ESRCH and re-REGISTER after a compositor restart (fixes B-4).
- 1.6 Init/service manager: Ring-3 init/serviced with unit files.
- 1.6 Device manager: register PCI drivers with the framework; raise hotplug events from xHCI/PCI.
- 1.7 Block device abstraction: route MikroFS, journal and fsd through BlockDevice.
- 1.7 Native filesystem read/write: raise the 64-entry table, LBA48 addressing.
- 1.7 Mount and unmount: writable mounts, stream instead of copying volumes into RAM.
- 1.8 PCI/PCIe enumeration: ECAM via MCFG; move rtl8139/ac97/virtio-gpu onto the shared enumerator.
- 1.8 USB host controller (xHCI) / USB device enumeration: interrupt-driven event ring, hub driver, port-change hot-plug.
- 1.9 Socket API: AF_UNIX, sendto/recvfrom, multi-fd poll/select, setsockopt.
- 1.10 Secure credential storage foundation: per-user keychain key derived from the login password, AEAD.
- 2.1 VSync/frame presentation: pace presents on the virtio-gpu flush fence.
- 2.2 Multi-window application support / Modal dialogs: transient-for in REGISTER; WM-level modal blocking.
- 2.4 Keyboard event handling: keycode/key-up events to clients in wsproto.
- 2.4 Pointer cursors: client cursor-shape request message.
- 2.4 Text selection: selectable terminal scrollback.
- 2.5 UI layout engine / Responsive layouts: measure pass with min/max and flex; reflow on RESIZE.
- 2.5 Multiline text editors: extract a reusable TextArea widget from Notepad.
- 2.6 Unicode text rendering: ship Hebrew, symbol and CJK/emoji fallback fonts.
- 2.6 Font size scaling / 2.8 Appearance settings: system-wide text scale token honoured by all apps.
- 2.8 Language/region settings: translate the remaining apps and Settings strings.
- 2.12 UI component tests / Window management tests / Rendering correctness tests: host-side headless Canvas, widget and WM tests with golden images.
- 2.12 Multi-application stress tests / Input latency tests: QEMU scripts that spawn all apps and time injected input (QMP).

### L (weeks)

- 1.1 UEFI bootloader: migrate to bootloader 0.11 or Limine, boot under OVMF (see docs/uefi_plan.md); unlocks a real cmdline and KASLR.
- 1.2 Kernel/user isolation / 1.10 Kernel address-space protections: KPTI and applied KASLR.
- 1.8 ACPI integration: MCFG and an AML interpreter (proper S5, battery `_BST`).
- 1.7 Virtual filesystem interface: vnode/FileSystem trait with per-mount ops; stop caching whole files in RAM.
- 1.9 IPv4: fragmentation and reassembly.
- 2.1 Display mode selection / 2.8 Display settings / Resolution and scaling / 2.12 Display resolution switching tests: virtio-gpu GET_DISPLAY_INFO + mode-set syscall, compositor re-layout, apply `ui_scale`, then tests.
- 2.4 Drag-and-drop: offer/enter/drop protocol with SHM payloads, Files as source and target.
- 2.1 GPU acceleration on target hardware: N/A-ENV under TCG (would need virgl/venus on a KVM host).
