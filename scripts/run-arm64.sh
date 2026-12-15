#!/usr/bin/env bash
# Boot the aarch64 MikroOS kernel on QEMU `virt` (cargo runner for
# aarch64-unknown-none-softfloat, or run directly: scripts/run-arm64.sh <kernel-elf>).
#
# On an Apple Silicon (or any arm64) host this uses HVF/KVM — the guest
# runs on the real CPU instead of TCG's instruction-by-instruction
# translation, which is the whole point of the port. Elsewhere it falls
# back to TCG.
#
# Devices mirror the x86 run-args: virtio-gpu (display), xHCI + USB
# keyboard/tablet (input), virtio-blk system disk (MikroFS + fsd), RTL8139
# NIC (user networking). There is no IDE/PS2/VGA on `virt`.
#
#   MIKRO_DISK=path    system disk image (default: hdd-arm64.img at the repo
#                      root, created blank — 64 MiB — if missing; the OS
#                      formats it on first boot). Never the x86 hdd.img.
#   MIKRO_HEADLESS=1   no window (serial only), e.g. for CI / smoke tests
#   MIKRO_ACCEL=tcg    force TCG even on an arm64 host
#   MIKRO_MACHINE=...  -machine value (default virt,gic-version=3; newer macOS
#                      HVF refuses GICv2 emulation), e.g.
#                      virt,gic-version=2 or virt,highmem=off
#   MIKRO_MEM=4G       guest RAM (default 2G)
# Further arguments go to QEMU unchanged (e.g. -append "loglevel=7").
set -euo pipefail
KERNEL="$1"; shift || true
ROOT="$(cd "$(dirname "$0")/.." && pwd)"

DISK="${MIKRO_DISK:-$ROOT/hdd-arm64.img}"
if [[ ! -f "$DISK" ]]; then
    dd if=/dev/zero of="$DISK" bs=1048576 count=64 2>/dev/null
fi

accel=tcg
if [[ "${MIKRO_ACCEL:-}" != tcg ]]; then
    case "$(uname -s)-$(uname -m)" in
        Darwin-arm64) accel=hvf ;;
        Linux-aarch64) [[ -w /dev/kvm ]] && accel=kvm ;;
    esac
fi
if [[ $accel == tcg ]]; then cpu=(-accel tcg,thread=multi -cpu max); else cpu=(-accel "$accel" -cpu host); fi

display=()
[[ -n "${MIKRO_HEADLESS:-}" ]] && display=(-display none)

exec qemu-system-aarch64 \
    -machine "${MIKRO_MACHINE:-virt,gic-version=3}" "${cpu[@]}" \
    -m "${MIKRO_MEM:-2G}" -smp 1 \
    -kernel "$KERNEL" \
    -device virtio-gpu-pci \
    -device qemu-xhci -device usb-kbd -device usb-tablet \
    -drive "file=$DISK,format=raw,if=none,id=sysdisk" -device virtio-blk-pci,drive=sysdisk \
    -netdev user,id=net0 -device rtl8139,netdev=net0 \
    -serial stdio \
    ${display[@]+"${display[@]}"} "$@"
