#!/usr/bin/env python3
"""MikroOS QEMU test harness (Python 3.8+, standard library only).

Boots a *scratch copy* of the bootimage with a blank data disk, drives the guest
through QMP (keyboard + absolute usb-tablet pointer), takes screendumps, waits on
serial-log patterns and logs in through the first-boot password flow.

Nothing in the repository is ever written: the bootimage is copied into a work
directory, the data disk is a fresh zero-filled image (the OS formats it on first
boot), and the QMP socket uses a short *relative* path inside the work directory
(unix socket paths must stay under ~104 bytes on macOS).

Typical use::

    from qemu_harness import MikroVM
    with MikroVM("smoke") as vm:
        vm.wait_desktop()           # boot + first-boot login
        vm.key("meta_l")            # tap Super -> launcher
        vm.type_text("calc\\n")
        vm.wait_serial(r"\\[exec\\] ELF '/apps/calculator'")
        img = vm.screendump()

Environment knobs (all optional):
    MIKRO_IMG        bootimage (default <repo>/target/x86_64-unknown-none/debug/bootimage-mikro_os.bin)
    MIKRO_TEST_DIR   parent dir for per-test work dirs (default $TMPDIR/mikro-tests)
    MIKRO_ACCEL      QEMU -accel (default tcg,thread=multi,tb-size=1024; "kvm" on Linux CI with /dev/kvm)
    MIKRO_MEM        guest RAM (default 4G)
    MIKRO_SMP        vCPUs (default 1)
    MIKRO_TIME_SCALE multiply every timeout (default 1.0; raise on slow hosts)
    MIKRO_PASSWORD   password used for first-boot setup/login (default "secret1")
    MIKRO_KEEP       1 = keep the work dir (serial log, screenshots) after a pass
    MIKRO_CLICK_HOLD seconds a mouse button is held per click (default 0.3)
    MIKRO_ONLY       comma-separated substrings: run only matching scenarios
    MIKRO_JUNIT      write a JUnit XML report of the scenario results here
    MIKRO_STRICT     1 = count XFAIL (known product gaps) as failures
"""

from __future__ import annotations

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from typing import Callable, Iterable, List, Optional, Sequence, Tuple

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DEFAULT_IMG = os.path.join(ROOT, "target", "x86_64-unknown-none", "debug", "bootimage-mikro_os.bin")

TIME_SCALE = float(os.environ.get("MIKRO_TIME_SCALE", "1.0"))
CLICK_HOLD = float(os.environ.get("MIKRO_CLICK_HOLD", "0.3"))

# Kernel death (mirrors scripts/boot-smoke.sh).
CRASH_RE = re.compile(
    r"KERNEL PANIC|MIKROOS-CRASH-BEGIN|NESTED KERNEL PANIC|DOUBLE FAULT|^(\[ *[0-9]+\] )?Panic: "
    r"|PAGE FAULT|GENERAL PROTECTION FAULT|MACHINE CHECK|\[OOM\] Kernel heap",
    re.M,
)
USER_FAULT_RE = re.compile(r"\[fault\]")

# Boot / session milestones.
RE_COMPOSITOR = r"\[compositor\] starting"
RE_GREETER = r"\[greeter\] entering main loop"
RE_LOGIN_OK = r"\[greeter\] (initial password set; )?login ok"
RE_SESSION = r"\[compositor\] session established"
RE_TERMINAL_READY = r"\[terminal\] (content ready|t3: first content rendered)"


class HarnessError(Exception):
    pass


class GuestCrash(HarnessError):
    pass


class Skip(Exception):
    """Raised by a scenario that cannot run on this build (reported as SKIP)."""


class KnownGap(Exception):
    """A documented product gap the scenario detected (reported as XFAIL, not a failure).
    Set MIKRO_STRICT=1 to count these as failures."""


def T(secs: float) -> float:
    return secs * TIME_SCALE


# ── Images ──────────────────────────────────────────────────────────────────


class Image:
    """A packed RGB image (as produced by QMP screendump in PPM format)."""

    def __init__(self, w: int, h: int, rgb: bytes):
        self.w, self.h, self.rgb = w, h, rgb

    @classmethod
    def load_ppm(cls, path: str) -> "Image":
        with open(path, "rb") as f:
            data = f.read()
        # Header: P6 <ws> W <ws> H <ws> MAXVAL <single ws> data (comments allowed).
        tokens: List[bytes] = []
        i = 0
        while len(tokens) < 4:
            while data[i:i + 1].isspace():
                i += 1
            if data[i:i + 1] == b"#":
                while data[i:i + 1] not in (b"\n", b""):
                    i += 1
                continue
            j = i
            while not data[j:j + 1].isspace():
                j += 1
            tokens.append(data[i:j])
            i = j
        i += 1
        if tokens[0] != b"P6" or int(tokens[3]) != 255:
            raise HarnessError("unsupported PPM in %s: %r" % (path, tokens))
        w, h = int(tokens[1]), int(tokens[2])
        return cls(w, h, data[i:i + w * h * 3])

    def save_ppm(self, path: str) -> None:
        with open(path, "wb") as f:
            f.write(b"P6\n%d %d\n255\n" % (self.w, self.h))
            f.write(self.rgb)

    def px(self, x: int, y: int) -> Tuple[int, int, int]:
        o = (y * self.w + x) * 3
        return self.rgb[o], self.rgb[o + 1], self.rgb[o + 2]

    def region(self, x: int, y: int, w: int, h: int) -> bytes:
        x0, y0 = max(0, x), max(0, y)
        x1, y1 = min(self.w, x + w), min(self.h, y + h)
        out = bytearray()
        for yy in range(y0, y1):
            o = (yy * self.w + x0) * 3
            out += self.rgb[o:o + (x1 - x0) * 3]
        return bytes(out)

    def mean(self, x: int = 0, y: int = 0, w: Optional[int] = None, h: Optional[int] = None) -> Tuple[float, float, float]:
        r = self.region(x, y, w if w is not None else self.w, h if h is not None else self.h)
        n = max(1, len(r) // 3)
        return (sum(r[0::3]) / n, sum(r[1::3]) / n, sum(r[2::3]) / n)

    def luma(self, *a) -> float:
        r, g, b = self.mean(*a)
        return 0.299 * r + 0.587 * g + 0.114 * b

    def diff_fraction(self, other: "Image", x: int = 0, y: int = 0, w: Optional[int] = None,
                      h: Optional[int] = None, tol: int = 16) -> float:
        """Fraction of pixels in the rect whose max channel delta exceeds `tol`."""
        if (self.w, self.h) != (other.w, other.h):
            return 1.0
        a = self.region(x, y, w if w is not None else self.w, h if h is not None else self.h)
        b = other.region(x, y, w if w is not None else self.w, h if h is not None else self.h)
        n = len(a) // 3
        if n == 0:
            return 0.0
        diff = 0
        # Sample every pixel; stride 1 on small rects, coarser on full screens.
        step = 1 if n < 200_000 else 3
        tot = 0
        for p in range(0, n, step):
            o = p * 3
            tot += 1
            if (abs(a[o] - b[o]) > tol or abs(a[o + 1] - b[o + 1]) > tol or abs(a[o + 2] - b[o + 2]) > tol):
                diff += 1
        return diff / max(1, tot)

    def bbox_of_change(self, other: "Image", tol: int = 24, step: int = 4) -> Optional[Tuple[int, int, int, int]]:
        """Bounding box (x0, y0, x1, y1) of pixels that differ (sampled on a grid)."""
        if (self.w, self.h) != (other.w, other.h):
            return (0, 0, self.w, self.h)
        x0 = y0 = 1 << 30
        x1 = y1 = -1
        a, b, w = self.rgb, other.rgb, self.w
        for y in range(0, self.h, step):
            row = y * w * 3
            for x in range(0, w, step):
                o = row + x * 3
                if abs(a[o] - b[o]) > tol or abs(a[o + 1] - b[o + 1]) > tol or abs(a[o + 2] - b[o + 2]) > tol:
                    x0, y0, x1, y1 = min(x0, x), min(y0, y), max(x1, x), max(y1, y)
        return None if x1 < 0 else (x0, y0, x1 + step, y1 + step)


# ── QMP ─────────────────────────────────────────────────────────────────────


class QMP:
    def __init__(self, path: str, timeout: float = 30.0):
        self.path = path
        self.sock: Optional[socket.socket] = None
        self.buf = b""
        self.events: List[dict] = []
        deadline = time.time() + timeout
        last: Optional[Exception] = None
        while time.time() < deadline:
            try:
                s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                s.connect(path)
                self.sock = s
                break
            except OSError as e:  # QEMU not listening yet
                last = e
                time.sleep(0.2)
        if self.sock is None:
            raise HarnessError("cannot connect QMP socket %s: %s" % (path, last))
        self.sock.settimeout(timeout)
        greeting = self._read_msg()
        if "QMP" not in greeting:
            raise HarnessError("bad QMP greeting: %r" % greeting)
        self.cmd("qmp_capabilities")

    def _read_msg(self) -> dict:
        while b"\n" not in self.buf:
            chunk = self.sock.recv(65536)
            if not chunk:
                raise HarnessError("QMP connection closed")
            self.buf += chunk
        line, self.buf = self.buf.split(b"\n", 1)
        return json.loads(line.decode("utf-8", "replace"))

    def cmd(self, name: str, args: Optional[dict] = None, timeout: float = 60.0) -> object:
        msg = {"execute": name}
        if args:
            msg["arguments"] = args
        self.sock.settimeout(timeout)
        self.sock.sendall(json.dumps(msg).encode() + b"\n")
        while True:
            r = self._read_msg()
            if "event" in r:
                self.events.append(r)
                continue
            if "error" in r:
                raise HarnessError("QMP %s failed: %s" % (name, r["error"]))
            return r.get("return")

    def hmp(self, line: str) -> str:
        return str(self.cmd("human-monitor-command", {"command-line": line}))

    def close(self) -> None:
        try:
            if self.sock:
                self.sock.close()
        finally:
            self.sock = None


# ── Key mapping (US layout) ─────────────────────────────────────────────────

_CHAR_KEYS = {
    " ": ("spc", False), "\n": ("ret", False), "\t": ("tab", False), "\b": ("backspace", False),
    "-": ("minus", False), "_": ("minus", True), "=": ("equal", False), "+": ("equal", True),
    "[": ("bracket_left", False), "{": ("bracket_left", True), "]": ("bracket_right", False),
    "}": ("bracket_right", True), ";": ("semicolon", False), ":": ("semicolon", True),
    "'": ("apostrophe", False), '"': ("apostrophe", True), ",": ("comma", False), "<": ("comma", True),
    ".": ("dot", False), ">": ("dot", True), "/": ("slash", False), "?": ("slash", True),
    "\\": ("backslash", False), "|": ("backslash", True), "`": ("grave_accent", False),
    "~": ("grave_accent", True), "!": ("1", True), "@": ("2", True), "#": ("3", True), "$": ("4", True),
    "%": ("5", True), "^": ("6", True), "&": ("7", True), "*": ("8", True), "(": ("9", True), ")": ("0", True),
}

_ALIASES = {"super": "meta_l", "win": "meta_l", "enter": "ret", "esc": "esc", "escape": "esc",
            "ctrl": "ctrl", "control": "ctrl", "shift": "shift", "alt": "alt", "del": "delete",
            "space": "spc", "pgup": "pgup", "pgdn": "pgdn", "bksp": "backspace"}


def char_to_key(c: str) -> Tuple[str, bool]:
    if c in _CHAR_KEYS:
        return _CHAR_KEYS[c]
    if "a" <= c <= "z" or "0" <= c <= "9":
        return c, False
    if "A" <= c <= "Z":
        return c.lower(), True
    raise HarnessError("no key mapping for %r" % c)


# ── VM ──────────────────────────────────────────────────────────────────────


class MikroVM:
    """One QEMU instance on a scratch copy of the bootimage + a blank data disk."""

    TABLET_MAX = 0x7FFF

    def __init__(self, name: str = "vm", *, image: Optional[str] = None, smp: Optional[int] = None,
                 mem: Optional[str] = None, accel: Optional[str] = None, disk_mb: int = 64,
                 extra_args: Sequence[str] = (), workdir: Optional[str] = None, net: bool = True,
                 password: Optional[str] = None, keep: Optional[bool] = None, verbose: bool = True):
        self.name = name
        self.image = image or os.environ.get("MIKRO_IMG", DEFAULT_IMG)
        self.smp = int(smp or os.environ.get("MIKRO_SMP", "1"))
        self.mem = mem or os.environ.get("MIKRO_MEM", "4G")
        self.accel = accel or os.environ.get("MIKRO_ACCEL", "tcg,thread=multi,tb-size=1024")
        self.disk_mb = disk_mb
        self.extra_args = list(extra_args)
        self.net = net
        self.password = password or os.environ.get("MIKRO_PASSWORD", "secret1")
        self.keep = keep if keep is not None else os.environ.get("MIKRO_KEEP") == "1"
        self.verbose = verbose
        parent = os.environ.get("MIKRO_TEST_DIR") or os.path.join(tempfile.gettempdir(), "mikro-tests")
        os.makedirs(parent, exist_ok=True)
        self.workdir = workdir or tempfile.mkdtemp(prefix=name + ".", dir=parent)
        os.makedirs(self.workdir, exist_ok=True)
        self.serial_path = os.path.join(self.workdir, "serial.log")
        self.proc: Optional[subprocess.Popen] = None
        self.qmp: Optional[QMP] = None
        self.screen: Optional[Tuple[int, int]] = None
        self.mark = 0          # serial offset: wait_serial() searches from here by default
        self.shot_n = 0
        self.failed = False
        self.t0 = time.time()
        self.logged_in = False

    # ── lifecycle ──
    def log(self, msg: str) -> None:
        if self.verbose:
            print("[%6.1fs %s] %s" % (time.time() - self.t0, self.name, msg), flush=True)

    def start(self) -> "MikroVM":
        if not os.path.isfile(self.image):
            raise HarnessError("bootimage not found: %s (run `cargo bootimage`)" % self.image)
        if not shutil.which("qemu-system-x86_64"):
            raise HarnessError("qemu-system-x86_64 not in PATH")
        shutil.copyfile(self.image, os.path.join(self.workdir, "boot.bin"))
        # MIKRO_DISK_SRC: boot a scratch copy of an existing data disk (e.g. a
        # user's hdd.img) instead of a blank one.
        src = os.environ.get("MIKRO_DISK_SRC")
        if src:
            shutil.copyfile(src, os.path.join(self.workdir, "hdd.img"))
        else:
            with open(os.path.join(self.workdir, "hdd.img"), "wb") as f:
                f.truncate(self.disk_mb * 1024 * 1024)
        open(self.serial_path, "wb").close()
        for s in ("q.sock",):
            try:
                os.unlink(os.path.join(self.workdir, s))
            except FileNotFoundError:
                pass
        args = [
            "qemu-system-x86_64",
            "-accel", self.accel, "-cpu", "max", "-m", self.mem, "-smp", str(self.smp),
            "-vga", "none", "-device", "virtio-gpu-pci",
            "-device", "AC97,audiodev=snd0", "-audiodev", "none,id=snd0",
            "-display", "none", "-monitor", "none", "-no-reboot",
            "-serial", "file:serial.log",
            "-qmp", "unix:q.sock,server=on,wait=off",
            "-device", "isa-debug-exit,iobase=0xf4,iosize=0x04",
            "-drive", "format=raw,file=boot.bin",
            "-drive", "id=hdd,file=hdd.img,format=raw,if=ide,index=1,media=disk",
            "-device", "qemu-xhci", "-device", "usb-kbd", "-device", "usb-tablet",
        ]
        if self.net:
            args += ["-netdev", "user,id=net0", "-device", "rtl8139,netdev=net0,id=nic0"]
        args += self.extra_args
        self.log("starting QEMU in %s (smp=%d mem=%s accel=%s)" % (self.workdir, self.smp, self.mem, self.accel))
        self.qemu_stderr = open(os.path.join(self.workdir, "qemu.stderr"), "wb")
        # cwd=workdir keeps every socket/file path short and relative.
        self.proc = subprocess.Popen(args, cwd=self.workdir, stdin=subprocess.DEVNULL,
                                     stdout=self.qemu_stderr, stderr=subprocess.STDOUT)
        self.t0 = time.time()
        cwd = os.getcwd()
        try:
            os.chdir(self.workdir)
            self.qmp = QMP("q.sock")
        finally:
            os.chdir(cwd)
        return self

    def stop(self) -> None:
        if self.qmp:
            try:
                self.qmp.cmd("quit", timeout=5)
            except Exception:
                pass
            self.qmp.close()
            self.qmp = None
        if self.proc:
            try:
                self.proc.wait(timeout=10)
            except subprocess.TimeoutExpired:
                self.proc.terminate()
                try:
                    self.proc.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    self.proc.kill()
                    self.proc.wait()
            self.proc = None
        if getattr(self, "qemu_stderr", None):
            self.qemu_stderr.close()
        if not self.failed and not self.keep:
            shutil.rmtree(self.workdir, ignore_errors=True)
        else:
            self.log("artifacts kept in %s" % self.workdir)

    def __enter__(self) -> "MikroVM":
        return self.start()

    def __exit__(self, et, ev, tb) -> None:
        if et is not None and et not in (Skip, KnownGap):
            self.failed = True
            try:
                self.screendump("failure")
            except Exception:
                pass
            sys.stdout.write("----- serial tail (%s) -----\n%s\n" % (self.serial_path, self.serial_tail(60)))
        self.stop()

    def alive(self) -> bool:
        return self.proc is not None and self.proc.poll() is None

    # ── serial ──
    def serial(self) -> str:
        with open(self.serial_path, "rb") as f:
            return f.read().decode("utf-8", "replace").replace("\r", "")

    def serial_tail(self, n: int = 40) -> str:
        return "\n".join(self.serial().splitlines()[-n:])

    def set_mark(self) -> int:
        """Remember the current end of the serial log; later waits start here."""
        self.mark = len(self.serial())
        return self.mark

    def since(self, mark: Optional[int] = None) -> str:
        return self.serial()[self.mark if mark is None else mark:]

    def check_crash(self) -> None:
        text = self.serial()
        m = CRASH_RE.search(text)
        if m:
            time.sleep(1.5)
            raise GuestCrash("kernel crash marker: %r\n%s" % (m.group(0), self.serial_tail(40)))
        if self.proc is not None and self.proc.poll() is not None:
            raise GuestCrash("QEMU exited (rc=%s)" % self.proc.returncode)

    def wait_serial(self, pattern: str, timeout: float = 60.0, since: Optional[int] = None,
                    count: int = 1) -> re.Match:
        """Wait for `pattern` (regex) to appear `count` times after `since` (default: mark)."""
        rx = re.compile(pattern, re.M)
        start = self.mark if since is None else since
        deadline = time.time() + T(timeout)
        while True:
            text = self.serial()[start:]
            ms = list(rx.finditer(text))
            if len(ms) >= count:
                return ms[count - 1]
            self.check_crash()
            if time.time() > deadline:
                raise HarnessError("timeout (%.0fs) waiting for /%s/ x%d\n--- serial tail ---\n%s"
                                   % (T(timeout), pattern, count, self.serial_tail(30)))
            time.sleep(0.25)

    def count_serial(self, pattern: str, since: Optional[int] = None) -> int:
        return len(re.findall(pattern, self.serial()[self.mark if since is None else since:], re.M))

    def user_faults(self, since: int = 0) -> List[str]:
        return [l for l in self.serial()[since:].splitlines() if USER_FAULT_RE.search(l)]

    # ── screen ──
    def screendump(self, label: Optional[str] = None) -> Image:
        self.shot_n += 1
        fname = "shot%03d%s.ppm" % (self.shot_n, ("-" + label) if label else "")
        # QMP resolves relative filenames against QEMU's cwd (= workdir).
        self.qmp.cmd("screendump", {"filename": fname}, timeout=30)
        path = os.path.join(self.workdir, fname)
        for _ in range(50):
            if os.path.exists(path) and os.path.getsize(path) > 0:
                break
            time.sleep(0.05)
        img = Image.load_ppm(path)
        self.screen = (img.w, img.h)
        if not label and not self.keep:
            # Unlabelled shots are scratch (polling); keep labelled ones as evidence.
            try:
                os.unlink(path)
            except OSError:
                pass
        return img

    def screen_size(self) -> Tuple[int, int]:
        if self.screen is None:
            self.screendump()
        return self.screen

    def wait_screen_change(self, ref: Image, timeout: float = 20.0, frac: float = 0.002,
                           rect: Optional[Tuple[int, int, int, int]] = None, tol: int = 16) -> Image:
        deadline = time.time() + T(timeout)
        while True:
            img = self.screendump()
            r = rect or (0, 0, img.w, img.h)
            if ref.diff_fraction(img, *r, tol=tol) > frac:
                return img
            self.check_crash()
            if time.time() > deadline:
                raise HarnessError("screen did not change within %.0fs" % T(timeout))
            time.sleep(0.2)

    def wait_screen_stable(self, timeout: float = 30.0, settle: float = 1.0, frac: float = 0.001) -> Image:
        """Wait until two screendumps `settle` seconds apart match (animations done)."""
        deadline = time.time() + T(timeout)
        prev = self.screendump()
        while True:
            time.sleep(settle)
            cur = self.screendump()
            if prev.diff_fraction(cur, tol=8) <= frac:
                return cur
            if time.time() > deadline:
                return cur
            self.check_crash()
            prev = cur

    # ── input ──
    def _abs(self, x: int, y: int) -> Tuple[int, int]:
        w, h = self.screen_size()
        x = min(max(int(x), 0), w - 1)
        y = min(max(int(y), 0), h - 1)
        return (x * self.TABLET_MAX // max(1, w - 1), y * self.TABLET_MAX // max(1, h - 1))

    def _send(self, events: List[dict]) -> None:
        self.qmp.cmd("input-send-event", {"events": events})

    def move(self, x: int, y: int) -> None:
        ax, ay = self._abs(x, y)
        self._send([{"type": "abs", "data": {"axis": "x", "value": ax}},
                    {"type": "abs", "data": {"axis": "y", "value": ay}}])
        self.pointer = (x, y)

    def button(self, down: bool, btn: str = "left") -> None:
        self._send([{"type": "btn", "data": {"down": down, "button": btn}}])

    def click(self, x: int, y: int, btn: str = "left", hold: Optional[float] = None, settle: float = 0.3) -> None:
        """Absolute click. The pointer is parked on the target first and the button is
        held for `hold` seconds (default MIKRO_CLICK_HOLD=0.3): the guest samples button
        *levels* once per compositor frame, so a press+release shorter than a frame
        (easily 100-300 ms under loaded TCG) can be missed entirely."""
        hold = CLICK_HOLD if hold is None else hold
        self.move(x, y)
        time.sleep(0.2)
        self.move(x + 1, y)
        self.move(x, y)
        time.sleep(0.1)
        self.button(True, btn)
        time.sleep(hold)
        self.move(x, y)
        self.button(False, btn)
        time.sleep(0.05)
        self.move(x, y)
        time.sleep(settle)

    def double_click(self, x: int, y: int) -> None:
        self.move(x, y)
        time.sleep(0.15)
        for _ in range(2):
            self.button(True)
            time.sleep(0.06)
            self.button(False)
            time.sleep(0.08)
        time.sleep(0.25)

    def drag(self, x0: int, y0: int, x1: int, y1: int, steps: int = 12, step_delay: float = 0.1) -> None:
        """Press at (x0,y0), move in `steps` increments, release at (x1,y1). The press and
        release are each held for a full CLICK_HOLD so the compositor sees both levels."""
        self.move(x0, y0)
        time.sleep(0.25)
        self.button(True)
        time.sleep(CLICK_HOLD + 0.1)
        for i in range(1, steps + 1):
            self.move(x0 + (x1 - x0) * i // steps, y0 + (y1 - y0) * i // steps)
            time.sleep(step_delay)
        time.sleep(CLICK_HOLD)
        self.button(False)
        time.sleep(0.1)
        self.move(x1, y1)
        time.sleep(0.3)

    def scroll(self, x: int, y: int, clicks: int) -> None:
        self.move(x, y)
        btn = "wheel-up" if clicks > 0 else "wheel-down"
        for _ in range(abs(clicks)):
            self.button(True, btn)
            self.button(False, btn)
            time.sleep(0.05)

    def key(self, combo: str, hold_ms: int = 80, delay: float = 0.12) -> None:
        """Press a chord like "alt-tab", "ctrl-alt-right", "meta_l", "ret", "a"."""
        keys = []
        for k in combo.split("-") if combo != "-" else ["minus"]:
            k = _ALIASES.get(k.lower(), k.lower())
            keys.append({"type": "qcode", "data": k})
        self.qmp.cmd("send-key", {"keys": keys, "hold-time": hold_ms})
        time.sleep(delay)

    def key_down(self, k: str) -> None:
        self._send([{"type": "key", "data": {"down": True, "key": {"type": "qcode", "data": _ALIASES.get(k, k)}}}])

    def key_up(self, k: str) -> None:
        self._send([{"type": "key", "data": {"down": False, "key": {"type": "qcode", "data": _ALIASES.get(k, k)}}}])

    def type_text(self, text: str, delay: float = 0.06) -> None:
        for c in text:
            k, shift = char_to_key(c)
            self.key(("shift-" + k) if shift else k, hold_ms=40, delay=delay)

    def hmp(self, line: str) -> str:
        return self.qmp.hmp(line)

    # ── flows ──
    def wait_boot(self, timeout: float = 420.0) -> None:
        self.wait_serial(RE_COMPOSITOR, timeout=timeout, since=0)
        self.wait_serial(RE_GREETER, timeout=timeout, since=0)
        self.log("greeter up")

    def wait_greeter_drawn(self, timeout: float = 120.0) -> Image:
        """The greeter logs its main loop before its first full frame lands; wait for a
        non-black, stable screen."""
        deadline = time.time() + T(timeout)
        while True:
            img = self.screendump()
            if img.luma() > 12:
                break
            if time.time() > deadline:
                raise HarnessError("greeter never drew a frame")
            time.sleep(1.0)
        return self.wait_screen_stable(timeout=30, settle=1.0)

    def greeter_root_avatar(self, n_users: int = 2) -> Tuple[int, int]:
        """Centre of the root avatar in the greeter's user selector (greeter/src/main.rs
        `layout`/`avatar_pos`: sel_cy = h*44/100, gap = 2*46+56; root is first)."""
        w, h = self.screen_size()
        gap = 46 * 2 + 56
        total = (n_users - 1) * gap
        return (w // 2 - total // 2, h * 44 // 100)

    def login(self, password: Optional[str] = None, method: str = "mouse", timeout: float = 240.0) -> None:
        """Log root in. On a blank disk the greeter runs the first-boot flow: the first
        submit returns SETUP_REQUIRED, then the password is entered and confirmed. On
        later locks a single entry suffices; the loop stops as soon as login succeeds."""
        pw = password or self.password
        self.wait_greeter_drawn()
        mark = self.set_mark()
        if method == "mouse":
            x, y = self.greeter_root_avatar()
            self.log("clicking root avatar at (%d,%d)" % (x, y))
            self.click(x, y)
        else:
            self.log("selecting root with the keyboard (Enter)")
            self.key("ret")
        time.sleep(T(2.0))
        for attempt in range(4):
            self.type_text(pw)
            self.key("ret")
            try:
                self.wait_serial(RE_LOGIN_OK, timeout=8 if attempt < 3 else 30, since=mark)
                break
            except HarnessError:
                if attempt == 3:
                    raise HarnessError("login did not succeed after 4 submissions\n" + self.serial_tail(30))
                time.sleep(T(1.0))
        self.log("login ok")
        if self.logged_in:
            # Unlock of an existing session: no new "session established"; the
            # lock greeter exits and its window is reaped instead.
            self.wait_serial(r"\[compositor\] (reap_dead_externals|DETACH window_id)", timeout=timeout, since=mark)
        else:
            self.wait_serial(RE_SESSION, timeout=timeout, since=mark)
        self.logged_in = True

    def wait_desktop(self, method: str = "mouse", terminal: bool = True, timeout: float = 420.0) -> Image:
        """Boot + log in + wait for the auto-spawned terminal and a settled desktop."""
        self.wait_boot(timeout)
        self.login(method=method)
        if terminal:
            self.wait_serial(RE_TERMINAL_READY, timeout=240)
            self.pin_terminal_theme()
        img = self.wait_screen_stable(timeout=60, settle=1.5)
        self.screendump("desktop")
        self.log("desktop ready")
        return img

    def pin_terminal_theme(self) -> None:
        """The terminal's default theme follows the system (light on the default
        light desktop); scenarios locate it as the big DARK window, so pin the
        Dark theme through /etc/terminal.conf (the terminal re-applies it live).
        The freshly logged-in terminal has keyboard focus. MIKRO_TERM_THEME=auto
        keeps the system-following default."""
        theme = os.environ.get("MIKRO_TERM_THEME", "0")
        if theme == "auto":
            return
        time.sleep(T(1.5))
        mark = self.set_mark()
        self.type_text("echo theme=%s > /etc/terminal.conf\n" % theme, delay=0.08)
        try:
            self.wait_serial(r"launched /System/bin/echo as pid=\d+", timeout=60, since=mark)
        except HarnessError:
            self.log("warning: could not pin the terminal theme")
        time.sleep(T(2.5))


# ── scenario runner ─────────────────────────────────────────────────────────


class Result:
    def __init__(self, name: str, status: str, secs: float, detail: str = ""):
        self.name, self.status, self.secs, self.detail = name, status, secs, detail


def run_cases(cases: Sequence[Tuple[str, Callable[[], None]]], title: str) -> int:
    """Run (name, fn) pairs; print a PASS/FAIL/SKIP table; return a process exit code."""
    only = os.environ.get("MIKRO_ONLY")
    results: List[Result] = []
    for name, fn in cases:
        if only and not any(o.strip() and o.strip() in name for o in only.split(",")):
            continue
        t = time.time()
        print("=== %s: %s" % (title, name), flush=True)
        try:
            fn()
            results.append(Result(name, "PASS", time.time() - t))
        except Skip as e:
            results.append(Result(name, "SKIP", time.time() - t, str(e)))
        except KnownGap as e:
            st = "FAIL" if os.environ.get("MIKRO_STRICT") == "1" else "XFAIL"
            results.append(Result(name, st, time.time() - t, str(e)))
        except Exception as e:  # noqa: BLE001 - report every failure, keep going
            import traceback
            traceback.print_exc()
            results.append(Result(name, "FAIL", time.time() - t, str(e).splitlines()[0] if str(e) else type(e).__name__))
    print("\n===== %s results =====" % title)
    for r in results:
        print("  %-4s %-34s %6.0fs  %s" % (r.status, r.name, r.secs, r.detail[:110]))
    fails = sum(r.status == "FAIL" for r in results)
    print("%d passed, %d failed, %d skipped, %d xfail" % (
        sum(r.status == "PASS" for r in results), fails,
        sum(r.status == "SKIP" for r in results), sum(r.status == "XFAIL" for r in results)))
    junit = os.environ.get("MIKRO_JUNIT")
    if junit:
        _write_junit(junit, title, results)
    return 1 if fails else 0


def _write_junit(path: str, title: str, results: Sequence["Result"]) -> None:
    from xml.sax.saxutils import escape, quoteattr
    out = ['<?xml version="1.0" encoding="UTF-8"?>',
           '<testsuite name=%s tests="%d">' % (quoteattr(title), len(results))]
    for r in results:
        out.append('  <testcase classname=%s name=%s time="%.1f">' % (quoteattr(title), quoteattr(r.name), r.secs))
        if r.status == "FAIL":
            out.append('    <failure message=%s/>' % quoteattr(r.detail))
        elif r.status in ("SKIP", "XFAIL"):
            out.append('    <skipped message=%s/>' % quoteattr(r.status + ": " + r.detail))
        out.append("  </testcase>")
    out.append("</testsuite>")
    with open(path, "w") as f:
        f.write("\n".join(out) + "\n")


def check(cond: bool, msg: str) -> None:
    if not cond:
        raise AssertionError(msg)


if __name__ == "__main__":
    # Manual driver: boot, log in, save a desktop screenshot, then exit.
    import argparse

    ap = argparse.ArgumentParser(description="Boot MikroOS, log in, take a screenshot.")
    ap.add_argument("--keyboard", action="store_true", help="log in with the keyboard instead of the mouse")
    ap.add_argument("--hold", type=float, default=0, help="keep the VM running N seconds after login")
    a = ap.parse_args()
    vm = MikroVM("manual", keep=True)
    with vm:
        vm.wait_desktop(method="keyboard" if a.keyboard else "mouse")
        print("screen %dx%d; artifacts in %s" % (vm.screen_size() + (vm.workdir,)))
        if a.hold:
            time.sleep(a.hold)
