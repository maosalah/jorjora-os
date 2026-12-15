/* MikroOS aarch64 kernel image for QEMU `virt`.
 *
 * QEMU's ELF loader places each segment at its LMA (physical) and jumps to
 * the physical entry with the MMU off. The kernel is linked at its
 * linear-map VA (KERNEL_VA_BASE + phys), so boot.S only has to turn on a
 * TTBR1 map of RAM and branch to the high address. RAM starts at
 * 0x4000_0000; QEMU puts the DTB at the very bottom of it, so the image
 * starts 2 MiB in.
 */
ENTRY(_start_phys)

KERNEL_VA_BASE = 0xFFFF800000000000;
KERNEL_PHYS    = 0x40200000;

SECTIONS
{
    . = KERNEL_VA_BASE + KERNEL_PHYS;
    __kernel_start = .;

    .text : AT(ADDR(.text) - KERNEL_VA_BASE) {
        KEEP(*(.text.boot))
        *(.text .text.*)
    }

    . = ALIGN(4096);
    .rodata : AT(ADDR(.rodata) - KERNEL_VA_BASE) {
        *(.rodata .rodata.*)
    }

    . = ALIGN(4096);
    .data : AT(ADDR(.data) - KERNEL_VA_BASE) {
        *(.data .data.*)
        *(.got .got.*)
    }

    . = ALIGN(4096);
    .bss (NOLOAD) : AT(ADDR(.bss) - KERNEL_VA_BASE) {
        __bss_start = .;
        *(.bss .bss.*)
        *(COMMON)
        . = ALIGN(16);
        __bss_end = .;
    }

    . = ALIGN(4096);
    __kernel_end = .;

    /DISCARD/ : { *(.comment) *(.eh_frame*) *(.note*) }
}

_start_phys = _start - KERNEL_VA_BASE;
