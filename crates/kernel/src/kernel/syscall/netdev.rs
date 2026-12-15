//! Raw NIC frame syscalls for the user-space network daemon (R2 netd).
//!
//! These bypass the in-kernel network stack and hand a Ring-3 process direct
//! access to the NIC's frame transport, so they are gated by the `HW_NET`
//! capability — granted only to `/System/Services/netd`. This is the netd analog
//! of the `SYS_BLK_*` block transport that the filesystem server (`fsd`) uses: the
//! kernel keeps only the thin NIC driver, and IP/DHCP/ICMP/TCP move out to netd.
//!
//! R2-P0 (this slice) exposes device info + raw TX (and RX for the future full
//! daemon). The kernel's own network stack is still active, so a real netd must
//! coordinate RX ownership before draining frames — see architecture.md §15 R2.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use lazy_static::lazy_static;
use spin::Mutex;

use crate::kernel::scheduler::ProcessId;
use crate::kernel::security::Capability;

use super::abi::{SyscallError, SyscallResult};
use super::copy::{copy_from_user, copy_to_user};

/// Max raw ethernet frame (jumbo-free): 1514 + slack.
const MAX_FRAME: usize = 2048;
/// Bounded RX-mirror queue depth (drop-oldest on overflow).
const RX_MIRROR_CAP: usize = 64;

lazy_static! {
    /// Frames the kernel NIC RX path mirrors to netd (the kernel stack still
    /// processes the originals, so this tap is non-destructive). `sys_net_rx`
    /// drains this — it does NOT call `poll_recv` directly, which would steal
    /// frames from the still-active in-kernel stack. This is the kernel→netd RX
    /// delivery path that a full netd will eventually own outright.
    static ref RX_MIRROR: Mutex<VecDeque<Vec<u8>>> = Mutex::new(VecDeque::new());
}

/// Mirror a received frame to netd (called from the kernel NIC RX path, including
/// the NIC *interrupt handler*). Uses `try_lock` and never blocks — the handler must
/// not wait on a lock a preempted syscall (`sys_net_rx`) may hold (deadlock). On
/// contention the mirror copy is simply dropped (netd misses one observed frame).
pub fn mirror_rx(frame: &[u8]) {
    if let Some(mut q) = RX_MIRROR.try_lock() {
        if q.len() >= RX_MIRROR_CAP {
            q.pop_front();
        }
        q.push_back(frame.to_vec());
    }
}

/// `net_dev_info(buf)` → write the NIC's MAC (6 bytes) + a link-up flag (1 byte)
/// to `buf`. Returns 7. Requires `HW_NET`.
pub(super) fn sys_net_dev_info(pid: ProcessId, buf: u64, cap: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_NET)?;
    let mac = crate::drivers::rtl8139::mac().unwrap_or([0u8; 6]);
    let up = crate::drivers::rtl8139::is_up();
    // Layout: mac[6], link[1], ip[4], netmask[4], gateway[4], dns[4] (23 bytes).
    // Callers that read fewer bytes (e.g. just mac+link) still work — this only appends.
    let (ip, mask, gw, dns) = crate::drivers::network::eth0_ipv4_config();
    let mut out = [0u8; 23];
    out[..6].copy_from_slice(&mac);
    out[6] = up as u8;
    out[7..11].copy_from_slice(&ip);
    out[11..15].copy_from_slice(&mask);
    out[15..19].copy_from_slice(&gw);
    out[19..23].copy_from_slice(&dns);
    // Respect the caller's buffer capacity: never write past what it provided.
    let n = if cap == 0 { out.len() } else { (cap as usize).min(out.len()) };
    copy_to_user(pid, buf, &out[..n])?;
    Ok(n as i64)
}

/// `net_tx(buf, len)` — transmit one raw ethernet frame. Returns `len` on success.
pub(super) fn sys_net_tx(pid: ProcessId, buf: u64, len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_NET)?;
    if len == 0 || len as usize > MAX_FRAME {
        return Err(SyscallError::EINVAL);
    }
    let frame = copy_from_user(pid, buf, len as usize, MAX_FRAME)?;
    if crate::drivers::rtl8139::send_frame(&frame) {
        Ok(len as i64)
    } else {
        Err(SyscallError::EIO)
    }
}

/// `net_rx(buf, cap)` — receive one mirrored frame into `buf` (non-blocking). Returns
/// the frame length, or 0 if none pending. Drains the RX-mirror queue (frames the
/// kernel stack already received and copied here), so netd observes traffic without
/// stealing it from the in-kernel stack. A future full netd flips this to exclusive
/// ownership of the NIC RX ring.
pub(super) fn sys_net_rx(pid: ProcessId, buf: u64, cap: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_NET)?;
    // Once netd owns RX it is the sole ring drainer: pull straight from the NIC ring
    // (and refresh its watchdog liveness). Before ownership it drains the mirror tap.
    let frame = if crate::drivers::network::netd_owns_rx() {
        crate::drivers::network::netd_heartbeat();
        crate::drivers::rtl8139::poll_recv()
    } else {
        RX_MIRROR.lock().pop_front()
    };
    match frame {
        Some(frame) => {
            if frame.len() > cap as usize {
                return Err(SyscallError::EINVAL);
            }
            copy_to_user(pid, buf, &frame)?;
            Ok(frame.len() as i64)
        }
        None => Ok(0),
    }
}

/// `net_inject(buf, len)` — netd hands a frame it drained back to the in-kernel
/// network stack (so the kernel keeps working while netd owns the NIC RX ring).
pub(super) fn sys_net_inject(pid: ProcessId, buf: u64, len: u64) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_NET)?;
    if len == 0 || len as usize > MAX_FRAME {
        return Err(SyscallError::EINVAL);
    }
    let frame = copy_from_user(pid, buf, len as usize, MAX_FRAME)?;
    crate::drivers::network::rx_inject(frame);
    Ok(len as i64)
}

/// `net_own_rx()` — netd declares itself the sole NIC RX drainer (R6-P5). The kernel
/// stops draining the ring and consumes frames netd injects; a watchdog reclaims RX
/// if netd goes silent.
pub(super) fn sys_net_own_rx(pid: ProcessId) -> SyscallResult {
    crate::kernel::security::check_permission(pid, Capability::HW_NET)?;
    crate::drivers::network::netd_take_rx();
    Ok(0)
}
