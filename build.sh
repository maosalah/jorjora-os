#!/bin/bash

# MikroOS Build Script
# سكريبت بناء MikroOS

set -e

echo "╔══════════════════════════════════════════════════════════════╗"
echo "║           MikroOS Build System / نظام بناء MikroOS           ║"
echo "╚══════════════════════════════════════════════════════════════╝"
echo ""

# Check for Rust
if ! command -v rustup &> /dev/null; then
    echo "[ERROR] Rustup not found. Please install Rust first."
    echo "        Visit: https://rustup.rs"
    exit 1
fi

# Setup nightly Rust
echo "[1/5] Setting up Rust nightly..."
rustup install nightly 2>/dev/null || true
rustup default nightly
rustup component add rust-src --toolchain nightly
rustup component add llvm-tools-preview --toolchain nightly

# Install bootimage
echo "[2/5] Installing bootimage..."
cargo install bootimage 2>/dev/null || true

# Create HDD disk image for QEMU (used as persistent ATA disk)
echo "[3/5] Preparing QEMU hard disk image..."
if [ ! -f "hdd.img" ]; then
    echo "  Creating 64 MB hdd.img..."
    if command -v qemu-img &> /dev/null; then
        qemu-img create -f raw hdd.img 64M
    else
        dd if=/dev/zero of=hdd.img bs=1M count=64 status=none
    fi
    echo "  hdd.img created."
else
    echo "  hdd.img already exists, skipping."
fi

# Build
echo "[4/5] Building MikroOS..."
cargo build

# Create bootable image
echo "[5/5] Creating bootable image..."
cargo bootimage

echo ""
echo "Build complete!"
echo ""
echo "To run in QEMU (with HDD + NIC):"
echo "  cargo run"
echo ""
echo "Or manually (with HVF hardware acceleration on macOS):"
echo "  qemu-system-x86_64 \\"
echo "    -accel hvf -accel tcg,thread=multi,tb-size=1024 -cpu max -m 4G \\"
echo "    -vga none -device virtio-gpu-pci \\"
echo "    -device AC97,audiodev=snd0 -audiodev coreaudio,id=snd0 \\"
echo "    -drive format=raw,file=target/x86_64-mikro_os/debug/bootimage-mikro_os.bin \\"
echo "    -drive file=hdd.img,format=raw,if=ide,index=1,media=disk \\"
echo "    -netdev user,id=net0 -device rtl8139,netdev=net0 \\"
echo "    -serial stdio"
echo ""
echo "For release build:"
echo "  cargo build --release"
echo "  cargo bootimage --release"
