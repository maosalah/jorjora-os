#!/usr/bin/env python3
"""Multi-application stress: open every app from the launcher, type into each,
then close them all with Alt+F4. Asserts: every external app registers a
window and later detaches, no kernel panic / kernel-mode [fault], the
desktop ends up with no client windows, a terminal can be reopened from the
launcher, and the compositor still reacts to input at the end.
"""

import re
import time

from _common import (
    APPS, T, check, compositor_alive, main, open_app,
)

# Launcher queries in open order; in-process windows (Settings, Widgets,
# Network) have no binary and are asserted only through the close count.
ORDER = ["calculator", "files", "notepad", "paint", "preview", "system monitor",
         "settings", "widgets", "network"]


def open_type_close_all(vm, rounds=1):
    for rnd in range(rounds):
        start = vm.set_mark()
        opened = {}
        for q in ORDER:
            pid, wid = open_app(vm, q, path=APPS.get(q))
            if pid:
                opened[q] = (pid, wid)
            vm.type_text("hello 123", delay=0.03)
            vm.key("ret")
            time.sleep(T(0.5))
            vm.check_crash()
        vm.screendump("all-open-%d" % rnd)
        check(len(opened) == sum(1 for q in ORDER if q in APPS),
              "not every external app registered: %s" % sorted(opened))
        # Close everything (the auto-spawned terminal too) with Alt+F4 until
        # every registered client window has detached. A clean CLOSE does not
        # trigger the compositor's dead-client self-heal, so the desktop ends
        # up empty and a terminal is reopened from the launcher afterwards.
        mark = vm.set_mark()
        live = set(int(x) for x in re.findall(r"REGISTER client .*-> window_id=(\d+)", vm.serial()))
        live -= set(int(x) for x in re.findall(r"DETACH window_id=(\d+)", vm.serial()))
        for _ in range(len(ORDER) + 8):
            vm.key("alt-f4")
            time.sleep(T(1.2))
            gone = set(int(x) for x in re.findall(r"DETACH window_id=(\d+)", vm.since(mark)))
            if live <= gone:
                break
        time.sleep(T(2))
        detached = set(int(x) for x in re.findall(r"DETACH window_id=(\d+)", vm.since(start)))
        missing = [q for q, (_, wid) in opened.items() if wid not in detached]
        check(not missing, "apps never detached after Alt+F4: %s" % missing)
        still = sorted(live - detached)
        check(not still, "client windows still registered after closing all: %s" % still)
        vm.screendump("after-close-%d" % rnd)
        open_app(vm, "terminal")
    uf = vm.user_faults()
    if uf:
        print("note: %d user-mode fault line(s): %s" % (len(uf), uf[:3]))
    compositor_alive(vm)


def stress(vm):
    open_type_close_all(vm, rounds=1)


def stress_x3(vm):
    open_type_close_all(vm, rounds=3)


CASES = [("open_type_close_all", stress), ("open_type_close_all_x3", stress_x3)]

if __name__ == "__main__":
    main(CASES[:1], "multi_app")
