//! NVMe driver (NVM Express 1.4 base spec) — polled, one I/O queue pair.
//!
//! Bring-up: find class 01.08.02 functions, map BAR0, disable the controller
//! (CC.EN = 0, wait CSTS.RDY = 0), program a 32-entry admin SQ/CQ (AQA/ASQ/
//! ACQ), enable with 4 KiB pages and 64/16-byte SQ/CQ entries, wait RDY.
//! IDENTIFY controller (CNS 1) gives model/serial; IDENTIFY active namespace
//! list (CNS 2) and IDENTIFY namespace (CNS 0) give each namespace's size and
//! LBA format. One I/O CQ/SQ pair (qid 1, 32 entries, interrupts off) is then
//! created and READ (0x02) / WRITE (0x01) / FLUSH (0x00) go through it.
//!
//! Data moves through a 32 KiB contiguous DMA bounce buffer described with
//! PRP1 + PRP2 (a PRP list page when more than two pages are involved).
//! Completions are polled by phase tag. Disks register as `nvme<C>n<NSID>`.

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use spin::Mutex;

use crate::drivers::blockdev::{self, ascii_field, check_io, r32, r64, w32, w64, wait_until, BlockDevice, BlockError, SECTOR_SIZE};
use crate::drivers::pci;

const REG_CAP: u64 = 0x00;
const REG_VS: u64 = 0x08;
const REG_INTMS: u64 = 0x0C;
const REG_CC: u64 = 0x14;
const REG_CSTS: u64 = 0x1C;
const REG_AQA: u64 = 0x24;
const REG_ASQ: u64 = 0x28;
const REG_ACQ: u64 = 0x30;

const QUEUE_ENTRIES: u16 = 32;
const BOUNCE_PAGES: usize = 8;

const OP_ADMIN_CREATE_SQ: u8 = 0x01;
const OP_ADMIN_CREATE_CQ: u8 = 0x05;
const OP_ADMIN_IDENTIFY: u8 = 0x06;
const OP_FLUSH: u8 = 0x00;
const OP_WRITE: u8 = 0x01;
const OP_READ: u8 = 0x02;

struct Queue {
    sq_virt: u64,
    sq_phys: u64,
    cq_virt: u64,
    cq_phys: u64,
    sq_tail: u16,
    cq_head: u16,
    phase: bool,
    sq_db: u64,
    cq_db: u64,
}

impl Queue {
    fn new(regs: u64, qid: u16, dstrd: u32) -> Option<Queue> {
        let (sq_phys, sq_virt) = blockdev::dma_alloc(1, false)?;
        let (cq_phys, cq_virt) = blockdev::dma_alloc(1, false)?;
        let stride = 4u64 << dstrd;
        Some(Queue {
            sq_virt,
            sq_phys,
            cq_virt,
            cq_phys,
            sq_tail: 0,
            cq_head: 0,
            phase: true,
            sq_db: regs + 0x1000 + (2 * qid as u64) * stride,
            cq_db: regs + 0x1000 + (2 * qid as u64 + 1) * stride,
        })
    }
}

struct Ctrl {
    admin: Queue,
    io: Option<Queue>,
    next_cid: u16,
    buf_phys: u64,
    buf_virt: u64,
    prp_phys: u64,
    prp_virt: u64,
    timeout_ms: u32,
}

/// A 64-byte submission entry, built as 16 dwords.
#[derive(Clone, Copy, Default)]
struct Cmd {
    dw: [u32; 16],
}

impl Cmd {
    fn new(opcode: u8, nsid: u32) -> Cmd {
        let mut c = Cmd::default();
        c.dw[0] = opcode as u32;
        c.dw[1] = nsid;
        c
    }
    fn prp(&mut self, p1: u64, p2: u64) {
        self.dw[6] = p1 as u32;
        self.dw[7] = (p1 >> 32) as u32;
        self.dw[8] = p2 as u32;
        self.dw[9] = (p2 >> 32) as u32;
    }
}

impl Ctrl {
    /// Submit on the admin (`io == false`) or I/O queue and poll for its
    /// completion. Returns the completion's DW0 or the status code on error.
    fn submit(&mut self, io: bool, mut cmd: Cmd) -> Result<u32, BlockError> {
        let cid = self.next_cid;
        self.next_cid = self.next_cid.wrapping_add(1);
        cmd.dw[0] = (cmd.dw[0] & 0xFFFF) | ((cid as u32) << 16);
        let timeout = self.timeout_ms;
        let q = if io { self.io.as_mut().ok_or(BlockError::NoDevice)? } else { &mut self.admin };
        unsafe {
            let slot = q.sq_virt + (q.sq_tail as u64) * 64;
            for (i, d) in cmd.dw.iter().enumerate() {
                w32(slot + (i as u64) * 4, *d);
            }
            q.sq_tail = (q.sq_tail + 1) % QUEUE_ENTRIES;
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            w32(q.sq_db, q.sq_tail as u32);

            let mut entry = 0u64;
            let ok = wait_until(timeout, || {
                entry = q.cq_virt + (q.cq_head as u64) * 16;
                let dw3 = crate::drivers::mmio::read((entry + 12) as *const u32);
                ((dw3 >> 16) & 1 == 1) == q.phase
            });
            if !ok {
                return Err(BlockError::Timeout);
            }
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
            let dw0 = crate::drivers::mmio::read(entry as *const u32);
            let dw3 = crate::drivers::mmio::read((entry + 12) as *const u32);
            q.cq_head += 1;
            if q.cq_head == QUEUE_ENTRIES {
                q.cq_head = 0;
                q.phase = !q.phase;
            }
            w32(q.cq_db, q.cq_head as u32);
            let status = (dw3 >> 17) & 0x7FFF;
            if (dw3 & 0xFFFF) as u16 != cid || status != 0 {
                crate::serial_println!("[nvme] command {:#x} failed: status {:#x}", cmd.dw[0] & 0xFF, status);
                return Err(BlockError::Io);
            }
            Ok(dw0)
        }
    }

    /// PRP1/PRP2 for `bytes` at the start of the bounce buffer.
    fn prps(&mut self, bytes: usize) -> (u64, u64) {
        let pages = (bytes + 4095) / 4096;
        let p2 = match pages {
            0 | 1 => 0,
            2 => self.buf_phys + 4096,
            _ => {
                for i in 1..pages {
                    unsafe { w64(self.prp_virt + ((i - 1) as u64) * 8, self.buf_phys + (i as u64) * 4096) };
                }
                self.prp_phys
            }
        };
        (self.buf_phys, p2)
    }

    fn identify(&mut self, cns: u32, nsid: u32) -> Result<(), BlockError> {
        let mut c = Cmd::new(OP_ADMIN_IDENTIFY, nsid);
        let (p1, p2) = self.prps(4096);
        c.prp(p1, p2);
        c.dw[10] = cns;
        self.submit(false, c).map(|_| ())
    }

    fn rw(&mut self, write: bool, nsid: u32, lba: u64, n: usize) -> Result<(), BlockError> {
        let mut c = Cmd::new(if write { OP_WRITE } else { OP_READ }, nsid);
        let (p1, p2) = self.prps(n * SECTOR_SIZE);
        c.prp(p1, p2);
        c.dw[10] = lba as u32;
        c.dw[11] = (lba >> 32) as u32;
        c.dw[12] = (n as u32 - 1) & 0xFFFF;
        self.submit(true, c).map(|_| ())
    }
}

pub struct NvmeNamespace {
    name: String,
    model: String,
    nsid: u32,
    sectors: u64,
    ctrl: Arc<Mutex<Ctrl>>,
}

const MAX_SECTORS_PER_CMD: usize = BOUNCE_PAGES * 4096 / SECTOR_SIZE;

impl BlockDevice for NvmeNamespace {
    fn name(&self) -> &str {
        &self.name
    }
    fn model(&self) -> &str {
        &self.model
    }
    fn sector_count(&self) -> u64 {
        self.sectors
    }
    fn read_sectors(&self, lba: u64, count: usize, buf: &mut [u8]) -> Result<(), BlockError> {
        check_io(self.sectors, lba, count, buf.len())?;
        let mut c = self.ctrl.lock();
        let mut done = 0;
        while done < count {
            let n = (count - done).min(MAX_SECTORS_PER_CMD);
            c.rw(false, self.nsid, lba + done as u64, n)?;
            unsafe {
                core::ptr::copy_nonoverlapping(c.buf_virt as *const u8, buf[done * SECTOR_SIZE..].as_mut_ptr(), n * SECTOR_SIZE);
            }
            done += n;
        }
        Ok(())
    }
    fn write_sectors(&self, lba: u64, count: usize, buf: &[u8]) -> Result<(), BlockError> {
        check_io(self.sectors, lba, count, buf.len())?;
        let mut c = self.ctrl.lock();
        let mut done = 0;
        while done < count {
            let n = (count - done).min(MAX_SECTORS_PER_CMD);
            unsafe {
                core::ptr::copy_nonoverlapping(buf[done * SECTOR_SIZE..].as_ptr(), c.buf_virt as *mut u8, n * SECTOR_SIZE);
            }
            c.rw(true, self.nsid, lba + done as u64, n)?;
            done += n;
        }
        Ok(())
    }
    fn flush(&self) -> Result<(), BlockError> {
        let mut c = self.ctrl.lock();
        c.submit(true, Cmd::new(OP_FLUSH, self.nsid)).map(|_| ())
    }
}

fn bring_up(d: &pci::PciDevice, index: usize) -> Result<Vec<NvmeNamespace>, &'static str> {
    let bar = d.bars[0];
    if !bar.is_mmio() || bar.base == 0 {
        return Err("no MMIO BAR0");
    }
    d.set_command(d.command() | pci::CMD_MEM_SPACE | pci::CMD_BUS_MASTER | pci::CMD_INTX_DISABLE);
    let regs = blockdev::map_mmio(bar.base, bar.size.clamp(0x2000, 0x10_0000)).ok_or("cannot map BAR0")?;
    unsafe {
        let cap = r64(regs + REG_CAP);
        let mqes = (cap & 0xFFFF) as u16 + 1;
        let dstrd = ((cap >> 32) & 0xF) as u32;
        let to_ms = (((cap >> 24) & 0xFF) as u32).max(1) * 500;
        let mpsmin = (cap >> 48) & 0xF;
        if mpsmin != 0 {
            return Err("controller does not support 4 KiB pages");
        }
        if (cap >> 37) & 1 == 0 {
            return Err("NVM command set not supported");
        }
        if mqes < QUEUE_ENTRIES {
            return Err("queues too small");
        }
        let vs = r32(regs + REG_VS);

        // Disable and wait for RDY = 0.
        w32(regs + REG_CC, r32(regs + REG_CC) & !1);
        if !wait_until(to_ms + 1000, || r32(regs + REG_CSTS) & 1 == 0) {
            return Err("disable timed out");
        }
        let admin = Queue::new(regs, 0, dstrd).ok_or("DMA alloc failed")?;
        w32(regs + REG_AQA, ((QUEUE_ENTRIES as u32 - 1) << 16) | (QUEUE_ENTRIES as u32 - 1));
        w64(regs + REG_ASQ, admin.sq_phys);
        w64(regs + REG_ACQ, admin.cq_phys);
        w32(regs + REG_INTMS, 0xFFFF_FFFF); // polled: mask every vector
        // EN | CSS=NVM | MPS=4K | AMS=RR | IOSQES=6 | IOCQES=4
        w32(regs + REG_CC, 1 | (6 << 16) | (4 << 20));
        if !wait_until(to_ms + 1000, || r32(regs + REG_CSTS) & 3 != 0) || r32(regs + REG_CSTS) & 2 != 0 {
            return Err("enable failed (CSTS.CFS or timeout)");
        }

        let (buf_phys, buf_virt) = blockdev::dma_alloc(BOUNCE_PAGES, false).ok_or("DMA alloc failed")?;
        let (prp_phys, prp_virt) = blockdev::dma_alloc(1, false).ok_or("DMA alloc failed")?;
        let mut c = Ctrl { admin, io: None, next_cid: 1, buf_phys, buf_virt, prp_phys, prp_virt, timeout_ms: to_ms.max(5000) };

        c.identify(1, 0).map_err(|_| "IDENTIFY controller failed")?;
        let idc = core::slice::from_raw_parts(buf_virt as *const u8, 4096);
        let serial = ascii_field(&idc[4..24]);
        let model = ascii_field(&idc[24..64]);
        let nn = u32::from_le_bytes([idc[516], idc[517], idc[518], idc[519]]);
        crate::serial_println!(
            "[nvme] {:02x}:{:02x}.{} v{}.{} \"{}\" s/n {} namespaces={} dstrd={}",
            d.bus, d.dev, d.func, vs >> 16, (vs >> 8) & 0xFF, model, serial, nn, dstrd
        );

        // I/O completion queue 1, then submission queue 1 bound to it.
        let io = Queue::new(regs, 1, dstrd).ok_or("DMA alloc failed")?;
        let mut cq = Cmd::new(OP_ADMIN_CREATE_CQ, 0);
        cq.prp(io.cq_phys, 0);
        cq.dw[10] = ((QUEUE_ENTRIES as u32 - 1) << 16) | 1;
        cq.dw[11] = 1; // physically contiguous, interrupts disabled
        c.submit(false, cq).map_err(|_| "create I/O CQ failed")?;
        let mut sq = Cmd::new(OP_ADMIN_CREATE_SQ, 0);
        sq.prp(io.sq_phys, 0);
        sq.dw[10] = ((QUEUE_ENTRIES as u32 - 1) << 16) | 1;
        sq.dw[11] = (1 << 16) | 1; // CQID 1, physically contiguous
        c.submit(false, sq).map_err(|_| "create I/O SQ failed")?;
        c.io = Some(io);

        // Active namespace list (CNS 2), falling back to 1..=nn for 1.0 controllers.
        let mut nsids: Vec<u32> = Vec::new();
        if c.identify(2, 0).is_ok() {
            let l = core::slice::from_raw_parts(buf_virt as *const u32, 1024);
            nsids.extend(l.iter().take_while(|&&x| x != 0).copied());
        }
        if nsids.is_empty() {
            nsids.extend(1..=nn.min(16));
        }

        let mut found = Vec::new();
        let mut ns_info = Vec::new();
        for nsid in nsids.into_iter().take(16) {
            if c.identify(0, nsid).is_err() {
                continue;
            }
            let ns = core::slice::from_raw_parts(buf_virt as *const u8, 4096);
            let nsze = u64::from_le_bytes(ns[0..8].try_into().unwrap());
            let flbas = (ns[26] & 0xF) as usize;
            let lbaf = u32::from_le_bytes(ns[128 + flbas * 4..132 + flbas * 4].try_into().unwrap());
            let lbads = (lbaf >> 16) & 0xFF;
            if nsze == 0 {
                continue;
            }
            if lbads != 9 {
                crate::serial_println!("[nvme] ns {}: {}-byte sectors not supported, skipped", nsid, 1u64 << lbads);
                continue;
            }
            ns_info.push((nsid, nsze));
        }
        let ctrl = Arc::new(Mutex::new(c));
        for (nsid, nsze) in ns_info {
            found.push(NvmeNamespace {
                name: format!("nvme{}n{}", index, nsid),
                model: format!("NVMe {} (s/n {})", model, serial),
                nsid,
                sectors: nsze,
                ctrl: ctrl.clone(),
            });
        }
        Ok(found)
    }
}

/// Probe every NVMe controller and register its namespaces.
pub fn init() {
    for (i, d) in pci::find_all_class(0x01, 0x08, Some(0x02)).iter().enumerate() {
        match bring_up(d, i) {
            Ok(list) => {
                for ns in list {
                    blockdev::register(Arc::new(ns));
                }
            }
            Err(e) => crate::serial_println!("[nvme] {:02x}:{:02x}.{}: {}", d.bus, d.dev, d.func, e),
        }
    }
}
