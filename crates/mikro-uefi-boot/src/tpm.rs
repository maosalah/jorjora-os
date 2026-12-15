//! Measured boot through EFI_TCG2_PROTOCOL: the kernel image is extended
//! into PCR 9 and the command line into PCR 8 (both with an EV_IPL event in
//! the firmware's TCG event log). PCR 8/9 (SHA-256 bank) are read back with
//! TPM2_PCR_Read before and after so the measurement can be checked
//! independently: PCR9' = SHA256(PCR9 || SHA256(kernel)).

use uefi::boot::{self, ScopedProtocol};
use uefi::println;
use uefi::proto::tcg::v2::{HashLogExtendEventFlags, PcrEventInputs, Tcg};
use uefi::proto::tcg::{EventType, PcrIndex};

pub const PCR_KERNEL: u32 = 9;
pub const PCR_CMDLINE: u32 = 8;

pub struct Tpm {
    tcg: ScopedProtocol<Tcg>,
}

impl Tpm {
    pub fn open() -> Option<Tpm> {
        let handle = boot::get_handle_for_protocol::<Tcg>().ok()?;
        let mut tcg = boot::open_protocol_exclusive::<Tcg>(handle).ok()?;
        let cap = tcg.get_capability().ok()?;
        if !cap.tpm_present() {
            return None;
        }
        Some(Tpm { tcg })
    }

    /// Extend `pcr` with SHA-256(`data`) (all active banks) and log `desc`.
    pub fn measure(&mut self, pcr: u32, data: &[u8], desc: &[u8]) -> bool {
        let mut buf = [0u8; 256];
        let Ok(ev) = PcrEventInputs::new_in_buffer(&mut buf, PcrIndex(pcr), EventType::IPL, desc) else {
            return false;
        };
        match self.tcg.hash_log_extend_event(HashLogExtendEventFlags::empty(), data, ev) {
            Ok(()) => true,
            Err(e) => {
                println!("TPM: HashLogExtendEvent(PCR {}) failed: {:?}", pcr, e.status());
                false
            }
        }
    }

    /// TPM2_PCR_Read of the SHA-256 bank for one PCR.
    pub fn read_pcr_sha256(&mut self, pcr: u32) -> Option<[u8; 32]> {
        let mut sel = [0u8; 3];
        sel[(pcr / 8) as usize] = 1 << (pcr % 8);
        #[rustfmt::skip]
        let cmd: [u8; 20] = [
            0x80, 0x01,             // TPM_ST_NO_SESSIONS
            0, 0, 0, 20,            // commandSize
            0, 0, 0x01, 0x7e,       // TPM_CC_PCR_Read
            0, 0, 0, 1,             // TPML_PCR_SELECTION.count
            0x00, 0x0b,             // TPM_ALG_SHA256
            3, sel[0], sel[1], sel[2],
        ];
        let mut resp = [0u8; 128];
        self.tcg.submit_command(&cmd, &mut resp).ok()?;
        let rc = u32::from_be_bytes(resp[6..10].try_into().ok()?);
        if rc != 0 {
            println!("TPM: PCR_Read rc={:#x}", rc);
            return None;
        }
        // header(10) updateCounter(4) TPML_PCR_SELECTION(4 + 2+1+3) count(4) size(2)
        let off = 10 + 4 + 10;
        let count = u32::from_be_bytes(resp[off..off + 4].try_into().ok()?);
        let size = u16::from_be_bytes(resp[off + 4..off + 6].try_into().ok()?);
        if count != 1 || size != 32 {
            return None;
        }
        resp[off + 6..off + 38].try_into().ok()
    }
}

pub fn hex(b: &[u8]) -> Hex<'_> {
    Hex(b)
}

pub struct Hex<'a>(&'a [u8]);

impl core::fmt::Display for Hex<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter) -> core::fmt::Result {
        for b in self.0 {
            write!(f, "{:02x}", b)?;
        }
        Ok(())
    }
}
