#![allow(dead_code)]
#[path = "../kernel/src/timestamp.rs"]
mod timestamp;
#[path = "../kernel/src/block.rs"]
mod block;
#[path = "../kernel/src/fat32.rs"]
mod fat32;
#[path = "../kernel/src/install_disk.rs"]
mod install_disk;
mod ntfs {
    pub fn volume_label(_: &mut impl crate::block::BlockDevice, _: u32, _: &mut [u8]) -> Option<usize> {
        None
    }
}
#[path = "../kernel/src/partitions.rs"]
mod partitions;
use block::{BlockDevice, Sector};
use partitions::Code;
use std::collections::BTreeMap;
struct Disk {
    sectors: u64,
    data: BTreeMap<u64, Sector>,
    writes: usize,
    fail: Option<usize>,
}
impl Disk {
    fn new(mib: u64) -> Self {
        Self {
            sectors: mib * 2048,
            data: BTreeMap::new(),
            writes: 0,
            fail: None,
        }
    }
}
impl BlockDevice for Disk {
    fn sectors(&self) -> u64 {
        self.sectors
    }
    fn read(&mut self, lba: u64, b: &mut Sector) -> Result<(), &'static str> {
        if lba >= self.sectors {
            return Err("outside disk");
        }
        *b = self.data.get(&lba).copied().unwrap_or([0; 512]);
        Ok(())
    }
    fn write(&mut self, lba: u64, b: &Sector) -> Result<(), &'static str> {
        if lba >= self.sectors {
            return Err("outside disk");
        }
        if self.fail.is_some_and(|n| self.writes >= n) {
            return Err("injected failure");
        }
        if b.iter().any(|&c| c != 0) {
            self.data.insert(lba, *b);
        } else {
            self.data.remove(&lba);
        }
        self.writes += 1;
        Ok(())
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        Ok(())
    }
}
#[test]
fn automatic_and_custom_codes() {
    for (n, expected) in [
        (0, "A1"),
        (999, "A1000"),
        (1000, "B1"),
        (25999, "Z1000"),
        (26000, "AA1"),
        (27000, "AB1"),
    ] {
        assert_eq!(Code::automatic(n).text(), expected);
        assert_eq!(Code::automatic(n).automatic_ordinal(), Some(n));
    }
    for code in ["C1", "B99", "K000", "AA1000"] {
        assert_eq!(Code::parse(code).unwrap().text(), code);
    }
    assert_eq!(Code::parse("k000").unwrap().text(), "K000");
    assert_eq!(Code::parse("K000").unwrap().automatic_ordinal(), None);
    for code in ["A", "0", "A:1", "A 1", "<A1>", "Ä1", ""] {
        assert!(Code::parse(code).is_err());
    }
}
#[test]
fn creates_more_than_four_real_partitions_preserving_old_file() {
    let mut disk = Disk::new(512);
    let p = partitions::create(&mut disk, 36, Code::parse("K000").unwrap()).unwrap();
    let v = fat32::Volume::mount(&mut disk, p.start, p.sectors).unwrap();
    let mut file = v.create(&mut disk, v.root, "keep.txt", false).unwrap();
    v.write_file(&mut disk, &mut file, b"keep original data")
        .unwrap();
    for n in 1..9 {
        partitions::create(&mut disk, 36, Code::automatic(n)).unwrap();
    }
    let mut count = 0;
    partitions::visit(&mut disk, |d, p| {
        count += 1;
        assert!(partitions::read_code(d, p)?.is_some());
        fat32::Volume::mount(d, p.start, p.sectors)?;
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 9);
    assert_eq!(
        install_disk::PartitionPlan::read_from_disk(&mut disk, None).unwrap().count,
        9
    );
    let mut b = [0; 512];
    assert_eq!(v.read_file(&mut disk, file, &mut b).unwrap(), 18);
    assert_eq!(&b[..18], b"keep original data");
    let before = disk.data.clone();
    assert!(partitions::create(&mut disk, 36, Code::parse("K000").unwrap()).is_err());
    assert!(partitions::create(&mut disk, 9999, Code::parse("Z1").unwrap()).is_err());
    assert_eq!(disk.data, before);
}
#[test]
fn streams_1100_partitions_without_a_fixed_catalog_limit() {
    let mut disk = Disk::new(42000);
    let mut mbr = [0; 512];
    mbr[450] = 0x0f;
    mbr[454..458].copy_from_slice(&2048u32.to_le_bytes());
    mbr[458..462].copy_from_slice(&(disk.sectors as u32 - 2048).to_le_bytes());
    mbr[510..].copy_from_slice(&[0x55, 0xaa]);
    disk.write(0, &mbr).unwrap();
    for n in 0..1100u32 {
        let at = 2048 + n * 37 * 2048;
        let mut ebr = [0; 512];
        ebr[450] = 0x0c;
        ebr[454..458].copy_from_slice(&2048u32.to_le_bytes());
        ebr[458..462].copy_from_slice(&(36 * 2048u32).to_le_bytes());
        ebr[510..].copy_from_slice(&[0x55, 0xaa]);
        if n < 1099 {
            let next = at + 37 * 2048;
            ebr[466] = 0x0f;
            ebr[470..474].copy_from_slice(&(next - 2048).to_le_bytes());
            ebr[474..478].copy_from_slice(&(disk.sectors as u32 - next).to_le_bytes());
        }
        disk.write(at as u64, &ebr).unwrap();
    }
    let mut count = 0;
    partitions::visit(&mut disk, |_, _| {
        count += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 1100);
    assert!(
        install_disk::PartitionPlan::read_from_disk(&mut disk, None).is_err(),
        "setup must refuse rather than truncate an EBR chain exceeding MAX_PARTITIONS"
    );
    // A backward link must be rejected without any write.
    let mut ebr = *disk.data.get(&2048).unwrap();
    ebr[470..474].copy_from_slice(&0u32.to_le_bytes());
    disk.write(2048, &ebr).unwrap();
    let writes = disk.writes;
    assert!(partitions::visit(&mut disk, |_, _| Ok(())).is_err());
    assert_eq!(disk.writes, writes);
}
#[test]
fn failed_format_never_publishes_a_partition() {
    let mut disk = Disk::new(128);
    disk.fail = Some(5);
    assert!(partitions::create(&mut disk, 36, Code::parse("A1").unwrap()).is_err());
    disk.fail = None;
    let mut count = 0;
    partitions::visit(&mut disk, |_, _| {
        count += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 0);
}

#[test]
fn volume_creation_timestamp_and_space_usage_are_persisted_and_read_only() {
    let mut disk = Disk::new(128);
    let p = partitions::create(&mut disk, 36, Code::parse("THICH1").unwrap()).unwrap();
    let writes_before = disk.writes;
    let created = partitions::read_created(&mut disk, p);
    assert_ne!(created, 0, "newly created volume must record creation timestamp");
    assert_eq!(disk.writes, writes_before, "reading volume creation timestamp must not write");

    let vol = fat32::Volume::mount(&mut disk, p.start, p.sectors).unwrap();
    let (total, used0, free0, cluster_bytes) = vol.space_usage(&mut disk).unwrap();
    assert_eq!(disk.writes, writes_before, "space_usage must not modify disk");
    assert_eq!(used0 + free0, total);
    assert_eq!(used0, cluster_bytes as u64, "empty FAT32 volume uses 1 root cluster");

    let mut f = vol.create(&mut disk, vol.root, "data.txt", false).unwrap();
    vol.write_file(&mut disk, &mut f, &[b'X'; 600]).unwrap();
    let writes_after_file = disk.writes;
    let (total2, used1, free1, _) = vol.space_usage(&mut disk).unwrap();
    assert_eq!(disk.writes, writes_after_file);
    assert_eq!(total2, total);
    assert_eq!(used1 + free1, total);
    assert!(used1 > used0 && free1 < free0);

    vol.remove(&mut disk, f).unwrap();
    let (_, used2, free2, _) = vol.space_usage(&mut disk).unwrap();
    assert_eq!(used2, used0);
    assert_eq!(free2, free0);
}
