"""Shared helpers for the MikroOS desktop scenarios (tests/desktop/*.py).

Every scenario is a function `scenario(vm)` that expects a logged-in desktop
with the auto-spawned terminal focused (unless it is marked NEEDS_GREETER, in
which case it receives the VM at the greeter and must log in itself).
Geometry constants come from the 1024x768 default mode; helpers locate
windows from screendumps instead of hard-coding where possible.
"""

import os
import re
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.dirname(os.path.dirname(HERE))
sys.path.insert(0, os.path.join(REPO, "scripts"))

from qemu_harness import (  # noqa: E402,F401
    T, GuestCrash, HarnessError, Image, KnownGap, MikroVM, Skip, check, run_cases,
)

# Dock (wm/layout.rs dock_slot_rect, 1024x768): launcher, system menu, then apps.
DOCK_Y = 726
DOCK_LAUNCHER = (47, DOCK_Y)
DOCK_SYSMENU = (101, DOCK_Y)
DOCK_FIRST_APP_X = 155
DOCK_SLOT_DX = 54

# Spawn / window-server markers.
RE_SPAWN = r"\[syscall\] spawn: pid=\d+ launched %s as pid=(\d+)"
RE_TERM_SPAWN = r"\[syscall\] term_spawn: pid=\d+ launched %s as pid=(\d+)"
RE_REGISTER = r"\[compositor\] REGISTER client pid=%s .*-> window_id=(\d+)"
RE_FOCUS = r"\[compositor\] focus change: external window (\d+) -> (\d+)"

APPS = {
    # launcher query -> (binary path, needs keyboard-typable content)
    "terminal": "/Applications/terminal",
    "calculator": "/Applications/calculator",
    "files": "/Applications/filemanager",
    "notepad": "/Applications/notepad",
    "paint": "/Applications/paint",
    "preview": "/Applications/preview",
    "system monitor": "/Applications/taskmanager",
}


def dark_bbox(img, thresh=70, rect=None, step=2, min_run=160):
    """Bounding box (x0, y0, x1, y1) of the large dark area (luma < thresh) —
    the terminal's body is the only big dark region on the default wallpaper.
    Only rows/columns with at least `min_run` dark pixels count, so small dark
    glyphs (title-bar icons, the cursor) never stretch the box."""
    x0r, y0r, x1r, y1r = rect or (0, 0, img.w, img.h - 90)  # skip the dock band
    rgb, w = img.rgb, img.w
    rows = {}
    cols = {}
    for y in range(y0r, y1r, step):
        row = y * w * 3
        for x in range(x0r, x1r, step):
            o = row + x * 3
            if 299 * rgb[o] + 587 * rgb[o + 1] + 114 * rgb[o + 2] < thresh * 1000:
                rows[y] = rows.get(y, 0) + 1
                cols[x] = cols.get(x, 0) + 1
    ys = [y for y, n in rows.items() if n * step >= min_run]
    xs = [x for x, n in cols.items() if n * step >= min_run]
    if not ys or not xs:
        return None
    return (min(xs), min(ys), max(xs) + step, max(ys) + step)


def near(a, b, tol):
    return abs(a - b) <= tol


def no_new_kernel_faults(vm, since=0):
    vm.check_crash()
    bad = [l for l in vm.serial()[since:].splitlines() if "[fault]" in l and "user" not in l]
    check(not bad, "kernel-mode [fault] lines: %s" % bad[:3])


def compositor_alive(vm):
    """The compositor must still answer: a launcher toggle changes the screen."""
    ref = vm.screendump()
    vm.key("meta_l")
    try:
        vm.wait_screen_change(ref, timeout=20, frac=0.05)
    finally:
        vm.key("esc")
        time.sleep(T(1.0))


def open_app(vm, query, path=None, timeout=120):
    """Open an app through the launcher (Super tap, type, Enter). Returns
    (pid, window_id) for external apps, (None, None) for in-process ones."""
    path = path or APPS.get(query)
    mark = vm.set_mark()
    vm.key("meta_l")
    time.sleep(T(1.2))
    vm.type_text(query, delay=0.05)
    time.sleep(T(0.6))
    vm.key("ret")
    if not path:
        time.sleep(T(3))
        return None, None
    m = vm.wait_serial(RE_SPAWN % re.escape(path), timeout=timeout, since=mark)
    pid = m.group(1)
    w = vm.wait_serial(RE_REGISTER % pid, timeout=timeout, since=mark)
    time.sleep(T(2.0))
    return int(pid), int(w.group(1))


def focus_terminal(vm):
    """Click inside the terminal body (located on screen) so it has focus.
    Clicks near its lower-right corner: newly opened apps cascade over the
    middle of the screen and would swallow a click (and the typing) there."""
    img = vm.screendump()
    bb = dark_bbox(img)
    check(bb is not None, "terminal window not found on screen")
    vm.click(bb[2] - 40, bb[3] - 30)
    time.sleep(T(0.5))
    return bb


def term_run(vm, cmd, wait=None, timeout=60):
    """Type a command into the focused terminal; optionally wait for a serial
    pattern after it (Ring-3 program stdout is mirrored to the serial port)."""
    mark = vm.set_mark()
    vm.type_text(cmd + "\n", delay=0.04)
    if wait:
        return vm.wait_serial(wait, timeout=timeout, since=mark)
    return None


def sysinfo(vm, timeout=60):
    """Run /bin/sysinfo in the focused terminal and parse its serial copy."""
    mark = vm.set_mark()
    vm.type_text("sysinfo\n", delay=0.04)
    vm.wait_serial(r"Memory:.* in \d+ frames", timeout=timeout, since=mark)
    out = re.sub(r"\x1b\[[0-9;]*m", "", vm.serial()[mark:])
    res = {}
    m = re.search(r"Memory:\s+(\S+ ?\S*) in (\d+) frames", out)
    res["frames"] = int(m.group(2))
    m = re.search(r"Processes:\s+(\d+)", out)
    if m:
        res["procs"] = int(m.group(1))
    m = re.search(r"Heap:\s+(.+?) used, peak (.+)", out)
    if m:
        res["heap"] = _bytes(m.group(1))
        res["heap_peak"] = _bytes(m.group(2))
    return res


def _bytes(s):
    m = re.match(r"\s*([\d.]+)\s*([KMG]?i?B?)", s.strip())
    if not m:
        return None
    v = float(m.group(1))
    u = m.group(2).upper()[:1]
    return int(v * {"K": 1024, "M": 1024 ** 2, "G": 1024 ** 3}.get(u, 1))


def main(cases, title, needs_greeter=()):
    """Standalone entry: one fresh VM per case (isolation). Cases listed in
    `needs_greeter` get the VM at the greeter instead of a logged-in desktop."""
    def wrap(name, fn):
        def run():
            if hasattr(fn, "precheck"):
                fn.precheck()
            with MikroVM(name) as vm:
                if name in needs_greeter:
                    vm.wait_boot()
                else:
                    vm.wait_desktop()
                fn(vm)
                no_new_kernel_faults(vm)
        return run
    sys.exit(run_cases([(n, wrap(n, f)) for n, f in cases], title))
