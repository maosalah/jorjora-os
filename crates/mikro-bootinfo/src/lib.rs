//! `bootloader` 0.9's boot-information types, vendored for aarch64.
//!
//! The x86_64 kernel receives a `bootloader::BootInfo`; the aarch64 boot
//! path (`arm64/`) builds the same structure from the device tree and the
//! kernel does `extern crate mikro_bootinfo as bootloader;`, so everything
//! downstream (`memory::BootInfoFrameAllocator`, ACPI's RAM bound, ...) is
//! shared. The real crate is x86-only (`compile_error!` elsewhere).

#![no_std]

pub use crate::bootinfo::BootInfo;

pub mod bootinfo;
