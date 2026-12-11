#![allow(dead_code)]
#[path = "../kernel/src/timestamp.rs"]
mod timestamp;
#[path = "../kernel/src/block.rs"]
mod block;
#[path = "../kernel/src/crash_record.rs"]
mod crash_record;
#[path = "../kernel/src/fat32.rs"]
mod fat32;
#[path = "../kernel/src/install_disk.rs"]
mod install_disk;
mod ntfs {
    pub fn volume_label(_: &mut impl crate::block::BlockDevice, _: u64, _: &mut [u8]) -> Option<usize> {
        None
    }
}
/// Bắt chước cổng đầu của kernel/src/btrfs.rs: superblock tại +64 KiB
/// (sector base+128), magic `_BHRfS_M` tại byte 64.
mod btrfs {
    use crate::block::BlockDevice;
    pub fn probe(d: &mut impl BlockDevice, base: u64) -> bool {
        let mut s = [0u8; 512];
        d.read(base + 128, &mut s).is_ok() && &s[64..72] == b"_BHRfS_M"
    }
    pub fn volume_label(_: &mut impl crate::block::BlockDevice, _: u64, _: &mut [u8]) -> Option<usize> {
        None
    }
}
/// Bắt chước đúng hành vi trên đĩa của kernel/src/ext.rs: superblock tại byte
/// 1024 của phân vùng (sector base+2), magic 0xEF53 tại offset 56.
mod ext {
    use crate::block::BlockDevice;
    pub fn probe(d: &mut impl BlockDevice, base: u64) -> bool {
        let mut s = [0u8; 512];
        d.read(base + 2, &mut s).is_ok() && u16::from_le_bytes([s[56], s[57]]) == 0xEF53
    }
    pub fn volume_label(_: &mut impl crate::block::BlockDevice, _: u64, _: &mut [u8]) -> Option<usize> {
        None
    }
}
#[path = "../kernel/src/partitions.rs"]
mod partitions;
use block::{BlockDevice, Sector};
use crash_record::{encode, message, sequence, Journal};
use std::collections::BTreeMap;

struct Disk {
    data: BTreeMap<u64, Sector>,
    writes: Vec<u64>,
    fail: bool,
}
impl BlockDevice for Disk {
    fn sectors(&self) -> u64 {
        131072
    }
    fn read(&mut self, n: u64, b: &mut Sector) -> Result<(), &'static str> {
        *b = self.data.get(&n).copied().unwrap_or([0; 512]);
        Ok(())
    }
    fn write(&mut self, n: u64, b: &Sector) -> Result<(), &'static str> {
        if self.fail {
            return Err("injected write failure");
        }
        self.data.insert(n, *b);
        self.writes.push(n);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        Ok(())
    }
}
fn disk() -> (Disk, partitions::Partition) {
    let p = partitions::Partition {
        start: 2048,
        sectors: 73728,
        kind: 0x0c,
    };
    let mut d = Disk {
        data: BTreeMap::new(),
        writes: vec![],
        fail: false,
    };
    let mut mbr = [0; 512];
    mbr[450] = p.kind;
    mbr[454..458].copy_from_slice(&(p.start as u32).to_le_bytes());
    mbr[458..462].copy_from_slice(&(p.sectors as u32).to_le_bytes());
    mbr[510..].copy_from_slice(&[0x55, 0xaa]);
    d.data.insert(0, mbr);
    d.data.insert(
        p.start as u64,
        install_disk::FatLayout::new(p.start as u32, p.sectors as u32)
            .unwrap()
            .boot(b"TEST DATA  ", 42),
    );
    (d, p)
}

#[test]
fn utf8_truncation_and_corruption() {
    let mut b = [0; 512];
    encode(
        &mut b,
        7,
        format_args!("{}\n{}", "ệ".repeat(160), "ố".repeat(10)),
    );
    assert_eq!(sequence(&b), Some(7));
    assert!(message(&b).is_char_boundary(message(&b).len()));
    assert!(!message(&b).contains('\n'));
    b[40] ^= 1;
    assert_eq!(sequence(&b), None);
}

#[test]
fn alternating_records_survive_reboot_and_torn_write() {
    let (mut d, p) = disk();
    let mut b = [0; 512];
    let before = d.data.clone();
    let mut journal = Journal::probe(&mut d, p, &mut b).unwrap().unwrap();
    journal
        .save(&mut d, &mut b, format_args!("panic first"))
        .unwrap();
    let mut journal = Journal::probe(&mut d, p, &mut b).unwrap().unwrap();
    assert_eq!(message(&b), "panic first");
    journal
        .save(&mut d, &mut b, format_args!("panic second"))
        .unwrap();
    assert_eq!(d.writes, [2051, 2052]);
    Journal::probe(&mut d, p, &mut b).unwrap().unwrap();
    assert_eq!(message(&b), "panic second");
    d.data.get_mut(&2052).unwrap()[400] ^= 1;
    Journal::probe(&mut d, p, &mut b).unwrap().unwrap();
    assert_eq!(message(&b), "panic first");
    for (n, sector) in before {
        assert_eq!(d.data[&n], sector);
    }
}

#[test]
fn foreign_volume_and_reserved_data_are_never_claimed() {
    let (mut d, p) = disk();
    let mut b = [0; 512];
    d.data.get_mut(&(p.start as u64)).unwrap()[90] = 0;
    assert!(Journal::probe(&mut d, p, &mut b).unwrap().is_none());
    let (mut d, p) = disk();
    d.data.insert(2052, [0x25; 512]);
    assert!(Journal::probe(&mut d, p, &mut b).unwrap().is_none());
    assert!(d.writes.is_empty());
    let mut newer = [0; 512];
    encode(&mut newer, 1, format_args!("future journal version"));
    newer[8] = 2;
    d.data.insert(2052, newer);
    assert!(Journal::probe(&mut d, p, &mut b).unwrap().is_none());
}

#[test]
fn stale_partition_or_volume_is_refused() {
    let (mut d, p) = disk();
    let mut b = [0; 512];
    let mut journal = Journal::probe(&mut d, p, &mut b).unwrap().unwrap();
    d.data.get_mut(&0).unwrap()[450] = 0x83;
    assert!(journal
        .save(&mut d, &mut b, format_args!("must not write"))
        .is_err());
    assert!(d.writes.is_empty());
    d.data.get_mut(&0).unwrap()[450] = p.kind;
    d.data.get_mut(&(p.start as u64)).unwrap()[67] ^= 1;
    assert!(journal
        .save(&mut d, &mut b, format_args!("must not write"))
        .is_err());
    assert!(d.writes.is_empty());
}

#[test]
fn disk_failure_keeps_previous_record() {
    let (mut d, p) = disk();
    let mut b = [0; 512];
    let mut journal = Journal::probe(&mut d, p, &mut b).unwrap().unwrap();
    journal
        .save(&mut d, &mut b, format_args!("original"))
        .unwrap();
    d.fail = true;
    assert!(journal
        .save(&mut d, &mut b, format_args!("failed"))
        .is_err());
    Journal::probe(&mut d, p, &mut b).unwrap().unwrap();
    assert_eq!(message(&b), "original");
}
