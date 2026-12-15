#!/usr/bin/env bash
# Boot MikroOS through the UEFI loader under QEMU with OVMF/AAVMF.
#
#   scripts/run-uefi.sh <x86_64|aarch64> <esp.img> [extra qemu args]
#
# <esp.img> comes from scripts/mkesp.sh. The firmware code is QEMU's bundled
# edk2 build (pflash unit 0, read-only); the variable store (unit 1) is a
# fresh copy of the vars template for every run, so nothing persists.
#
# Disks: the ESP is a virtio-blk disk; the system disk (MikroFS + fsd) is the
# IDE primary slave on x86 `pc` (same slot as the BIOS run-args), an AHCI
# disk on x86 `q35`, and a virtio-blk disk on aarch64 — the kernel picks it
# (drivers::ata / blockdev::pick_system_disk) and never touches the ESP.
#
# Environment:
#   MIKRO_DISK=path      system disk (default: hdd-uefi.img for x86,
#                        hdd-arm64.img for aarch64, at the repo root, created
#                        blank — 64 MiB — if missing). Never the x86 hdd.img.
#   MIKRO_HEADLESS=1     no display window (serial only)
#   MIKRO_TPM=1          attach a TPM 2.0 (swtpm on a unix socket in the run
#                        dir; x86 tpm-tis, aarch64 tpm-tis-device)
#   MIKRO_SECUREBOOT=1   x86: q35,smm=on + the Secure Boot firmware build and
#                        a vars store with our PK/KEK/db enrolled
#                        (MIKRO_VARS, default build/secureboot/OVMF_VARS.fd
#                        from scripts/secureboot.sh)
#   MIKRO_MACHINE=q35    x86 without Secure Boot but on q35 (no IDE)
#   MIKRO_VARS=path      vars store template to copy instead of the default
#   MIKRO_RUNDIR=dir     where sockets/vars/TPM state go (default: a new
#                        short /tmp dir); keep it short (unix socket paths)
#   MIKRO_ACCEL=tcg      aarch64: force TCG instead of HVF/KVM
#   MIKRO_ARM_ACPI=1     aarch64: keep QEMU's ACPI tables (AAVMF then hides
#                        the device tree; default is acpi=off)
set -euo pipefail
ARCH="${1:-}"; ESP="${2:-}"
[ -n "$ARCH" ] && [ -n "$ESP" ] || { echo "usage: $0 <x86_64|aarch64> <esp.img> [qemu args]" >&2; exit 2; }
shift 2
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
FW="${MIKRO_FW_DIR:-/opt/homebrew/share/qemu}"
[ -f "$ESP" ] || { echo "run-uefi: no ESP image $ESP" >&2; exit 1; }

RUN="${MIKRO_RUNDIR:-$(mktemp -d /tmp/mkuefi.XXXXXX)}"
mkdir -p "$RUN"
SWTPM_PID=""
cleanup() {
  if [ -n "$SWTPM_PID" ]; then kill "$SWTPM_PID" 2>/dev/null || true; fi
  rm -f "$RUN/vars.fd"
  [ -z "${MIKRO_RUNDIR:-}" ] && rm -rf "$RUN"
  return 0
}
trap cleanup EXIT

copy() { cp -c "$1" "$2" 2>/dev/null || cp "$1" "$2"; } # APFS clone when possible

case "$ARCH" in
  x86_64)
    DEFAULT_DISK="$ROOT/hdd-uefi.img"
    if [ -n "${MIKRO_SECUREBOOT:-}" ]; then
      CODE="$FW/edk2-x86_64-secure-code.fd"
      VARS="${MIKRO_VARS:-$ROOT/build/secureboot/OVMF_VARS.fd}"
      MACHINE=(-machine q35,smm=on -global driver=cfi.pflash01,property=secure,value=on)
    else
      CODE="$FW/edk2-x86_64-code.fd"
      VARS="${MIKRO_VARS:-$FW/edk2-i386-vars.fd}"
      MACHINE=(-machine "${MIKRO_MACHINE:-pc}")
    fi
    ;;
  aarch64)
    DEFAULT_DISK="$ROOT/hdd-arm64.img"
    CODE="$FW/edk2-aarch64-code.fd"
    VARS="${MIKRO_VARS:-$FW/edk2-arm-vars.fd}"
    # acpi=off: with ACPI tables present, AAVMF hides the device tree from
    # the OS; the kernel (and the loader's handoff) want the DTB.
    if [ -n "${MIKRO_ARM_ACPI:-}" ]; then MACHINE=(-machine virt,gic-version=3)
    else MACHINE=(-machine virt,gic-version=3,acpi=off); fi
    ;;
  *) echo "run-uefi: arch must be x86_64 or aarch64" >&2; exit 2 ;;
esac
[ -f "$VARS" ] || { echo "run-uefi: no vars store $VARS (MIKRO_SECUREBOOT needs scripts/secureboot.sh first)" >&2; exit 1; }
copy "$VARS" "$RUN/vars.fd"

DISK="${MIKRO_DISK:-$DEFAULT_DISK}"
case "$(cd "$(dirname "$DISK")" 2>/dev/null && pwd)/$(basename "$DISK")" in
  "$ROOT/hdd.img") echo "run-uefi: refusing to use the x86 hdd.img" >&2; exit 1 ;;
esac
[ -f "$DISK" ] || dd if=/dev/zero of="$DISK" bs=1048576 count=64 2>/dev/null

TPM=()
if [ -n "${MIKRO_TPM:-}" ]; then
  mkdir -p "$RUN/tpm"
  swtpm socket --tpm2 --tpmstate "dir=$RUN/tpm" --ctrl "type=unixio,path=$RUN/tpm.sock" \
    --flags not-need-init,startup-clear >"$RUN/swtpm.log" 2>&1 &
  SWTPM_PID=$!
  for _ in $(seq 50); do [ -S "$RUN/tpm.sock" ] && break; sleep 0.1; done
  [ -S "$RUN/tpm.sock" ] || { echo "run-uefi: swtpm did not start (see $RUN/swtpm.log)" >&2; exit 1; }
  if [ "$ARCH" = x86_64 ]; then dev=tpm-tis; else dev=tpm-tis-device; fi
  TPM=(-chardev "socket,id=chrtpm,path=$RUN/tpm.sock" -tpmdev emulator,id=tpm0,chardev=chrtpm -device "$dev,tpmdev=tpm0")
fi

DISPLAY_ARGS=()
[ -n "${MIKRO_HEADLESS:-}" ] && DISPLAY_ARGS=(-display none)

PFLASH=(-drive "if=pflash,format=raw,unit=0,file=$CODE,readonly=on"
        -drive "if=pflash,format=raw,unit=1,file=$RUN/vars.fd")
ESP_ARGS=(-drive "file=$ESP,format=raw,if=none,id=esp" -device virtio-blk-pci,drive=esp,bootindex=0)

if [ "$ARCH" = x86_64 ]; then
  if [ "${MACHINE[1]}" = pc ]; then
    SYS=(-drive "file=$DISK,format=raw,if=ide,index=1,media=disk")
  else
    SYS=(-drive "file=$DISK,format=raw,if=none,id=sys" -device ide-hd,drive=sys,bus=ide.1)
  fi
  if [ -n "${MIKRO_HEADLESS:-}" ]; then AUDIO=(-audiodev none,id=snd0); else AUDIO=(-audiodev coreaudio,id=snd0,in.voices=0); fi
  # The x86 Cargo.toml run-args, minus the BIOS boot disk. -cpu max without
  # la57: OVMF would otherwise run with 5-level paging, and the kernel's
  # page-table code (x86_64 0.14) is 4-level only.
  qemu-system-x86_64 "${MACHINE[@]}" \
    -accel tcg,thread=multi,tb-size=1024 -cpu max,la57=off -m 4G \
    "${PFLASH[@]}" \
    -vga none -device virtio-gpu-pci \
    -device AC97,audiodev=snd0 "${AUDIO[@]}" \
    -serial stdio \
    -device isa-debug-exit,iobase=0xf4,iosize=0x04 \
    "${ESP_ARGS[@]}" "${SYS[@]}" \
    -netdev user,id=net0 -device rtl8139,netdev=net0 \
    -device qemu-xhci -device usb-kbd -device usb-tablet \
    ${TPM[@]+"${TPM[@]}"} ${DISPLAY_ARGS[@]+"${DISPLAY_ARGS[@]}"} "$@"
else
  accel=tcg
  if [ "${MIKRO_ACCEL:-}" != tcg ]; then
    case "$(uname -s)-$(uname -m)" in
      Darwin-arm64) accel=hvf ;;
      Linux-aarch64) [ -w /dev/kvm ] && accel=kvm ;;
    esac
  fi
  if [ "$accel" = tcg ]; then CPU=(-accel tcg,thread=multi -cpu max); else CPU=(-accel "$accel" -cpu host); fi
  # Same devices as scripts/run-arm64.sh.
  qemu-system-aarch64 "${MACHINE[@]}" "${CPU[@]}" -m 2G -smp 1 \
    "${PFLASH[@]}" \
    -device virtio-gpu-pci \
    -device qemu-xhci -device usb-kbd -device usb-tablet \
    "${ESP_ARGS[@]}" \
    -drive "file=$DISK,format=raw,if=none,id=sysdisk" -device virtio-blk-pci,drive=sysdisk \
    -netdev user,id=net0 -device rtl8139,netdev=net0 \
    -serial stdio \
    ${TPM[@]+"${TPM[@]}"} ${DISPLAY_ARGS[@]+"${DISPLAY_ARGS[@]}"} "$@"
fi
