#!/usr/bin/env bash
# Compositor crash-recovery test (B-4): GUI clients must survive a compositor
# restart and be re-adopted by the new instance.
#
# Boots the bootimage headless in QEMU on a BLANK scratch disk (never the
# repo's hdd.img), logs in through the greeter's first-boot flow (root →
# create password twice, keyboard only), waits for the terminal window, then
# presses Ctrl+Alt+Backspace — the compositor's "zap" shortcut, which exits it
# with a failure status so serviced restarts it (the same path as a crash).
# PASS when, after the restart:
#   * a second "[compositor] starting" appears,
#   * the new compositor logs "re-adopted client pid=<terminal pid>",
#   * the terminal logs that its window was re-adopted, and it is still alive,
#   * no kernel crash marker appears.
# A screendump of the recovered desktop is saved next to the serial log.
#
# Usage: scripts/compositor-restart-test.sh [timeout_secs=420] [workdir=$TMPDIR/mikro-restart.XXXX]
# Env: MIKRO_IMG (bootimage), SMOKE_ACCEL (default tcg,thread=multi,tb-size=1024),
#      SMOKE_MEM (default 2G), TEST_PASSWORD (default secret1).
set -u

TIMEOUT="${1:-420}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMG="${MIKRO_IMG:-$ROOT/target/x86_64-unknown-none/debug/bootimage-mikro_os.bin}"
ACCEL="${SMOKE_ACCEL:-tcg,thread=multi,tb-size=1024}"
MEM="${SMOKE_MEM:-2G}"
PASS_WORD="${TEST_PASSWORD:-secret1}"

[ -f "$IMG" ] || { echo "restart-test: image not found: $IMG (run 'cargo bootimage')" >&2; exit 2; }
command -v qemu-system-x86_64 >/dev/null || { echo "restart-test: qemu-system-x86_64 not in PATH" >&2; exit 2; }
command -v nc >/dev/null || { echo "restart-test: nc not in PATH" >&2; exit 2; }

WORK="${2:-$(mktemp -d "${TMPDIR:-/tmp}/mikro-restart.XXXXXX")}"
mkdir -p "$WORK"
cd "$WORK" || exit 2
LOG="$WORK/serial.log"
# The monitor socket path must stay short (< 104 bytes): use a relative name.
SOCK=mon.sock
rm -f "$SOCK" "$LOG"
cp "$IMG" boot.bin
dd if=/dev/zero of=hdd.img bs=1048576 count=64 2>/dev/null

qemu-system-x86_64 \
  -accel "$ACCEL" -cpu max -m "$MEM" \
  -vga none -device virtio-gpu-pci \
  -device AC97,audiodev=snd0 -audiodev none,id=snd0 \
  -display none -no-reboot \
  -monitor "unix:$SOCK,server,nowait" \
  -serial "file:$LOG" \
  -drive "format=raw,file=$WORK/boot.bin" \
  -drive "file=$WORK/hdd.img,format=raw,if=ide,index=1,media=disk" \
  -netdev user,id=net0 -device rtl8139,netdev=net0 >"$WORK/qemu.out" 2>&1 &
QPID=$!
cleanup() {
  if kill -0 "$QPID" 2>/dev/null; then
    kill -TERM "$QPID" 2>/dev/null
    for _ in $(seq 1 20); do kill -0 "$QPID" 2>/dev/null || break; sleep 0.5; done
    kill -KILL "$QPID" 2>/dev/null
  fi
}
trap cleanup EXIT

mon() { for c in "$@"; do printf '%s\n' "$c" | nc -U "$SOCK" -w 1 >/dev/null 2>&1; sleep 0.25; done; }
typekeys() {
  local s="$1" c k
  for ((i = 0; i < ${#s}; i++)); do
    c="${s:$i:1}"
    case "$c" in " ") k=spc ;; "-") k=minus ;; ".") k=dot ;; "/") k=slash ;; *) k="$c" ;; esac
    mon "sendkey $k"
  done
}
CRASH_RE='KERNEL PANIC|MIKROOS-CRASH-BEGIN|DOUBLE FAULT|PAGE FAULT|GENERAL PROTECTION FAULT'
START=$(date +%s)
fail() {
  echo "restart-test: FAIL — $*"
  echo "===== serial tail ($LOG) ====="
  tail -40 "$LOG" | tr -d '\r'
  exit 1
}
# wait_for <regex> <what> — poll the serial log until it matches (or fail).
wait_for() {
  while ! grep -aqE "$1" "$LOG" 2>/dev/null; do
    grep -aqE "$CRASH_RE" "$LOG" 2>/dev/null && fail "kernel crash while waiting for $2"
    kill -0 "$QPID" 2>/dev/null || fail "QEMU exited while waiting for $2"
    [ $(( $(date +%s) - START )) -ge "$TIMEOUT" ] && fail "timeout waiting for $2"
    sleep 1
  done
  echo "restart-test: $2 ($(( $(date +%s) - START ))s)"
}

wait_for '\[greeter\] entering main loop' "greeter up"
sleep 2
# Select root (first tile) and run the first-boot password flow twice.
mon "sendkey left" "sendkey ret"
sleep 2
for _ in 1 2; do typekeys "$PASS_WORD"; mon "sendkey ret"; sleep 3; done
wait_for '\[terminal\] window registered' "terminal window registered"
TPID="$(grep -aoE '\[terminal\] window registered: .*pid=[0-9]+' "$LOG" | tail -1 | sed -E 's/.*pid=([0-9]+)/\1/')"
[ -n "$TPID" ] || fail "could not read the terminal pid"
sleep 5
N0="$(grep -ac '\[compositor\] starting' "$LOG")"

# Zap the compositor (Ctrl+Alt+Backspace → exit(1) → serviced OnFailure restart).
mon "sendkey ctrl-alt-backspace"
while [ "$(grep -ac '\[compositor\] starting' "$LOG")" -le "$N0" ]; do
  grep -aqE "$CRASH_RE" "$LOG" && fail "kernel crash after the zap"
  [ $(( $(date +%s) - START )) -ge "$TIMEOUT" ] && fail "the compositor was not restarted"
  sleep 1
done
echo "restart-test: compositor restarted ($(( $(date +%s) - START ))s)"
wait_for "re-adopted client pid=$TPID " "new compositor re-adopted the terminal (pid $TPID)"
wait_for '\[client\] window [0-9]+ re-adopted' "terminal's client library re-registered its window"
sleep 8
grep -aqE "$CRASH_RE" "$LOG" && fail "kernel crash after recovery"
grep -aqE "desktop empty after client death|no client re-registered after restart" "$LOG" \
  && fail "the compositor had to spawn a fresh terminal (re-adoption failed)"
mon "screendump $WORK/recovered.ppm"
sleep 1
echo "restart-test: PASS ($(( $(date +%s) - START ))s) — screendump: $WORK/recovered.ppm, log: $LOG"
exit 0
