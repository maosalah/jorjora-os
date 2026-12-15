#!/usr/bin/env bash
# Build an EFI System Partition disk image for the MikroOS UEFI loader.
#
#   scripts/mkesp.sh <x86_64|aarch64> <kernel-elf> <out.img>
#
# The image is a GPT disk with one FAT32 ESP partition (type EF00):
#   /EFI/BOOT/BOOTX64.EFI | BOOTAA64.EFI   the loader (crates/mikro-uefi-boot)
#   /MIKRO/A/KERNEL.ELF + KERNEL.SIG       the kernel (debug info stripped,
#                                          like bootimage does) + Ed25519 sig
#   /MIKRO/B/                              empty slot
#   /MIKRO/BOOTSTATE                       version=1 active=A tries=3
#                                          state_A=good state_B=empty recovery=0
# (layout: crates/mikro-handoff/src/lib.rs).
#
# Environment:
#   MIKRO_SLOT_B=<elf>      also install a kernel into slot B (state_B=good)
#   MIKRO_BOOTSTATE=<text>  BOOTSTATE contents instead of the default
#   MIKRO_CMDLINE=<text>    write /MIKRO/CMDLINE (kernel command line)
#   MIKRO_LOADER=<efi>      use this loader binary instead of building it
#   MIKRO_ESP_MB=<n>        partition size in MiB (default: fits the kernels)
#   MIKRO_SB_SIGN=1         Authenticode-sign the loader for Secure Boot
#                           (scripts/secureboot.sh; keys in build/secureboot)
#
# Signing key: crates/kernel/keys/kernel_ed25519.pem (gitignored) and
# kernel_ed25519.pub (raw 32 bytes, compiled into the loader); generated here
# when missing.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ARCH="${1:-}"; KERNEL="${2:-}"; OUT="${3:-}"
die() { echo "mkesp: $*" >&2; exit 1; }
[ -n "$ARCH" ] && [ -n "$KERNEL" ] && [ -n "$OUT" ] || die "usage: $0 <x86_64|aarch64> <kernel-elf> <out.img>"
case "$ARCH" in
  x86_64) EFI_NAME=BOOTX64.EFI ;;
  aarch64) EFI_NAME=BOOTAA64.EFI ;;
  *) die "arch must be x86_64 or aarch64" ;;
esac
[ -f "$KERNEL" ] || die "no kernel at $KERNEL"
export PATH="/opt/homebrew/opt/llvm/bin:/opt/homebrew/bin:$PATH"
for t in mformat mmd mcopy openssl python3 llvm-objcopy; do
  command -v "$t" >/dev/null || die "$t not found"
done

KEYS="$ROOT/crates/kernel/keys"
PEM="$KEYS/kernel_ed25519.pem"
PUB="$KEYS/kernel_ed25519.pub"
mkdir -p "$KEYS"
if [ ! -f "$PEM" ]; then
  [ -f "$PUB" ] && die "$PUB exists but its private key $PEM does not; cannot sign"
  openssl genpkey -algorithm ed25519 -out "$PEM"
  chmod 600 "$PEM"
fi
if [ ! -f "$PUB" ]; then
  openssl pkey -in "$PEM" -pubout -outform DER | tail -c 32 > "$PUB"
fi

if [ -n "${MIKRO_LOADER:-}" ]; then
  LOADER="$MIKRO_LOADER"
else
  ( cd "$ROOT/crates/mikro-uefi-boot" && cargo build --release --target "$ARCH-unknown-uefi" ) >&2 \
    || die "loader build failed"
  LOADER="$ROOT/crates/mikro-uefi-boot/target/$ARCH-unknown-uefi/release/mikro-uefi-boot.efi"
fi
[ -f "$LOADER" ] || die "no loader at $LOADER"

WORK="$(mktemp -d "${TMPDIR:-/tmp}/mkesp.XXXXXX")"
trap 'rm -rf "$WORK"' EXIT

if [ -n "${MIKRO_SB_SIGN:-}" ]; then
  # Authenticode-sign the loader with build/secureboot/db.key (UEFI Secure Boot).
  "$ROOT/scripts/secureboot.sh" sign "$LOADER" "$WORK/loader.efi" >&2
  LOADER="$WORK/loader.efi"
fi

stage_kernel() { # <elf> <slot>
  local d="$WORK/$2"; mkdir -p "$d"
  llvm-objcopy --strip-debug "$1" "$d/KERNEL.ELF"
  openssl pkeyutl -sign -inkey "$PEM" -rawin -in "$d/KERNEL.ELF" -out "$d/KERNEL.SIG"
  [ "$(wc -c < "$d/KERNEL.SIG")" -eq 64 ] || die "signature for slot $2 is not 64 bytes"
}
stage_kernel "$KERNEL" A
STATE_B=empty
if [ -n "${MIKRO_SLOT_B:-}" ]; then
  stage_kernel "$MIKRO_SLOT_B" B
  STATE_B=good
fi
if [ -n "${MIKRO_BOOTSTATE:-}" ]; then
  printf '%s\n' "$MIKRO_BOOTSTATE" > "$WORK/BOOTSTATE"
else
  printf 'version=1\nactive=A\ntries=3\nstate_A=good\nstate_B=%s\nrecovery=0\n' "$STATE_B" > "$WORK/BOOTSTATE"
fi

# Partition size: room for both slots with margin, at least 64 MiB (FAT32).
need=$(( $(du -sk "$WORK" | cut -f1) / 1024 + $(wc -c < "$LOADER") / 1048576 ))
MB="${MIKRO_ESP_MB:-$(( need * 2 + 32 ))}"
[ "$MB" -lt 64 ] && MB=64
START=2048                                # first usable LBA (1 MiB aligned)
SECTORS=$(( MB * 2048 ))
TOTAL=$(( START + SECTORS + 34 ))         # + backup GPT

rm -f "$OUT"
python3 - "$OUT" "$START" "$SECTORS" "$TOTAL" <<'PY'
import struct, sys, uuid, zlib
out, start, sectors, total = sys.argv[1], *map(int, sys.argv[2:])
ESP = uuid.UUID("c12a7328-f81f-11d2-ba4b-00a0c93ec93b").bytes_le
disk_guid, part_guid = uuid.uuid4().bytes_le, uuid.uuid4().bytes_le
entry = ESP + part_guid + struct.pack("<QQQ", start, start + sectors - 1, 0) + "EFI System".encode("utf-16-le").ljust(72, b"\0")
entries = entry.ljust(128 * 128, b"\0")
ecrc = zlib.crc32(entries)
def header(lba, backup, entries_lba):
    h = struct.pack("<8sIIIIQQQQ16sQIII", b"EFI PART", 0x10000, 92, 0, 0, lba, backup,
                    34, total - 34, disk_guid, entries_lba, 128, 128, ecrc)
    h = h[:16] + struct.pack("<I", zlib.crc32(h)) + h[20:]
    return h.ljust(512, b"\0")
mbr = bytearray(512)
mbr[446:462] = struct.pack("<BBBBBBBBII", 0, 0, 2, 0, 0xEE, 0xFF, 0xFF, 0xFF, 1, min(total - 1, 0xFFFFFFFF))
mbr[510:512] = b"\x55\xaa"
with open(out, "wb") as f:
    f.truncate(total * 512)
    f.seek(0); f.write(mbr); f.write(header(1, total - 1, 2)); f.write(entries)
    f.seek((total - 33) * 512); f.write(entries); f.write(header(total - 1, 1, total - 33))
PY

IMG="$OUT@@$(( START * 512 ))"
mformat -i "$IMG" -F -T "$SECTORS" -v MIKROESP :: >/dev/null
mmd -i "$IMG" ::/EFI ::/EFI/BOOT ::/MIKRO ::/MIKRO/A ::/MIKRO/B
mcopy -i "$IMG" "$LOADER" "::/EFI/BOOT/$EFI_NAME"
mcopy -i "$IMG" "$WORK/A/KERNEL.ELF" "$WORK/A/KERNEL.SIG" ::/MIKRO/A/
if [ -d "$WORK/B" ]; then mcopy -i "$IMG" "$WORK/B/KERNEL.ELF" "$WORK/B/KERNEL.SIG" ::/MIKRO/B/; fi
mcopy -i "$IMG" "$WORK/BOOTSTATE" ::/MIKRO/BOOTSTATE
if [ -n "${MIKRO_CMDLINE:-}" ]; then
  printf '%s\n' "$MIKRO_CMDLINE" > "$WORK/CMDLINE"
  mcopy -i "$IMG" "$WORK/CMDLINE" ::/MIKRO/CMDLINE
fi
echo "mkesp: $OUT ($ARCH, ${MB} MiB ESP): loader $(wc -c < "$LOADER") B, slot A $(wc -c < "$WORK/A/KERNEL.ELF") B, slot B ${STATE_B}" >&2
