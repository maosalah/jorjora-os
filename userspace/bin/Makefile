ASM := nasm
LD  := x86_64-elf-ld

# Only the low-level system programs remain in assembly. All ordinary coreutils
# (ls, cat, cp, mv, rm, which, ps, echo, pwd, …) are now Rust binaries built from
# `apps/bin/` and staged here by the kernel build, where they are HMAC-signed and
# embedded — see crates/kernel/build.rs.
# (fsd + fstest moved to Rust under apps/bin/ — a real VFS can't be hosted in asm.)
PROGRAMS := init serviced gfxd
LDFLAGS  := -static -nostdlib -Ttext 0x08000000 -e _start

.PHONY: all clean

ifeq ($(ARCH),aarch64)
# aarch64 port: `make ARCH=aarch64 OUT=<dir>` assembles the `<prog>.aarch64.s`
# twins (GNU syntax, ../libc/mikro-aarch64.inc) with an LLVM clang and links
# them with ld.lld into OUT (never in place, so the x86 binaries here stay).
# Linked with the Rust userland's script (apps/bin/link.ld): text at
# 0x0800_0000, page-aligned W^X segments, entry `_start`, no ELF header
# segment (plain -Ttext makes ld.lld map the headers at 0x200000).
LLVM_BIN ?= $(firstword $(wildcard /opt/homebrew/opt/llvm/bin /usr/local/opt/llvm/bin))
A64_CC   ?= $(if $(LLVM_BIN),$(LLVM_BIN)/clang,clang)
A64_LD   ?= $(if $(wildcard $(LLVM_BIN)/ld.lld),$(LLVM_BIN)/ld.lld,ld.lld)
OUT      ?= aarch64
A64_LDFLAGS := -static -nostdlib -T ../../apps/bin/link.ld -e _start -z max-page-size=4096 -z common-page-size=4096

all: $(addprefix $(OUT)/,$(PROGRAMS))

$(OUT)/%: $(OUT)/%.o ../../apps/bin/link.ld
	$(A64_LD) $(A64_LDFLAGS) -o $@ $<

$(OUT)/%.o: %.aarch64.s ../libc/mikro-aarch64.inc | $(OUT)
	$(A64_CC) --target=aarch64-none-elf -c $< -o $@

$(OUT):
	mkdir -p $@

clean:
	rm -f $(addprefix $(OUT)/,$(PROGRAMS)) $(OUT)/*.o
else
all: $(PROGRAMS)

%: %.o
	$(LD) $(LDFLAGS) -o $@ $<

%.o: %.asm ../libc/mikro.inc
	$(ASM) -f elf64 $< -o $@

clean:
	rm -f $(PROGRAMS) *.o
endif
