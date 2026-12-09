//! Cứu hộ đĩa NAS Synology: GPT → md superblock v1.2 → LVM2 tuyến tính →
//! chữ ký Btrfs. Dựng ảnh tổng hợp rồi chạy mã kernel thật trên host.

#![allow(dead_code)]

// Kernel in qua UART; trên host chỉ bỏ qua.
#[macro_export]
macro_rules! serial_println {
    ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }};
}

#[path = "../kernel/src/timestamp.rs"]
mod timestamp;
#[path = "../kernel/src/block.rs"]
mod block;
#[path = "../kernel/src/fat32.rs"]
mod fat32;
#[path = "../kernel/src/install_disk.rs"]
mod install_disk;
pub mod log {
    pub fn log_info(msg: &str) {
        println!("[host-log] {}", msg);
    }
    pub fn log_warn(msg: &str) {
        println!("[host-log] {}", msg);
    }
    pub fn log_error(msg: &str) {
        println!("[host-log] {}", msg);
    }
}
#[path = "../kernel/src/fat32_fs.rs"]
mod fat32_fs;
#[path = "../kernel/src/ramfs.rs"]
mod ramfs;
#[path = "../kernel/src/vfs.rs"]
mod vfs;
#[path = "../kernel/src/ntfs.rs"]
mod ntfs;
#[path = "../kernel/src/partitions.rs"]
mod partitions;
#[path = "../kernel/src/mdadm.rs"]
mod mdadm;
#[path = "../kernel/src/lvm.rs"]
mod lvm;
#[path = "../kernel/src/btrfs.rs"]
mod btrfs;

use block::{BlockDevice, Sector};
use partitions::Partition;
use std::collections::BTreeMap;

struct Disk {
    sectors: u64,
    data: BTreeMap<u64, Sector>,
}
impl Disk {
    fn new(mib: u64) -> Self {
        Self {
            sectors: mib * 2048,
            data: BTreeMap::new(),
        }
    }
    fn put(&mut self, lba: u64, bytes: &[u8]) {
        assert!(bytes.len() <= 512 && lba < self.sectors);
        let mut s = [0u8; 512];
        s[..bytes.len()].copy_from_slice(bytes);
        self.data.insert(lba, s);
    }
    fn put_at_byte(&mut self, byte: u64, bytes: &[u8]) {
        let mut lba = byte / 512;
        let mut off = (byte % 512) as usize;
        let mut rest = bytes;
        while !rest.is_empty() {
            let n = (512 - off).min(rest.len());
            let mut s = self.data.get(&lba).copied().unwrap_or([0u8; 512]);
            s[off..off + n].copy_from_slice(&rest[..n]);
            self.data.insert(lba, s);
            rest = &rest[n..];
            lba += 1;
            off = 0;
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
        self.data.insert(lba, *b);
        Ok(())
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        Ok(())
    }
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn le(b: &mut [u8], o: usize, n: u64) {
    b[o..o + 8].copy_from_slice(&n.to_le_bytes());
}
fn le32(b: &mut [u8], o: usize, n: u32) {
    b[o..o + 4].copy_from_slice(&n.to_le_bytes());
}

const GUID_LINUX_RAID: [u8; 16] = [
    0x0f, 0x88, 0x9d, 0xa1, 0xfc, 0x05, 0x3b, 0x4d, 0xb0, 0x09, 0x31, 0xf7, 0xf7, 0xa9, 0xfd,
    0xbb,
];
const GUID_LINUX_FS: [u8; 16] = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d,
    0xe4,
];
const GUID_EFI_SP: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9,
    0x3b,
];

/// Dựng GPT với 3 mục: EFI SP, Linux fs, Linux RAID (như đĩa Synology).
/// Trả về (đĩa, phân vùng RAID).
fn build_gpt() -> (Disk, Partition) {
    let mut d = Disk::new(512); // 512 MiB = 1_048_576 sector
    let last = d.sectors - 1;
    // MBR bảo vệ: một mục 0xEE.
    let mut m = [0u8; 512];
    m[446 + 4] = 0xee;
    le(&mut m, 446 + 8, 1);
    le(&mut m, 446 + 12, last);
    m[510..].copy_from_slice(&[0x55, 0xaa]);
    d.put(0, &m);
    // Header GPT tại LBA1.
    let mut h = [0u8; 512];
    h[..8].copy_from_slice(b"EFI PART");
    le32(&mut h, 8, 0x0001_0000);
    le32(&mut h, 12, 92);
    le(&mut h, 24, 1); // my_lba
    le(&mut h, 32, last); // alt_lba
    le(&mut h, 40, 34); // first usable
    le(&mut h, 48, last - 33); // last usable
    le(&mut h, 72, 2); // entries_lba
    le32(&mut h, 80, 3); // num entries
    le32(&mut h, 84, 128); // entry size
    // Bảng mục tại LBA2: EFI SP (34..2047), Linux fs (2048..4095), RAID (4096..).
    let mut table = [0u8; 512];
    let put_entry = |t: &mut [u8], i: usize, guid: [u8; 16], first: u64, last: u64| {
        let o = i * 128;
        t[o..o + 16].copy_from_slice(&guid);
        le(t, o + 32, first);
        le(t, o + 40, last);
    };
    put_entry(&mut table, 0, GUID_EFI_SP, 34, 2047);
    put_entry(&mut table, 1, GUID_LINUX_FS, 2048, 4095);
    put_entry(&mut table, 2, GUID_LINUX_RAID, 4096, last - 34);
    // CRC bảng mục tính trên num_entries × entry_size = 3 × 128 byte.
    le32(&mut h, 88, crc32(&table[..384]));
    h[16..20].fill(0);
    let hcrc = crc32(&h[..92]);
    le32(&mut h, 16, hcrc);
    d.put(1, &h);
    d.put(2, &table);
    (
        d,
        Partition {
            start: 4096,
            sectors: (last - 34 - 4096 + 1) as u32,
            kind: 0xfd,
        },
    )
}

/// Ghi siêu khối md v1.2 vào phân vùng thành viên.
fn put_md_sb(d: &mut Disk, part: &Partition, level: i32, raid_disks: u32, data_offset: u64) {
    let mut b = [0u8; 512];
    le32(&mut b, 0, 0xa92b_4efc);
    le32(&mut b, 4, 1); // major version
    le(&mut b, 64, 1_700_000_000); // ctime
    le(&mut b, 72, (level as u32) as u64);
    le32(&mut b, 88, 512); // chunksize
    le32(&mut b, 92, raid_disks);
    le(&mut b, 192, data_offset);
    le(&mut b, 200, part.sectors as u64 - data_offset - 8);
    d.put(part.start as u64 + 8, &b);
}

const LVM_MDA_OFF: u64 = 4096; // byte, từ đầu thiết bị md
const LVM_DATA_OFF: u64 = 1 << 20; // 1 MiB
const LVM_EXTENT_SECTORS: u64 = 4096; // 2 MiB

const LVM_TEXT: &[u8] = b"vg1000 {
id = \"vg-id\"
seqno = 2
format = \"lvm2\"
status = [\"RESIZEABLE\", \"READ\", \"WRITE\"]
flags = []
extent_size = 4096
max_lv = 0
max_pv = 0
metadata_copies = 0

physical_volumes {
pv0 {
id = \"pv-id\"
device = \"/dev/md3\"
status = [\"ALLOCATABLE\"]
flags = []
dev_size = 1100000
pe_start = 2048
pe_count = 200
}
}

logical_volumes {
lv {
id = \"lv-id\"
status = [\"READ\", \"WRITE\", \"VISIBLE\"]
flags = []
creation_time = 1700000000
creation_host = \"syno\"
segment_count = 1

segment1 {
start_extent = 0
extent_count = 200
type = \"striped\"
stripe_count = 1
stripes = [\"pv0\", 0]
}
}
}
}
";

fn lvm_crc(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xf597_a6cf;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    crc
}

/// Ghi nhãn LVM2 + metadata + (tuỳ chọn) superblock Btrfs cho một thiết bị md
/// bắt đầu tại `base` LBA.
fn put_lvm(d: &mut Disk, base: u64, with_btrfs: bool) {
    // Nhãn tại sector 1 của thiết bị.
    let mut s = [0u8; 512];
    s[..8].copy_from_slice(b"LABELONE");
    le(&mut s, 8, 1); // sector_xl
    le32(&mut s, 20, 32); // offset tới pv_header
    s[24..32].copy_from_slice(b"LVM2 001");
    // pv_header tại +32: uuid 32B, device_size, khu metadata, khu data.
    s[32 + 40..32 + 48].copy_from_slice(&LVM_MDA_OFF.to_le_bytes());
    s[32 + 48..32 + 56].copy_from_slice(&(1u64 << 20).to_le_bytes());
    s[32 + 56..32 + 64].copy_from_slice(&LVM_DATA_OFF.to_le_bytes());
    s[32 + 64..32 + 72].copy_from_slice(&(1u64 << 20).to_le_bytes());
    d.put(base + 1, &s);

    // mda_header tại đầu khu metadata.
    let mda = base * 512 + LVM_MDA_OFF;
    let mut m = [0u8; 512];
    m[..16].copy_from_slice(b" LVM2 x[5A%r0N*>");
    le32(&mut m, 16, 1); // version
    le(&mut m, 24, LVM_MDA_OFF); // start
    le(&mut m, 32, 1 << 20); // size
    // raw_locn[0] tại +32: offset (so với khu metadata), size, crc, flags.
    le(&mut m, 32, 512); // bản sao metadata tại +512 trong khu
    le(&mut m, 40, LVM_TEXT.len() as u64);
    le32(&mut m, 48, lvm_crc(LVM_TEXT));
    d.put_at_byte(mda, &m);
    d.put_at_byte(mda + 512, LVM_TEXT);

    if with_btrfs {
        // LV bắt đầu tại data area (start_extent 0) → superblock tại +64 KiB.
        put_btrfs_full(d, base + LVM_DATA_OFF / 512, "SYNOLOGY");
    }
}

fn put_btrfs_sb(d: &mut Disk, base: u64, label: &str) {
    let mut sb = [0u8; 4096];
    sb[64..72].copy_from_slice(b"_BHRfS_M");
    le(&mut sb, 112, 4 << 40); // total_bytes
    le(&mut sb, 120, 1 << 30); // bytes_used
    le(&mut sb, 136, 1); // num_devices
    le32(&mut sb, 144, 4096); // sectorsize
    le32(&mut sb, 148, 16384); // nodesize
    let bytes = label.as_bytes();
    sb[299..299 + bytes.len().min(255)].copy_from_slice(&bytes[..bytes.len().min(255)]);
    for (i, chunk) in sb.chunks(512).enumerate() {
        let mut s = [0u8; 512];
        s[..chunk.len()].copy_from_slice(chunk);
        d.put(base + 128 + i as u64, &s);
    }
}

#[test]
fn gpt_partitions_and_kinds() {
    let (mut d, raid) = build_gpt();
    let mut found = Vec::new();
    partitions::visit(&mut d, |_, p| {
        found.push(p);
        Ok(())
    })
    .expect("GPT hợp lệ phải đọc được");
    assert_eq!(found.len(), 3, "3 phân vùng GPT");
    assert_eq!((found[0].start, found[0].sectors, found[0].kind), (34, 2014, 0xef));
    assert_eq!((found[1].start, found[1].sectors, found[1].kind), (2048, 2048, 0x07));
    assert_eq!(
        (found[2].start, found[2].sectors, found[2].kind),
        (raid.start, raid.sectors, 0xfd)
    );
}

#[test]
fn gpt_crc_rejected() {
    let (mut d, _) = build_gpt();
    let mut h = d.data.get(&1).copied().unwrap();
    h[40] ^= 0xff; // phá first_usable
    d.data.insert(1, h);
    assert!(partitions::visit(&mut d, |_, _| Ok(())).is_err(), "CRC header sai phải lỗi");
    // Cả đĩa bị bỏ qua trong danh sách — không được suy diễn phân vùng.
    let mut n = 0;
    let _ = partitions::visit(&mut d, |_, _| {
        n += 1;
        Ok(())
    });
    assert_eq!(n, 0);
}

#[test]
fn md_raid1_data_area_and_level5_rejected() {
    let (mut d, part) = build_gpt();
    put_md_sb(&mut d, &part, 1, 2, 2048);
    match mdadm::data_area(&mut d, part).expect("đọc md") {
        mdadm::MdCheck::Ok(area) => {
            assert_eq!(area.start_lba, part.start as u64 + 2048);
            assert_eq!(area.sectors, part.sectors as u64 - 2048 - 8);
        }
        other => panic!("mong Ok, nhận {:?}", matches!(other, mdadm::MdCheck::None)),
    }
    // RAID 5 cần 3 đĩa → từ chối rõ ràng.
    put_md_sb(&mut d, &part, 5, 3, 2048);
    match mdadm::data_area(&mut d, part).unwrap() {
        mdadm::MdCheck::Unsupported { level, raid_disks } => {
            assert_eq!((level, raid_disks), (5, 3));
        }
        _ => panic!("RAID 5 phải bị từ chối"),
    }
}

#[test]
fn lvm_linear_lv_found() {
    let (mut d, part) = build_gpt();
    put_md_sb(&mut d, &part, 1, 2, 2048);
    let area = match mdadm::data_area(&mut d, part).unwrap() {
        mdadm::MdCheck::Ok(a) => a,
        _ => panic!(),
    };
    put_lvm(&mut d, area.start_lba, false);
    let lv = lvm::find_lv(&mut d, area.start_lba, area.sectors)
        .expect("LVM hợp lệ")
        .expect("phải có LV");
    assert_eq!(lv.start_lba, area.start_lba + LVM_DATA_OFF / 512);
    assert_eq!(lv.sectors, 200 * LVM_EXTENT_SECTORS);
}

#[test]
fn end_to_end_synology_detection() {
    let (mut d, part) = build_gpt();
    put_md_sb(&mut d, &part, 1, 2, 2048);
    let area = match mdadm::data_area(&mut d, part).unwrap() {
        mdadm::MdCheck::Ok(a) => a,
        _ => panic!(),
    };
    put_lvm(&mut d, area.start_lba, true);
    let lv = lvm::find_lv(&mut d, area.start_lba, area.sectors)
        .unwrap()
        .expect("LV");
    assert!(btrfs::probe(&mut d, lv.start_lba), "Btrfs phải nhận diện được");
    let mut label = [0u8; 64];
    let n = btrfs::volume_label(&mut d, lv.start_lba, &mut label).expect("nhãn");
    assert_eq!(&label[..n], b"SYNOLOGY");
    // Ổ trong danh sách sẽ có start/sectors bão hòa u32 như drive_manager hiển thị.
    assert_eq!(lv.start_lba, area.start_lba + LVM_DATA_OFF / 512);
}

#[test]
fn mbr_disk_still_works() {
    // Regression: đĩa MBR FAT32 bình thường không bị ảnh hưởng bởi nhánh GPT.
    let mut d = Disk::new(64);
    let mut m = [0u8; 512];
    m[446 + 4] = 0x0c;
    le(&mut m, 446 + 8, 2048);
    le(&mut m, 446 + 12, 100_000);
    m[510..].copy_from_slice(&[0x55, 0xaa]);
    d.put(0, &m);
    let mut found = Vec::new();
    partitions::visit(&mut d, |_, p| {
        found.push(p);
        Ok(())
    })
    .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, 0x0c);
}

// ============================================================================
// BTRFS: stub ahci::DiskSource + ảnh tổng hợp đầy đủ cây
// ============================================================================

pub mod ahci {
    use crate::block::{BlockDevice, Sector};
    use std::collections::BTreeMap;
    use std::sync::Mutex as StdMutex;
    static IMAGES: StdMutex<BTreeMap<u8, BTreeMap<u64, Sector>>> = StdMutex::new(BTreeMap::new());
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct DiskSource {
        pub id: u8,
    }
    impl DiskSource {
        pub fn index(&self) -> u8 {
            self.id
        }
        pub fn install_map(id: u8, map: &BTreeMap<u64, Sector>) -> Self {
            IMAGES.lock().unwrap().insert(id, map.clone());
            Self { id }
        }
    }
    impl BlockDevice for DiskSource {
        fn sectors(&self) -> u64 {
            IMAGES.lock().unwrap().get(&self.id).map_or(0, |m| m.len() as u64)
        }
        fn read(&mut self, lba: u64, b: &mut Sector) -> Result<(), &'static str> {
            *b = IMAGES
                .lock()
                .unwrap()
                .get(&self.id)
                .and_then(|m| m.get(&lba))
                .copied()
                .unwrap_or([0; 512]);
            Ok(())
        }
        fn write(&mut self, _: u64, _: &Sector) -> Result<(), &'static str> {
            Err("read-only test image")
        }
        fn flush(&mut self) -> Result<(), &'static str> {
            Ok(())
        }
    }
}

use btrfs::crc32c;
use vfs::{FileSystem as _, Inode};

const NODE: usize = 16384;
const FSID: [u8; 16] = [7; 16];
const CHUNK_LOGICAL_LEN: u64 = 64 << 20;
const CHUNK_ROOT_BT: u64 = 0x210000;
const ROOT_TREE_BT: u64 = 0x1a0000;
const FS_TREE_BT: u64 = 0x220000;
const DATA_LOGICAL: u64 = 0x400000;

fn key_bytes(out: &mut [u8], at: usize, objectid: u64, typ: u8, offset: u64) {
    out[at..at + 8].copy_from_slice(&objectid.to_le_bytes());
    out[at + 8] = typ;
    out[at + 9..at + 17].copy_from_slice(&offset.to_le_bytes());
}

fn finish_node(buf: &mut [u8; NODE], logical: u64, level: u8, nritems: u32) {
    buf[48..56].copy_from_slice(&logical.to_le_bytes());
    buf[80..88].copy_from_slice(&1u64.to_le_bytes()); // generation
    buf[88..96].copy_from_slice(&(5u64).to_le_bytes()); // owner
    buf[96..100].copy_from_slice(&nritems.to_le_bytes());
    buf[100] = level;
    buf[32..48].copy_from_slice(&FSID);
    let csum = crc32c(&buf[32..NODE]);
    buf[0..4].copy_from_slice(&csum.to_le_bytes());
}

/// Ghi node lá: payload đặt từ CUỐI node lùi lại (quy tắc btrfs: item.offset
/// tính từ ĐẦU node, gồm cả header 101 byte).
fn put_leaf(d: &mut Disk, base_lba: u64, logical: u64, items: &[(u64, u8, u64, &[u8])]) {
    let mut buf = [0u8; NODE];
    let mut data_at = NODE;
    for (i, (objectid, typ, offset, payload)) in items.iter().enumerate() {
        data_at -= payload.len();
        buf[data_at..data_at + payload.len()].copy_from_slice(payload);
        let at = 101 + i * 25;
        key_bytes(&mut buf, at, *objectid, *typ, *offset);
        buf[at + 17..at + 21].copy_from_slice(&(data_at as u32).to_le_bytes());
        buf[at + 21..at + 25].copy_from_slice(&(payload.len() as u32).to_le_bytes());
    }
    finish_node(&mut buf, logical, 0, items.len() as u32);
    for (i, chunk) in buf.chunks(512).enumerate() {
        d.put(base_lba + logical / 512 + i as u64, chunk);
    }
}

fn btrfs_chunk_item() -> Vec<u8> {
    // btrfs_chunk: length, owner, stripe_len, type, io_align, io_width,
    // sector_size, num_stripes, sub_stripes, stripe[0] {devid, offset, uuid}.
    let mut c = vec![0u8; 80];
    c[0..8].copy_from_slice(&CHUNK_LOGICAL_LEN.to_le_bytes());
    c[16..24].copy_from_slice(&65536u64.to_le_bytes());
    c[24..32].copy_from_slice(&7u64.to_le_bytes()); // SYSTEM|METADATA|DATA
    c[44..46].copy_from_slice(&1u16.to_le_bytes());
    c[48..56].copy_from_slice(&1u64.to_le_bytes()); // devid
    c[56..64].copy_from_slice(&0u64.to_le_bytes()); // physical offset
    c
}

fn put_btrfs_full(d: &mut Disk, base_lba: u64, label: &str) {
    let chunk = btrfs_chunk_item();
    let mut sb = [0u8; 4096];
    sb[64..72].copy_from_slice(b"_BHRfS_M");
    sb[32..48].copy_from_slice(&FSID);
    sb[48..56].copy_from_slice(&(0x10000u64).to_le_bytes()); // bytenr
    sb[80..88].copy_from_slice(&ROOT_TREE_BT.to_le_bytes());
    sb[88..96].copy_from_slice(&CHUNK_ROOT_BT.to_le_bytes());
    sb[112..120].copy_from_slice(&CHUNK_LOGICAL_LEN.to_le_bytes()); // total_bytes
    sb[120..128].copy_from_slice(&(1u64 << 20).to_le_bytes()); // bytes_used
    sb[136..144].copy_from_slice(&1u64.to_le_bytes()); // num_devices
    sb[144..148].copy_from_slice(&4096u32.to_le_bytes()); // sectorsize
    sb[148..152].copy_from_slice(&(NODE as u32).to_le_bytes()); // nodesize
    // sys_chunk_array: KEY(256, 228, 0) + chunk item.
    let mut array_at = 2048;
    key_bytes(&mut sb, array_at, 256, 228, 0);
    array_at += 17;
    sb[array_at..array_at + chunk.len()].copy_from_slice(&chunk);
    array_at += chunk.len();
    sb[160..164].copy_from_slice(&((array_at - 2048) as u32).to_le_bytes());
    let bytes = label.as_bytes();
    sb[299..299 + bytes.len()].copy_from_slice(bytes);
    let csum = crc32c(&sb[32..4096]);
    sb[0..4].copy_from_slice(&csum.to_le_bytes());
    for (i, s) in sb.chunks(512).enumerate() {
        d.put(base_lba + 128 + i as u64, s);
    }
    // Chunk tree: 1 lá với 1 CHUNK_ITEM.
    put_leaf(d, base_lba, CHUNK_ROOT_BT, &[(256, 228, 0, &chunk)]);
    // Root tree: ROOT_ITEM cho FS_TREE → bytenr + level.
    let mut root_item = vec![0u8; 215];
    root_item[152..160].copy_from_slice(&FS_TREE_BT.to_le_bytes());
    root_item[214] = 0;
    put_leaf(d, base_lba, ROOT_TREE_BT, &[(5, 132, 0, &root_item)]);
}

fn inode_item(size: u64, mode: u32) -> Vec<u8> {
    let mut it = vec![0u8; 136];
    it[0..8].copy_from_slice(&size.to_le_bytes());
    it[28..32].copy_from_slice(&mode.to_le_bytes());
    it[88..96].copy_from_slice(&1_700_000_000u64.to_le_bytes()); // atime
    it[100..108].copy_from_slice(&1_700_000_100u64.to_le_bytes()); // mtime
    it[112..120].copy_from_slice(&1_700_000_200u64.to_le_bytes()); // ctime
    it
}
fn inode_ref(parent: u64) -> Vec<u8> {
    let mut r = vec![0u8; 10];
    r[0..8].copy_from_slice(&parent.to_le_bytes());
    r[8..10].copy_from_slice(&0u16.to_le_bytes());
    r
}
fn dir_item(child_objid: u64, name: &[u8], dir_type: u8) -> Vec<u8> {
    let mut it = vec![0u8; 30 + name.len()];
    key_bytes(&mut it, 0, child_objid, 1, 0); // location (objid, INODE_ITEM, 0)
    it[25..27].copy_from_slice(&0u16.to_le_bytes()); // data_len
    it[27..29].copy_from_slice(&(name.len() as u16).to_le_bytes());
    it[29] = dir_type;
    it[30..].copy_from_slice(name);
    it
}
fn file_extent_inline(data: &[u8]) -> Vec<u8> {
    let mut e = vec![0u8; 21 + data.len()];
    e[8..16].copy_from_slice(&(data.len() as u64).to_le_bytes()); // ram_bytes
    e[20] = 0; // type inline
    e[21..].copy_from_slice(data);
    e
}
fn file_extent_regular(disk_bytenr: u64, num_bytes: u64) -> Vec<u8> {
    let mut e = vec![0u8; 53];
    e[8..16].copy_from_slice(&num_bytes.to_le_bytes()); // ram_bytes
    e[20] = 1; // type regular
    e[21..29].copy_from_slice(&disk_bytenr.to_le_bytes());
    e[29..37].copy_from_slice(&num_bytes.to_le_bytes()); // disk_num_bytes
    e[37..45].copy_from_slice(&0u64.to_le_bytes()); // offset trong extent
    e[45..53].copy_from_slice(&num_bytes.to_le_bytes()); // num_bytes
    e
}

/// Dựng hệ tệp Btrfs hoàn chỉnh: 2 tệp + 1 thư mục dưới gốc FS_TREE.
fn put_btrfs_tree(d: &mut Disk, base_lba: u64) {
    put_btrfs_full(d, base_lba, "SYNOLOGY");
    let big_len: u64 = 100_000;
    let inline_data: &[u8] = &[0x58, 0x69, 0x6e, 0x20, 0x63, 0x68, 0xc3, 0xa0, 0x6f, 0x21, 0x21]; // "Xin chào!!"
    let items: Vec<(u64, u8, u64, Vec<u8>)> = vec![
        (256, 1, 0, inode_item(0, 0o040755)),
        (256, 12, 0, inode_ref(256)),
        (256, 96, 0, dir_item(257, b"thu_muc", 2)),
        (256, 96, 1, dir_item(258, b"inline.txt", 1)),
        (256, 96, 2, dir_item(259, b"bigfile.txt", 1)),
        (257, 1, 0, inode_item(0, 0o040755)),
        (257, 12, 0, inode_ref(256)),
        (258, 1, 0, inode_item(11, 0o100644)),
        (258, 12, 0, inode_ref(256)),
        (258, 108, 0, file_extent_inline(inline_data)),
        (259, 1, 0, inode_item(big_len, 0o100644)),
        (259, 12, 0, inode_ref(256)),
        (259, 108, 0, file_extent_regular(DATA_LOGICAL, big_len)),
    ];
    let refs: Vec<(u64, u8, u64, &[u8])> = items
        .iter()
        .map(|(a, b, c, v)| (*a, *b, *c, v.as_slice()))
        .collect();
    put_leaf(d, base_lba, FS_TREE_BT, &refs);
    // Dữ liệu tệp lớn: pattern xác định tại logical DATA_LOGICAL.
    let mut pattern = vec![0u8; big_len as usize];
    for (i, b) in pattern.iter_mut().enumerate() {
        *b = (i * 7 % 251) as u8;
    }
    let lba = base_lba + DATA_LOGICAL / 512;
    for (i, s) in pattern.chunks(512).enumerate() {
        let mut sec = [0u8; 512];
        sec[..s.len()].copy_from_slice(s);
        d.put(lba + i as u64, &sec);
    }
}

#[test]
fn crc32c_standard_check_value() {
    // Giá trị chuẩn của CRC-32C ("123456789" → 0xE3069283) khớp btrfs.
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
}

#[test]
fn btrfs_mount_readdir_lookup_read() {
    let (mut d, part) = build_gpt();
    put_md_sb(&mut d, &part, 1, 2, 2048);
    let area = match mdadm::data_area(&mut d, part).unwrap() {
        mdadm::MdCheck::Ok(a) => a,
        _ => panic!(),
    };
    put_lvm(&mut d, area.start_lba, false);
    let lv = lvm::find_lv(&mut d, area.start_lba, area.sectors)
        .unwrap()
        .expect("LV");
    put_btrfs_tree(&mut d, lv.start_lba);
    let ds = ahci::DiskSource::install_map(9, &d.data);

    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, lv.start_lba as u32, 0).expect("mount Btrfs");

    // readdir gốc: 3 mục đúng tên/loại/kích thước.
    let mut names: Vec<(String, bool, u64)> = Vec::new();
    fs.readdir(Inode::ROOT, &mut |_id, stat| {
        names.push((stat.name.text().to_string(), stat.is_dir, stat.size));
        Ok(())
    })
    .expect("readdir");
    names.sort();
    assert_eq!(
        names,
        vec![
            ("bigfile.txt".to_string(), false, 100_000),
            ("inline.txt".to_string(), false, 11),
            ("thu_muc".to_string(), true, 0),
        ]
    );

    // lookup (mặc định theo readdir) — so tên không phân biệt hoa thường.
    let id = fs
        .lookup(Inode::ROOT, "INLINE.TXT")
        .expect("lookup");
    let (tree, objid) = (id.index >> 44, id.index & ((1usize << 44) - 1));
    assert_eq!((tree as u64, objid as u64), (5, 258));

    // stat: cha theo INODE_REF, thời gian từ inode.
    let st = fs.stat(id).expect("stat");
    assert_eq!(st.size, 11);
    assert_eq!(st.modified, 1_700_000_100);
    let parent = st.parent;
    assert_eq!(parent.index & ((1usize << 44) - 1), 256);

    // Đọc tệp inline trọn vẹn.
    let mut buf = [0u8; 32];
    let n = fs.read_at(id, 0, &mut buf).expect("read inline");
    assert_eq!(n, 11);
    assert_eq!(&buf[..11], &[0x58, 0x69, 0x6e, 0x20, 0x63, 0x68, 0xc3, 0xa0, 0x6f, 0x21, 0x21]);

    // Đọc tệp regular: đúng pattern ở giữa tệp; vượt quá size chỉ trả phần có.
    let big = fs
        .lookup(Inode::ROOT, "bigfile.txt")
        .expect("lookup big");
    let mut buf = [0u8; 100];
    let n = fs.read_at(big, 50_000, &mut buf).expect("read big");
    assert_eq!(n, 100);
    for (i, b) in buf.iter().enumerate() {
        assert_eq!(*b, ((50_000 + i) * 7 % 251) as u8);
    }
    let mut tail = [0u8; 16];
    let n = fs.read_at(big, 99_995, &mut tail).expect("read tail");
    assert_eq!(n, 5, "chỉ đọc tới kích thước tệp");

    // Ghi bị chặn rõ ràng.
    assert!(fs.write_at(id, 0, b"x").is_err());
    assert!(fs.create(Inode::ROOT, "moi.txt", false).is_err());
}

#[test]
fn btrfs_rejects_corrupt_node() {
    let (mut d, part) = build_gpt();
    put_md_sb(&mut d, &part, 1, 2, 2048);
    let area = match mdadm::data_area(&mut d, part).unwrap() {
        mdadm::MdCheck::Ok(a) => a,
        _ => panic!(),
    };
    put_lvm(&mut d, area.start_lba, false);
    let lv = lvm::find_lv(&mut d, area.start_lba, area.sectors)
        .unwrap()
        .expect("LV");
    put_btrfs_tree(&mut d, lv.start_lba);
    // Phá 1 byte node fs tree → mount phải từ chối (CRC node).
    let bad_lba = lv.start_lba + FS_TREE_BT / 512 + 3;
    let mut sec = d.data.get(&bad_lba).copied().unwrap();
    sec[100] ^= 0xff; // level
    d.data.insert(bad_lba, sec);
    let ds = ahci::DiskSource::install_map(10, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    assert!(
        fs.mount(ds, lv.start_lba as u32, 0).is_err(),
        "node CRC sai phải bị từ chối"
    );
}
