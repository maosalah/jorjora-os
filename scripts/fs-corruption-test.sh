#!/usr/bin/env bash
# MikroFS corruption / recovery test (QEMU, headless).
#
# Works ONLY on copies: the persistence disk (default <repo>/hdd.img, or a
# blank 64 MiB disk) is copied into a temp dir, damaged there with
# scripts/mikrofs_tool.py, booted, and checked again on the host:
#
#   A) legacy-disk copy: a file entry with a stale CRC, a committed journal
#      transaction followed by one with a corrupt record, stale /tmp entries
#      -> boot must not panic; MikroFS drops + clears the corrupt entry, the
#      journal replays the good transaction and stops at the corrupt one,
#      /tmp is purged, boot fsck reports clean, the host fsck agrees, and an
#      untouched neighbour file survives intact.
#   B) superblock CRC + journal superblock damaged -> no panic, both detected.
#   C) blank disk -> fresh v2 format (512-entry table), host fsck clean.
#
# Usage: scripts/fs-corruption-test.sh [timeout-secs-per-boot]
# Env:   MIKRO_IMG (bootimage), MIKRO_HDD (source disk), SMOKE_ACCEL, SMOKE_MEM.
set -u

TIMEOUT="${1:-300}"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
IMG="${MIKRO_IMG:-$ROOT/target/x86_64-unknown-none/debug/bootimage-mikro_os.bin}"
HDD_SRC="${MIKRO_HDD:-$ROOT/hdd.img}"
ACCEL="${SMOKE_ACCEL:-tcg,thread=multi,tb-size=1024}"
MEM="${SMOKE_MEM:-2G}"
TOOL=(python3 -I "$ROOT/scripts/mikrofs_tool.py")
CRASH_RE='KERNEL PANIC|MIKROOS-CRASH-BEGIN|NESTED KERNEL PANIC|DOUBLE FAULT|^(\[ *[0-9]+\] )?Panic: |PAGE FAULT|GENERAL PROTECTION FAULT|MACHINE CHECK'

[ -f "$IMG" ] || { echo "fs-corruption-test: image not found: $IMG" >&2; exit 2; }
command -v qemu-system-x86_64 >/dev/null || { echo "fs-corruption-test: no qemu" >&2; exit 2; }

WORK="$(mktemp -d "${TMPDIR:-/tmp}/mikro-fscorrupt.XXXXXX")"
QPID=""
cleanup() {
  [ -n "$QPID" ] && kill -TERM "$QPID" 2>/dev/null && wait "$QPID" 2>/dev/null
  [ -n "${KEEP_WORK:-}" ] || rm -rf "$WORK"
}
trap cleanup EXIT
cp "$IMG" "$WORK/boot.bin"

FAILS=0
check() { # check <description> <command...>
  local d="$1"; shift
  if "$@" >/dev/null 2>&1; then echo "  ok   $d"; else echo "  FAIL $d"; FAILS=$((FAILS + 1)); fi
}
logged() { grep -aqE "$1" "$LOG"; }
not_logged() { ! grep -aqE "$1" "$LOG"; }

# boot <disk> <log>: boot until the boot-time fsck line (+ a settle period so
# the journal/fsd work after it lands), then stop QEMU cleanly.
boot() {
  local disk="$1"; LOG="$2"; : > "$LOG"
  qemu-system-x86_64 -accel "$ACCEL" -cpu max -m "$MEM" \
    -vga none -device virtio-gpu-pci -display none -monitor none -no-reboot \
    -serial "file:$LOG" -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    -drive "format=raw,file=$WORK/boot.bin" \
    -drive "file=$disk,format=raw,if=ide,index=1,media=disk" \
    -netdev user,id=net0 -device rtl8139,netdev=net0 &
  QPID=$!
  local t=0
  while [ $t -lt "$TIMEOUT" ]; do
    sleep 2; t=$((t + 2))
    grep -aqE "$CRASH_RE" "$LOG" && break
    grep -aqE '\[fsd\].*(mounted|formatted)' "$LOG" && { sleep 6; break; }
    kill -0 "$QPID" 2>/dev/null || break
  done
  kill -TERM "$QPID" 2>/dev/null; wait "$QPID" 2>/dev/null; QPID=""
}

echo "== A: corrupt entry CRC + corrupt journal record + stale /tmp (copy of $(basename "$HDD_SRC"))"
A="$WORK/a.img"
if [ -f "$HDD_SRC" ]; then cp "$HDD_SRC" "$A"; else dd if=/dev/zero of="$A" bs=1048576 count=64 2>/dev/null; fi
"${TOOL[@]}" fsck "$A" >/dev/null 2>&1 || true
"${TOOL[@]}" has-file "$A" fscorrupt || "${TOOL[@]}" add-dir "$A" fscorrupt
"${TOOL[@]}" add-file "$A" fscorrupt/keeper.txt "keep me intact"
"${TOOL[@]}" add-file "$A" fscorrupt/victim.txt "this entry gets a stale CRC"
"${TOOL[@]}" has-file "$A" tmp || "${TOOL[@]}" add-dir "$A" tmp
"${TOOL[@]}" add-file "$A" tmp/stale.txt "should be purged at boot"
"${TOOL[@]}" corrupt-entry "$A" fscorrupt/victim.txt
read -r GOOD BAD < <("${TOOL[@]}" free-sectors "$A" 2)
"${TOOL[@]}" journal-inject "$A" "$GOOD" 0xA5 "$BAD" 0x5A
check "host fsck detects the damage" bash -c "! ${TOOL[*]} fsck '$A'"
boot "$A" "$WORK/a.log"
check "no kernel crash"                       not_logged "$CRASH_RE"
check "journal replayed the good transaction" logged '\[journal\] Recovery complete: [1-9]'
check "journal stopped at the corrupt record" logged '\[journal\] Corrupt entry at [0-9]+: journal checksum mismatch'
check "corrupt entry dropped + repaired"      logged 'dropped 1 corrupt file entr\(ies\); on-disk repair done'
check "/tmp purged"                           logged '/tmp is RAM-only: purged'
check "boot fsck clean"                       logged 'fsck: clean'
check "host fsck clean after boot"            "${TOOL[@]}" fsck "$A"
check "good journal block applied"            "${TOOL[@]}" sector-is "$A" "$GOOD" 0xA5
check "corrupt journal block NOT applied"     bash -c "! ${TOOL[*]} sector-is '$A' '$BAD' 0x5A"
check "neighbour file intact"                 "${TOOL[@]}" has-file "$A" fscorrupt/keeper.txt "keep me intact"
check "victim entry gone"                     bash -c "! ${TOOL[*]} has-file '$A' fscorrupt/victim.txt"
check "no tmp/ entries left on disk"          bash -c "! ${TOOL[*]} has-file '$A' tmp/stale.txt"

echo "== B: damaged MikroFS superblock CRC + invalid journal superblock"
B="$WORK/b.img"
cp "$A" "$B"
"${TOOL[@]}" corrupt-sb "$B"
"${TOOL[@]}" corrupt-journal-sb "$B"
boot "$B" "$WORK/b.log"
check "no kernel crash"                   not_logged "$CRASH_RE"
check "journal metadata reset detected"   logged 'Invalid journal metadata, resetting log'
check "superblock CRC mismatch detected"  logged 'superblock CRC mismatch'
check "fsck reported the bad superblock"  logged 'fsck: (ISSUES|clean)'
check "files still mount"                 logged 'Loading filesystem v[12]'

echo "== C: blank disk -> fresh v2 format"
C="$WORK/c.img"
dd if=/dev/zero of="$C" bs=1048576 count=64 2>/dev/null
boot "$C" "$WORK/c.log"
check "no kernel crash"            not_logged "$CRASH_RE"
check "formatted v2 (512 entries)" logged 'formatted successfully \(v2, 512 entries\)'
check "host fsck clean"            "${TOOL[@]}" fsck "$C"
check "fsd formatted FSD2 v4"      logged 'formatted fresh on-disk /fsd \(FSD2 v4\)'

if [ "$FAILS" -eq 0 ]; then
  echo "fs-corruption-test: PASS"
  exit 0
fi
echo "fs-corruption-test: FAIL ($FAILS check(s)); logs in $WORK (set KEEP_WORK=1 to keep)"
exit 1
