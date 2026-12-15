#!/usr/bin/env python3
"""Display resolution switching. The kernel ABI has display_modes (312) and
display_set_mode (313); this test needs a *scriptable* entry point to drive
it. It looks for a /bin tool (apps/bin/src/bin/{display,xrandr,modeset,
resolution}.rs) and, if one exists, runs `<tool> 800 600` in the terminal and
asserts the QEMU scanout (screendump size) follows, then switches back.
Otherwise it SKIPs with the reason.
"""

import os
import time

from _common import REPO, Skip, T, check, focus_terminal, main

TOOLS = ["display", "xrandr", "modeset", "resolution"]


def find_tool():
    tool = next((t for t in TOOLS if os.path.exists(os.path.join(REPO, "apps/bin/src/bin/%s.rs" % t))), None)
    if tool is None:
        gui = open(os.path.join(REPO, "apps/gui/src/sys.rs")).read()
        has_wrapper = "display_set_mode" in gui
        raise Skip("no scriptable mode-set entry point: syscall 313 exists%s, but no /bin tool (%s) and no "
                   "Settings control a test can drive yet" % (" (GUI wrapper present)" if has_wrapper else "",
                                                              "/".join(TOOLS)))
    return tool


def switch_modes(vm):
    tool = find_tool()
    w0, h0 = vm.screen_size()
    focus_terminal(vm)
    vm.type_text("%s 800 600\n" % tool)
    deadline = time.time() + T(30)
    while time.time() < deadline and vm.screendump().w == w0:
        time.sleep(1)
    img = vm.screendump("800x600")
    check((img.w, img.h) == (800, 600), "scanout is %dx%d after mode set" % (img.w, img.h))
    time.sleep(T(3))
    focus_terminal(vm)
    vm.type_text("%s %d %d\n" % (tool, w0, h0))
    deadline = time.time() + T(30)
    while time.time() < deadline and vm.screendump().w != w0:
        time.sleep(1)
    check(vm.screen_size() == (w0, h0), "did not switch back to %dx%d" % (w0, h0))


switch_modes.precheck = find_tool      # SKIP before booting a VM
CASES = [("switch_modes", switch_modes)]

if __name__ == "__main__":
    main(CASES, "display_modes")
