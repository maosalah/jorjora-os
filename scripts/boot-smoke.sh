#!/usr/bin/env bash
# MikroOS boot smoke test with a PASS/FAIL exit code.
#
# Boots the bootimage headless in QEMU (TCG by default — portable to Linux CI
# and Apple Silicon), with a *temporary copy* of the data disk so the repo's
# hdd.img is never modified, and watches the serial log until either:
#   * a kernel crash marker appears                         -> FAIL (exit 1)
#   * every boot milestone has appeared (+ a settle period) -> PASS (exit 0)
#   * the timeout expires / QEMU exits with milestones missing -> FAIL (exit 1)
# Setup problems (no image, no qemu) exit 2. QEMU is always shut down via
# SIGTERM (clean exit) with a SIGKILL fallback.
#
# Usage: scripts/boot-smoke.sh [timeout_secs=300] [serial_log=$TMPDIR/mikroos-boot.log]
#
# Environment overrides:
#   MIKRO_IMG         bootimage   (default target/x86_64-unknown-none/debug/bootimage-mikro_os.bin)
#   MIKRO_HDD         data disk to copy (default <repo>/hdd.img; blank 64 MiB disk if absent)
#   MIKRO_KERNEL_ELF  kernel ELF for symbolizing a crash (default target/.../debug/mikro_os)
#   SMOKE_ACCEL       QEMU -accel value (default "tcg,thread=multi,tb-size=1024"; e.g. "kvm")
#   SMOKE_MEM         guest RAM (default 4G)
#   SMOKE_SETTLE      seconds to keep running after all milestones (default 8)
#   SMOKE_MILESTONES  space-separated subset of: compositor greeter fsck dhcp storage
#                     (default: all but storage; storage is added when test disks are attached)
#   MIKRO_DISKS       directory of storage test disks made by scripts/mkdisks.sh (default
#                     <repo>/target/disks). Each image present is attached as a scratch copy:
#                     esp-gpt.img -> AHCI (sata0), nvme.img -> NVMe (nvme0n1), vblk.img ->
#                     virtio-blk (vda). Missing images are simply skipped.
set -u

TIMEOUT="${1:-300}"
LOG="${2:-${TMPDIR:-/tmp}/mikroos-boot.log}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMG="${MIKRO_IMG:-$ROOT/target/x86_64-unknown-none/debug/bootimage-mikro_os.bin}"
HDD_SRC="${MIKRO_HDD:-$ROOT/hdd.img}"
ELF="${MIKRO_KERNEL_ELF:-$ROOT/target/x86_64-unknown-none/debug/mikro_os}"
ACCEL="${SMOKE_ACCEL:-tcg,thread=multi,tb-size=1024}"
MEM="${SMOKE_MEM:-4G}"
SETTLE="${SMOKE_SETTLE:-8}"
WANT="${SMOKE_MILESTONES:-compositor greeter fsck dhcp}"

# Milestone name -> extended regex matched against the serial log.
milestone_re() {
  case "$1" in
    compositor) echo '\[compositor\] starting' ;;
    greeter)    echo '\[greeter\] entering main loop' ;;
    fsck)       echo 'fsck: clean' ;;
    dhcp)       echo '\[dhcp\] lease IP=' ;;
    storage)    echo '\[fat\] .*manifest verify .*\(PASS\)' ;;
    *)          echo "__unknown_milestone_$1__" ;;
  esac
}

# Anything here means the kernel itself died.
CRASH_RE='KERNEL PANIC|MIKROOS-CRASH-BEGIN|NESTED KERNEL PANIC|DOUBLE FAULT|^(\[ *[0-9]+\] )?Panic: |PAGE FAULT|GENERAL PROTECTION FAULT|MACHINE CHECK|\[OOM\] Kernel heap'

die_setup() { echo "boot-smoke: $*" >&2; exit 2; }

[ -f "$IMG" ] || die_setup "image not found: $IMG (run 'cargo bootimage' first)"
command -v qemu-system-x86_64 >/dev/null 2>&1 || die_setup "qemu-system-x86_64 not in PATH"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/mikroos-smoke.XXXXXX")" || die_setup "mktemp failed"
QPID=""
cleanup() {
  stop_qemu
  rm -rf "$WORK"
}
stop_qemu() {
  [ -n "$QPID" ] || return 0
  if kill -0 "$QPID" 2>/dev/null; then
    kill -TERM "$QPID" 2>/dev/null           # QEMU exits cleanly on SIGTERM
    for _ in $(seq 1 20); do
      kill -0 "$QPID" 2>/dev/null || break
      sleep 0.5
    done
    kill -0 "$QPID" 2>/dev/null && kill -KILL "$QPID" 2>/dev/null
  fi
  wait "$QPID" 2>/dev/null
  QEMU_RC=$?
  QPID=""
}
trap cleanup EXIT
trap 'exit 130' INT TERM

HDD="$WORK/hdd.img"
if [ -f "$HDD_SRC" ]; then
  cp "$HDD_SRC" "$HDD" || die_setup "cannot copy $HDD_SRC"
else
  echo "boot-smoke: $HDD_SRC missing; using a blank 64 MiB disk"
  dd if=/dev/zero of="$HDD" bs=1048576 count=64 2>/dev/null || die_setup "cannot create blank disk"
fi
# Optional storage test disks (scripts/mkdisks.sh). Never required: absent
# images are skipped, and the originals are never written (copies only).
DISK_DIR="${MIKRO_DISKS:-$ROOT/target/disks}"
STORAGE_ARGS=()
if [ -f "$DISK_DIR/esp-gpt.img" ] && cp "$DISK_DIR/esp-gpt.img" "$WORK/esp-gpt.img"; then
  STORAGE_ARGS+=(-device ahci,id=ahci -drive "id=sata0,if=none,file=$WORK/esp-gpt.img,format=raw"
                 -device ide-hd,drive=sata0,bus=ahci.0,model=MIKROTEST-SATA)
fi
if [ -f "$DISK_DIR/nvme.img" ] && cp "$DISK_DIR/nvme.img" "$WORK/nvme.img"; then
  STORAGE_ARGS+=(-drive "id=nvm,if=none,file=$WORK/nvme.img,format=raw" -device nvme,serial=MIKROTEST,drive=nvm)
fi
if [ -f "$DISK_DIR/vblk.img" ] && cp "$DISK_DIR/vblk.img" "$WORK/vblk.img"; then
  STORAGE_ARGS+=(-drive "id=vblk,if=none,file=$WORK/vblk.img,format=raw"
                 -device virtio-blk-pci,drive=vblk,serial=MIKROTEST-VD)
fi
if [ ${#STORAGE_ARGS[@]} -gt 0 ]; then
  echo "boot-smoke: storage test disks attached from $DISK_DIR"
  [ -z "${SMOKE_MILESTONES:-}" ] && WANT="$WANT storage"
fi
# A storage self-test failure (data mismatch, failed write/read-back) fails the run.
STORAGE_FAIL_RE='\[fat\] .*manifest verify .*\(FAIL\)|\[blk\] .* write-test .*: FAIL'

# The bootimage is opened read-write by QEMU too; boot a copy so a concurrent
# `cargo bootimage` (or another smoke run) can't race with this one.
cp "$IMG" "$WORK/boot.bin" || die_setup "cannot copy $IMG"

mkdir -p "$(dirname "$LOG")"
: > "$LOG"
QEMU_RC=0
echo "boot-smoke: accel=$ACCEL mem=$MEM timeout=${TIMEOUT}s log=$LOG"
qemu-system-x86_64 \
  -accel "$ACCEL" -cpu max -m "$MEM" \
  -vga none -device virtio-gpu-pci \
  -device AC97,audiodev=snd0 -audiodev none,id=snd0 \
  -display none -monitor none -no-reboot \
  -serial "file:$LOG" \
  -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
  -drive "format=raw,file=$WORK/boot.bin" \
  -drive "file=$HDD,format=raw,if=ide,index=1,media=disk" \
  -netdev user,id=net0 -device rtl8139,netdev=net0 \
  -device qemu-xhci -device usb-kbd -device usb-tablet \
  ${STORAGE_ARGS[@]+"${STORAGE_ARGS[@]}"} &
QPID=$!

# Kernel image range: [lowest LOAD vaddr, highest LOAD end) from the ELF when a
# readelf is available, else the default link window (user code is >= 0x0800_0000).
KLO=$((0x200000)); KHI=$((0x08000000))
READELF="$(command -v llvm-readelf || command -v readelf || true)"
if [ -n "$READELF" ] && [ -f "$ELF" ]; then
  lo=""; hi=0
  while read -r typ _off vaddr _paddr _fsz msz _rest; do
    [ "$typ" = LOAD ] || continue
    a=$((vaddr)); e=$((a + msz))
    if [ -z "$lo" ] || [ "$a" -lt "$lo" ]; then lo=$a; fi
    if [ "$e" -gt "$hi" ]; then hi=$e; fi
  done < <("$READELF" -lW "$ELF" 2>/dev/null)
  if [ -n "$lo" ]; then KLO=$lo; KHI=$hi; fi
fi

kernel_rip_faults() {
  # "[fault] ... rip=0x..." lines whose rip lies inside the kernel image.
  grep -aE '\[fault\].*rip=0x[0-9a-fA-F]+' "$LOG" 2>/dev/null | while IFS= read -r line; do
    rip="$(printf '%s' "$line" | sed -E 's/.*rip=0x([0-9a-fA-F]+).*/\1/')"
    [ ${#rip} -le 15 ] || continue          # >= 2^60: not a low-half kernel address
    v=$((16#$rip))
    if [ "$v" -ge "$KLO" ] && [ "$v" -lt "$KHI" ]; then printf '%s\n' "$line"; fi
  done
}

all_reached() {
  for m in $WANT; do
    grep -aqE "$(milestone_re "$m")" "$LOG" 2>/dev/null || return 1
  done
  return 0
}

RESULT=""
REASON=""
START=$(date +%s)
REACHED_AT=""
while :; do
  sleep 1
  if grep -aqE "$CRASH_RE" "$LOG" 2>/dev/null; then
    sleep 2   # let the crash block finish flushing
    RESULT=FAIL; REASON="kernel crash marker in serial log"; break
  fi
  if [ ${#STORAGE_ARGS[@]} -gt 0 ] && grep -aqE "$STORAGE_FAIL_RE" "$LOG" 2>/dev/null; then
    RESULT=FAIL; REASON="storage self-test failure"; break
  fi
  if [ -n "$(kernel_rip_faults | head -1)" ]; then
    RESULT=FAIL; REASON="[fault] with a kernel-image rip"; break
  fi
  now=$(date +%s)
  if [ -z "$REACHED_AT" ] && all_reached; then
    REACHED_AT=$now
    echo "boot-smoke: all milestones reached after $((now - START))s; settling ${SETTLE}s"
  fi
  if [ -n "$REACHED_AT" ] && [ $((now - REACHED_AT)) -ge "$SETTLE" ]; then
    RESULT=PASS; break
  fi
  if ! kill -0 "$QPID" 2>/dev/null; then
    RESULT=FAIL; REASON="QEMU exited before all milestones"; break
  fi
  if [ $((now - START)) -ge "$TIMEOUT" ]; then
    RESULT=FAIL; REASON="timeout (${TIMEOUT}s) with milestones missing"; break
  fi
done
stop_qemu

echo "===== boot milestones ====="
for m in $WANT; do
  hit="$(grep -aE "$(milestone_re "$m")" "$LOG" 2>/dev/null | head -1 | tr -d '\r')"
  if [ -n "$hit" ]; then printf '  %-11s OK       %s\n' "$m" "$hit"; else printf '  %-11s MISSING\n' "$m"; fi
done
ufaults=$(grep -ac '\[fault\] user' "$LOG" 2>/dev/null || true)
[ "${ufaults:-0}" -gt 0 ] && echo "  (note: ${ufaults} user-mode fault line(s) logged; not a kernel failure)"

if [ "$RESULT" != PASS ]; then
  echo "===== serial tail ($LOG) ====="
  tail -60 "$LOG" 2>/dev/null | tr -d '\r'
  kernel_rip_faults | head -5
  if grep -aq 'MIKROOS-CRASH-BEGIN' "$LOG" 2>/dev/null && [ -f "$ELF" ]; then
    echo "===== symbolized backtrace ====="
    "$ROOT/scripts/symbolize.sh" "$LOG" "$ELF" 2>&1 | head -80 || true
  fi
  echo "boot-smoke: FAIL — $REASON (qemu rc=$QEMU_RC)"
  exit 1
fi
echo "boot-smoke: PASS ($(( $(date +%s) - START ))s, qemu rc=$QEMU_RC)"
exit 0
