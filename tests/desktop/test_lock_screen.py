#!/usr/bin/env python3
"""Lock screen: lock from the system menu, then try to get past it (click the
hidden dock's launcher / system-menu / app buttons, Super, Alt+Tab, Ctrl+Esc,
type an app name). Asserts nothing was spawned, the lock greeter stays up and
the session only resumes after the password.
"""

import re
import time

from _common import (
    DOCK_FIRST_APP_X, DOCK_LAUNCHER, DOCK_SYSMENU, DOCK_Y, T, check, dark_bbox, main,
)

# System menu item offsets from the menu's bottom edge (wm/menu.rs rows; the
# menu rises above the dock). "Lock Screen" is the 4th item: measured on 1024x768.
LOCK_ITEM = (142, 556)


def lock_via_menu(vm):
    mark = vm.set_mark()
    vm.click(*DOCK_SYSMENU)
    time.sleep(T(1.5))
    vm.screendump("sysmenu")
    vm.click(*LOCK_ITEM)
    vm.wait_serial(r"\[syscall\] spawn: pid=\d+ launched /System/greeter as pid=(\d+)", timeout=30, since=mark)
    vm.wait_serial(r"\[greeter\] entering main loop", timeout=120, since=mark)
    return vm.wait_greeter_drawn()


def lock_blocks_shell(vm):
    locked = lock_via_menu(vm)
    vm.screendump("locked")
    mark = vm.set_mark()
    attempts = [lambda: vm.click(*DOCK_LAUNCHER), lambda: vm.click(*DOCK_SYSMENU),
                lambda: vm.click(DOCK_FIRST_APP_X, DOCK_Y), lambda: vm.key("meta_l"),
                lambda: vm.key("alt-tab", hold_ms=150), lambda: vm.key("ctrl-esc"),
                lambda: vm.key("meta_l-2"), lambda: vm.click(400, 300)]
    for a in attempts:
        a()
        time.sleep(T(0.8))
    time.sleep(T(2))
    after = vm.screendump("after-bypass-attempts")
    log = vm.since(mark)
    spawned = re.findall(r"launched (/Applications/\S+|/System/bin/\S+)", log)
    check(not spawned, "lock bypass: processes spawned while locked: %s" % spawned)
    check("login ok" not in log, "session unlocked without a password")
    # The greeter must still cover the screen: no terminal body visible, and the
    # frame is still (mostly) the lock screen (its clock/focus ring may change).
    check(dark_bbox(after) is None, "desktop window visible through the lock screen")
    d = locked.diff_fraction(after, tol=24)
    check(d < 0.25, "screen changed by %.0f%% while locked" % (d * 100))
    # Unlock with the password; the desktop must come back.
    vm.login()
    time.sleep(T(3))
    img = vm.wait_screen_stable(timeout=30, settle=1.0)
    vm.screendump("unlocked")
    check(dark_bbox(img) is not None, "terminal not visible after unlock")


def wrong_password_stays_locked(vm):
    lock_via_menu(vm)
    mark = vm.set_mark()
    x, y = vm.greeter_root_avatar()
    vm.click(x, y)
    time.sleep(T(1.5))
    vm.type_text("wrongpw1\n")
    time.sleep(T(3))
    check("login ok" not in vm.since(mark), "wrong password accepted")
    vm.key("esc")
    time.sleep(T(1))
    vm.login()
    check(dark_bbox(vm.wait_screen_stable(timeout=30, settle=1.0)) is not None, "desktop not back")


CASES = [("lock_blocks_shell", lock_blocks_shell), ("wrong_password_stays_locked", wrong_password_stays_locked)]

if __name__ == "__main__":
    main(CASES, "lock_screen")
