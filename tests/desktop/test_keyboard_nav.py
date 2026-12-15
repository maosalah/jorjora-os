#!/usr/bin/env python3
"""Keyboard navigation: greeter (arrows / Enter), launcher (Super + type +
Enter), Alt+Tab window switching, and Settings tabs with the keyboard.

Run standalone (one VM per case): python3 tests/desktop/test_keyboard_nav.py
"""

import time

from _common import (
    RE_FOCUS, KnownGap, T, check, main, open_app,
)


def greeter_keyboard_login(vm):
    """At the greeter: Right/Left move the avatar focus ring, Enter opens the
    password page for the focused user, and the whole first-boot login
    (password + confirm) is completed with the keyboard only."""
    img0 = vm.wait_greeter_drawn()
    w, h = img0.w, img0.h
    sel = (0, h * 30 // 100, w, h * 30 // 100)        # avatar row band
    vm.key("right")
    img1 = vm.wait_screen_change(img0, timeout=15, frac=0.002, rect=sel)
    vm.wait_screen_stable(timeout=10, settle=0.6)
    vm.key("left")
    img2 = vm.wait_screen_change(img1, timeout=15, frac=0.002, rect=sel)
    img2 = vm.wait_screen_stable(timeout=10, settle=0.6)
    check(img0.diff_fraction(img2, *sel, tol=24) < 0.02,
          "Left did not return the focus ring to root (band diff %.3f)" % img0.diff_fraction(img2, *sel, tol=24))
    # Enter -> password page (the avatar row is replaced by one big avatar + pill).
    vm.login(method="keyboard")
    vm.wait_serial(r"\[terminal\] (content ready|t3: first content rendered)", timeout=240, since=0)
    vm.pin_terminal_theme()
    vm.wait_screen_stable(timeout=60, settle=1.5)


def launcher_type_enter(vm):
    """Super tap opens the launcher, typing filters it, Enter launches the first match."""
    ref = vm.screendump()
    vm.key("meta_l")
    img = vm.wait_screen_change(ref, timeout=20, frac=0.2)
    vm.screendump("launcher-open")
    vm.key("esc")
    vm.wait_screen_change(img, timeout=20, frac=0.2)
    pid, wid = open_app(vm, "calculator")
    vm.screendump("launcher-calculator")
    check(pid and wid, "calculator did not register a window")


def alt_tab(vm):
    """Alt+Tab switches focus between the two most recent windows (serial focus log)."""
    _, calc_wid = open_app(vm, "calculator")
    mark = vm.set_mark()
    vm.key("alt-tab", hold_ms=150)
    m = vm.wait_serial(RE_FOCUS, timeout=20, since=mark)
    check(int(m.group(1)) == calc_wid, "Alt+Tab focus left %s, expected calculator %d" % (m.group(1), calc_wid))
    other = int(m.group(2))
    vm.screendump("alttab-1")
    mark = vm.set_mark()
    vm.key("alt-tab", hold_ms=150)
    m = vm.wait_serial(RE_FOCUS, timeout=20, since=mark)
    check(int(m.group(1)) == other and int(m.group(2)) == calc_wid,
          "second Alt+Tab did not return to the calculator: %s" % m.group(0))
    # Alt+Shift+Tab walks the list backwards: it picks the LEAST recently used
    # window (with exactly two windows that is `other`; a shared VM may hold more).
    mark = vm.set_mark()
    vm.key("alt-shift-tab", hold_ms=150)
    m = vm.wait_serial(RE_FOCUS, timeout=20, since=mark)
    check(int(m.group(1)) == calc_wid and int(m.group(2)) != calc_wid,
          "Alt+Shift+Tab did not move focus off the calculator: %s" % m.group(0))


def settings_keyboard_tabs(vm):
    """Open Settings from the launcher, then try to change its tab with the
    keyboard (Ctrl+Tab, Tab, Down). The settings panel (wm/settings_panel.rs
    on_key) only routes keys to the Wallpaper/Users lists and Network inputs,
    so tab switching by keyboard is a known gap -> XFAIL until implemented."""
    open_app(vm, "settings", path=None)
    base = vm.wait_screen_stable(timeout=20, settle=1.0)
    vm.screendump("settings-open")
    changed = False
    for combo in ("ctrl-tab", "tab", "down", "ctrl-pgdn"):
        vm.key(combo)
        time.sleep(T(1.2))
        img = vm.screendump()
        if base.diff_fraction(img, tol=24) > 0.05:
            changed = True
            vm.screendump("settings-after-" + combo)
            break
    if not changed:
        raise KnownGap("Settings ignores Ctrl+Tab/Tab/Down for tab switching (settings_panel.rs on_key)")


CASES = [
    ("greeter_keyboard_login", greeter_keyboard_login),
    ("launcher_type_enter", launcher_type_enter),
    ("alt_tab", alt_tab),
    ("settings_keyboard_tabs", settings_keyboard_tabs),
]
NEEDS_GREETER = {"greeter_keyboard_login"}

if __name__ == "__main__":
    main(CASES, "keyboard_nav", needs_greeter=NEEDS_GREETER)
