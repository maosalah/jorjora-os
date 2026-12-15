#!/usr/bin/env python3
"""Input latency: inject a key into the focused terminal over QMP and time
until the echoed glyph changes the screen (polling screendumps of the whole
frame, so the resolution is one screendump, ~30-120 ms). Reports min/median/
p90 and fails when the median exceeds MIKRO_LATENCY_MAX_MS (default 2000 ms,
generous for TCG; on KVM expect well under 100 ms).
"""

import os
import time

from _common import T, check, dark_bbox, focus_terminal, main


def measure(vm, n=12):
    bb = focus_terminal(vm)
    rect = (bb[0], bb[1], bb[2] - bb[0], bb[3] - bb[1])
    samples = []
    for i in range(n):
        ref = vm.wait_screen_stable(timeout=10, settle=0.5)
        ch = "abcdefghijkl"[i % 12]
        t0 = time.time()
        vm.key(ch, hold_ms=30, delay=0)
        deadline = t0 + T(15)
        while True:
            img = vm.screendump()
            if ref.diff_fraction(img, *rect, tol=24) > 0.0003:
                samples.append((time.time() - t0) * 1000.0)
                break
            if time.time() > deadline:
                samples.append(float("inf"))
                break
    vm.key("ctrl-u")              # clear the line (best effort)
    for _ in range(n):
        vm.key("backspace", delay=0.02)
    return samples


def terminal_echo(vm):
    s = sorted(measure(vm))
    fin = [x for x in s if x != float("inf")]
    check(len(fin) >= len(s) - 1, "%d keystrokes never echoed" % (len(s) - len(fin)))
    med = fin[len(fin) // 2]
    p90 = fin[min(len(fin) - 1, int(len(fin) * 0.9))]
    print("input latency (key -> terminal frame): min %.0f ms, median %.0f ms, p90 %.0f ms, n=%d"
          % (fin[0], med, p90, len(fin)))
    limit = float(os.environ.get("MIKRO_LATENCY_MAX_MS", "2000"))
    check(med <= limit, "median latency %.0f ms > %.0f ms" % (med, limit))


CASES = [("terminal_echo", terminal_echo)]

if __name__ == "__main__":
    main(CASES, "input_latency")
