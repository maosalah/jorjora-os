#!/usr/bin/env bash
# Boot MikroOS under QEMU halted at the first instruction with a GDB stub
# (-s -S → tcp::1234), then attach gdb (Linux) or lldb (macOS) with the kernel
# ELF's symbols. See docs/debugging.md.
#
# Usage: scripts/gdb.sh [--gdb|--lldb|--qemu-only] [--port N] [-- extra qemu args]
#
#   --qemu-only   start QEMU and wait; attach your own debugger/IDE to :PORT
#   --gdb/--lldb  force the debugger (default: gdb if found, else lldb)
#
# Environment: MIKRO_IMG, MIKRO_HDD, MIKRO_KERNEL_ELF (same meaning as in
# boot-smoke.sh). The data disk is a temporary copy; the repo's hdd.img is
# never written. Serial output goes to $TMPDIR/mikroos-gdb-serial.log.
set -u
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMG="${MIKRO_IMG:-$ROOT/target/x86_64-unknown-none/debug/bootimage-mikro_os.bin}"
HDD_SRC="${MIKRO_HDD:-$ROOT/hdd.img}"
ELF="${MIKRO_KERNEL_ELF:-$ROOT/target/x86_64-unknown-none/debug/mikro_os}"
PORT=1234
DBG=""
EXTRA=()
while [ $# -gt 0 ]; do
  case "$1" in
    --gdb) DBG=gdb ;;
    --lldb) DBG=lldb ;;
    --qemu-only) DBG=none ;;
    --port) shift; PORT="$1" ;;
    --) shift; EXTRA=("$@"); break ;;
    -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
    *) echo "gdb.sh: unknown option $1" >&2; exit 2 ;;
  esac
  shift
done

[ -f "$IMG" ] || { echo "gdb.sh: image not found: $IMG (cargo bootimage)" >&2; exit 2; }
[ -f "$ELF" ] || { echo "gdb.sh: kernel ELF not found: $ELF" >&2; exit 2; }
if [ -z "$DBG" ]; then
  if command -v gdb >/dev/null 2>&1; then DBG=gdb
  elif command -v lldb >/dev/null 2>&1; then DBG=lldb
  else DBG=none; fi
fi

WORK="$(mktemp -d "${TMPDIR:-/tmp}/mikroos-gdb.XXXXXX")"
SERIAL="${TMPDIR:-/tmp}/mikroos-gdb-serial.log"
if [ -f "$HDD_SRC" ]; then cp "$HDD_SRC" "$WORK/hdd.img"
else dd if=/dev/zero of="$WORK/hdd.img" bs=1048576 count=64 2>/dev/null; fi
cp "$IMG" "$WORK/boot.bin"

QPID=""
cleanup() {
  if [ -n "$QPID" ] && kill -0 "$QPID" 2>/dev/null; then
    kill -TERM "$QPID" 2>/dev/null; sleep 1; kill -KILL "$QPID" 2>/dev/null
  fi
  wait "$QPID" 2>/dev/null
  rm -rf "$WORK"
}
trap cleanup EXIT

# Single-threaded TCG: deterministic stepping; HW breakpoints work everywhere.
qemu-system-x86_64 \
  -accel tcg -cpu max -m 4G \
  -vga none -device virtio-gpu-pci \
  -device AC97,audiodev=snd0 -audiodev none,id=snd0 \
  -serial "file:$SERIAL" -no-reboot -no-shutdown \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -drive "format=raw,file=$WORK/boot.bin" \
  -drive "file=$WORK/hdd.img,format=raw,if=ide,index=1,media=disk" \
  -netdev user,id=net0 -device rtl8139,netdev=net0 \
  -gdb "tcp::$PORT" -S ${EXTRA[@]+"${EXTRA[@]}"} &
QPID=$!
sleep 1
kill -0 "$QPID" 2>/dev/null || { echo "gdb.sh: QEMU failed to start" >&2; exit 1; }
echo "gdb.sh: QEMU halted, gdb stub on :$PORT; serial -> $SERIAL (tail -f it)"

case "$DBG" in
  gdb)
    # The kernel is linked at its run address (static, no PIE), so the ELF's
    # symbols apply directly. `hbreak` is needed for code the bootloader has not
    # copied into place yet (a software int3 would be overwritten).
    gdb -q "$ELF" \
      -ex "set architecture i386:x86-64" \
      -ex "set disassembly-flavor intel" \
      -ex "target remote :$PORT" \
      -ex "hbreak mikro_os::kernel_main" \
      -ex "hbreak rust_begin_unwind" \
      -ex "echo \n[gdb.sh] breakpoints: kernel_main, rust_begin_unwind (panic). 'c' to run.\n"
    ;;
  lldb)
    lldb "$ELF" \
      -o "gdb-remote $PORT" \
      -o "breakpoint set --hardware --name kernel_main" \
      -o "breakpoint set --hardware --name rust_begin_unwind" \
      -o "script print('[gdb.sh] breakpoints: kernel_main, rust_begin_unwind (panic). c to run.')"
    ;;
  none)
    echo "gdb.sh: attach with: gdb $ELF -ex 'target remote :$PORT'"
    echo "        or:          lldb $ELF -o 'gdb-remote $PORT'"
    echo "gdb.sh: Ctrl-C to stop QEMU."
    wait "$QPID"
    ;;
esac
