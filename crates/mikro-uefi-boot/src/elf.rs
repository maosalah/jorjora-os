//! Just enough ELF64 to load the kernel.
#![allow(dead_code)] // fields/flags used by one architecture only

pub const PT_LOAD: u32 = 1;
pub const PF_X: u32 = 1;
pub const PF_W: u32 = 2;

#[cfg(target_arch = "x86_64")]
pub const EM_HOST: u16 = 62; // EM_X86_64
#[cfg(target_arch = "aarch64")]
pub const EM_HOST: u16 = 183; // EM_AARCH64

#[derive(Clone, Copy, Debug)]
pub struct Phdr {
    pub p_type: u32,
    pub flags: u32,
    pub offset: u64,
    pub vaddr: u64,
    pub paddr: u64,
    pub filesz: u64,
    pub memsz: u64,
}

pub struct Elf<'a> {
    pub data: &'a [u8],
    pub entry: u64,
    phoff: usize,
    phentsize: usize,
    phnum: usize,
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

impl<'a> Elf<'a> {
    pub fn parse(data: &'a [u8]) -> Result<Elf<'a>, &'static str> {
        if data.len() < 64 || &data[..4] != b"\x7fELF" {
            return Err("not an ELF file");
        }
        if data[4] != 2 || data[5] != 1 {
            return Err("not a little-endian ELF64 file");
        }
        if u16_at(data, 18) != EM_HOST {
            return Err("ELF is for another CPU architecture");
        }
        let phoff = u64_at(data, 32) as usize;
        let phentsize = u16_at(data, 54) as usize;
        let phnum = u16_at(data, 56) as usize;
        if phentsize < 56 || phoff.checked_add(phentsize * phnum).map_or(true, |e| e > data.len()) {
            return Err("bad program header table");
        }
        let elf = Elf { data, entry: u64_at(data, 24), phoff, phentsize, phnum };
        for ph in elf.phdrs() {
            if ph.p_type == PT_LOAD
                && (ph.offset.checked_add(ph.filesz).map_or(true, |e| e > data.len() as u64)
                    || ph.filesz > ph.memsz)
            {
                return Err("PT_LOAD segment outside the file");
            }
        }
        Ok(elf)
    }

    pub fn phdrs(&self) -> impl Iterator<Item = Phdr> + '_ {
        (0..self.phnum).map(move |i| {
            let o = self.phoff + i * self.phentsize;
            let b = self.data;
            Phdr {
                p_type: u32_at(b, o),
                flags: u32_at(b, o + 4),
                offset: u64_at(b, o + 8),
                vaddr: u64_at(b, o + 16),
                paddr: u64_at(b, o + 24),
                filesz: u64_at(b, o + 32),
                memsz: u64_at(b, o + 40),
            }
        })
    }

    pub fn loads(&self) -> impl Iterator<Item = Phdr> + '_ {
        self.phdrs().filter(|p| p.p_type == PT_LOAD && p.memsz > 0)
    }
}
