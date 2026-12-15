#!/usr/bin/env python3
"""Compositor crash recovery: kill the compositor from the terminal (`kill
<pid>`, SIGKILL) and assert serviced restarts it (restart policy OnFailure,
limit 3), it re-maps the framebuffer, the session's desktop comes back (a
terminal is respawned and drawn) and input works again. Whether pre-existing
client windows reconnect (feature matrix B-4) is reported, not asserted.
"""

import os
import re
import time

from _common import (
    RE_REGISTER, T, check, compositor_alive, dark_bbox, focus_terminal, main, open_app,
)


def compositor_pid(vm):
    pids = re.findall(r"\[serviced\] started 'compositor' pid=(\d+)", vm.serial())
    check(pids, "no '[serviced] started compositor' line")
    return int(pids[-1])


def kill_once(vm, label):
    pid = compositor_pid(vm)
    focus_terminal(vm)
    mark = vm.set_mark()
    vm.type_text("kill %d\n" % pid)
    vm.wait_serial(r"\[serviced\] service 'compositor' exited -?\d+, restart (queued|in \d+ ms)", timeout=60, since=mark)
    m = vm.wait_serial(r"\[serviced\] started 'compositor' pid=(\d+)", timeout=60, since=mark)
    check(int(m.group(1)) != pid, "compositor pid did not change")
    vm.wait_serial(r"\[compositor\] starting", timeout=60, since=mark)
    vm.wait_serial(r"\[compositor\] framebuffer mapped", timeout=60, since=mark)
    # The surviving terminal re-attaches to the new compositor (B-4); older
    # builds respawned a fresh one instead. Either way a terminal registers.
    t = vm.wait_serial(r"(?:launched /Applications/terminal as pid=(\d+)"
                       r"|re-adopted client pid=(\d+) window \"Terminal\")", timeout=120, since=mark)
    vm.wait_serial(RE_REGISTER % (t.group(1) or t.group(2)), timeout=120, since=mark)
    time.sleep(T(3))
    img = vm.wait_screen_stable(timeout=60, settle=1.5)
    vm.screendump(label)
    check(dark_bbox(img) is not None, "desktop/terminal not redrawn after restart")
    compositor_alive(vm)
    return mark


def kill_and_restart(vm):
    calc_pid, _ = open_app(vm, "calculator")
    mark = kill_once(vm, "after-restart")
    back = re.search(r"REGISTER client pid=%d " % calc_pid, vm.since(mark))
    print("note: calculator (pid %d) %s after the restart" % (
        calc_pid, "re-registered" if back else "did NOT reconnect (B-4: clients do not re-REGISTER)"))


def kill_repeatedly(vm):
    # serviced's restart budget for the compositor is 3 (kernel/serviced.rs);
    # spend whatever is left of it (a shared VM may already have used some).
    limit = int(os.environ.get("MIKRO_KILL_ROUNDS", "3"))
    used = len(re.findall(r"service 'compositor' exited -?\d+, restart (?:queued|in \d+ ms)", vm.serial()))
    rounds = max(0, limit - used)
    check(rounds > 0, "restart budget already exhausted in this VM")
    for i in range(rounds):
        kill_once(vm, "restart-%d" % (i + 1))


CASES = [("kill_and_restart", kill_and_restart), ("kill_repeatedly", kill_repeatedly)]

if __name__ == "__main__":
    main(CASES, "compositor_recovery")
