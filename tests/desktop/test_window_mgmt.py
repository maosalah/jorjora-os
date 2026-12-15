#!/usr/bin/env python3
"""Window management on the auto-spawned terminal: move, resize, maximize,
minimize/restore, keyboard + drag snapping, virtual desktops, close.

The terminal body is the only large dark area on the default wallpaper, so
its on-screen rectangle is recovered from each screendump (`dark_bbox`) and
the assertions are geometric (with a few pixels of tolerance). Close is
asserted from the serial log (DETACH / reap lines).
"""

import time

from _common import (
    DOCK_FIRST_APP_X, DOCK_Y, RE_REGISTER, T, check, dark_bbox, main, near, open_app,
)

TITLE_ABOVE_BODY = 18     # body top (dark) -> title-bar centre
TOL = 8


def term_bbox(vm, label=None):
    img = vm.wait_screen_stable(timeout=20, settle=0.8)
    if label:
        vm.screendump(label)
    return dark_bbox(img)


def bbox_after(vm, prev, label=None, timeout=15):
    """Poll until the terminal's box differs from `prev` (input is processed
    asynchronously; under TCG a click can take a second or more to show), then
    let animations settle. Returns the final box (== prev if nothing changed)."""
    deadline = time.time() + T(timeout)
    cur = prev
    while time.time() < deadline:
        cur = dark_bbox(vm.screendump())
        if cur != prev:
            break
        time.sleep(0.3)
    if cur != prev:
        return term_bbox(vm, label)
    if label:
        vm.screendump(label)
    return cur


def title_point(bb):
    # Right of the tab pill / "+" button, left of the toolbar icons.
    return (bb[0] + (bb[2] - bb[0]) * 2 // 3 - 40, bb[1] - TITLE_ABOVE_BODY)


def move(vm):
    bb = term_bbox(vm)
    check(bb is not None, "terminal not visible")
    x, y = title_point(bb)
    vm.drag(x, y, x - 90, y + 70)
    nb = bbox_after(vm, bb, "moved")
    check(nb is not None, "terminal vanished after drag")
    dx, dy = nb[0] - bb[0], nb[1] - bb[1]
    check(near(dx, -90, TOL) and near(dy, 70, TOL), "moved by (%d,%d), expected (-90,70): %s -> %s" % (dx, dy, bb, nb))
    check(near(nb[2] - nb[0], bb[2] - bb[0], TOL), "width changed during a move")


def resize(vm):
    bb = term_bbox(vm)
    x, y = bb[2] - 3, bb[3] - 3
    vm.drag(x, y, x + 80, y + 50, steps=10)
    time.sleep(T(2))            # the client re-renders at the new size
    nb = bbox_after(vm, bb, "resized")
    check(nb is not None, "terminal vanished after resize")
    gw, gh = (nb[2] - nb[0]) - (bb[2] - bb[0]), (nb[3] - nb[1]) - (bb[3] - bb[1])
    check(near(gw, 80, 12) and near(gh, 50, 12), "grew by (%d,%d), expected ~(80,50): %s -> %s" % (gw, gh, bb, nb))
    check(near(nb[0], bb[0], TOL) and near(nb[1], bb[1], TOL), "top-left moved during resize")


def maximize_restore(vm):
    w, h = vm.screen_size()
    bb = term_bbox(vm)
    # Traffic lights: close / maximize / minimize measured from the right edge.
    tx, ty = bb[2] - 64, bb[1] - TITLE_ABOVE_BODY
    vm.click(tx, ty)
    mb = bbox_after(vm, bb, "maximized")
    check(mb and mb[0] <= 6 and mb[2] >= w - 6, "not maximized (bbox %s)" % (mb,))
    vm.click(mb[2] - 64, mb[1] - TITLE_ABOVE_BODY)
    rb = bbox_after(vm, mb, "restored")
    check(rb and all(near(a, b, TOL) for a, b in zip(rb, bb)), "restore %s != original %s" % (rb, bb))


def minimize_restore(vm):
    bb = term_bbox(vm)
    vm.click(bb[2] - 103, bb[1] - TITLE_ABOVE_BODY)
    time.sleep(T(1.5))
    check(bbox_after(vm, bb, "minimized") is None, "terminal still visible after minimize")
    vm.click(DOCK_FIRST_APP_X, DOCK_Y)          # the terminal's dock entry
    time.sleep(T(1.5))
    rb = bbox_after(vm, None, "unminimized")
    check(rb and all(near(a, b, TOL) for a, b in zip(rb, bb)), "dock restore %s != %s" % (rb, bb))


def snap_keyboard(vm):
    w, h = vm.screen_size()
    bb = term_bbox(vm)
    vm.key("meta_l-left")
    lb = bbox_after(vm, bb, "snap-left")
    check(lb and lb[0] <= 6 and near(lb[2], w // 2, 12), "Super+Left: %s" % (lb,))
    vm.key("meta_l-right")
    rb = bbox_after(vm, lb, "snap-right")
    check(rb and near(rb[0], w // 2, 12) and rb[2] >= w - 6, "Super+Right: %s" % (rb,))
    vm.key("meta_l-up")
    mb = bbox_after(vm, rb, "snap-max")
    check(mb and mb[0] <= 6 and mb[2] >= w - 6, "Super+Up: %s" % (mb,))
    vm.key("meta_l-down")
    ub = bbox_after(vm, mb, "unsnap")
    check(ub and all(near(a, b, TOL) for a, b in zip(ub, bb)), "Super+Down did not restore %s (got %s)" % (bb, ub))


def snap_drag(vm):
    w, h = vm.screen_size()
    bb = term_bbox(vm)
    x, y = title_point(bb)
    vm.drag(x, y, 1, h // 2, steps=16)
    lb = bbox_after(vm, bb, "dragsnap-left")
    check(lb and lb[0] <= 6 and near(lb[2], w // 2, 12), "drag to the left edge did not half-snap: %s" % (lb,))
    vm.key("meta_l-left")      # same target again = unsnap
    ub = bbox_after(vm, lb)
    check(ub is not None and ub[2] - ub[0] < w // 2 + 200, "unsnap failed: %s" % (ub,))


def virtual_desktops(vm):
    bb = term_bbox(vm)
    vm.key("meta_l-2")
    check(bbox_after(vm, bb, "ws2") is None, "terminal visible on workspace 2")
    vm.key("meta_l-1")
    check(bbox_after(vm, None) is not None, "terminal missing back on workspace 1")
    vm.key("ctrl-alt-right")
    check(bbox_after(vm, bb) is None, "Ctrl+Alt+Right did not leave workspace 1")
    vm.key("ctrl-alt-left")
    check(bbox_after(vm, None) is not None, "Ctrl+Alt+Left did not return to workspace 1")
    # Move the focused window to desktop 3 and follow it.
    vm.key("meta_l-shift-3")
    check(bbox_after(vm, bb, "moved-away") is None, "Super+Shift+3 left the terminal on workspace 1")
    vm.key("meta_l-3")
    nb = bbox_after(vm, None, "ws3")
    check(nb is not None and near(nb[0], bb[0], TOL), "terminal not on workspace 3: %s" % (nb,))
    vm.key("meta_l-shift-1")
    vm.key("meta_l-1")
    check(bbox_after(vm, None) is not None, "terminal did not come back to workspace 1")


def close_windows(vm):
    calc_pid, calc_wid = open_app(vm, "calculator")
    # Raise + maximize the terminal so its close button is on top and at a
    # known place whatever earlier scenarios did to its geometry.
    vm.key("alt-tab", hold_ms=150)
    time.sleep(T(1))
    vm.key("meta_l-up")
    bb = bbox_after(vm, None)
    check(bb is not None and bb[2] >= vm.screen_size()[0] - 6, "terminal not maximized before close: %s" % (bb,))
    mark = vm.set_mark()
    # Close button of the terminal (the calculator overlaps its left half only).
    vm.click(bb[2] - 26, bb[1] - TITLE_ABOVE_BODY)
    vm.wait_serial(r"\[compositor\] (DETACH|reap_dead_externals|CLOSE)", timeout=30, since=mark)
    time.sleep(T(1.5))
    check(term_bbox(vm, "terminal-closed") is None, "terminal still drawn after close")
    # Alt+F4 the calculator: the client gets CLOSEREQ and detaches cleanly.
    mark = vm.set_mark()
    vm.key("alt-f4")
    vm.wait_serial(r"\[compositor\] DETACH window_id=%d" % calc_wid, timeout=30, since=mark)
    time.sleep(T(1.5))
    # The desktop is now empty; the launcher must still bring a terminal back.
    open_app(vm, "terminal")
    check(term_bbox(vm, "terminal-reopened") is not None, "terminal not visible after reopening")


CASES = [
    ("move", move),
    ("resize", resize),
    ("maximize_restore", maximize_restore),
    ("minimize_restore", minimize_restore),
    ("snap_keyboard", snap_keyboard),
    ("snap_drag", snap_drag),
    ("virtual_desktops", virtual_desktops),
    ("close_windows", close_windows),
]

if __name__ == "__main__":
    main(CASES, "window_mgmt")
