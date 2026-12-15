//! USB core definitions shared by the host-controller driver (`drivers::xhci`)
//! and the class drivers: standard requests, descriptor parsing.

pub mod hid;
pub mod uvc;

// ── Standard requests (USB 2.0 §9.4) ────────────────────────────────────────
pub const REQ_GET_DESCRIPTOR: u8 = 0x06;
pub const REQ_SET_CONFIGURATION: u8 = 0x09;

pub const DESC_DEVICE: u8 = 1;
pub const DESC_CONFIGURATION: u8 = 2;
pub const DESC_INTERFACE: u8 = 4;
pub const DESC_ENDPOINT: u8 = 5;
pub const DESC_STRING: u8 = 3;
/// US English, the language every device with strings supports in practice.
pub const LANG_EN_US: u16 = 0x0409;

/// bmRequestType values.
pub const RT_DEV_IN: u8 = 0x80; // device-to-host, standard, device
pub const RT_DEV_OUT: u8 = 0x00;
pub const RT_IFACE_IN: u8 = 0x81; // device-to-host, standard, interface
pub const RT_CLASS_IFACE_OUT: u8 = 0x21; // host-to-device, class, interface

pub const CLASS_HID: u8 = 0x03;
pub const CLASS_VIDEO: u8 = 0x0E;

/// The fields of the 18-byte device descriptor we use.
#[derive(Debug, Clone, Copy, Default)]
pub struct DeviceDescriptor {
    pub usb_version: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub max_packet0: u8,
    pub vendor: u16,
    pub product: u16,
    pub num_configs: u8,
    /// iManufacturer / iProduct string indices (0 = none).
    pub manufacturer_str: u8,
    pub product_str: u8,
}

impl DeviceDescriptor {
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < 18 || b[1] != DESC_DEVICE {
            return None;
        }
        Some(DeviceDescriptor {
            usb_version: u16::from_le_bytes([b[2], b[3]]),
            class: b[4],
            subclass: b[5],
            protocol: b[6],
            max_packet0: b[7],
            vendor: u16::from_le_bytes([b[8], b[9]]),
            product: u16::from_le_bytes([b[10], b[11]]),
            num_configs: b[17],
            manufacturer_str: b[14],
            product_str: b[15],
        })
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct EndpointInfo {
    /// bEndpointAddress (bit 7 = IN).
    pub address: u8,
    /// bmAttributes & 3 (3 = interrupt).
    pub transfer_type: u8,
    /// wMaxPacketSize (raw, including the high-speed burst bits).
    pub max_packet: u16,
    pub interval: u8,
}

impl EndpointInfo {
    pub fn is_interrupt_in(&self) -> bool {
        self.address & 0x80 != 0 && self.transfer_type == 3
    }
    /// xHCI Device Context Index of this endpoint.
    pub fn dci(&self) -> u8 {
        (self.address & 0x0F) * 2 + if self.address & 0x80 != 0 { 1 } else { 0 }
    }
}

/// One interface (alternate setting 0 only) and its endpoints.
#[derive(Debug, Clone, Copy, Default)]
pub struct InterfaceInfo {
    pub number: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// wDescriptorLength of the HID report descriptor (0 if none).
    pub hid_report_len: u16,
    pub endpoints: [EndpointInfo; 4],
    pub num_endpoints: usize,
}

impl InterfaceInfo {
    /// First interrupt-IN endpoint, if any.
    pub fn interrupt_in(&self) -> Option<EndpointInfo> {
        self.endpoints[..self.num_endpoints].iter().copied().find(|e| e.is_interrupt_in())
    }
}

pub const MAX_INTERFACES: usize = 8;

/// A parsed configuration descriptor tree (alternate setting 0 interfaces).
#[derive(Debug, Clone, Copy, Default)]
pub struct ConfigInfo {
    pub value: u8,
    pub interfaces: [InterfaceInfo; MAX_INTERFACES],
    pub num_interfaces: usize,
}

impl ConfigInfo {
    /// Walk the full configuration descriptor blob. Bounded by the slice; any
    /// malformed (zero-length) descriptor ends the walk.
    pub fn parse(b: &[u8]) -> Option<Self> {
        if b.len() < 9 || b[1] != DESC_CONFIGURATION {
            return None;
        }
        let mut cfg = ConfigInfo { value: b[5], ..Default::default() };
        let mut cur: Option<usize> = None; // index of the interface being filled
        let mut i = 0usize;
        while i + 2 <= b.len() {
            let len = b[i] as usize;
            if len < 2 || i + len > b.len() {
                break;
            }
            let d = &b[i..i + len];
            match d[1] {
                DESC_INTERFACE if len >= 9 => {
                    // Only alternate setting 0 is used.
                    if d[3] == 0 && cfg.num_interfaces < MAX_INTERFACES {
                        cfg.interfaces[cfg.num_interfaces] = InterfaceInfo {
                            number: d[2],
                            class: d[5],
                            subclass: d[6],
                            protocol: d[7],
                            ..Default::default()
                        };
                        cur = Some(cfg.num_interfaces);
                        cfg.num_interfaces += 1;
                    } else {
                        cur = None;
                    }
                }
                0x21 if len >= 9 => {
                    // HID class descriptor: report descriptor length follows.
                    if let Some(ci) = cur {
                        let n = d[5] as usize;
                        for k in 0..n {
                            let o = 6 + k * 3;
                            if o + 3 <= len && d[o] == 0x22 {
                                cfg.interfaces[ci].hid_report_len = u16::from_le_bytes([d[o + 1], d[o + 2]]);
                            }
                        }
                    }
                }
                DESC_ENDPOINT if len >= 7 => {
                    if let Some(ci) = cur {
                        let itf = &mut cfg.interfaces[ci];
                        if itf.num_endpoints < itf.endpoints.len() {
                            itf.endpoints[itf.num_endpoints] = EndpointInfo {
                                address: d[2],
                                transfer_type: d[3] & 0x3,
                                max_packet: u16::from_le_bytes([d[4], d[5]]),
                                interval: d[6],
                            };
                            itf.num_endpoints += 1;
                        }
                    }
                }
                _ => {}
            }
            i += len;
        }
        Some(cfg)
    }
}

/// Decode a string descriptor (UTF-16LE) into `out` as printable ASCII
/// (anything else becomes '?'), NUL-padded. Returns the length written.
pub fn string_descriptor_ascii(b: &[u8], out: &mut [u8]) -> usize {
    out.iter_mut().for_each(|c| *c = 0);
    if b.len() < 2 || b[1] != DESC_STRING {
        return 0;
    }
    let len = (b[0] as usize).min(b.len());
    let mut n = 0;
    let mut i = 2;
    while i + 1 < len && n < out.len() {
        let u = u16::from_le_bytes([b[i], b[i + 1]]);
        out[n] = if (0x20..0x7F).contains(&u) { u as u8 } else { b'?' };
        n += 1;
        i += 2;
    }
    // Trim trailing spaces (common padding).
    while n > 0 && out[n - 1] == b' ' {
        n -= 1;
        out[n] = 0;
    }
    n
}
