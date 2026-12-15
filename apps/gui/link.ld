/* Link script for MikroOS Ring-3 GUI programs (static ET_EXEC, no PIE).
 * Segments are page-aligned so no 4 KiB page mixes executable and writable
 * bytes — required for the kernel's strict W^X enforcement. */
ENTRY(_start)

SECTIONS {
    . = 0x08000000;

    .text : {
        *(.text._start)
        *(.text .text.*)
    }

    . = ALIGN(0x1000);
    .rodata : { *(.rodata .rodata.*) }

    . = ALIGN(0x1000);
    .data   : { *(.data .data.*) }

    . = ALIGN(0x1000);
    .bss : {
        *(.bss .bss.*)
        *(COMMON)
    }

    /DISCARD/ : {
        *(.eh_frame)
        *(.eh_frame_hdr)
        *(.comment)
        *(.note .note.*)
    }
}
