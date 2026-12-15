# Build the hello Ring-3 test ELF and embed it into hdd.img (MikroFS sector layout).
#
# Requirements: nasm, ld (binutils cross or native x86_64 Linux/macOS)
#
# Usage:
#   make           — builds userspace/hello/hello
#   make install   — writes ELF into hdd.img at MikroFS offset
#   make run       — cargo run (starts QEMU with updated disk)

ASM   := nasm
LD    := x86_64-elf-ld

SRC := hello.asm
OBJ := hello.o
ELF := hello

# MikroFS stores files starting at sector 2 (LBA 2).
# Each file entry is 64 bytes of header + file data, padded to sector boundary.
# For a one-file disk, we write the file starting at LBA 2 (byte offset 1024).
HDD_IMG := ../../hdd.img
INSTALL_OFFSET := 1024   # bytes (LBA 2)

.PHONY: all clean install run

all: $(ELF)

$(OBJ): $(SRC)
	$(ASM) -f elf64 $< -o $@

$(ELF): $(OBJ)
	$(LD) -static -nostdlib -Ttext 0x08000000 -o $@ $<
	@echo "[hello] ELF built: $$(wc -c < $(ELF)) bytes"

install: $(ELF)
	@if [ ! -f $(HDD_IMG) ]; then echo "hdd.img not found at $(HDD_IMG)"; exit 1; fi
	@echo "[hello] Writing ELF to hdd.img at offset $(INSTALL_OFFSET)..."
	dd if=$(ELF) of=$(HDD_IMG) bs=1 seek=$(INSTALL_OFFSET) conv=notrunc 2>/dev/null
	@echo "[hello] Done. Run 'make run' to test."

run: install
	cd ../.. && cargo run

clean:
	rm -f $(OBJ) $(ELF)
