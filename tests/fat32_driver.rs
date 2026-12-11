#![allow(dead_code)]
#[path = "../kernel/src/timestamp.rs"]
mod timestamp;
#[path = "../kernel/src/block.rs"]
mod block;
#[path = "../kernel/src/fat32.rs"]
mod fat32;
#[path = "../kernel/src/install_disk.rs"]
mod install_disk;
#[path = "../kernel/src/partitions.rs"]
mod partitions;
mod ntfs {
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
use block::{BlockDevice, Sector};
use fat32::{Entry, Volume};

struct MemoryDisk {
    bytes: Vec<u8>,
    writes: usize,
    fail_after: Option<usize>,
}
impl BlockDevice for MemoryDisk {
    fn sectors(&self) -> u64 {
        self.bytes.len() as u64 / 512
    }
    fn read(&mut self, lba: u64, b: &mut Sector) -> Result<(), &'static str> {
        let start = lba as usize * 512;
        b.copy_from_slice(
            self.bytes
                .get(start..start + 512)
                .ok_or("read outside disk")?,
        );
        Ok(())
    }
    fn write(&mut self, lba: u64, b: &Sector) -> Result<(), &'static str> {
        if self.fail_after.is_some_and(|n| self.writes >= n) {
            return Err("injected write failure");
        }
        let start = lba as usize * 512;
        self.bytes
            .get_mut(start..start + 512)
            .ok_or("write outside disk")?
            .copy_from_slice(b);
        self.writes += 1;
        Ok(())
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        Ok(())
    }
}
fn fixture() -> (MemoryDisk, Volume) {
    let layout = install_disk::FatLayout::new(2048, 73728).unwrap();
    let mut disk = MemoryDisk {
        bytes: vec![0; 40 * 1024 * 1024],
        writes: 0,
        fail_after: None,
    };
    let boot = layout.boot(b"TEST FAT32 ", 123);
    disk.write(layout.start as u64, &boot).unwrap();
    disk.write(layout.start as u64 + 6, &boot).unwrap();
    disk.write(layout.start as u64 + 1, &layout.info()).unwrap();
    disk.write(layout.start as u64 + 7, &layout.info()).unwrap();
    let mut fat = [0; 512];
    fat[..4].copy_from_slice(&0x0fff_fff8u32.to_le_bytes());
    fat[4..8].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
    fat[8..12].copy_from_slice(&0x0fff_ffffu32.to_le_bytes());
    disk.write(layout.start as u64 + 32, &fat).unwrap();
    disk.write(layout.start as u64 + 32 + layout.fat_sectors as u64, &fat)
        .unwrap();
    let volume = Volume::mount(&mut disk, u64::from(layout.start), u64::from(layout.sectors)).unwrap();
    (disk, volume)
}
fn entries(v: Volume, d: &mut MemoryDisk, dir: u32) -> Vec<Entry> {
    let mut entries = Vec::new();
    v.list(d, dir, |e| {
        entries.push(e);
        Ok(())
    })
    .unwrap();
    entries
}

#[test]
fn folders_long_names_save_remount_rename_delete_and_boundary() {
    let (mut d, v) = fixture();
    let before = d.bytes[..2048 * 512].to_vec();
    let after = d.bytes[(2048 + 73728) * 512..].to_vec();
    let folder = v.create(&mut d, v.root, "My Documents", true).unwrap();
    assert_ne!(folder.created, 0);
    let mut file = v
        .create(&mut d, folder.cluster, "a long filename.txt", false)
        .unwrap();
    v.write_file(&mut d, &mut file, b"persistent content")
        .unwrap();
    v.write_file(&mut d, &mut file, b"updated").unwrap();
    let timestamps = (file.created, file.accessed, file.modified);
    let v = Volume::mount(&mut d, 2048, 73728).unwrap();
    let dir = entries(v, &mut d, v.root)[0];
    assert_eq!(dir.name(), "My Documents");
    let file = entries(v, &mut d, dir.cluster)[0];
    assert_eq!(file.name(), "a long filename.txt");
    assert_eq!((file.created, file.accessed, file.modified), timestamps);
    let mut b = [0; 512];
    assert_eq!(v.read_file(&mut d, file, &mut b).unwrap(), 7);
    assert_eq!(&b[..7], b"updated");
    assert!(v.remove(&mut d, dir).is_err());
    let file = v.rename(&mut d, file, "renamed.txt").unwrap();
    assert_eq!((file.created, file.accessed, file.modified), timestamps);
    let reloaded = entries(v, &mut d, dir.cluster)[0];
    assert_eq!((reloaded.created, reloaded.accessed, reloaded.modified), timestamps);
    assert_eq!(entries(v, &mut d, dir.cluster)[0].name(), "renamed.txt");
    assert_eq!(v.read_file(&mut d, file, &mut b).unwrap(), 7);
    v.remove(&mut d, file).unwrap();
    v.remove(&mut d, dir).unwrap();
    assert!(entries(v, &mut d, v.root).is_empty());
    assert_eq!(&d.bytes[..before.len()], &before);
    assert_eq!(&d.bytes[(2048 + 73728) * 512..], &after);
    let fat_size = install_disk::FatLayout::new(2048, 73728)
        .unwrap()
        .fat_sectors as usize
        * 512;
    let start = (2048 + 32) * 512;
    assert_eq!(
        &d.bytes[start..start + fat_size],
        &d.bytes[start + fat_size..start + 2 * fat_size]
    );
}

#[test]
fn vietnamese_long_names_round_trip_on_disk_without_mojibake() {
    let (mut d, v) = fixture();
    let folder = v.create(&mut d, v.root, "Thư mục", true).unwrap();
    let mut file = v.create(&mut d, folder.cluster, "Báo cáo.txt", false).unwrap();
    v.write_file(&mut d, &mut file, "Tiếng Việt không BOM".as_bytes()).unwrap();
    let remounted = fat32::Volume::mount(&mut d, 2048, 73728).unwrap();
    let root = entries(remounted, &mut d, remounted.root);
    assert!(root.iter().any(|e| e.name() == "Thư mục"));
    let files = entries(remounted, &mut d, folder.cluster);
    assert!(files.iter().any(|e| e.name() == "Báo cáo.txt"));
}
#[test]
fn directory_growth_alias_collisions_duplicate_and_invalid_names() {
    let (mut d, v) = fixture();
    for i in 0..22 {
        v.create(&mut d, v.root, &format!("long document {i}.txt"), false)
            .unwrap();
    }
    assert_eq!(entries(v, &mut d, v.root).len(), 22);
    let writes = d.writes;
    for name in ["LONG DOCUMENT 1.TXT", "../bad", "", "bad:", "trailing."] {
        assert!(v.create(&mut d, v.root, name, false).is_err(), "{name}");
    }
    assert_eq!(d.writes, writes);
    let mut file = entries(v, &mut d, v.root)[3];
    v.write_file(&mut d, &mut file, &[42; 512]).unwrap();
    let mut b = [0; 512];
    assert_eq!(v.read_file(&mut d, file, &mut b).unwrap(), 512);
    assert_eq!(b, [42; 512]);
    v.write_file(&mut d, &mut file, &[7; 513]).unwrap();
    let mut larger = [0; 513];
    assert_eq!(v.read_file(&mut d, file, &mut larger).unwrap(), 513);
    assert_eq!(larger, [7; 513]);
}
#[test]
fn failed_save_keeps_previous_file_and_invalid_bpb_rejected() {
    let (mut d, v) = fixture();
    let mut file = v.create(&mut d, v.root, "keep.txt", false).unwrap();
    v.write_file(&mut d, &mut file, b"keep me").unwrap();
    d.fail_after = Some(d.writes + 4); // Before the directory entry commit.
    assert!(v.write_file(&mut d, &mut file, b"replacement").is_err());
    d.fail_after = None;
    let original = entries(v, &mut d, v.root)[0];
    let mut b = [0; 512];
    assert_eq!(v.read_file(&mut d, original, &mut b).unwrap(), 7);
    assert_eq!(&b[..7], b"keep me");
    d.bytes[2048 * 512 + 13] = 0;
    let writes = d.writes;
    assert!(Volume::mount(&mut d, 2048, 73728).is_err());
    assert_eq!(d.writes, writes);
}

#[test]
fn mbr_and_ebr_discovery_readonly_and_divergent_fat() {
    let (mut d, v) = fixture();
    d.bytes[450] = 0x0c;
    d.bytes[454..458].copy_from_slice(&2048u32.to_le_bytes());
    d.bytes[458..462].copy_from_slice(&73728u32.to_le_bytes());
    d.bytes[510..512].copy_from_slice(&[0x55, 0xaa]);
    assert_eq!(fat32::find_partition(&mut d).unwrap(), (2048, 73728));
    // The same volume as a logical partition inside a bounded EBR chain.
    d.bytes[450] = 0x0f;
    d.bytes[454..458].copy_from_slice(&1024u32.to_le_bytes());
    d.bytes[458..462].copy_from_slice(&74752u32.to_le_bytes());
    let ebr = 1024 * 512;
    d.bytes[ebr + 450] = 0x0c;
    d.bytes[ebr + 454..ebr + 458].copy_from_slice(&1024u32.to_le_bytes());
    d.bytes[ebr + 458..ebr + 462].copy_from_slice(&73728u32.to_le_bytes());
    d.bytes[ebr + 510..ebr + 512].copy_from_slice(&[0x55, 0xaa]);
    assert_eq!(fat32::find_partition(&mut d).unwrap(), (2048, 73728));
    let mut file = v.create(&mut d, v.root, "read only.txt", false).unwrap();
    let layout = install_disk::FatLayout::new(2048, 73728).unwrap();
    d.bytes[layout.data_start() as usize * 512 + file.slot as usize * 32 + 11] |= 1;
    file = entries(v, &mut d, v.root)[0];
    let writes = d.writes;
    assert!(v.write_file(&mut d, &mut file, b"blocked").is_err());
    assert!(v.rename(&mut d, file, "other.txt").is_err());
    assert!(v.remove(&mut d, file).is_err());
    assert_eq!(d.writes, writes);
    // Refuse to allocate a cluster marked used in only the second FAT.
    let other = (2048 + 32 + layout.fat_sectors as usize) * 512;
    d.bytes[other + 12..other + 16].copy_from_slice(&0x0fffffffu32.to_le_bytes());
    assert!(v.create(&mut d, v.root, "blocked folder", true).is_err());
}
