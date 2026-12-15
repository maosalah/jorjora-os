# Testing MikroOS

This page lists the automated test suites, how to run each one, and what
CI runs. Kernel debugging (crash dumps, symbolizing, gdb) is covered in
[debugging.md](debugging.md).

| Suite | Where | Needs | Time | CI |
|---|---|---|---|---|
| Pure-crate unit tests | `crates/mikro-{abi,audio,image,font,crypto}` | host cargo | < 1 min | yes |
| Host GUI tests (canvas goldens, widgets) | `tests/gui-host`, `scripts/host-gui-tests.sh` | host cargo | ~1 min cold, < 1 s warm | yes (`host-gui-tests` job) |
| Boot smoke | `scripts/boot-smoke.sh` | bootimage + QEMU | 1–8 min | yes |
| Desktop scenarios | `tests/desktop/` | bootimage + QEMU | ~1–2 min per scenario | the reduced `ci` suite |
| Concurrency stress (SMP) | `tests/stress/test_concurrency.py` | bootimage + QEMU | 5–15 min | no (manual / nightly) |
| Driver fault injection | `tests/stress/test_fault_injection.py` | bootimage + QEMU | ~6 min | no |
| Soak | `tests/soak/soak.py` | bootimage + QEMU | N minutes | no |

Every QEMU-based test boots a **scratch copy** of the bootimage with a
**blank 64 MiB data disk** in its own work directory. The OS formats the disk
on first boot, and the greeter then runs the first-boot "create a password"
flow. The repository's `hdd.img` and any running QEMU are never touched.

## Host GUI tests (`tests/gui-host`)

```
scripts/host-gui-tests.sh                    # run everything
scripts/host-gui-tests.sh --test widgets     # one test binary
UPDATE_GOLDENS=1 scripts/host-gui-tests.sh   # regenerate goldens after an intended change
OUT=/tmp/diffs scripts/host-gui-tests.sh     # where failing renders + diff images go
```

`tests/gui-host` is a standalone crate with its own `[workspace]`, so it is
not part of the OS build. It compiles the real, unmodified GUI sources with
`#[path]` includes: `apps/gui/src/{canvas,widget,design,text_layout,surface,icon,i18n,desktop_config,wsproto}`.
It links them against `mikro-font`, `mikro-image` and `mikro-abi`, and
replaces `crate::sys` with a host shim (`src/sys.rs`):

- `mem_commit` zeroes memory.
- The clipboard is in memory.
- `read_file_all` maps `/etc/system/assets/...` to `apps/gui/assets/...`.
- The framebuffer calls go nowhere.

`libmikro` itself cannot be used on the host because it contains x86
`syscall` inline asm.

The script runs cargo from a temporary directory because the repo-root
`.cargo/config.toml` forces the bare-metal target and `build-std`, and cargo
reads its config from the current directory.

- **Goldens** (`tests/canvas_golden.rs`, binary PPMs in `goldens/`) cover:
  - rects and rounded rects, AA circles and lines, alpha blending, nested clipping
  - soft shadows, TTF text (NotoSans-Regular) and bitmap text
  - present paths (`fb_present`, mapped surface with stride, `present_diff`)

  A pixel counts as different if any channel differs by more than 2. A golden
  may have at most 0.5 % differing pixels; text allows a delta of 4 and 1 %,
  to absorb f32 anti-aliasing differences between macOS arm64 and Linux x86_64.
- **Widgets** (`tests/widgets.rs`, `tests/toolkit.rs`) check event→state:
  - Button: click, release outside, keyboard activation
  - Switch, Checkbox, RadioGroup, Dropdown
  - Slider: drag and clamp
  - TextInput: typing, caret keys, UTF-8, select-all/undo, clipboard copy/cut/paste, password mask, click-to-caret
  - Panel: Tab focus
  - a draw smoke test of every widget, with and without a font

## The QEMU harness (`scripts/qemu_harness.py`)

The harness uses only the Python 3 standard library. `MikroVM`:

- **Boot**: starts QEMU on the same device set as `boot-smoke.sh`, with a QMP
  socket and the serial port written to a file in the work directory. The
  socket path is relative (`q.sock`) because macOS limits unix socket paths
  to 104 bytes.
- **Input**: injects keys with `send-key` (`vm.key("alt-tab")`,
  `vm.type_text("ls\n")`). The pointer is an absolute `usb-tablet`
  (`input-send-event` abs axes), so `vm.click(x, y)` and `vm.drag(...)` land
  on exact pixels.
- **Clicks**: each button press is held for `MIKRO_CLICK_HOLD` (0.3 s). The
  compositor samples button *levels* once per frame, so a shorter press can
  be missed (see the flakiness note below).
- **Screen**: takes screendumps (PPM) into an `Image` with pixel, mean, diff
  and bbox helpers. `wait_screen_change` and `wait_screen_stable` poll
  screendumps.
- **Serial**: `wait_serial(regex, since=mark)` polls the serial log. Every wait
  also fails fast on a kernel crash marker (the same regex as
  `boot-smoke.sh`) or a QEMU exit.
- **Login**: `vm.login()` clicks the root avatar (or presses Enter with
  `method="keyboard"`) and types the password until `[greeter] ... login ok`
  appears. On a blank disk that means three submissions: the first returns
  SETUP_REQUIRED, then the password is entered and confirmed.
  `vm.wait_desktop()` boots, logs in and waits for the auto-spawned
  terminal.

Manual use:

```
python3 scripts/qemu_harness.py --hold 600   # boot, log in, keep the VM up 10 min
```

Environment variables:

| Variable | Default | Meaning |
|---|---|---|
| `MIKRO_IMG` | `target/x86_64-unknown-none/debug/bootimage-mikro_os.bin` | bootimage |
| `MIKRO_TEST_DIR` | `$TMPDIR/mikro-tests` | parent directory for per-VM work directories |
| `MIKRO_ACCEL` | `tcg,thread=multi,tb-size=1024` | `kvm` on Linux with `/dev/kvm` |
| `MIKRO_MEM`, `MIKRO_SMP` | `4G`, `1` | guest RAM and vCPUs |
| `MIKRO_TIME_SCALE` | `1.0` | multiplies every timeout (CI uses 3 without KVM) |
| `MIKRO_PASSWORD` | `secret1` | first-boot password |
| `MIKRO_KEEP` | unset | `1` keeps the work directory even on PASS |
| `MIKRO_CLICK_HOLD` | `0.3` | seconds a mouse button is held per click |
| `MIKRO_ONLY` | unset | run only scenarios whose names contain one of these comma-separated strings |
| `MIKRO_JUNIT` | unset | write a JUnit XML report of the results |
| `MIKRO_STRICT` | unset | `1` counts XFAIL (documented product gaps) as failures |

On failure the work directory (`serial.log`, `shotNNN-<label>.ppm`, a
`failure` screendump, `qemu.stderr`) is kept, and its path is printed.

## Desktop scenarios (`tests/desktop/`)

```
python3 tests/desktop/run.py --list
python3 tests/desktop/run.py                         # all, one fresh VM per scenario (isolated)
python3 tests/desktop/run.py --shared                # all in one VM (faster; failures can cascade)
python3 tests/desktop/run.py --suite ci --shared     # what CI runs
python3 tests/desktop/run.py window_mgmt lock_screen.lock_blocks_shell
python3 tests/desktop/test_window_mgmt.py            # one module, one VM per case
```

Results are PASS, FAIL, SKIP (not applicable to this build) or XFAIL (a
documented product gap the test detected). The run exits non-zero only on
FAIL.

| Module | Scenarios | Assertions |
|---|---|---|
| `keyboard_nav` | `greeter_keyboard_login`, `launcher_type_enter`, `alt_tab`, `settings_keyboard_tabs` | The greeter focus ring moves with Right/Left; login uses only the keyboard. Super + typed query + Enter spawns the app and its window registers. Alt+Tab, Alt+Tab and Alt+Shift+Tab move focus (`[compositor] focus change` lines). Settings tab switching by keyboard is **XFAIL**: `settings_panel.rs on_key` has no tab navigation. |
| `window_mgmt` | `move`, `resize`, `maximize_restore`, `minimize_restore`, `snap_keyboard`, `snap_drag`, `virtual_desktops`, `close_windows` | Geometric checks on the terminal window (located on screen as the large dark body) within ±8 px: title drag, corner resize, the green/yellow buttons, Super+Left/Right/Up/Down, a drag to the screen edge, Super+N, Super+Shift+N and Ctrl+Alt+arrows. Close checks the `CLOSE` and `DETACH` serial lines, and that the launcher can reopen a terminal. |
| `multi_app` | `open_type_close_all` (+ `_x3`) | Opens all 9 apps from the launcher (7 external processes and 3 in-process windows) and types into each. Every external app must REGISTER and later DETACH under Alt+F4. Fails on a panic or a kernel-mode `[fault]`. The compositor must still respond. |
| `input_latency` | `terminal_echo` | Key injected over QMP → first changed terminal frame, by polling screendumps (~30–120 ms resolution). Prints min/median/p90 and fails if the median exceeds `MIKRO_LATENCY_MAX_MS` (default 2000). |
| `lock_screen` | `lock_blocks_shell`, `wrong_password_stays_locked` | Locks from the system menu, then tries to get past the lock with the dock launcher, system menu and app buttons, Super, Alt+Tab, Ctrl+Esc, Super+2 and a click. Nothing may spawn, no window may show through, and only the password unlocks. |
| `display_modes` | `switch_modes` | **SKIP** until a scriptable mode-set entry point exists. Syscalls 312/313 are in the ABI, but there is no `/bin` tool and no Settings control the test can drive. Once a `display`/`xrandr`/`modeset`/`resolution` tool exists, the test runs `tool 800 600` and checks the QEMU scanout size. |
| `compositor_recovery` | `kill_and_restart`, `kill_repeatedly` | Runs `kill <compositor pid>` from the terminal. Checks that serviced queues a restart and starts a new pid, the framebuffer is re-mapped, a terminal is respawned and drawn, and input works. It also reports whether pre-existing clients reconnect; they don't today (B-4). `kill_repeatedly` uses up the whole restart budget (3). |

## Stress, fault injection, soak

```
python3 tests/stress/test_concurrency.py        # -smp 4 (MIKRO_SMP), threadtest x8 + spawn storm
python3 tests/stress/test_fault_injection.py    # NIC link flap, virtio-blk hot removal, data-disk EIO
python3 tests/soak/soak.py --minutes 30 --seed 42
```

- **Concurrency** (`tests/stress/test_concurrency.py`):
  - `threadtest_repeat` runs `/bin/threadtest` `MIKRO_THREADTEST_RUNS`
    times. Each run must print `threadtest: PASS`; Ring-3 stdout is mirrored
    to serial.
  - `spawn_storm` types `MIKRO_STORM_ROUNDS` overlapping 8-stage pipelines.
    Every `term_spawn`ed pid must exit, the process count must return to
    baseline, and physical memory drift must stay under 64 MiB.
- **Fault injection** (`tests/stress/test_fault_injection.py`) uses QEMU
  itself, so no guest knobs are needed:
  - `set_link nic0 off/on` while pinging the slirp gateway: pings fail
    cleanly while the link is down and recover after it comes back.
  - `drive_del` on a scratch virtio-blk disk, then on the data disk itself.
    The kernel must report errors without panicking, and the desktop must
    keep responding.
- **Soak** (`tests/soak/soak.py`): random churn on desktops 1–3, using the
  given seed:
  - opens apps, types, Alt+Tab, Alt+F4, snaps, switches desktops, clicks
    and scrolls
  - takes a memory sample every `--sample-every` seconds by running
    `sysinfo` in a terminal parked on desktop 4
  - writes `soak.csv`
  - after closing everything, fails if physical memory exceeds the baseline
    by more than `--max-drift-mib`

## CI (`.github/workflows/ci.yml`)

- **`host-gui-tests`** (a separate job, a few minutes): `scripts/host-gui-tests.sh`.
  Failing renders and diffs are uploaded as `gui-host-diffs`.
- **`build-and-boot`**: after the boot smoke test, it enables KVM if the
  runner exposes `/dev/kvm` (otherwise it uses TCG with
  `MIKRO_TIME_SCALE=3`). It then runs
  `tests/desktop/run.py --suite ci --shared`, which is 10 scenarios in one VM
  (about 5 min on KVM). The step has a 25 min cap. The JUnit report and, on
  failure, the work directories are uploaded as `desktop-tests`.

Stress, fault injection, soak, `multi_app` and the per-scenario-VM mode are
not in CI because they take too long. Run them locally, or from a nightly
`workflow_dispatch`.

## Known flakiness and limits

- **Lost clicks under load.** Before kernel button-edge latching
  (`drivers/mouse.rs` `take_button_edges`), the compositor saw only button
  *levels*. A press and release that both fell between two compositor
  frames was invisible, and so was a lost release, which also swallows the
  next press. On a heavily loaded host (load average above 15) this made
  roughly 1 in 6 clicks or drags no-ops.

  The harness holds every button for 0.3 s. It does not retry, so a lost
  click still fails the test. If you see this, re-run with
  `MIKRO_CLICK_HOLD=0.6` or on an idle host before you suspect the window
  manager.
- Screen geometry assumes the default 1024×768 mode and the default
  wallpaper. The terminal is found as the large dark area, and the dock and
  system-menu positions come from `wm/layout.rs`.
- Under TCG, a boot to the desktop takes 60–100 s on an Apple Silicon host.
  Keep scenario counts per VM high (`--shared`) when iterating.
