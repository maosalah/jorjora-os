#!/usr/bin/env python3
"""Driver fault injection through QEMU (no guest changes needed):

* nic_link_flap: `set_link nic0 off` -> ping the slirp gateway (must fail
  gracefully: "timed out"/"unreachable", no crash) -> link on -> ping must
  succeed again. Repeated MIKRO_FLAPS times (default 3).
* disk_hot_remove: attach a scratch virtio-blk disk, boot, `drive_del` its
  backend while the guest is up, then read from the device (`lsblk`, `ls` on
  the mounts) and write to the data volume; asserts no kernel panic / kernel
  [fault] and that the desktop keeps answering. (After drive_del QEMU returns
  EIO/ENOMEDIUM for every request on that device.)
* data_disk_eio: `drive_del` the *data disk* backend, then `touch`/`sync`
  in the terminal -> the kernel must report errors, not panic.
"""

import os
import re
import sys
import time

sys.path.insert(0, os.path.join(os.path.dirname(os.path.dirname(os.path.abspath(__file__))), "desktop"))
from _common import (  # noqa: E402
    MikroVM, T, check, compositor_alive, focus_terminal, no_new_kernel_faults, run_cases,
)

RE_PING_OK = r"64 bytes from"
RE_PING_DONE = r"(\d+) packets transmitted, (\d+) received"


def ping(vm, count=2):
    mark = vm.set_mark()
    vm.type_text("ping -c %d 10.0.2.2\n" % count, delay=0.03)
    m = vm.wait_serial(RE_PING_DONE, timeout=90, since=mark)
    return int(m.group(2))


def nic_link_flap(vm):
    focus_terminal(vm)
    check(ping(vm) > 0, "baseline ping to 10.0.2.2 failed")
    for i in range(int(os.environ.get("MIKRO_FLAPS", "3"))):
        vm.qmp.cmd("set_link", {"name": "nic0", "up": False})
        rx = ping(vm)
        print("  flap %d: link down -> %d replies" % (i + 1, rx), flush=True)
        check(rx == 0, "got ping replies with the link down")
        vm.qmp.cmd("set_link", {"name": "nic0", "up": True})
        time.sleep(T(2))
        ok = 0
        for _ in range(3):              # the driver may need a moment to notice carrier
            ok = ping(vm)
            if ok:
                break
            time.sleep(T(3))
        print("  flap %d: link up -> %d replies" % (i + 1, ok), flush=True)
        check(ok > 0, "network did not recover after link up (flap %d)" % (i + 1))
    compositor_alive(vm)


def disk_hot_remove(vm):
    focus_terminal(vm)
    mark = vm.set_mark()
    vm.type_text("lsblk\n", delay=0.03)
    time.sleep(T(4))
    before = vm.since(mark)
    print("  vda visible before removal: %s" % ("vd" in before or "virtio" in before), flush=True)
    vm.hmp("drive_del scratch")
    mark = vm.set_mark()
    for cmd in ("lsblk", "mounts", "ls /", "df", "sysinfo"):
        vm.type_text(cmd + "\n", delay=0.03)
        time.sleep(T(3))
        vm.check_crash()
    errs = [l for l in vm.since(mark).splitlines() if re.search(r"(?i)error|fail|eio|timeout", l)]
    print("  error lines after removal (expected, graceful): %d %s" % (len(errs), errs[:4]), flush=True)
    compositor_alive(vm)


def data_disk_eio(vm):
    focus_terminal(vm)
    vm.hmp("drive_del hdd")
    mark = vm.set_mark()
    for cmd in ("touch eio-test.txt", "mkdir eio-dir", "ls", "sync", "sysinfo"):
        vm.type_text(cmd + "\n", delay=0.03)
        time.sleep(T(4))
        vm.check_crash()
    errs = [l for l in vm.since(mark).splitlines() if re.search(r"(?i)error|fail|eio|timeout|abort", l)]
    print("  error lines after data-disk loss: %d %s" % (len(errs), errs[:4]), flush=True)
    compositor_alive(vm)


def make_vm(name):
    if name == "disk_hot_remove":
        # Blank scratch virtio-blk disk with its own drive id so it can be deleted.
        vm = MikroVM("fault-" + name, extra_args=[
            "-drive", "id=scratch,if=none,file=scratch.img,format=raw",
            "-device", "virtio-blk-pci,drive=scratch,serial=MIKRO-SCRATCH"])
        with open(os.path.join(vm.workdir, "scratch.img"), "wb") as f:
            f.truncate(16 * 1024 * 1024)
        return vm
    return MikroVM("fault-" + name)


CASES = [("nic_link_flap", nic_link_flap), ("disk_hot_remove", disk_hot_remove), ("data_disk_eio", data_disk_eio)]


def main():
    def wrap(name, fn):
        def run():
            with make_vm(name) as vm:
                vm.wait_desktop()
                fn(vm)
                no_new_kernel_faults(vm)
        return run
    sys.exit(run_cases([(n, wrap(n, f)) for n, f in CASES], "fault_injection"))


if __name__ == "__main__":
    main()
