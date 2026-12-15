//! ELF Loader - MikroOS
//! 
//! Executable and Linkable Format parser and loader

use alloc::vec::Vec;
use alloc::string::String;
use crate::kernel::memory::protection::{
    self,
    MemoryRegion,
    ProtectionFlags,
    RegionType,
};
use crate::kernel::memory;
use crate::kernel::scheduler::{
    self,
    MemoryMapSummary,
    Priority,
    ProcessId,
    ProcessState,
};
use crate::kernel::thread;
use crate::kernel::usermode;
use x86_64::structures::paging::PageTableFlags;
use x86_64::{PhysAddr, VirtAddr};

const USER_TOP: u64 = 0x0000_8000_0000_0000;
const USER_STACK_TOP: u64 = 0x0000_7FFF_FFFF_0000;
/// Exclusive upper bound for `PT_LOAD` segments: the start of the mmap window
/// (`AddressSpace::mmap_next`'s initial value).
const ELF_IMAGE_TOP: u64 = 0x0000_5000_0000_0000;
const USER_STACK_SIZE: usize = 64 * 1024;
/// Lazily-mapped stack growth below the eager top (demand-zero), so deep call
/// chains (the compositor's render + TTF rasterizer) don't overflow the small
/// eager stack. Costs nothing until touched.
const STACK_GROW_SIZE: usize = 8 * 1024 * 1024;
const USER_HEAP_BASE: u64 = 0x0000_0000_1000_0000;
const USER_HEAP_SIZE: usize = 64 * 1024;

/// ELF magic number
pub const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];

/// ELF class (32-bit or 64-bit)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfClass {
    Elf32 = 1,
    Elf64 = 2,
}

/// ELF data encoding (endianness)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfData {
    LittleEndian = 1,
    BigEndian = 2,
}

/// ELF type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfType {
    None = 0,
    Relocatable = 1,
    Executable = 2,
    SharedObject = 3,
    Core = 4,
}

impl ElfType {
    pub fn from_u16(val: u16) -> Option<Self> {
        match val {
            0 => Some(ElfType::None),
            1 => Some(ElfType::Relocatable),
            2 => Some(ElfType::Executable),
            3 => Some(ElfType::SharedObject),
            4 => Some(ElfType::Core),
            _ => None,
        }
    }
}

/// ELF machine architecture
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfMachine {
    None,
    I386,
    X86_64,
    Arm,
    AArch64,
    RiscV,
    Other(u16),
}

impl ElfMachine {
    pub fn from_u16(val: u16) -> Self {
        match val {
            0 => ElfMachine::None,
            3 => ElfMachine::I386,
            62 => ElfMachine::X86_64,
            40 => ElfMachine::Arm,
            183 => ElfMachine::AArch64,
            243 => ElfMachine::RiscV,
            _ => ElfMachine::Other(val),
        }
    }
}

/// Program header type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgramHeaderType {
    Null,
    Load,
    Dynamic,
    Interp,
    Note,
    Shlib,
    Phdr,
    Tls,
    Other(u32),
}

impl ProgramHeaderType {
    pub fn from_u32(val: u32) -> Self {
        match val {
            0 => ProgramHeaderType::Null,
            1 => ProgramHeaderType::Load,
            2 => ProgramHeaderType::Dynamic,
            3 => ProgramHeaderType::Interp,
            4 => ProgramHeaderType::Note,
            5 => ProgramHeaderType::Shlib,
            6 => ProgramHeaderType::Phdr,
            7 => ProgramHeaderType::Tls,
            _ => ProgramHeaderType::Other(val),
        }
    }
}

/// Program header flags
#[derive(Debug, Clone, Copy)]
pub struct ProgramFlags(pub u32);

impl ProgramFlags {
    pub const EXECUTE: u32 = 0x1;
    pub const WRITE: u32 = 0x2;
    pub const READ: u32 = 0x4;
    
    pub fn is_executable(&self) -> bool {
        self.0 & Self::EXECUTE != 0
    }
    
    pub fn is_writable(&self) -> bool {
        self.0 & Self::WRITE != 0
    }
    
    pub fn is_readable(&self) -> bool {
        self.0 & Self::READ != 0
    }
    
    pub fn to_string(&self) -> String {
        let mut s = String::new();
        s.push(if self.is_readable() { 'R' } else { '-' });
        s.push(if self.is_writable() { 'W' } else { '-' });
        s.push(if self.is_executable() { 'X' } else { '-' });
        s
    }
}

/// Section header type
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionType {
    Null,
    ProgBits,
    SymTab,
    StrTab,
    Rela,
    Hash,
    Dynamic,
    Note,
    NoBits,
    Rel,
    Shlib,
    DynSym,
    Other(u32),
}

impl SectionType {
    pub fn from_u32(val: u32) -> Self {
        match val {
            0 => SectionType::Null,
            1 => SectionType::ProgBits,
            2 => SectionType::SymTab,
            3 => SectionType::StrTab,
            4 => SectionType::Rela,
            5 => SectionType::Hash,
            6 => SectionType::Dynamic,
            7 => SectionType::Note,
            8 => SectionType::NoBits,
            9 => SectionType::Rel,
            10 => SectionType::Shlib,
            11 => SectionType::DynSym,
            _ => SectionType::Other(val),
        }
    }
}

/// ELF64 Header
#[derive(Debug, Clone)]
pub struct Elf64Header {
    pub class: ElfClass,
    pub data: ElfData,
    pub version: u8,
    pub osabi: u8,
    pub elf_type: ElfType,
    pub machine: ElfMachine,
    pub entry: u64,
    pub phoff: u64,
    pub shoff: u64,
    pub flags: u32,
    pub ehsize: u16,
    pub phentsize: u16,
    pub phnum: u16,
    pub shentsize: u16,
    pub shnum: u16,
    pub shstrndx: u16,
}

impl Elf64Header {
    pub const SIZE: usize = 64;
    
    pub fn parse(data: &[u8]) -> Result<Self, ElfError> {
        if data.len() < Self::SIZE {
            return Err(ElfError::InvalidSize);
        }
        
        // Check magic
        if data[0..4] != ELF_MAGIC {
            return Err(ElfError::InvalidMagic);
        }
        
        let class = match data[4] {
            1 => ElfClass::Elf32,
            2 => ElfClass::Elf64,
            _ => return Err(ElfError::InvalidClass),
        };
        
        let data_encoding = match data[5] {
            1 => ElfData::LittleEndian,
            2 => ElfData::BigEndian,
            _ => return Err(ElfError::InvalidEncoding),
        };
        
        // For now, only support 64-bit little-endian
        if class != ElfClass::Elf64 {
            return Err(ElfError::UnsupportedClass);
        }
        if data_encoding != ElfData::LittleEndian {
            return Err(ElfError::UnsupportedEncoding);
        }
        
        let elf_type = ElfType::from_u16(u16::from_le_bytes([data[16], data[17]]))
            .ok_or(ElfError::InvalidType)?;
        
        Ok(Elf64Header {
            class,
            data: data_encoding,
            version: data[6],
            osabi: data[7],
            elf_type,
            machine: ElfMachine::from_u16(u16::from_le_bytes([data[18], data[19]])),
            entry: u64::from_le_bytes([
                data[24], data[25], data[26], data[27],
                data[28], data[29], data[30], data[31],
            ]),
            phoff: u64::from_le_bytes([
                data[32], data[33], data[34], data[35],
                data[36], data[37], data[38], data[39],
            ]),
            shoff: u64::from_le_bytes([
                data[40], data[41], data[42], data[43],
                data[44], data[45], data[46], data[47],
            ]),
            flags: u32::from_le_bytes([data[48], data[49], data[50], data[51]]),
            ehsize: u16::from_le_bytes([data[52], data[53]]),
            phentsize: u16::from_le_bytes([data[54], data[55]]),
            phnum: u16::from_le_bytes([data[56], data[57]]),
            shentsize: u16::from_le_bytes([data[58], data[59]]),
            shnum: u16::from_le_bytes([data[60], data[61]]),
            shstrndx: u16::from_le_bytes([data[62], data[63]]),
        })
    }
}

/// ELF64 Program Header
#[derive(Debug, Clone)]
pub struct Elf64ProgramHeader {
    pub p_type: ProgramHeaderType,
    pub flags: ProgramFlags,
    pub offset: u64,
    pub vaddr: u64,
    pub paddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}

impl Elf64ProgramHeader {
    pub const SIZE: usize = 56;
    
    pub fn parse(data: &[u8]) -> Result<Self, ElfError> {
        if data.len() < Self::SIZE {
            return Err(ElfError::InvalidSize);
        }
        
        Ok(Elf64ProgramHeader {
            p_type: ProgramHeaderType::from_u32(u32::from_le_bytes([
                data[0], data[1], data[2], data[3],
            ])),
            flags: ProgramFlags(u32::from_le_bytes([
                data[4], data[5], data[6], data[7],
            ])),
            offset: u64::from_le_bytes([
                data[8], data[9], data[10], data[11],
                data[12], data[13], data[14], data[15],
            ]),
            vaddr: u64::from_le_bytes([
                data[16], data[17], data[18], data[19],
                data[20], data[21], data[22], data[23],
            ]),
            paddr: u64::from_le_bytes([
                data[24], data[25], data[26], data[27],
                data[28], data[29], data[30], data[31],
            ]),
            filesz: u64::from_le_bytes([
                data[32], data[33], data[34], data[35],
                data[36], data[37], data[38], data[39],
            ]),
            memsz: u64::from_le_bytes([
                data[40], data[41], data[42], data[43],
                data[44], data[45], data[46], data[47],
            ]),
            align: u64::from_le_bytes([
                data[48], data[49], data[50], data[51],
                data[52], data[53], data[54], data[55],
            ]),
        })
    }
}

/// ELF64 Section Header
#[derive(Debug, Clone)]
pub struct Elf64SectionHeader {
    pub name_offset: u32,
    pub sh_type: SectionType,
    pub flags: u64,
    pub addr: u64,
    pub offset: u64,
    pub size: u64,
    pub link: u32,
    pub info: u32,
    pub addralign: u64,
    pub entsize: u64,
}

impl Elf64SectionHeader {
    pub const SIZE: usize = 64;
    
    pub fn parse(data: &[u8]) -> Result<Self, ElfError> {
        if data.len() < Self::SIZE {
            return Err(ElfError::InvalidSize);
        }
        
        Ok(Elf64SectionHeader {
            name_offset: u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
            sh_type: SectionType::from_u32(u32::from_le_bytes([
                data[4], data[5], data[6], data[7],
            ])),
            flags: u64::from_le_bytes([
                data[8], data[9], data[10], data[11],
                data[12], data[13], data[14], data[15],
            ]),
            addr: u64::from_le_bytes([
                data[16], data[17], data[18], data[19],
                data[20], data[21], data[22], data[23],
            ]),
            offset: u64::from_le_bytes([
                data[24], data[25], data[26], data[27],
                data[28], data[29], data[30], data[31],
            ]),
            size: u64::from_le_bytes([
                data[32], data[33], data[34], data[35],
                data[36], data[37], data[38], data[39],
            ]),
            link: u32::from_le_bytes([data[40], data[41], data[42], data[43]]),
            info: u32::from_le_bytes([data[44], data[45], data[46], data[47]]),
            addralign: u64::from_le_bytes([
                data[48], data[49], data[50], data[51],
                data[52], data[53], data[54], data[55],
            ]),
            entsize: u64::from_le_bytes([
                data[56], data[57], data[58], data[59],
                data[60], data[61], data[62], data[63],
            ]),
        })
    }
}

/// ELF Symbol
#[derive(Debug, Clone)]
pub struct Elf64Symbol {
    pub name_offset: u32,
    pub info: u8,
    pub other: u8,
    pub shndx: u16,
    pub value: u64,
    pub size: u64,
}

impl Elf64Symbol {
    pub const SIZE: usize = 24;
    
    pub fn parse(data: &[u8]) -> Result<Self, ElfError> {
        if data.len() < Self::SIZE {
            return Err(ElfError::InvalidSize);
        }
        
        Ok(Elf64Symbol {
            name_offset: u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
            info: data[4],
            other: data[5],
            shndx: u16::from_le_bytes([data[6], data[7]]),
            value: u64::from_le_bytes([
                data[8], data[9], data[10], data[11],
                data[12], data[13], data[14], data[15],
            ]),
            size: u64::from_le_bytes([
                data[16], data[17], data[18], data[19],
                data[20], data[21], data[22], data[23],
            ]),
        })
    }
    
    pub fn bind(&self) -> u8 {
        self.info >> 4
    }
    
    pub fn symbol_type(&self) -> u8 {
        self.info & 0xf
    }
}

/// ELF parsing/loading errors
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ElfError {
    InvalidMagic,
    InvalidSize,
    InvalidClass,
    InvalidEncoding,
    InvalidType,
    UnsupportedClass,
    UnsupportedEncoding,
    UnsupportedMachine,
    InvalidProgramHeader,
    InvalidSectionHeader,
    LoadError,
    NotExecutable,
    UnsupportedDynamic,
    InvalidAddress,
    /// Executable failed signature policy (`kernel::exec_sig`): a trusted-path
    /// binary whose HMAC didn't match the build manifest (tampered or unsigned).
    SignatureInvalid,
}

impl ElfError {
    pub fn as_str(&self) -> &'static str {
        match self {
            ElfError::InvalidMagic => "Invalid ELF magic number",
            ElfError::InvalidSize => "File too small",
            ElfError::InvalidClass => "Invalid ELF class",
            ElfError::InvalidEncoding => "Invalid data encoding",
            ElfError::InvalidType => "Invalid ELF type",
            ElfError::UnsupportedClass => "Unsupported ELF class (only 64-bit supported)",
            ElfError::UnsupportedEncoding => "Unsupported encoding (only little-endian supported)",
            ElfError::UnsupportedMachine => "Unsupported machine architecture",
            ElfError::InvalidProgramHeader => "Invalid program header",
            ElfError::InvalidSectionHeader => "Invalid section header",
            ElfError::LoadError => "Failed to load segment",
            ElfError::NotExecutable => "Not an executable ELF",
            ElfError::UnsupportedDynamic => "Dynamic/PIE ELF files are not supported; build a static ET_EXEC binary",
            ElfError::InvalidAddress => "Invalid userspace virtual address",
            ElfError::SignatureInvalid => "Executable signature verification failed",
        }
    }
}

/// Loaded segment info
#[derive(Debug, Clone)]
pub struct LoadedSegment {
    pub vaddr: u64,
    /// File-backed bytes only (length == p_filesz). The BSS tail
    /// (`memsz - data.len()`) is NOT materialized here — it is mapped lazily as
    /// demand-zero pages so a large static heap (e.g. the GUI compositor's 13 MiB)
    /// costs no kernel heap and no load-time memset.
    pub data: Vec<u8>,
    /// Total in-memory size of the segment (p_memsz); >= data.len().
    pub memsz: usize,
    pub flags: ProgramFlags,
}

/// Parsed ELF file
#[derive(Debug)]
pub struct ElfFile {
    pub header: Elf64Header,
    pub program_headers: Vec<Elf64ProgramHeader>,
    pub section_headers: Vec<Elf64SectionHeader>,
    pub segments: Vec<LoadedSegment>,
}

impl ElfFile {
    /// Parse an ELF file from raw bytes
    pub fn parse(data: &[u8]) -> Result<Self, ElfError> {
        let header = Elf64Header::parse(data)?;
        
        // Check machine type
        #[cfg(target_arch = "x86_64")]
        const NATIVE: ElfMachine = ElfMachine::X86_64;
        #[cfg(target_arch = "aarch64")]
        const NATIVE: ElfMachine = ElfMachine::AArch64;
        if header.machine != NATIVE {
            return Err(ElfError::UnsupportedMachine);
        }
        
        // Parse program headers.
        //
        // `phoff`/`phentsize`/`phnum` are attacker-controlled u64/u16 fields. Every
        // index computation below (`phoff + i*phentsize`) MUST use checked arithmetic:
        // an unchecked `usize` add can overflow and wrap `start` to a small value while
        // `end` wraps too, slipping past the `end > data.len()` guard and then panicking
        // in `&data[start..end]` (start > end) — a kernel panic (DoS) on a crafted ELF,
        // reachable BEFORE the signature/`validate_for_execution` checks. We also require
        // the entry size to be at least the real header size so a tiny `phentsize` can't
        // desync the stride.
        let mut program_headers = Vec::new();
        let ph_offset = header.phoff as usize;
        let ph_size = header.phentsize as usize;
        if header.phnum != 0 && ph_size < Elf64ProgramHeader::SIZE {
            return Err(ElfError::InvalidProgramHeader);
        }
        for i in 0..header.phnum as usize {
            let start = i
                .checked_mul(ph_size)
                .and_then(|o| o.checked_add(ph_offset))
                .ok_or(ElfError::InvalidProgramHeader)?;
            let end = start
                .checked_add(ph_size)
                .ok_or(ElfError::InvalidProgramHeader)?;
            if end > data.len() {
                return Err(ElfError::InvalidProgramHeader);
            }
            program_headers.push(Elf64ProgramHeader::parse(&data[start..end])?);
        }

        // Parse section headers (same overflow discipline).
        let mut section_headers = Vec::new();
        let sh_offset = header.shoff as usize;
        let sh_size = header.shentsize as usize;
        if header.shnum != 0 && sh_size < Elf64SectionHeader::SIZE {
            return Err(ElfError::InvalidSectionHeader);
        }
        for i in 0..header.shnum as usize {
            let start = i
                .checked_mul(sh_size)
                .and_then(|o| o.checked_add(sh_offset))
                .ok_or(ElfError::InvalidSectionHeader)?;
            let end = start
                .checked_add(sh_size)
                .ok_or(ElfError::InvalidSectionHeader)?;
            if end > data.len() {
                return Err(ElfError::InvalidSectionHeader);
            }
            section_headers.push(Elf64SectionHeader::parse(&data[start..end])?);
        }
        
        // Load segments
        let mut segments = Vec::new();
        for ph in &program_headers {
            if ph.p_type == ProgramHeaderType::Load {
                if ph.memsz < ph.filesz {
                    return Err(ElfError::InvalidProgramHeader);
                }

                let offset = ph.offset as usize;
                let filesz = ph.filesz as usize;
                let memsz = ph.memsz as usize;
                let file_end = offset
                    .checked_add(filesz)
                    .ok_or(ElfError::InvalidProgramHeader)?;
                if file_end > data.len() {
                    return Err(ElfError::InvalidProgramHeader);
                }
                
                // Keep ONLY the file-backed bytes. The BSS tail (memsz - filesz)
                // is deliberately NOT zero-filled here: materializing it would
                // allocate the full memsz in the kernel heap (13 MiB for the GUI
                // heap) and defeat demand-zero paging, which keys off data.len().
                // The mapper installs demand-zero markers for the uncovered pages.
                let mut segment_data = Vec::with_capacity(filesz);
                segment_data.extend_from_slice(&data[offset..file_end]);

                segments.push(LoadedSegment {
                    vaddr: ph.vaddr,
                    data: segment_data,
                    memsz,
                    flags: ph.flags,
                });
            }
        }
        
        Ok(ElfFile {
            header,
            program_headers,
            section_headers,
            segments,
        })
    }
    
    /// Get entry point address
    pub fn entry_point(&self) -> u64 {
        self.header.entry
    }
    
    /// Check if this is an executable
    pub fn is_executable(&self) -> bool {
        self.header.elf_type == ElfType::Executable
    }

    pub fn validate_for_execution(&self) -> Result<(), ElfError> {
        if !self.is_executable() {
            return Err(ElfError::NotExecutable);
        }

        if self
            .program_headers
            .iter()
            .any(|ph| ph.p_type == ProgramHeaderType::Interp || ph.p_type == ProgramHeaderType::Dynamic)
        {
            return Err(ElfError::UnsupportedDynamic);
        }

        let entry_ok = self.program_headers.iter().any(|ph| {
            ph.p_type == ProgramHeaderType::Load
                && ph.flags.is_executable()
                && ph.vaddr <= self.header.entry
                && self.header.entry < ph.vaddr.saturating_add(ph.memsz)
        });
        if !entry_ok {
            return Err(ElfError::InvalidAddress);
        }

        // Per-LOAD checks: in-range, W^X (no writable+executable segment), bounded
        // size, and non-overlapping. Overlapping LOADs would give a page ambiguous
        // protection; an RWX segment would let injected data be executed; an
        // unbounded `memsz` lets a tiny ELF demand a huge zero-filled image.
        const MAX_ELF_SEGMENT_SIZE: u64 = 256 * 1024 * 1024;
        const MAX_ELF_BSS_SIZE: u64 = 128 * 1024 * 1024;
        const MAX_PROCESS_VMEM: u64 = 1024 * 1024 * 1024;

        let mut ranges: Vec<(u64, u64)> = Vec::new();
        let mut total_vmem: u64 = 0;
        for ph in &self.program_headers {
            if ph.p_type != ProgramHeaderType::Load || ph.memsz == 0 {
                continue;
            }

            let end_incl = ph
                .vaddr
                .checked_add(ph.memsz.saturating_sub(1))
                .ok_or(ElfError::InvalidAddress)?;
            if ph.vaddr == 0 || ph.vaddr >= USER_TOP || end_incl >= USER_TOP {
                return Err(ElfError::InvalidAddress);
            }
            // The image must stay below the kernel-managed windows (mmap,
            // framebuffer/MMIO/SHM/vDSO, stack). A segment placed in the shared
            // window would have its private frames skipped by munmap/teardown
            // (leaked on every exec) and be clobbered by SHM/vDSO/fb mappings.
            if end_incl >= ELF_IMAGE_TOP {
                return Err(ElfError::InvalidAddress);
            }

            // W^X — a LOAD segment must not be both writable and executable.
            if ph.flags.is_writable() && ph.flags.is_executable() {
                return Err(ElfError::InvalidProgramHeader);
            }

            // Size limits (whole segment + the demand-zero BSS tail).
            if ph.memsz > MAX_ELF_SEGMENT_SIZE {
                return Err(ElfError::InvalidProgramHeader);
            }
            if ph.memsz > ph.filesz && ph.memsz - ph.filesz > MAX_ELF_BSS_SIZE {
                return Err(ElfError::InvalidProgramHeader);
            }
            total_vmem = total_vmem.checked_add(ph.memsz).ok_or(ElfError::InvalidAddress)?;

            // Overlap with any earlier LOAD range [start, end).
            let start = ph.vaddr;
            let end = ph.vaddr.checked_add(ph.memsz).ok_or(ElfError::InvalidAddress)?;
            for (a, b) in &ranges {
                if start < *b && end > *a {
                    return Err(ElfError::InvalidProgramHeader);
                }
            }
            ranges.push((start, end));
        }
        if total_vmem > MAX_PROCESS_VMEM {
            return Err(ElfError::InvalidProgramHeader);
        }

        Ok(())
    }
    
    /// Get info string
    pub fn info_string(&self) -> String {
        use core::fmt::Write;
        let mut s = String::new();
        let _ = writeln!(s, "ELF64 {:?}", self.header.elf_type);
        let _ = writeln!(s, "Machine: {:?}", self.header.machine);
        let _ = writeln!(s, "Entry: 0x{:x}", self.header.entry);
        let _ = writeln!(s, "Program headers: {}", self.program_headers.len());
        let _ = writeln!(s, "Section headers: {}", self.section_headers.len());
        let _ = writeln!(s, "Loadable segments: {}", self.segments.len());
        s
    }
}

/// Check if data looks like an ELF file
pub fn is_elf(data: &[u8]) -> bool {
    data.len() >= 4 && data[0..4] == ELF_MAGIC
}

/// Quick info about an ELF without full parsing
pub fn quick_info(data: &[u8]) -> Option<String> {
    if !is_elf(data) {
        return None;
    }
    
    use core::fmt::Write;
    let mut s = String::new();
    
    let class = match data.get(4)? {
        1 => "ELF32",
        2 => "ELF64",
        _ => "Unknown",
    };
    
    let encoding = match data.get(5)? {
        1 => "Little Endian",
        2 => "Big Endian",
        _ => "Unknown",
    };
    
    let _ = write!(s, "{} {}", class, encoding);
    Some(s)
}

/// Execution context for running ELF binaries
#[derive(Debug)]
pub struct ExecutionContext {
    pub entry: u64,
    pub segments: Vec<LoadedSegment>,
    pub stack_pointer: u64,
    pub argc: usize,
    pub argv: Vec<String>,
    pub stack_image: Vec<u8>,
    /// ASLR (2.3): the (randomized) base VA the stack image is mapped at. The
    /// stack top is slid down by a random, page-aligned amount per process, so the
    /// stack/argv addresses are not predictable across runs. Threaded to the map
    /// site so the mapping VA matches the `stack_pointer`/argv pointers above.
    pub stack_base: u64,
}

impl ExecutionContext {
    pub fn new(elf: &ElfFile, argv: Vec<String>) -> Result<Self, ElfError> {
        Self::new_with_env(elf, argv, &[])
    }

    /// Like [`ExecutionContext::new`], also placing `envp` on the initial stack
    /// (SysV layout: argc, argv..., NULL, envp..., NULL).
    pub fn new_with_env(elf: &ElfFile, argv: Vec<String>, envp: &[String]) -> Result<Self, ElfError> {
        elf.validate_for_execution()?;
        // Random, page-aligned stack-top slide of up to 256 pages (1 MiB). The
        // stack window has gigabytes of headroom below USER_STACK_TOP, so every
        // value in this range keeps the stack fully isolated (the region below the
        // mapping stays unmapped → a stack overflow faults: an implicit guard).
        let slide = (crate::kernel::aslr::entropy64() % 256) * 0x1000;
        let stack_top = USER_STACK_TOP - slide;
        let stack_base = stack_top - USER_STACK_SIZE as u64;
        let (stack_pointer, stack_image) = build_initial_stack(&argv, envp, stack_top)?;

        Ok(ExecutionContext {
            entry: elf.entry_point(),
            segments: elf.segments.clone(),
            stack_pointer,
            stack_base,
            argc: argv.len(),
            argv,
            stack_image,
        })
    }
}

fn push_stack_u64(stack: &mut [u8], cursor: &mut usize, value: u64) -> Result<(), ElfError> {
    if *cursor < core::mem::size_of::<u64>() {
        return Err(ElfError::LoadError);
    }
    *cursor -= core::mem::size_of::<u64>();
    stack[*cursor..*cursor + 8].copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn build_initial_stack(argv: &[String], envp: &[String], stack_top: u64) -> Result<(u64, Vec<u8>), ElfError> {
    let stack_base = stack_top - USER_STACK_SIZE as u64;
    let mut stack = Vec::new();
    stack.resize(USER_STACK_SIZE, 0);

    let mut cursor = USER_STACK_SIZE;

    // Copy the strings to the top of the stack; returns their user addresses
    // (in reverse order of `items`).
    let mut place = |items: &[String], cursor: &mut usize| -> Result<Vec<u64>, ElfError> {
        let mut ptrs = Vec::new();
        for item in items.iter().rev() {
            let bytes = item.as_bytes();
            let needed = bytes.len().saturating_add(1);
            if *cursor < needed + 4096 {
                return Err(ElfError::LoadError);
            }
            *cursor -= needed;
            stack[*cursor..*cursor + bytes.len()].copy_from_slice(bytes);
            stack[*cursor + bytes.len()] = 0;
            ptrs.push(stack_base + *cursor as u64);
        }
        Ok(ptrs)
    };
    let env_ptrs = place(envp, &mut cursor)?;
    let arg_ptrs = place(argv, &mut cursor)?;

    cursor &= !0xF;
    // SysV: RSP is 16-byte aligned at `_start`, pointing at argc. Words pushed
    // below: env NULL + envc + argv NULL + argc pointers + argc itself.
    let words = 1 + env_ptrs.len() + 1 + arg_ptrs.len() + 1;
    if words % 2 == 1 {
        push_stack_u64(&mut stack, &mut cursor, 0)?; // pad (reads as auxv AT_NULL)
    }
    push_stack_u64(&mut stack, &mut cursor, 0)?; // envp terminator
    for ptr in &env_ptrs {
        push_stack_u64(&mut stack, &mut cursor, *ptr)?;
    }
    push_stack_u64(&mut stack, &mut cursor, 0)?; // argv terminator
    for ptr in &arg_ptrs {
        push_stack_u64(&mut stack, &mut cursor, *ptr)?;
    }
    push_stack_u64(&mut stack, &mut cursor, argv.len() as u64)?;

    Ok((stack_base + cursor as u64, stack))
}

/// Simple symbol table for loaded executables
pub struct SymbolTable {
    pub symbols: Vec<(String, u64)>,
}

impl SymbolTable {
    pub fn new() -> Self {
        SymbolTable { symbols: Vec::new() }
    }
    
    pub fn add(&mut self, name: String, addr: u64) {
        self.symbols.push((name, addr));
    }
    
    pub fn lookup(&self, name: &str) -> Option<u64> {
        self.symbols.iter().find(|(n, _)| n == name).map(|(_, a)| *a)
    }
    
    pub fn lookup_addr(&self, addr: u64) -> Option<&str> {
        self.symbols.iter()
            .find(|(_, a)| *a == addr)
            .map(|(n, _)| n.as_str())
    }
}

fn program_flags_to_protection(flags: ProgramFlags) -> ProtectionFlags {
    let mut bits = ProtectionFlags::READ | ProtectionFlags::USER;
    if flags.is_writable() {
        bits |= ProtectionFlags::WRITE;
    }
    if flags.is_executable() {
        bits |= ProtectionFlags::EXEC;
    }
    ProtectionFlags::new(bits)
}

#[allow(dead_code)]
fn classify_segment(ph: &Elf64ProgramHeader) -> RegionType {
    if ph.flags.is_executable() {
        RegionType::Code
    } else {
        RegionType::Data
    }
}


fn build_memory_map_summary(elf: &ElfFile, _ctx: &ExecutionContext) -> MemoryMapSummary {
    let mut code_segments = 0usize;
    let mut data_segments = 0usize;
    let mut bss_segments = 0usize;

    for ph in &elf.program_headers {
        if ph.p_type != ProgramHeaderType::Load {
            continue;
        }

        if ph.flags.is_executable() {
            code_segments += 1;
        } else {
            data_segments += 1;
        }

        if ph.memsz > ph.filesz {
            bss_segments += 1;
        }
    }

    MemoryMapSummary {
        code_segments,
        data_segments,
        bss_segments,
        stack_base: USER_STACK_TOP.saturating_sub(USER_STACK_SIZE as u64),
        stack_size: USER_STACK_SIZE,
        heap_base: USER_HEAP_BASE,
        heap_size: 0,
    }
}

fn register_address_space_regions(pid: ProcessId, elf: &ElfFile) {
    let mut spaces = protection::ADDRESS_SPACES.lock();
    if let Some(space) = spaces.get_mut(&pid) {
        // Collect page-aligned LOAD ranges first.  Adjacent or even the same
        // page can be shared by several segments (e.g. the end of `.rodata`
        // and the start of `.data`/`.bss`), which after page rounding produces
        // overlapping ranges.  `add_region` rejects overlaps, so register the
        // raw segments into coalesced ranges, OR-ing their protection bits and
        // executability so no mapped page is left without a protection record.
        struct Range {
            start: u64,
            end: u64,
            prot: u8,
            exec: bool,
        }
        let mut ranges: Vec<Range> = Vec::new();
        for ph in &elf.program_headers {
            if ph.p_type != ProgramHeaderType::Load || ph.memsz == 0 {
                continue;
            }

            let start = ph.vaddr & !0xFFF;
            let end = (ph.vaddr + ph.memsz + 0xFFF) & !0xFFF;
            let prot = program_flags_to_protection(ph.flags);
            let exec = ph.flags.is_executable();

            // Merge into any existing range it touches/overlaps.
            let mut merged = false;
            for r in ranges.iter_mut() {
                if start < r.end && end > r.start {
                    r.start = r.start.min(start);
                    r.end = r.end.max(end);
                    r.prot |= prot.bits();
                    r.exec |= exec;
                    merged = true;
                    break;
                }
            }
            if !merged {
                ranges.push(Range {
                    start,
                    end,
                    prot: prot.bits(),
                    exec,
                });
            }
        }

        for r in ranges {
            let region_type = if r.exec {
                RegionType::Code
            } else {
                RegionType::Data
            };
            let region = MemoryRegion::new(
                VirtAddr::new(r.start),
                (r.end - r.start) as usize,
                region_type,
                ProtectionFlags::new(r.prot),
            );
            let _ = space.add_region(region);
        }

        let stack_region = MemoryRegion::new(
            space.stack_bottom,
            (space.stack_top - space.stack_bottom) as usize,
            RegionType::Stack,
            ProtectionFlags::new(ProtectionFlags::READ | ProtectionFlags::WRITE | ProtectionFlags::USER),
        );
        let _ = space.add_region(stack_region);

        let heap_region = MemoryRegion::new(
            space.heap_start,
            USER_HEAP_SIZE,
            RegionType::Heap,
            ProtectionFlags::new(ProtectionFlags::READ | ProtectionFlags::WRITE | ProtectionFlags::USER),
        );
        let _ = space.add_region(heap_region);

        // R8: the read-only vDSO time page (mapped by vdso::map_into) — register it so
        // syscall pointer validation (validate_user_range → AddressSpace::check_access)
        // recognises reads of it.
        if crate::kernel::vdso::phys() != 0 {
            let vdso_region = MemoryRegion::new(
                x86_64::VirtAddr::new(crate::kernel::vdso::VDSO_BASE),
                0x1000,
                RegionType::ReadOnlyData,
                ProtectionFlags::new(ProtectionFlags::READ | ProtectionFlags::USER),
            );
            let _ = space.add_region(vdso_region);
        }
    }
}

fn elf_flags_to_pte(flags: ProgramFlags) -> PageTableFlags {
    let mut pte = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
    if flags.is_writable() {
        pte |= PageTableFlags::WRITABLE;
    }
    if !flags.is_executable() {
        pte |= PageTableFlags::NO_EXECUTE;
    }
    pte
}

fn map_elf_into_userspace(pml4_phys: PhysAddr, elf: &ElfFile, ctx: &ExecutionContext) -> Result<(), ElfError> {
    // Map all PT_LOAD segments together so segments that share a page (common
    // for small static binaries with adjacent RX/RO/RW regions) are mapped once
    // with the union of their protection flags.
    let mut image: Vec<memory::UserImageSegment> = Vec::new();
    for seg in &ctx.segments {
        let ph = elf
            .program_headers
            .iter()
            .find(|ph| ph.p_type == ProgramHeaderType::Load && ph.vaddr == seg.vaddr)
            .ok_or(ElfError::LoadError)?;
        image.push(memory::UserImageSegment {
            vaddr: seg.vaddr,
            data: &seg.data,
            // True in-memory size: the mapper copies the file bytes (seg.data)
            // and installs demand-zero markers for the BSS tail up to memsz.
            memsz: seg.memsz,
            flags: elf_flags_to_pte(ph.flags),
        });
    }
    memory::map_user_image_in_pml4(pml4_phys, &image).map_err(|_| ElfError::LoadError)?;

    // R8: map the read-only vDSO time page into this address space (best-effort — if
    // it fails the process simply uses the syscall path; SYS_VDSO_BASE confirms the
    // mapping before userspace ever reads it).
    let _ = crate::kernel::vdso::map_into(pml4_phys);

    // Map user stack (64 KiB, grows downward) at its ASLR-randomized base —
    // `ctx.stack_base` matches the `stack_pointer`/argv pointers built into the
    // stack image, so the slid base is consistent end to end.
    let stack_base = ctx.stack_base;
    memory::map_user_segment_in_pml4(
        pml4_phys,
        stack_base,
        &ctx.stack_image,
        USER_STACK_SIZE,
        PageTableFlags::PRESENT
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::WRITABLE
            | PageTableFlags::NO_EXECUTE,
    )
    .map_err(|_| ElfError::LoadError)?;

    // Demand-zero stack GROWTH region below the eager 64 KiB top. The eager top
    // holds argv; the region below is faulted in lazily (like the BSS heap) as the
    // stack descends, so a deep call chain — e.g. the GUI compositor's render +
    // TTF-rasterizer nesting — no longer overflows the small eager stack and
    // faults the whole window manager. Lazy, so untouched pages cost nothing; the
    // region below `grow_base` stays unmapped as the real overflow guard.
    let grow_base = stack_base.saturating_sub(STACK_GROW_SIZE as u64);
    let _ = memory::install_demand_zero_range(pml4_phys, grow_base, STACK_GROW_SIZE / 4096);

    // Map initial user heap window.
    memory::map_user_segment_in_pml4(
        pml4_phys,
        USER_HEAP_BASE,
        &[],
        USER_HEAP_SIZE,
        PageTableFlags::PRESENT
            | PageTableFlags::USER_ACCESSIBLE
            | PageTableFlags::WRITABLE
            | PageTableFlags::NO_EXECUTE,
    )
    .map_err(|_| ElfError::LoadError)?;

    Ok(())
}

fn current_security_identity() -> (u32, u32) {
    let users = crate::kernel::users::USER_MANAGER.lock();
    if let Some(session) = users.current_session() {
        let uid = session.euid;
        let gid = users
            .get_user_by_uid(session.uid)
            .map(|u| u.primary_gid)
            .unwrap_or(0);
        (uid, gid)
    } else {
        (0, 0)
    }
}

/// Create and register a new process from ELF data.
///
/// This performs the early user-process bring-up pipeline:
/// 1) Parse/load ELF segments
/// 2) Allocate a PID and create PCB (READY)
/// 3) Create process address space and memory map entries
/// 4) Create main thread with initial RIP/RSP
pub fn create_process(name: &str, elf_data: &[u8], args: Vec<String>) -> Result<ProcessId, ElfError> {
    create_process_env(name, elf_data, args, &[])
}

/// [`create_process`] with an environment (`KEY=VALUE` strings) placed on the
/// initial stack after argv (SysV `envp`).
pub fn create_process_env(
    name: &str,
    elf_data: &[u8],
    args: Vec<String>,
    envp: &[String],
) -> Result<ProcessId, ElfError> {
    x86_64::instructions::interrupts::without_interrupts(|| create_process_inner(name, elf_data, args, envp))
}

fn create_process_inner(name: &str, elf_data: &[u8], args: Vec<String>, envp: &[String]) -> Result<ProcessId, ElfError> {
    let elf = ElfFile::parse(elf_data)?;
    let mut argv = Vec::new();
    argv.push(String::from(name));
    argv.extend(args);
    let context = ExecutionContext::new_with_env(&elf, argv, envp)?;

    // Executable-signature policy: a tampered/unsigned binary on a trusted path
    // (/system, /services, /apps, /bin) is rejected before any mapping happens.
    crate::kernel::exec_sig::policy_check(name, elf_data)?;

    let map_summary = build_memory_map_summary(&elf, &context);
    let mut open_files = Vec::new();
    open_files.push(String::from("stdin"));
    open_files.push(String::from("stdout"));
    open_files.push(String::from("stderr"));
    let (user_cs, user_ss) = usermode::user_selectors();
    let (owner_uid, owner_gid) = current_security_identity();

    let pid = {
        let mut sched = scheduler::SCHEDULER.lock();
        sched.create_user_process(
            String::from(name),
            Priority::Normal,
            context.entry,
            context.stack_pointer,
            Some(map_summary),
            owner_uid,
            open_files,
            user_cs,
            user_ss,
        )
    };

    {
        // Base user context for the session identity, plus this binary's per-path
        // capability grant (see `security::extra_caps_for_path`). `spawn`/`exec`
        // re-register with an inherited identity afterwards, but they re-apply the
        // same per-path grant, so the binary's authority lands either way.
        let mut ctx = crate::kernel::security::SecurityContext::user(pid, owner_uid, owner_gid);
        ctx.capabilities = ctx
            .capabilities
            .grant(crate::kernel::security::extra_caps_for_path(name));
        crate::kernel::security::SECURITY.write().register_process(ctx);
    }

    protection::create_address_space(pid);
    // ASLR (2.3): align the protection metadata's stack range with the randomized
    // mapping so brk/stack-fault checks and the registered stack region match the
    // actual (slid) stack. `register_address_space_regions` reads these.
    {
        let mut spaces = protection::ADDRESS_SPACES.lock();
        if let Some(space) = spaces.get_mut(&pid) {
            space.stack_top = VirtAddr::new(context.stack_base + USER_STACK_SIZE as u64);
            // The real low limit includes the demand-zero growth region below.
            space.stack_bottom =
                VirtAddr::new(context.stack_base.saturating_sub(STACK_GROW_SIZE as u64));
        }
    }
    register_address_space_regions(pid, &elf);

    // Allocate and install the private level-4 page table before mapping any
    // user pages, so this process never borrows lower-half mappings from the
    // kernel or another process.
    let pml4_phys = match memory::AddressSpace::new() {
        Ok(aspace) => {
            use crate::kernel::process::PROCESS_MANAGER;
            let pml4_phys = aspace.pml4_phys();
            PROCESS_MANAGER.lock().set_page_table(pid, pml4_phys.as_u64());
            crate::serial_println!(
                "[elf] Process '{}' (pid={}) PML4 at phys=0x{:x}",
                name,
                pid,
                pml4_phys.as_u64()
            );
            pml4_phys
        }
        Err(_) => {
            scheduler::terminate_process(pid);
            protection::destroy_address_space(pid);
            return Err(ElfError::LoadError);
        }
    };

    if let Err(e) = map_elf_into_userspace(pml4_phys, &elf, &context) {
        // Mapping failed — clean up the scheduler / process-manager entry so
        // the timer interrupt cannot dispatch an unmapped process.
        scheduler::terminate_process(pid);
        protection::destroy_address_space(pid);
        return Err(e);
    }

    let main_tid = {
        let mut tm = thread::THREAD_MANAGER.lock();
        let tid = tm.create_main_thread(pid, name);
        if let Some(t) = tm.get_thread_mut(tid) {
            t.instruction_pointer = context.entry;
            t.stack_pointer = context.stack_pointer;
        }
        tid
    };

    crate::serial_println!(
        "[elf] Process '{}' loaded: pid={}, tid={}, entry=0x{:x}, segments={}",
        name,
        pid,
        main_tid,
        context.entry,
        context.segments.len()
    );

    // Now that the address space, image, and main thread are fully built, admit the
    // process to the run queue. Doing this LAST closes the SMP race where another
    // CPU could dispatch a process whose page table wasn't installed yet.
    scheduler::admit_process(pid);

    Ok(pid)
}

/// Where an in-place `exec` resumes: the new image's entry point and initial
/// stack pointer (argc/argv/envp already laid out on it).
#[derive(Debug, Clone, Copy)]
pub struct ExecImage {
    pub entry: u64,
    pub stack_pointer: u64,
}

/// Replace the user image of `pid` IN PLACE (POSIX `execve` semantics): same
/// pid, parent, process group, credentials, cwd and fd table (the caller
/// handles close-on-exec), but a brand-new address space holding `path`.
///
/// The new address space is fully built (ELF mapped, stack with `argv`/`envp`,
/// vDSO, heap window) and the signature policy checked BEFORE the old one is
/// touched, so every failure leaves the caller intact and able to see the
/// error. After the point of no return the old image is torn down (MAP_SHARED
/// pages harvested, private frames reclaimed, VMA metadata dropped), the new
/// PML4 is installed in the PCB and loaded into CR3 on this CPU, and the saved
/// full context is reset to the new entry point. The caller must still rewrite
/// its syscall-return frame (see `syscall::env`), since the syscall stub
/// returns through that frame rather than the PCB snapshot.
///
/// Must be called from the process's own syscall, on its only live thread.
pub fn exec_replace_image(
    pid: ProcessId,
    path: &str,
    elf_data: &[u8],
    argv: Vec<String>,
    envp: &[String],
) -> Result<ExecImage, ElfError> {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let elf = ElfFile::parse(elf_data)?;
        let context = ExecutionContext::new_with_env(&elf, argv, envp)?;
        crate::kernel::exec_sig::policy_check(path, elf_data)?;

        // 1. Build the complete new image off to the side.
        let aspace = memory::AddressSpace::new().map_err(|_| ElfError::LoadError)?;
        let new_pml4 = aspace.pml4_phys();
        if let Err(e) = map_elf_into_userspace(new_pml4, &elf, &context) {
            let _ = aspace.destroy();
            return Err(e);
        }

        // 2. Point of no return: drop the old image. `destroy_address_space`
        //    switches this CPU to the kernel PML4 first (we are running on the
        //    old one), harvests dirty MAP_SHARED pages and frees private frames.
        protection::destroy_address_space(pid);

        // 3. Install the new address space + its VMA metadata.
        crate::kernel::process::PROCESS_MANAGER
            .lock()
            .set_page_table(pid, new_pml4.as_u64());
        protection::create_address_space(pid);
        {
            let mut spaces = protection::ADDRESS_SPACES.lock();
            if let Some(space) = spaces.get_mut(&pid) {
                space.stack_top = VirtAddr::new(context.stack_base + USER_STACK_SIZE as u64);
                space.stack_bottom =
                    VirtAddr::new(context.stack_base.saturating_sub(STACK_GROW_SIZE as u64));
            }
        }
        register_address_space_regions(pid, &elf);

        // 4. Fresh register state for the new program.
        let (user_cs, user_ss) = usermode::user_selectors();
        let summary = build_memory_map_summary(&elf, &context);
        {
            let mut pm = crate::kernel::process::PROCESS_MANAGER.lock();
            if let Some(p) = pm.get_process_mut(pid) {
                p.name = String::from(path);
                p.memory_map = Some(summary);
                p.fs_base = 0;
                p.instruction_pointer = context.entry;
                p.stack_pointer = context.stack_pointer;
            }
            pm.save_full_context(
                pid,
                crate::kernel::process::CpuContext {
                    gpr: [0; crate::kernel::process::GPR_COUNT],
                    rip: context.entry,
                    rsp: context.stack_pointer,
                    rflags: 0x202,
                    cs: user_cs,
                    ss: user_ss,
                },
            );
        }
        thread::load_fs_base(0);

        // 5. Run on the new image from here on (the syscall returns into it).
        unsafe { memory::switch_address_space(new_pml4) };

        crate::serial_println!(
            "[elf] exec in place: pid={} now '{}' entry=0x{:x} sp=0x{:x}",
            pid, path, context.entry, context.stack_pointer
        );
        Ok(ExecImage { entry: context.entry, stack_pointer: context.stack_pointer })
    })
}

/// R5 — fork the calling process (eager copy). Creates a child that is a duplicate
/// of `parent_pid`: the same code/data/heap/stack contents (deep-copied frames), the
/// same register state, and the parent's identity + capabilities + open files + cwd.
/// The child returns 0 from the fork syscall; the parent receives the child pid.
/// (R5-P1a: eager copy of every private page; COW sharing comes in R5-P1b.)
pub fn fork_process(parent_pid: ProcessId) -> Result<ProcessId, ElfError> {
    x86_64::instructions::interrupts::without_interrupts(|| fork_process_inner(parent_pid))
}

fn fork_process_inner(parent_pid: ProcessId) -> Result<ProcessId, ElfError> {
    use crate::kernel::process::PROCESS_MANAGER;

    // Snapshot everything we need from the parent under one lock.
    let (parent_ctx, parent_pml4, name, owner_uid, open_files, mem_summary) = {
        let pm = PROCESS_MANAGER.lock();
        let p = pm.get_process(parent_pid).ok_or(ElfError::LoadError)?;
        (
            p.cpu_context,
            p.page_table_phys,
            p.name.clone(),
            p.owner_uid,
            p.open_files.clone(),
            p.memory_map.clone(),
        )
    };
    if parent_pml4 == 0 {
        return Err(ElfError::LoadError);
    }

    let (user_cs, user_ss) = usermode::user_selectors();

    // 1. Child PCB. entry/stack here are placeholders — the full-context copy below
    //    makes the child resume exactly where the parent's fork syscall returns.
    let child_pid = {
        let mut sched = scheduler::SCHEDULER.lock();
        sched.create_user_process(
            name.clone(),
            Priority::Normal,
            parent_ctx.rip,
            parent_ctx.rsp,
            mem_summary,
            owner_uid,
            open_files,
            user_cs,
            user_ss,
        )
    };

    // 2. Child inherits the parent's identity + capability set (never root by default).
    crate::kernel::security::SECURITY
        .write()
        .register_inherited(parent_pid, child_pid, &name);

    // 3. Clone the parent's VMA metadata, then allocate the child's private PML4.
    protection::create_address_space(child_pid);
    protection::clone_address_space(parent_pid, child_pid);

    let child_space = match memory::AddressSpace::new() {
        Ok(s) => {
            PROCESS_MANAGER.lock().set_page_table(child_pid, s.pml4_phys().as_u64());
            s
        }
        Err(_) => {
            scheduler::terminate_process(child_pid);
            protection::destroy_address_space(child_pid);
            return Err(ElfError::LoadError);
        }
    };

    // 4. Replicate the parent's private user pages into the child (writable pages
    //    shared copy-on-write, code eager-copied), then re-map the per-process vDSO
    //    (it lives in the SHARED window the copy deliberately skips).
    let parent_space = memory::AddressSpace::from_phys(x86_64::PhysAddr::new(parent_pml4));
    let (cow_shared, eager_copied) = match child_space.fork_from(&parent_space) {
        Ok(counts) => counts,
        Err(_) => {
            scheduler::terminate_process(child_pid);
            protection::destroy_address_space(child_pid);
            return Err(ElfError::LoadError);
        }
    };
    if crate::kernel::vdso::map_into(child_space.pml4_phys()).is_err() {
        scheduler::terminate_process(child_pid);
        protection::destroy_address_space(child_pid);
        return Err(ElfError::LoadError);
    }

    // 5. Give the child the parent's full register frame, but fork returns 0 in it.
    let mut child_ctx = parent_ctx;
    child_ctx.gpr[0] = 0; // GPR[0] is rax — fork()'s return value in the child
    {
        let mut pm = PROCESS_MANAGER.lock();
        pm.save_full_context(child_pid, child_ctx);
        pm.set_saved_rax(child_pid, 0);
    }

    // 6. Main-thread bookkeeping (mirrors create_process; the process is the
    //    schedulable unit, but the thread view stays consistent).
    {
        let mut tm = thread::THREAD_MANAGER.lock();
        let tid = tm.create_main_thread(child_pid, &name);
        if let Some(t) = tm.get_thread_mut(tid) {
            t.instruction_pointer = child_ctx.rip;
            t.stack_pointer = child_ctx.rsp;
        }
    }

    crate::serial_println!(
        "[elf] fork: parent pid={} -> child pid={} (resume rip=0x{:x}, cow_shared={} copied={})",
        parent_pid, child_pid, child_ctx.rip, cow_shared, eager_copied
    );

    // 7. Admit LAST — closes the SMP race where another CPU dispatches a
    //    half-constructed child before its page table is installed.
    scheduler::admit_process(child_pid);
    Ok(child_pid)
}

/// Get process info
pub fn get_process_info(pid: ProcessId) -> Option<(String, ProcessState, i32)> {
    let sched = scheduler::SCHEDULER.lock();
    sched.get_process(pid)
        .map(|p| (p.name.clone(), p.state, p.exit_code))
}

/// List all processes
pub fn list_processes() -> Vec<(ProcessId, String, ProcessState)> {
    let sched = scheduler::SCHEDULER.lock();
    sched.list_processes().iter()
        .map(|p| (p.pid, p.name.clone(), p.state))
        .collect()
}

/// Terminate a process
pub fn terminate_process(pid: ProcessId, exit_code: i32) -> bool {
    scheduler::terminate_process_with_exit(pid, exit_code)
}
