/* Link script for MikroOS Ring-3 programs.
 *
 * Programs are loaded at a fixed virtual address and entered at `_start`.
 * Keeping everything static (no PIE, no dynamic sections) matches what the
 * kernel ELF loader accepts (ET_EXEC, no INTERP/DYNAMIC). */
ENTRY(_start)

SECTIONS {
    . = 0x08000000;

    .text : {
        *(.text._start)
        *(.text .text.*)
    }

    /* Page-align each following segment so no 4 KiB page mixes executable
     * (.text) bytes with writable (.data/.bss) bytes. This is what lets the
     * kernel enforce a strict W^X invariant on the user image; without it the
     * text/data boundary page would have to be mapped RWX. */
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
