#!/usr/bin/env python3
"""Concurrency stress under SMP (default -smp 4):

* threadtest_repeat: run /bin/threadtest (4-thread futex mutex hammer, condvar,
  rwlock checks) MIKRO_THREADTEST_RUNS times (default 8) back to back; every
  run must print `threadtest: PASS` on the serial port.
* spawn_storm: MIKRO_STORM_ROUNDS (default 15) pipelines of 8 concurrent
  stages (`uname | cat | ... | wc`) typed into the terminal without waiting;
  every spawned stage must exit, nothing may crash, and the process count
  (sysinfo) must return to its baseline (no leaked/zombie processes).

    python3 tests/stress/test_concurrency.py            # both, one VM each
    MIKRO_SMP=2 python3 tests/stress/test_concurrency.py
"""

import os
import re
import sys
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "desktop"))
from _common import MikroVM, T, check, focus_terminal, no_new_kernel_faults, run_cases, sysinfo  # noqa: E402

SMP = int(os.environ.get("MIKRO_SMP", "4"))


def threadtest_repeat(vm):
    runs = int(os.environ.get("MIKRO_THREADTEST_RUNS", "8"))
    focus_terminal(vm)
    mark = vm.set_mark()
    results = []
    for i in range(runs):
        vm.type_text("threadtest\n", delay=0.03)
        m = vm.wait_serial(r"threadtest: (PASS|FAIL \(\d+\))", timeout=180, since=mark, count=i + 1)
        results.append(m.group(1))
        print("  threadtest run %d/%d: %s" % (i + 1, runs, m.group(1)), flush=True)
    fails = [l for l in vm.since(mark).splitlines() if "threadtest" in l and "FAIL" in l]
    check(all(r == "PASS" for r in results), "threadtest failures: %s" % fails[:5])


def spawn_storm(vm):
    rounds = int(os.environ.get("MIKRO_STORM_ROUNDS", "15"))
    focus_terminal(vm)
    base = sysinfo(vm)
    print("  baseline: %s" % base, flush=True)
    mark = vm.set_mark()
    line = "uname | cat | cat | cat | cat | cat | cat | wc\n"
    for _ in range(rounds):
        vm.type_text(line, delay=0.01)        # no wait: pipelines overlap
    expect = rounds * 8
    deadline = time.time() + T(600)
    while True:
        log = vm.since(mark)
        launched = re.findall(r"term_spawn: pid=\d+ launched \S+ as pid=(\d+)", log)
        exited = set(re.findall(r"\[syscall\] exit: pid=(\d+)", log)) | set(re.findall(r"reaped zombie: pid=(\d+)", log))
        if len(launched) >= expect and all(p in exited for p in launched):
            break
        vm.check_crash()
        if time.time() > deadline:
            missing = [p for p in launched if p not in exited]
            raise AssertionError("storm incomplete: %d/%d spawned, %d never exited (%s)"
                                 % (len(launched), expect, len(missing), missing[:8]))
        time.sleep(2)
    time.sleep(T(3))
    after = sysinfo(vm)
    print("  after storm: %s (spawned %d)" % (after, len(launched)), flush=True)
    if "procs" in base and "procs" in after:
        check(after["procs"] <= base["procs"] + 1, "process count grew %d -> %d (leak?)" % (base["procs"], after["procs"]))
    drift = (after["frames"] - base["frames"]) * 4
    print("  frame drift: %+d KiB" % drift)
    check(drift < 64 * 1024, "physical memory grew by %d KiB across the storm" % drift)


CASES = [("threadtest_repeat", threadtest_repeat), ("spawn_storm", spawn_storm)]


def main():
    def wrap(name, fn):
        def run():
            with MikroVM("stress-" + name, smp=SMP) as vm:
                vm.wait_desktop()
                fn(vm)
                no_new_kernel_faults(vm)
        return run
    sys.exit(run_cases([(n, wrap(n, f)) for n, f in CASES], "concurrency (smp=%d)" % SMP))


if __name__ == "__main__":
    main()
