#!/usr/bin/env python3
"""Run MikroOS desktop scenarios.

    tests/desktop/run.py                       # every scenario, one VM per scenario
    tests/desktop/run.py --shared              # every scenario in ONE VM (fast, less isolated)
    tests/desktop/run.py --suite ci --shared   # the reduced CI set
    tests/desktop/run.py window_mgmt.move lock_screen   # pick scenarios (module.case or module)
    tests/desktop/run.py --list

In --shared mode scenarios run in the listed order on one desktop; a scenario
that needs the greeter must come first (it performs the login), and the
destructive ones (compositor kill, lock) are ordered last.
Exit status: 0 if nothing FAILed (SKIP / XFAIL are not failures).
"""

import argparse
import importlib
import os
import sys
import time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _common import MikroVM, Skip, no_new_kernel_faults, run_cases  # noqa: E402

MODULES = ["keyboard_nav", "window_mgmt", "multi_app", "input_latency",
           "lock_screen", "display_modes", "compositor_recovery"]

SUITES = {
    # ~6-8 min under TCG: login by keyboard, launcher, Alt+Tab, the core WM ops,
    # the lock-screen bypass check and compositor crash recovery.
    "ci": ["keyboard_nav.greeter_keyboard_login", "keyboard_nav.launcher_type_enter",
           "keyboard_nav.alt_tab", "window_mgmt.move", "window_mgmt.maximize_restore",
           "window_mgmt.snap_keyboard", "window_mgmt.virtual_desktops",
           "input_latency.terminal_echo", "lock_screen.lock_blocks_shell",
           "compositor_recovery.kill_and_restart"],
}


def load():
    table = []
    for m in MODULES:
        mod = importlib.import_module("test_" + m)
        for name, fn in mod.CASES:
            table.append(("%s.%s" % (m, name), fn, name in getattr(mod, "NEEDS_GREETER", ())))
    return table


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("select", nargs="*", help="module or module.case names")
    ap.add_argument("--suite", choices=sorted(SUITES))
    ap.add_argument("--shared", action="store_true", help="run all selected scenarios in one VM")
    ap.add_argument("--list", action="store_true")
    a = ap.parse_args()
    table = load()
    if a.list:
        for n, _, g in table:
            print(n + ("   (starts at the greeter)" if g else ""))
        return 0
    want = list(a.select) + (SUITES[a.suite] if a.suite else [])
    if want:
        order = []
        for w in want:
            for row in table:
                if (row[0] == w or row[0].startswith(w + ".")) and row not in order:
                    order.append(row)
        table = order
    if not table:
        print("no scenarios selected")
        return 2

    if not a.shared:
        def wrap(name, fn, greeter):
            def run():
                if hasattr(fn, "precheck"):
                    fn.precheck()
                with MikroVM(name.replace(".", "-")) as vm:
                    vm.wait_boot() if greeter else vm.wait_desktop()
                    fn(vm)
                    no_new_kernel_faults(vm)
            return run
        return run_cases([(n, wrap(n, f, g)) for n, f, g in table], "desktop")

    # Shared VM: greeter-scenarios first.
    table.sort(key=lambda r: not r[2])
    state = {"vm": None, "ready": False}
    vm = MikroVM("desktop-shared")
    vm.start()
    state["vm"] = vm

    def wrap_shared(name, fn, greeter):
        def run():
            if hasattr(fn, "precheck"):
                fn.precheck()
            if not state["ready"]:
                if greeter:
                    vm.wait_boot()
                else:
                    vm.wait_desktop()
                state["ready"] = True
            elif greeter:
                raise Skip("needs a fresh greeter; run it first or without --shared")
            vm.check_crash()
            fn(vm)
            no_new_kernel_faults(vm)
            time.sleep(1)
        return run

    rc = 1
    try:
        rc = run_cases([(n, wrap_shared(n, f, g)) for n, f, g in table], "desktop (shared VM)")
    finally:
        vm.failed = rc != 0
        vm.stop()
    return rc


if __name__ == "__main__":
    sys.exit(main())
