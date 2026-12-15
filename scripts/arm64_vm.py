#!/usr/bin/env python3
"""Drive the aarch64 MikroOS GUI under QEMU/HVF for interactive tests.

Every command takes --dir D (a scratch directory holding the disk image,
monitor/QMP sockets and logs; keep its path short — unix socket paths must be
under ~100 bytes, so sockets are created relative to D).

  start  --kernel ELF [--fresh]   boot headless (blank 64 MiB disk with
         [--machine M] [--mem S]  --fresh) and wait for the login screen;
         [--qemu-arg A ...]       --machine/--mem override run-arm64.sh's
                                  -machine/-m (e.g. virt,gic-version=3, 4G),
                                  each --qemu-arg is passed to QEMU as is
                                  (write --qemu-arg=-append for dash values)
  start  --uefi ESP.IMG [--fresh] the same through AAVMF + the MikroOS UEFI
         [--no-wait]              loader (scripts/run-uefi.sh; MIKRO_TPM etc.
                                  pass through); --no-wait returns at once
                                  (e.g. to drive the boot menu with `key`)
  login  [--password P]           log in as root; on a fresh disk this runs
                                  the first-boot create + confirm flow
  click X Y [--right] [--double]  click at screen pixel (1024x768 display)
  drag X1 Y1 X2 Y2                press at 1, move to 2, release
  move X Y                        move the pointer
  scroll N                        wheel (N > 0 down, < 0 up)
  type TEXT                       type ASCII text (US layout)
  key COMBO [COMBO ...]           e.g. ret, esc, ctrl-s, shift-tab, ctrl-shift-z
  shot OUT.png                    screenshot
  log [N]                         last N lines of the serial log
  wait PATTERN [--timeout S]      wait until PATTERN appears in the serial log
  powerdown [--timeout S]         press the power key (QMP system_powerdown)
                                  and wait for the guest to power itself off
  stop                            power off the VM

The display is 1024x768; the pointer is a USB tablet driven through QMP
absolute events (the HMP mouse_move only delivers the first event).
"""
import argparse, json, os, socket, subprocess, sys, time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
W, H = 1024, 768


def _send_hmp(d, line):
    s = socket.socket(socket.AF_UNIX)
    s.connect("mon.sock")  # relative: cwd is the scratch dir (see main)
    s.recv(4096)
    s.sendall((line + "\n").encode())
    time.sleep(0.05)
    s.close()


class Qmp:
    def __init__(self, d):
        self.s = socket.socket(socket.AF_UNIX)
        self.s.connect("qmp.sock")
        self.f = self.s.makefile("rw")
        self.f.readline()
        self.cmd("qmp_capabilities")

    def cmd(self, c, args=None):
        self.f.write(json.dumps({"execute": c, "arguments": args or {}}) + "\n")
        self.f.flush()
        while True:
            r = json.loads(self.f.readline())
            if "return" in r or "error" in r:
                return r

    def events(self, evs):
        return self.cmd("input-send-event", {"events": evs})

    def move(self, x, y):
        self.events([
            {"type": "abs", "data": {"axis": "x", "value": int(x) * 32767 // W}},
            {"type": "abs", "data": {"axis": "y", "value": int(y) * 32767 // H}},
        ])

    def button(self, down, which="left"):
        self.events([{"type": "btn", "data": {"down": down, "button": which}}])

    def wheel(self, n):
        b = "wheel-down" if n > 0 else "wheel-up"
        for _ in range(abs(n)):
            self.button(True, b)
            self.button(False, b)
            time.sleep(0.05)


KEYMAP = {" ": "spc", "-": "minus", "=": "equal", "/": "slash", ".": "dot", ",": "comma",
          ";": "semicolon", "'": "apostrophe", "[": "bracket_left", "]": "bracket_right",
          "\\": "backslash", "`": "grave_accent", "\n": "ret", "\t": "tab"}
SHIFTED = {"_": "minus", "+": "equal", "?": "slash", ">": "dot", "<": "comma", ":": "semicolon",
           '"': "apostrophe", "{": "bracket_left", "}": "bracket_right", "|": "backslash",
           "~": "grave_accent", "!": "1", "@": "2", "#": "3", "$": "4", "%": "5", "^": "6",
           "&": "7", "*": "8", "(": "9", ")": "0"}


def type_text(d, text):
    for c in text:
        if c in SHIFTED:
            k = "shift-" + SHIFTED[c]
        elif c.isupper():
            k = "shift-" + c.lower()
        else:
            k = KEYMAP.get(c, c)
        _send_hmp(d, "sendkey " + k)
        time.sleep(0.06)


def serial(d):
    try:
        return open(os.path.join(d, "serial.log"), errors="ignore").read()
    except FileNotFoundError:
        return ""


def wait_for(d, pat, timeout):
    t0 = time.time()
    while time.time() - t0 < timeout:
        s = serial(d)
        if pat in s:
            return time.time() - t0
        if "KERNEL PANIC" in s or "Assertion failed" in s:
            sys.exit("guest crashed:\n" + s[-3000:])
        time.sleep(0.2)
    sys.exit("timeout waiting for %r" % pat)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--dir", required=True)
    sub = ap.add_subparsers(dest="cmd", required=True)
    p = sub.add_parser("start"); p.add_argument("--fresh", action="store_true")
    g = p.add_mutually_exclusive_group(required=True)
    g.add_argument("--kernel"); g.add_argument("--uefi", metavar="ESP")
    p.add_argument("--no-wait", action="store_true")
    p.add_argument("--machine"); p.add_argument("--mem"); p.add_argument("--qemu-arg", action="append", default=[])
    p = sub.add_parser("login"); p.add_argument("--password", default="secret1")
    p = sub.add_parser("click"); p.add_argument("x", type=int); p.add_argument("y", type=int)
    p.add_argument("--right", action="store_true"); p.add_argument("--double", action="store_true")
    p = sub.add_parser("drag"); [p.add_argument(n, type=int) for n in ("x1", "y1", "x2", "y2")]
    p = sub.add_parser("move"); p.add_argument("x", type=int); p.add_argument("y", type=int)
    p = sub.add_parser("scroll"); p.add_argument("n", type=int)
    p = sub.add_parser("type"); p.add_argument("text")
    p = sub.add_parser("key"); p.add_argument("combos", nargs="+")
    p = sub.add_parser("shot"); p.add_argument("out")
    p = sub.add_parser("log"); p.add_argument("n", type=int, nargs="?", default=40)
    p = sub.add_parser("wait"); p.add_argument("pattern"); p.add_argument("--timeout", type=float, default=60)
    p = sub.add_parser("powerdown"); p.add_argument("--timeout", type=float, default=60)
    sub.add_parser("stop")
    a = ap.parse_args()
    d = os.path.abspath(a.dir)
    os.makedirs(d, exist_ok=True)
    for attr in ("kernel", "out", "uefi"):
        if getattr(a, attr, None):
            setattr(a, attr, os.path.abspath(getattr(a, attr)))
    os.chdir(d)  # unix socket paths are length-limited: connect relative to d

    if a.cmd == "start":
        disk = os.path.join(d, "disk.img")
        if a.fresh or not os.path.exists(disk):
            with open(disk, "wb") as f:
                f.truncate(64 << 20)
        for s in ("mon.sock", "qmp.sock"):
            try:
                os.unlink(os.path.join(d, s))
            except FileNotFoundError:
                pass
        env = dict(os.environ, MIKRO_DISK=disk, MIKRO_HEADLESS="1")
        if a.machine:
            env["MIKRO_MACHINE"] = a.machine
        if a.mem:
            env["MIKRO_MEM"] = a.mem
        log = open(os.path.join(d, "serial.log"), "w")
        if a.uefi:
            env["MIKRO_RUNDIR"] = os.path.join(d, "run")
            cmd = [os.path.join(ROOT, "scripts/run-uefi.sh"), "aarch64", a.uefi]
        else:
            cmd = [os.path.join(ROOT, "scripts/run-arm64.sh"), os.path.abspath(a.kernel)]
        proc = subprocess.Popen(
            cmd + ["-monitor", "unix:mon.sock,server,nowait", "-qmp", "unix:qmp.sock,server,nowait"] + a.qemu_arg,
            cwd=d, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True)
        with open(os.path.join(d, "qemu.pid"), "w") as f:
            f.write(str(proc.pid))
        if a.no_wait:
            time.sleep(1)
            return
        t = wait_for(d, "[greeter] entering main loop", 90)
        time.sleep(1.5)
        print("login screen after %.1fs" % t)
    elif a.cmd == "login":
        fresh = "no /etc/shadow" in serial(d)
        q = Qmp(d)
        q.move(438, 337); time.sleep(0.3); q.button(True); time.sleep(0.1); q.button(False)
        time.sleep(1.5)
        type_text(d, a.password); _send_hmp(d, "sendkey ret")
        # First boot: create, then confirm. The confirm field takes a moment
        # to appear (keys typed before it are dropped), so retry until the
        # greeter reports success.
        for _ in range(4 if fresh else 0):
            if "login ok" in serial(d):
                break
            time.sleep(3)
            type_text(d, a.password); _send_hmp(d, "sendkey ret")
        wait_for(d, "[terminal] t3: first content rendered", 30)
        time.sleep(1.5)
        print("logged in")
    elif a.cmd in ("click", "drag", "move", "scroll"):
        q = Qmp(d)
        if a.cmd == "move":
            q.move(a.x, a.y)
        elif a.cmd == "scroll":
            q.wheel(a.n)
        elif a.cmd == "drag":
            q.move(a.x1, a.y1); time.sleep(0.2); q.button(True); time.sleep(0.15)
            steps = 8
            for i in range(1, steps + 1):
                q.move(a.x1 + (a.x2 - a.x1) * i // steps, a.y1 + (a.y2 - a.y1) * i // steps)
                time.sleep(0.05)
            time.sleep(0.1); q.button(False)
        else:
            b = "right" if a.right else "left"
            q.move(a.x, a.y); time.sleep(0.25)
            for _ in range(2 if a.double else 1):
                q.button(True, b); time.sleep(0.08); q.button(False, b); time.sleep(0.08)
        time.sleep(0.4)
    elif a.cmd == "type":
        type_text(d, a.text)
    elif a.cmd == "key":
        for c in a.combos:
            _send_hmp(d, "sendkey " + c); time.sleep(0.12)
    elif a.cmd == "shot":
        ppm = os.path.join(d, "shot.ppm")
        _send_hmp(d, "screendump shot.ppm"); time.sleep(0.8)
        subprocess.run(["sips", "-s", "format", "png", ppm, "--out", os.path.abspath(a.out)],
                       stdout=subprocess.DEVNULL, check=True)
        print(os.path.abspath(a.out))
    elif a.cmd == "log":
        print("\n".join(serial(d).splitlines()[-a.n:]))
    elif a.cmd == "wait":
        print("found after %.1fs" % wait_for(d, a.pattern, a.timeout))
    elif a.cmd == "powerdown":
        pid = int(open("qemu.pid").read())
        q = Qmp(d)
        q.cmd("system_powerdown")
        q.s.close()
        t0 = time.time()
        while time.time() - t0 < a.timeout:
            try:
                os.kill(pid, 0)
            except ProcessLookupError:
                print("powered off after %.1fs" % (time.time() - t0))
                return
            time.sleep(0.5)
        sys.exit("still running %.0fs after system_powerdown" % a.timeout)
    elif a.cmd == "stop":
        try:
            _send_hmp(d, "quit")
        except OSError:
            pass


if __name__ == "__main__":
    main()
