#!/usr/bin/env python3
"""Long-running desktop soak: N minutes of random input + app churn, sampling
memory (/bin/sysinfo: physical frames, kernel heap, process count) at a fixed
interval, then closing everything and comparing against the baseline.

    python3 tests/soak/soak.py --minutes 30 [--seed 1234] [--sample-every 120]

A dedicated terminal lives on virtual desktop 4 and is used only for the
measurements; the churn happens on desktops 1-3 (launcher opens, typing,
Alt+Tab, Alt+F4, snaps, workspace switches, clicks and wheel scrolls in the
window area). Fails on any kernel crash / kernel-mode [fault], if the
compositor stops answering, or if after closing every app the physical
memory in use exceeds the baseline by more than --max-drift-mib (default 64).
Writes soak.csv (one row per sample) into the run directory.
"""

import argparse
import os
import random
import sys
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "desktop"))
from _common import (  # noqa: E402
    APPS, MikroVM, T, compositor_alive, dark_bbox, no_new_kernel_faults, open_app, sysinfo,
)

QUERIES = ["calculator", "files", "notepad", "paint", "preview", "system monitor", "settings", "widgets"]
WORDS = ["hello", "mikro", "soak test", "1+2=", "abc 123", "the quick brown fox"]


def measure(vm):
    """Switch to desktop 4, focus its terminal, run sysinfo, come back to 1."""
    vm.key("meta_l-4")
    time.sleep(T(1.5))
    img = vm.wait_screen_stable(timeout=15, settle=0.6)
    bb = dark_bbox(img)
    if bb is None:
        raise AssertionError("measurement terminal on desktop 4 is gone")
    vm.click((bb[0] + bb[2]) // 2, (bb[1] + bb[3]) // 2 + 40)
    s = sysinfo(vm, timeout=90)
    vm.key("meta_l-1")
    time.sleep(T(1.0))
    return s


def churn_step(vm, rng, w, h, open_count):
    a = rng.random()
    if a < 0.22 and open_count[0] < 6:
        q = rng.choice(QUERIES)
        try:
            open_app(vm, q, path=APPS.get(q), timeout=90)
        except Exception as e:  # an app that fails to open is a finding, keep going
            print("  ! open %s failed: %s" % (q, str(e).splitlines()[0]), flush=True)
        open_count[0] += 1
        return "open " + q
    if a < 0.40:
        word = rng.choice(WORDS)
        vm.type_text(word, delay=0.03)
        return "type"
    if a < 0.52:
        vm.key("alt-tab", hold_ms=120)
        return "alt-tab"
    if a < 0.66:
        vm.key("alt-f4")
        open_count[0] = max(0, open_count[0] - 1)
        return "alt-f4"
    if a < 0.74:
        vm.key(rng.choice(["meta_l-left", "meta_l-right", "meta_l-up", "meta_l-down"]))
        return "snap"
    if a < 0.80:
        k = rng.choice(["2", "3"])
        vm.key("meta_l-" + k)
        time.sleep(0.6)
        vm.key("meta_l-1")
        return "workspace"
    if a < 0.92:
        vm.click(rng.randrange(40, w - 40), rng.randrange(60, h - 120))
        return "click"
    vm.scroll(rng.randrange(100, w - 100), rng.randrange(100, h - 150), rng.choice([-3, -1, 1, 3]))
    return "scroll"


def close_all(vm, max_presses=20):
    """Alt+F4 everything on desktops 1-3 (the measurement terminal is on 4)."""
    for ws in ("3", "2", "1"):
        vm.key("meta_l-" + ws)
        time.sleep(0.6)
        for _ in range(max_presses // 3):
            vm.key("alt-f4")
            time.sleep(0.8)
    vm.key("meta_l-1")
    time.sleep(T(3))


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--minutes", type=float, default=float(os.environ.get("MIKRO_SOAK_MIN", "10")))
    ap.add_argument("--seed", type=int, default=int(os.environ.get("MIKRO_SOAK_SEED", "0")) or int(time.time()))
    ap.add_argument("--sample-every", type=float, default=120.0, help="seconds between memory samples")
    ap.add_argument("--max-drift-mib", type=float, default=64.0)
    a = ap.parse_args()
    rng = random.Random(a.seed)
    print("soak: %.1f min, seed %d" % (a.minutes, a.seed), flush=True)

    vm = MikroVM("soak", keep=True)
    rows = []
    ok = False
    try:
        vm.start()
        vm.wait_desktop()
        w, h = vm.screen_size()
        vm.key("meta_l-shift-4")          # park the auto-spawned terminal on desktop 4
        time.sleep(T(1.5))
        base = measure(vm)
        t0 = time.time()
        rows.append((0.0, base["frames"], base.get("heap"), base.get("procs"), "baseline"))
        print("  baseline %s" % base, flush=True)
        last_sample = time.time()
        steps = 0
        open_count = [0]
        while time.time() - t0 < a.minutes * 60:
            act = churn_step(vm, rng, w, h, open_count)
            steps += 1
            time.sleep(rng.uniform(0.2, 1.2))
            vm.check_crash()
            if time.time() - last_sample >= a.sample_every:
                s = measure(vm)
                el = time.time() - t0
                rows.append((el, s["frames"], s.get("heap"), s.get("procs"), "churn"))
                print("  t=%5.0fs steps=%d frames=%d (%+.1f MiB) heap=%s procs=%s last=%s" % (
                    el, steps, s["frames"], (s["frames"] - base["frames"]) * 4 / 1024.0,
                    s.get("heap"), s.get("procs"), act), flush=True)
                last_sample = time.time()
        close_all(vm)
        compositor_alive(vm)
        end = measure(vm)
        rows.append((time.time() - t0, end["frames"], end.get("heap"), end.get("procs"), "after-close"))
        drift = (end["frames"] - base["frames"]) * 4 / 1024.0
        print("\nsoak summary: %d steps in %.1f min; frames %d -> %d (%+.1f MiB); heap %s -> %s; procs %s -> %s"
              % (steps, (time.time() - t0) / 60, base["frames"], end["frames"], drift, base.get("heap"),
                 end.get("heap"), base.get("procs"), end.get("procs")))
        uf = vm.user_faults()
        print("user-mode fault lines: %d" % len(uf))
        no_new_kernel_faults(vm)
        if drift > a.max_drift_mib:
            print("soak: FAIL - memory drift %.1f MiB > %.1f MiB" % (drift, a.max_drift_mib))
        else:
            ok = True
            print("soak: PASS")
    except Exception as e:  # noqa: BLE001
        import traceback
        traceback.print_exc()
        print("soak: FAIL - %s" % str(e).splitlines()[0])
    finally:
        with open(os.path.join(vm.workdir, "soak.csv"), "w") as f:
            f.write("elapsed_s,frames,heap_bytes,procs,phase\n")
            for r in rows:
                f.write("%.0f,%s,%s,%s,%s\n" % r)
        print("artifacts: %s (soak.csv, serial.log, screenshots)" % vm.workdir)
        vm.failed = not ok
        vm.stop()
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
