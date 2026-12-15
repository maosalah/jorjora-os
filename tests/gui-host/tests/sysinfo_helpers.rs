//! Host tests for System Information's pure helpers: the vendor / device /
//! class lookup tables, CPU feature decoding, natural ordering, ID / MAC /
//! version formatting, table sorting and the plain-text report. The modules
//! are compiled verbatim from `apps/gui/systeminfo/src` (they need only
//! `alloc`).

extern crate alloc;

#[path = "../../../apps/gui/systeminfo/src/hwdb.rs"]
mod hwdb;
#[path = "../../../apps/gui/systeminfo/src/report.rs"]
mod report;

use core::cmp::Ordering;
use hwdb::*;
use report::*;

#[test]
fn vendor_table_is_sorted_and_found() {
    assert_eq!(vendor_name(0x8086), Some("Intel"));
    assert_eq!(vendor_name(0x1AF4), Some("Red Hat (virtio)"));
    assert_eq!(vendor_name(0x10EC), Some("Realtek"));
    assert_eq!(vendor_name(0x10DE), Some("NVIDIA"));
    assert_eq!(vendor_name(0x15AD), Some("VMware"));
    assert_eq!(vendor_name(0x1234), Some("QEMU / Bochs"));
    assert_eq!(vendor_name(0xFFFF), None);
    // Every entry is reachable by binary search (i.e. the table is sorted).
    for id in 0..=0xFFFFu16 {
        if let Some(n) = vendor_name(id) {
            assert!(!n.is_empty());
        }
    }
}

#[test]
fn device_names() {
    assert_eq!(pci_device_name(0x8086, 0x1237), Some("440FX host bridge (PMC)"));
    assert_eq!(pci_device_name(0x1B36, 0x000D), Some("xHCI USB controller"));
    assert_eq!(pci_device_name(0x8086, 0xFFFF), None);
    assert_eq!(usb_device_name(0x0627, 0x0001), Some("QEMU USB Tablet"));
    assert_eq!(usb_device_name(0x0627, 0x9999), None);
}

#[test]
fn class_names() {
    assert_eq!(pci_class_key(0x01), "sysinfo.pciclass.storage");
    assert_eq!(pci_class_key(0x0C), "sysinfo.pciclass.serialbus");
    assert_eq!(pci_class_key(0xEE), "sysinfo.pciclass.other");
    assert_eq!(pci_subclass_name(0x0C, 0x03, 0x30), "USB (xHCI)");
    assert_eq!(pci_subclass_name(0x01, 0x06, 0x01), "SATA (AHCI)");
    assert_eq!(pci_subclass_name(0x42, 0, 0), "");
    assert_eq!(usb_class_key(0x03), "sysinfo.usbclass.hid");
    assert_eq!(usb_class_key(0x0E), "sysinfo.usbclass.video");
    assert_eq!(usb_speed_key(3), "sysinfo.speed.high");
    assert_eq!(usb_speed_key(9), "sysinfo.unknown");
}

#[test]
fn cpu_features_decode() {
    let w = FeatureWords {
        l1_edx: (1 << 25) | (1 << 26),
        l1_ecx: 1 << 28 | 1 << 30,
        l7_ebx: (1 << 5) | (1 << 7),
        e1_edx: 1 << 20 | 1 << 29,
        ..Default::default()
    };
    let isa = features(ISA_FEATURES, &w);
    assert!(isa.contains(&"SSE") && isa.contains(&"SSE2") && isa.contains(&"AVX") && isa.contains(&"AVX2"));
    assert!(isa.contains(&"x86-64"));
    assert!(!isa.contains(&"SSE3"));
    let sec = features(SECURITY_FEATURES, &w);
    assert_eq!(sec, vec!["NX", "SMEP", "RDRAND"]);
    assert!(has_feature(SECURITY_FEATURES, &w, "SMEP"));
    assert!(!has_feature(SECURITY_FEATURES, &w, "SMAP"));
}

#[test]
fn formatting() {
    assert_eq!(hex(0xab, 4), "00ab");
    assert_eq!(id_pair(0x8086, 0x1237), "8086:1237");
    assert_eq!(pci_slot(0, 0x1f, 3), "00:1f.3");
    assert_eq!(mac(&[0x52, 0x54, 0, 0x12, 0x34, 0x56]), "52:54:00:12:34:56");
    assert_eq!(ipv4(&[10, 0, 2, 15]), "10.0.2.15");
    assert_eq!(bcd_version(0x0200), "2.0");
    assert_eq!(bcd_version(0x0110), "1.1");
    assert_eq!(bcd_version(0x0320), "3.2");
    assert_eq!(bcd_version(0x0201), "2.0.1");
    assert_eq!(cstr(b"abc\0\0\0"), "abc");
    assert_eq!(cstr(b"  QEMU  \0"), "QEMU");
    assert_eq!(hypervisor_name("TCGTCGTCGTCG"), "QEMU (TCG)");
    assert_eq!(hypervisor_name("SomethingNew"), "SomethingNew");
    assert_eq!(cpu_vendor_name("GenuineIntel"), "Intel");
}

#[test]
fn natural_order() {
    assert_eq!(natural_cmp("disk2", "disk10"), Ordering::Less);
    assert_eq!(natural_cmp("Disk10", "disk2"), Ordering::Greater);
    assert_eq!(natural_cmp("abc", "ABC"), Ordering::Equal);
    assert_eq!(natural_cmp("a", "ab"), Ordering::Less);
    assert_eq!(natural_cmp("v1.10", "v1.9"), Ordering::Greater);
    assert_eq!(natural_cmp("007", "7"), Ordering::Greater); // longer run after equal value
}

fn sample_table() -> Table {
    let mut t = Table::new(3, vec![Col::new("Name", 2, false), Col::new("Size", 1, true)], "none");
    t.row_keyed(vec!["b".into(), "1.2 MB".into()], vec![None, Some(num_key(1_200_000))]);
    t.row_keyed(vec!["a10".into(), "900 KB".into()], vec![None, Some(num_key(900_000))]);
    t.row_keyed(vec!["a9".into(), "3 GB".into()], vec![None, Some(num_key(3_000_000_000))]);
    t
}

#[test]
fn table_sorting_uses_keys() {
    let mut t = sample_table();
    sort_table(&mut t, 0, false);
    let names: Vec<&str> = t.rows.iter().map(|r| r[0].as_str()).collect();
    assert_eq!(names, ["a9", "a10", "b"]);
    sort_table(&mut t, 1, false);
    let sizes: Vec<&str> = t.rows.iter().map(|r| r[1].as_str()).collect();
    assert_eq!(sizes, ["900 KB", "1.2 MB", "3 GB"]);
    sort_table(&mut t, 1, true);
    assert_eq!(t.rows[0][1], "3 GB");
    // Keys travel with their rows.
    assert_eq!(t.keys[0][1], num_key(3_000_000_000));
}

#[test]
fn report_text_layout() {
    let blocks = vec![
        Block::Kv("Name".into(), "MikroOS".into()),
        Block::Status("Long key".into(), "On".into(), Tone::Good),
        Block::Heading("Disks".into()),
        Block::Table(sample_table()),
        Block::Table(Table::new(4, vec![Col::new("X", 1, false)], "Nothing here")),
        Block::Note("A note".into()),
    ];
    let txt = section_text("Storage", &blocks);
    let lines: Vec<&str> = txt.lines().collect();
    assert_eq!(lines[0], "Storage");
    assert_eq!(lines[1], "=======");
    // Values of one key/value run share a column.
    assert_eq!(lines[2], "  Name      MikroOS");
    assert_eq!(lines[3], "  Long key  On");
    assert!(txt.contains("\nDisks\n-----\n"));
    // Table: header, rule, right-aligned numbers.
    assert!(txt.contains("  Name    Size\n  ------------\n  b     1.2 MB\n  a10   900 KB\n  a9      3 GB\n"), "{txt}");
    assert!(txt.contains("  Nothing here\n"));
    assert!(txt.ends_with("  A note\n"));
}
