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
#[path = "../kernel/src/ext.rs"]
mod ext;
#[path = "../kernel/src/hfs.rs"]
mod hfs;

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
            sectors: last - 34 - 4096 + 1,
            kind: 0xfd,
        },
    )
}

/// Ghi siêu khối md v1.2 vào phân vùng thành viên (bố cục mdp_superblock_1
/// thật: data_offset tại byte 128, data_size tại 136).
fn put_md_sb(d: &mut Disk, part: &Partition, level: i32, raid_disks: u32, data_offset: u64) {
    let mut b = [0u8; 512];
    le32(&mut b, 0, 0xa92b_4efc);
    le32(&mut b, 4, 1); // major version
    le(&mut b, 64, 1_700_000_000); // ctime
    le32(&mut b, 72, level as u32);
    le32(&mut b, 88, 512); // chunksize
    le32(&mut b, 92, raid_disks);
    le(&mut b, 128, data_offset);
    le(&mut b, 136, part.sectors as u64 - data_offset - 8);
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
    // Khu dữ liệu phải ĐỦ chứa LV của metadata (200 extent × 4096 sector):
    // parse_lv kiểm biên LV nằm trọn trong khu dữ liệu pv_header.
    s[32 + 64..32 + 72].copy_from_slice(&(200u64 * 4096 * 512).to_le_bytes());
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
    assert_eq!((found[1].start, found[1].sectors, found[1].kind), (2048, 2048, 0x83));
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
            // Ảnh thưa: "kích thước đĩa" = LBA lớn nhất đã ghi + 1 (đúng nghĩa
            // sectors() của đĩa thật — vùng chưa ghi đọc như sector 0). Trước
            // đây trả SỐ MỤC đã ghi, sai lệch với LBA thật → mọi kiểm tra biên
            // theo sectors() đều sai.
            IMAGES
                .lock()
                .unwrap()
                .get(&self.id)
                .and_then(|m| m.keys().next_back().copied())
                .map_or(0, |max| max + 1)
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
    sb[72..80].copy_from_slice(&1u64.to_le_bytes()); // generation
    sb[80..88].copy_from_slice(&ROOT_TREE_BT.to_le_bytes());
    sb[88..96].copy_from_slice(&CHUNK_ROOT_BT.to_le_bytes());
    sb[112..120].copy_from_slice(&CHUNK_LOGICAL_LEN.to_le_bytes()); // total_bytes
    sb[120..128].copy_from_slice(&(1u64 << 20).to_le_bytes()); // bytes_used
    sb[136..144].copy_from_slice(&1u64.to_le_bytes()); // num_devices
    sb[144..148].copy_from_slice(&4096u32.to_le_bytes()); // sectorsize
    sb[148..152].copy_from_slice(&(NODE as u32).to_le_bytes()); // nodesize
    // sys_chunk_array bắt đầu tại offset 811 (ngay sau dev_item + label +
    // metadata_uuid + nr_global_roots + reserved[27]): KEY(256, 228, 0) + item.
    let mut array_at = 811;
    key_bytes(&mut sb, array_at, 256, 228, 0);
    array_at += 17;
    sb[array_at..array_at + chunk.len()].copy_from_slice(&chunk);
    array_at += chunk.len();
    sb[160..164].copy_from_slice(&((array_at - 811) as u32).to_le_bytes());
    let bytes = label.as_bytes();
    sb[299..299 + bytes.len()].copy_from_slice(bytes);
    let csum = crc32c(&sb[32..4096]);
    sb[0..4].copy_from_slice(&csum.to_le_bytes());
    for (i, s) in sb.chunks(512).enumerate() {
        d.put(base_lba + 128 + i as u64, s);
    }
    // Chunk tree: 1 lá với 1 CHUNK_ITEM.
    put_leaf(d, base_lba, CHUNK_ROOT_BT, &[(256, 228, 0, &chunk)]);
    // Root tree: ROOT_ITEM cho FS_TREE — bố cục btrfs_root_item thật:
    // inode_item 160B, generation @160, root_dirid @168, bytenr @176.
    let mut root_item = vec![0u8; 188];
    root_item[160..168].copy_from_slice(&1u64.to_le_bytes()); // generation
    root_item[176..184].copy_from_slice(&FS_TREE_BT.to_le_bytes()); // bytenr
    put_leaf(d, base_lba, ROOT_TREE_BT, &[(5, 132, 0, &root_item)]);
}

/// INODE_ITEM bố cục chuẩn 160 byte: size @16, mode @52, atime @112,
/// ctime @124, mtime @136 (mỗi timespec 12B: sec u64 + nsec u32).
fn inode_item(size: u64, mode: u32) -> Vec<u8> {
    let mut it = vec![0u8; 160];
    it[16..24].copy_from_slice(&size.to_le_bytes());
    it[52..56].copy_from_slice(&mode.to_le_bytes());
    it[112..120].copy_from_slice(&1_700_000_000u64.to_le_bytes()); // atime
    it[124..132].copy_from_slice(&1_700_000_200u64.to_le_bytes()); // ctime
    it[136..144].copy_from_slice(&1_700_000_100u64.to_le_bytes()); // mtime
    it
}
/// INODE_REF bố cục thật: index u64 tại 0..8, name_len u16 tại 8..10, tên từ
/// byte 10 (parent_dirid nằm ở OFFSET của key, không nằm trong payload).
fn inode_ref(index: u64) -> Vec<u8> {
    let mut r = vec![0u8; 10];
    r[0..8].copy_from_slice(&index.to_le_bytes());
    r[8..10].copy_from_slice(&0u16.to_le_bytes());
    r
}
/// INODE_REF kèm tên inode trong thư mục cha (stat() phải trích xuất được).
fn inode_ref_named(index: u64, name: &[u8]) -> Vec<u8> {
    let mut r = inode_ref(index);
    r[8..10].copy_from_slice(&(name.len() as u16).to_le_bytes());
    r.extend_from_slice(name);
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
    file_extent_regular_offset(disk_bytenr, 0, num_bytes)
}
/// extent_offset ≠ 0: tệp dùng một PHẦN của vùng đĩa đã cấp phát — địa chỉ
/// đọc = disk_bytenr + extent_offset + skip (trước đây bỏ qua → đọc lệch).
fn file_extent_regular_offset(disk_bytenr: u64, extent_offset: u64, num_bytes: u64) -> Vec<u8> {
    let mut e = vec![0u8; 53];
    e[8..16].copy_from_slice(&num_bytes.to_le_bytes()); // ram_bytes
    e[20] = 1; // type regular
    e[21..29].copy_from_slice(&disk_bytenr.to_le_bytes());
    e[29..37].copy_from_slice(&num_bytes.to_le_bytes()); // disk_num_bytes
    e[37..45].copy_from_slice(&extent_offset.to_le_bytes()); // extent_offset
    e[45..53].copy_from_slice(&num_bytes.to_le_bytes()); // num_bytes
    e
}
/// Prealloc (type 2) chưa ghi: disk_bytenr = 0 → đọc phải trả zero.
fn file_extent_prealloc(num_bytes: u64) -> Vec<u8> {
    let mut e = file_extent_regular_offset(0, 0, num_bytes);
    e[20] = 2;
    e
}

/// Dựng hệ tệp Btrfs hoàn chỉnh: 2 tệp + 1 thư mục dưới gốc FS_TREE.
fn put_btrfs_tree(d: &mut Disk, base_lba: u64) {
    put_btrfs_full(d, base_lba, "SYNOLOGY");
    let big_len: u64 = 100_000;
    let inline_data: &[u8] = &[0x58, 0x69, 0x6e, 0x20, 0x63, 0x68, 0xc3, 0xa0, 0x6f, 0x21, 0x21]; // "Xin chào!!"
    let items: Vec<(u64, u8, u64, Vec<u8>)> = vec![
        // INODE_REF đúng quy ước đĩa thật: offset của key = parent_dirid.
        (256, 1, 0, inode_item(0, 0o040755)),
        (256, 12, 256, inode_ref(0)),
        (256, 96, 0, dir_item(257, b"thu_muc", 2)),
        (256, 96, 1, dir_item(258, b"inline.txt", 1)),
        (256, 96, 2, dir_item(259, b"bigfile.txt", 1)),
        (257, 1, 0, inode_item(0, 0o040755)),
        (257, 12, 256, inode_ref(0)),
        (258, 1, 0, inode_item(11, 0o100644)),
        (258, 12, 256, inode_ref_named(0, b"inline.txt")),
        (258, 108, 0, file_extent_inline(inline_data)),
        (259, 1, 0, inode_item(big_len, 0o100644)),
        (259, 12, 256, inode_ref(0)),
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
    fs.mount(ds, lv.start_lba, 0).expect("mount Btrfs");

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

    // lookup: Btrfs phân biệt HOA/thường — khớp chính xác mới tìm thấy.
    let id = fs
        .lookup(Inode::ROOT, "inline.txt")
        .expect("lookup đúng tên");
    let (tree, objid) = (id.index >> 44, id.index & ((1usize << 44) - 1));
    assert_eq!((tree as u64, objid as u64), (5, 258));
    assert!(
        fs.lookup(Inode::ROOT, "INLINE.TXT").is_err(),
        "Btrfs phân biệt hoa/thường — không được khớp trượt hoa/thường"
    );

    // stat: cha theo INODE_REF.offset, tên từ payload INODE_REF, thời gian từ
    // inode theo offset chuẩn (atime 112, ctime 124, mtime 136).
    let st = fs.stat(id).expect("stat");
    assert_eq!(st.size, 11);
    assert_eq!(st.accessed, 1_700_000_000);
    assert_eq!(st.modified, 1_700_000_100);
    assert_eq!(st.created, 1_700_000_200);
    assert_eq!(st.name.text(), "inline.txt", "tên từ INODE_REF");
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
        fs.mount(ds, lv.start_lba, 0).is_err(),
        "node CRC sai phải bị từ chối"
    );
}

#[test]
fn btrfs_maps_logical_inside_chunk_from_chunk_tree() {
    // Chunk 2 chỉ tồn tại trên chunk tree (không có trong sys_chunk_array):
    // đọc tệp tại logical GIỮA chunk buộc map_logical phải lùi một mục sau
    // seek — seek dừng ở chunk KẾ TIẾP vì offset của chunk chứa logical nhỏ
    // hơn logical. Trước khi sửa, đọc mọi tệp ngoài chunk bootstrap đều lỗi
    // "không ánh xạ được địa chỉ logic".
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

    const CHUNK2_LOGICAL: u64 = 64 << 20;
    const CHUNK2_PHYS: u64 = 1 << 20; // chunk 2 nằm lệch 1 MiB trên đĩa
    const FILE_LOGICAL: u64 = CHUNK2_LOGICAL + (12 << 20); // giữa chunk 2
    const FILE_LEN2: u64 = 4096;

    put_btrfs_full(&mut d, lv.start_lba, "SYNOLOGY");
    // Ghi lại lá chunk tree với 2 chunk: chunk bootstrap + chunk 2.
    let chunk0 = btrfs_chunk_item();
    let mut chunk1 = btrfs_chunk_item();
    chunk1[0..8].copy_from_slice(&(64u64 << 20).to_le_bytes());
    // btrfs_chunk.stripe[0]: devid ở 48..56, physical offset ở 56..64.
    chunk1[56..64].copy_from_slice(&CHUNK2_PHYS.to_le_bytes());
    put_leaf(
        &mut d,
        lv.start_lba,
        CHUNK_ROOT_BT,
        &[
            (256, 228, 0, &chunk0),
            (256, 228, CHUNK2_LOGICAL, &chunk1),
        ],
    );
    // Cây fs: 1 tệp có extent tại logical giữa chunk 2.
    let data: Vec<u8> = (0..FILE_LEN2 as usize).map(|i| (i * 11 % 253) as u8).collect();
    put_leaf(
        &mut d,
        lv.start_lba,
        FS_TREE_BT,
        &[
            (256, 1, 0, &inode_item(0, 0o040755)),
            (256, 12, 256, &inode_ref(0)),
            (256, 96, 0, &dir_item(257, b"trong_chunk.bin", 1)),
            (257, 1, 0, &inode_item(FILE_LEN2, 0o100644)),
            (257, 12, 256, &inode_ref(0)),
            (257, 108, 0, &file_extent_regular(FILE_LOGICAL, FILE_LEN2)),
        ],
    );
    // Dữ liệu trên đĩa: physical = CHUNK2_PHYS + (logical − chunk2_logical).
    let file_phys = CHUNK2_PHYS + (FILE_LOGICAL - CHUNK2_LOGICAL);
    let lba = lv.start_lba + file_phys / 512;
    for (i, s) in data.chunks(512).enumerate() {
        let mut sec = [0u8; 512];
        sec[..s.len()].copy_from_slice(s);
        d.put(lba + i as u64, &sec);
    }
    let ds = ahci::DiskSource::install_map(11, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, lv.start_lba, 0).expect("mount Btrfs");
    let id = fs.lookup(Inode::ROOT, "trong_chunk.bin").expect("lookup");
    let mut buf = [0u8; 64];
    let n = fs.read_at(id, 100, &mut buf).expect("đọc tệp giữa chunk 2");
    assert_eq!(n, 64);
    for (i, b) in buf.iter().enumerate() {
        assert_eq!(*b, ((100 + i) * 11 % 253) as u8);
    }
}

#[test]
fn btrfs_readdir_stops_at_64_entries() {
    // Thư mục 70 mục (cùng trỏ 1 inode để lá gọn): readdir phải trả Ok với
    // đúng 64 mục đầu thay vì lỗi "quá 64 mục".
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
    put_btrfs_full(&mut d, lv.start_lba, "SYNOLOGY");
    let mut items: Vec<(u64, u8, u64, Vec<u8>)> = vec![
        (256, 1, 0, inode_item(0, 0o040755)),
        (256, 12, 256, inode_ref(0)),
    ];
    for i in 0..70u64 {
        let name = format!("e{:03}", i);
        items.push((256, 96, i, dir_item(257, name.as_bytes(), 1)));
    }
    items.push((257, 1, 0, inode_item(2, 0o100644)));
    items.push((257, 12, 256, inode_ref(0)));
    items.push((257, 108, 0, file_extent_inline(b"hi")));
    let refs: Vec<(u64, u8, u64, &[u8])> = items
        .iter()
        .map(|(a, b, c, v)| (*a, *b, *c, v.as_slice()))
        .collect();
    put_leaf(&mut d, lv.start_lba, FS_TREE_BT, &refs);
    let ds = ahci::DiskSource::install_map(12, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, lv.start_lba, 0).expect("mount Btrfs");
    let mut count = 0usize;
    fs.readdir(Inode::ROOT, &mut |_id, stat| {
        assert_eq!(stat.name.text(), format!("e{:03}", count));
        count += 1;
        Ok(())
    })
    .expect("readdir phải dừng êm ở 64 mục");
    assert_eq!(count, 64, "chỉ duyệt đúng MAX_LISTED mục đầu");
}

#[test]
fn btrfs_mount_accepts_lzo_zstd_incompat_flags() {
    // Synology DSM bật sẵn cờ nén LZO|ZSTD trên superblock (offset 188) dù
    // phần lớn tệp không nén: mount phải chấp nhận, tệp thường vẫn đọc được.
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
    let mut sb = [0u8; 4096];
    for (i, s) in sb.chunks_mut(512).enumerate() {
        s.copy_from_slice(&d.data.get(&(lv.start_lba + 128 + i as u64)).copied().unwrap());
    }
    sb[188..196].copy_from_slice(&((1u64 << 3) | (1u64 << 4)).to_le_bytes());
    let csum = crc32c(&sb[32..4096]);
    sb[0..4].copy_from_slice(&csum.to_le_bytes());
    for (i, s) in sb.chunks(512).enumerate() {
        let mut sec = [0u8; 512];
        sec[..s.len()].copy_from_slice(s);
        d.put(lv.start_lba + 128 + i as u64, &sec);
    }
    let ds = ahci::DiskSource::install_map(13, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, lv.start_lba, 0).expect("mount với cờ LZO/ZSTD");
    let mut names = 0usize;
    fs.readdir(Inode::ROOT, &mut |_id, _stat| {
        names += 1;
        Ok(())
    })
    .expect("readdir sau mount");
    assert_eq!(names, 3);
}

#[test]
fn btrfs_mount_allows_num_devices_above_one() {
    // Rút 1 ổ khỏi SHR/RAID 1 nhiều khay: superblock ghi num_devices > 1 dù
    // dữ liệu nguyên vẹn trên devid 1 — probe/mount phải chấp nhận.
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
    let mut sb = [0u8; 4096];
    for (i, s) in sb.chunks_mut(512).enumerate() {
        s.copy_from_slice(&d.data.get(&(lv.start_lba + 128 + i as u64)).copied().unwrap());
    }
    sb[136..144].copy_from_slice(&2u64.to_le_bytes()); // num_devices = 2
    let csum = crc32c(&sb[32..4096]);
    sb[0..4].copy_from_slice(&csum.to_le_bytes());
    for (i, s) in sb.chunks(512).enumerate() {
        let mut sec = [0u8; 512];
        sec[..s.len()].copy_from_slice(s);
        d.put(lv.start_lba + 128 + i as u64, &sec);
    }
    assert!(btrfs::probe(&mut d, lv.start_lba), "probe num_devices=2");
    let ds = ahci::DiskSource::install_map(14, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, lv.start_lba, 0).expect("mount num_devices=2");
    let mut names = 0usize;
    fs.readdir(Inode::ROOT, &mut |_id, _stat| {
        names += 1;
        Ok(())
    })
    .expect("readdir");
    assert_eq!(names, 3);
}

#[test]
fn btrfs_mount_tolerates_sys_chunk_array_padding() {
    // Superblock Synology thật: sys_chunk_array_size trùm cả vùng đệm 0 ở
    // cuối mảng — mount phải dừng êm ở padding thay vì báo "mục lạ".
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
    let mut sb = [0u8; 4096];
    for (i, s) in sb.chunks_mut(512).enumerate() {
        s.copy_from_slice(&d.data.get(&(lv.start_lba + 128 + i as u64)).copied().unwrap());
    }
    sb[160..164].copy_from_slice(&2048u32.to_le_bytes()); // trùm cả padding
    let csum = crc32c(&sb[32..4096]);
    sb[0..4].copy_from_slice(&csum.to_le_bytes());
    for (i, s) in sb.chunks(512).enumerate() {
        let mut sec = [0u8; 512];
        sec[..s.len()].copy_from_slice(s);
        d.put(lv.start_lba + 128 + i as u64, &sec);
    }
    let ds = ahci::DiskSource::install_map(15, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, lv.start_lba, 0).expect("mount với padding sys_chunk_array");
    let mut names = 0usize;
    fs.readdir(Inode::ROOT, &mut |_id, _stat| {
        names += 1;
        Ok(())
    })
    .expect("readdir sau mount");
    assert_eq!(names, 3);
}

#[test]
fn syno_resolve_volume_plain_btrfs_partition_without_md() {
    // Volume DSM Basic (không md, không LVM): Btrfs ngay tại đầu phân vùng —
    // probe trần phải tìm thấy trước khi dò md.
    let (mut d, part) = build_gpt();
    put_btrfs_tree(&mut d, part.start as u64);
    let v = mdadm::resolve_volume(&mut d, part)
        .expect("đọc đĩa")
        .expect("volume Btrfs trần");
    assert_eq!(v.kind, 0xfd);
    assert_eq!(v.start_lba, part.start as u64);
    assert_eq!(v.sectors, part.sectors as u64);
}

#[test]
fn syno_resolve_volume_btrfs_through_md_lvm() {
    // Chuỗi Synology đầy đủ: phân vùng thành viên md → LVM → volume Btrfs.
    let (mut d, part) = build_gpt();
    put_md_sb(&mut d, &part, 1, 2, 2048);
    let area = match mdadm::data_area(&mut d, part).unwrap() {
        mdadm::MdCheck::Ok(a) => a,
        _ => panic!(),
    };
    put_lvm(&mut d, area.start_lba, true);
    let v = mdadm::resolve_volume(&mut d, part)
        .expect("đọc md")
        .expect("volume Btrfs");
    assert_eq!(v.kind, 0xfd);
    assert_eq!(v.start_lba, area.start_lba + LVM_DATA_OFF / 512);
}

#[test]
fn syno_resolve_volume_md_without_lvm_direct_btrfs() {
    // DSM đóng gói md TRỰC TIẾP không qua LVM: Btrfs ngay tại đầu vùng dữ liệu.
    let (mut d, part) = build_gpt();
    put_md_sb(&mut d, &part, 1, 2, 2048);
    let base = part.start as u64 + 2048;
    put_btrfs_tree(&mut d, base);
    let v = mdadm::resolve_volume(&mut d, part)
        .expect("đọc md")
        .expect("volume Btrfs");
    assert_eq!(v.kind, 0xfd);
    assert_eq!(v.start_lba, base);
    assert_eq!(v.sectors, part.sectors as u64 - 2048 - 8);
}

#[test]
fn syno_resolve_volume_scans_1mib_steps_without_lvm() {
    // Btrfs nằm lệch 2 MiB vào vùng dữ liệu md: quét bước 1 MiB phải tìm ra.
    let (mut d, part) = build_gpt();
    put_md_sb(&mut d, &part, 1, 2, 2048);
    let base = part.start as u64 + 2048 + 2 * 2048;
    put_btrfs_tree(&mut d, base);
    let v = mdadm::resolve_volume(&mut d, part)
        .expect("đọc md")
        .expect("volume Btrfs sau quét");
    assert_eq!(v.kind, 0xfd);
    assert_eq!(v.start_lba, base);
}

#[test]
fn syno_resolve_volume_ext_inside_md_lvm() {
    // Volume EXT4 qua md+LVM (kiểu volume Synology cũ): kind 0x83, start đầu LV.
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
    build_ext_image(&mut d, lv.start_lba);
    let v = mdadm::resolve_volume(&mut d, part)
        .expect("đọc md")
        .expect("volume EXT");
    assert_eq!(v.kind, 0x83);
    assert_eq!(v.start_lba, lv.start_lba);
}

// ============================================================================
// EXT: ảnh ext4 tổng hợp (block 1 KiB, 1 nhóm, extent + indirect + sparse)
// ============================================================================

use ext::ExtFs;

const EXT_BLOCKS: u64 = 8192; // 8 MiB với block 1 KiB
const GDT_BLOCK: u64 = 2;
const BITMAP_BLOCK: u64 = 3;
const IBITMAP_BLOCK: u64 = 4;
const ITABLE_BLOCK: u64 = 5;
const ROOT_DIR_BLOCK: u64 = 70;
const FILE_BLOCK: u64 = 71;
const SUBDIR_BLOCK: u64 = 76;
const SPARSE_A_BLOCK: u64 = 77;
const SPARSE_B_BLOCK: u64 = 87;
const INDIRECT_FILE_BLOCK: u64 = 92;
const FILE_LEN: u64 = 5000;
const SPARSE_LEN: u64 = 100_000;

fn ext_put_inode(
    d: &mut Disk,
    base: u64,
    itable_block: u64,
    ino: u32,
    mode: u16,
    size: u64,
    size_high: bool,
    flags: u32,
    iblock: &[u8],
    iblocks_lo: u32,
) {
    let mut it = [0u8; 256];
    it[0..2].copy_from_slice(&mode.to_le_bytes());
    it[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    it[8..12].copy_from_slice(&1_700_000_000u32.to_le_bytes()); // atime
    it[12..16].copy_from_slice(&1_700_000_100u32.to_le_bytes()); // ctime
    it[16..20].copy_from_slice(&1_700_000_200u32.to_le_bytes()); // mtime
    it[26..28].copy_from_slice(&1u16.to_le_bytes()); // links
    it[28..32].copy_from_slice(&iblocks_lo.to_le_bytes());
    it[32..36].copy_from_slice(&flags.to_le_bytes());
    if size_high {
        it[108..112].copy_from_slice(&((size >> 32) as u32).to_le_bytes());
    }
    let n = iblock.len().min(60);
    it[40..40 + n].copy_from_slice(&iblock[..n]);
    // Inode 1 bắt đầu ngay đầu bảng; mỗi inode 256 byte = nửa sector.
    let byte = (ino as u64 - 1) * 256;
    d.put_at_byte(base * 512 + itable_block * 1024 + byte, &it);
}

fn ext_extent_header(entries: u16, depth: u16) -> Vec<u8> {
    let mut h = vec![0u8; 12];
    h[0..2].copy_from_slice(&0xF30Au16.to_le_bytes());
    h[2..4].copy_from_slice(&entries.to_le_bytes());
    h[4..6].copy_from_slice(&4u16.to_le_bytes()); // max
    h[6..8].copy_from_slice(&depth.to_le_bytes());
    h
}
fn ext_extent_leaf(entry_index: usize, file_block: u32, disk_block: u64, len_blocks: u16) -> Vec<u8> {
    let mut e = vec![0u8; 12];
    e[0..4].copy_from_slice(&file_block.to_le_bytes());
    e[4..6].copy_from_slice(&len_blocks.to_le_bytes());
    e[6..8].copy_from_slice(&((disk_block >> 32) as u16).to_le_bytes());
    e[8..12].copy_from_slice(&(disk_block as u32).to_le_bytes());
    let _ = entry_index;
    e
}

fn dirent(ino: u32, name: &[u8], ftype: u8, rec_len: u16) -> Vec<u8> {
    let mut e = vec![0u8; rec_len as usize];
    e[0..4].copy_from_slice(&ino.to_le_bytes());
    e[4..6].copy_from_slice(&rec_len.to_le_bytes());
    e[6] = name.len() as u8;
    e[7] = ftype;
    e[8..8 + name.len()].copy_from_slice(name);
    e
}

/// Dựng phân vùng ext4 tổng hợp ở LBA `base` (block 1 KiB).
fn build_ext_image(d: &mut Disk, base: u64) {
    // Superblock tại byte 1024.
    let mut sb = [0u8; 1024];
    sb[0..4].copy_from_slice(&64u32.to_le_bytes()); // inodes_count
    sb[4..8].copy_from_slice(&(EXT_BLOCKS as u32).to_le_bytes());
    sb[12..16].copy_from_slice(&8000u32.to_le_bytes()); // free blocks
    sb[20..24].copy_from_slice(&1u32.to_le_bytes()); // first_data_block
    sb[24] = 0; // log_block_size = 0 → 1 KiB
    sb[32..36].copy_from_slice(&(EXT_BLOCKS as u32).to_le_bytes()); // blocks_per_group
    sb[40..44].copy_from_slice(&64u32.to_le_bytes()); // inodes_per_group
    sb[56..58].copy_from_slice(&0xEF53u16.to_le_bytes()); // magic
    sb[76..80].copy_from_slice(&1u32.to_le_bytes()); // rev_level
    sb[84..88].copy_from_slice(&11u32.to_le_bytes()); // first_ino
    sb[88..90].copy_from_slice(&256u16.to_le_bytes()); // inode_size
    // incompat: FILETYPE | EXTENTS
    sb[96..100].copy_from_slice(&(0x2u32 | 0x40).to_le_bytes());
    let label = b"LINUXBOX";
    sb[120..120 + label.len()].copy_from_slice(label);
    d.put_at_byte(base * 512 + 1024, &sb);

    // Group descriptor 0: block bitmap, inode bitmap, inode table.
    let mut gd = [0u8; 32];
    gd[0..4].copy_from_slice(&(BITMAP_BLOCK as u32).to_le_bytes());
    gd[4..8].copy_from_slice(&(IBITMAP_BLOCK as u32).to_le_bytes());
    gd[8..12].copy_from_slice(&(ITABLE_BLOCK as u32).to_le_bytes());
    let mut gdt = [0u8; 1024];
    gdt[..32].copy_from_slice(&gd);
    d.put(base + GDT_BLOCK * 2, &gdt[..512]);
    d.put(base + GDT_BLOCK * 2 + 1, &gdt[512..]);

    // Root inode 2: extent 1 block tại ROOT_DIR_BLOCK.
    let mut ib = ext_extent_header(1, 0);
    ib.extend_from_slice(&ext_extent_leaf(0, 0, ROOT_DIR_BLOCK, 1));
    ext_put_inode(d, base, ITABLE_BLOCK, 2, 0o40755, 1024, false, 0x80000, &ib, 2);

    // Thư mục gốc: . .. file.txt subdir sparse.bin link.txt + filler.
    let mut dir = Vec::new();
    dir.extend_from_slice(&dirent(2, b".", 2, 12));
    dir.extend_from_slice(&dirent(2, b"..", 2, 12));
    dir.extend_from_slice(&dirent(11, b"file.txt", 1, 16));
    dir.extend_from_slice(&dirent(12, b"subdir", 2, 16));
    dir.extend_from_slice(&dirent(13, b"sparse.bin", 1, 20));
    dir.extend_from_slice(&dirent(14, b"link.txt", 1, 16));
    dir.extend_from_slice(&dirent(15, b"old.txt", 1, 16));
    dir.extend_from_slice(&dirent(0, b"", 0, 1024 - 108)); // filler trống
    let mut blk = [0u8; 1024];
    blk[..dir.len()].copy_from_slice(&dir);
    d.put(base + ROOT_DIR_BLOCK * 2, &blk[..512]);
    d.put(base + ROOT_DIR_BLOCK * 2 + 1, &blk[512..]);

    // file.txt (inode 11): extent 5 block tại FILE_BLOCK, pattern.
    let mut ib = ext_extent_header(1, 0);
    ib.extend_from_slice(&ext_extent_leaf(0, 0, FILE_BLOCK, 5));
    ext_put_inode(d, base, ITABLE_BLOCK, 11, 0o100644, FILE_LEN, false, 0x80000, &ib, 10);
    for b in 0..5u64 {
        for h in 0..2u64 {
            let mut sec = [0u8; 512];
            for (i, c) in sec.iter_mut().enumerate() {
                let off = (b * 1024 + h * 512 + i as u64) as usize;
                *c = if off < FILE_LEN as usize {
                    (off * 13 % 249) as u8
                } else {
                    0
                };
            }
            d.put(base + (FILE_BLOCK + b) * 2 + h, &sec);
        }
    }

    // subdir (inode 12): 1 block, chỉ . .. và deep.txt (rỗng, inode 16).
    let mut ib = ext_extent_header(1, 0);
    ib.extend_from_slice(&ext_extent_leaf(0, 0, SUBDIR_BLOCK, 1));
    ext_put_inode(d, base, ITABLE_BLOCK, 12, 0o40755, 1024, false, 0x80000, &ib, 2);
    let mut dir2 = Vec::new();
    dir2.extend_from_slice(&dirent(12, b".", 2, 12));
    dir2.extend_from_slice(&dirent(2, b"..", 2, 12));
    dir2.extend_from_slice(&dirent(16, b"deep.txt", 1, 16));
    dir2.extend_from_slice(&dirent(0, b"", 0, 1024 - 40));
    let mut blk2 = [0u8; 1024];
    blk2[..dir2.len()].copy_from_slice(&dir2);
    d.put(base + SUBDIR_BLOCK * 2, &blk2[..512]);
    d.put(base + SUBDIR_BLOCK * 2 + 1, &blk2[512..]);
    // inode 16: rỗng, extent 0 mục.
    let ib16 = ext_extent_header(0, 0);
    ext_put_inode(d, base, ITABLE_BLOCK, 16, 0o100644, 0, false, 0x80000, &ib16, 0);

    // sparse.bin (inode 13): 2 extent + khoảng thưa giữa, size 100 000.
    let mut ib = ext_extent_header(2, 0);
    ib.extend_from_slice(&ext_extent_leaf(0, 0, SPARSE_A_BLOCK, 10));
    ib.extend_from_slice(&ext_extent_leaf(1, 20, SPARSE_B_BLOCK, 10));
    ext_put_inode(d, base, ITABLE_BLOCK, 13, 0o100644, SPARSE_LEN, false, 0x80000, &ib, 40);
    for b in 0..10u64 {
        for h in 0..2u64 {
            let mut sec = [0u8; 512];
            for (i, c) in sec.iter_mut().enumerate() {
                let off = (b * 1024 + h * 512 + i as u64) as usize;
                *c = (off * 3 % 241) as u8;
            }
            d.put(base + (SPARSE_A_BLOCK + b) * 2 + h, &sec);
            let mut sec2 = [0u8; 512];
            for (i, c) in sec2.iter_mut().enumerate() {
                let off = (b * 1024 + h * 512 + i as u64) as usize;
                *c = (off * 5 % 239) as u8;
            }
            d.put(base + (SPARSE_B_BLOCK + b) * 2 + h, &sec2);
        }
    }

    // link.txt (inode 14): symlink nhanh — đích trong i_block.
    let target = b"file.txt";
    ext_put_inode(d, base, ITABLE_BLOCK, 14, 0o120777, target.len() as u64, false, 0, target, 0);

    // old.txt (inode 15): ext2 kiểu gián tiếp — 3 block trực tiếp.
    let mut ib_direct = [0u8; 60];
    ib_direct[0..4].copy_from_slice(&(INDIRECT_FILE_BLOCK as u32).to_le_bytes());
    ib_direct[4..8].copy_from_slice(&(INDIRECT_FILE_BLOCK as u32 + 1).to_le_bytes());
    ib_direct[8..12].copy_from_slice(&(INDIRECT_FILE_BLOCK as u32 + 2).to_le_bytes());
    ext_put_inode(
        d,
        base,
        ITABLE_BLOCK,
        15,
        0o100644,
        3072,
        false,
        0,
        &ib_direct,
        6,
    );
    for b in 0..3u64 {
        for h in 0..2u64 {
            let mut sec = [0u8; 512];
            for (i, c) in sec.iter_mut().enumerate() {
                let off = (b * 1024 + h * 512 + i as u64) as usize;
                *c = (off * 11 % 253) as u8;
            }
            d.put(base + (INDIRECT_FILE_BLOCK + b) * 2 + h, &sec);
        }
    }
}

fn ext_mount(d: &Disk, base_lba: u64) -> ExtFs {
    let ds = ahci::DiskSource::install_map(20, &d.data);
    let mut fs = ExtFs::empty();
    fs.mount(ds, base_lba, 0).expect("mount EXT");
    fs
}

#[test]
fn ext_probe_label_space() {
    let mut d = Disk::new(16);
    let base = 2048u64;
    build_ext_image(&mut d, base);
    // probe qua phân vùng thật (MBR giả lập không cần — tra trực tiếp).
    assert!(ext::probe(&mut d, base));
    let mut label = [0u8; 32];
    let n = ext::volume_label(&mut d, base, &mut label).expect("nhãn");
    assert_eq!(&label[..n], b"LINUXBOX");
    let (total, free) = ext::space_usage(&mut d, base).expect("dung lượng");
    assert_eq!(total, EXT_BLOCKS * 1024);
    assert_eq!(free, 8000 * 1024);
}

#[test]
fn ext_mount_readdir_read_lookup() {
    let mut d = Disk::new(16);
    let base = 2048u64;
    build_ext_image(&mut d, base);
    let mut fs = ext_mount(&d, base);

    // readdir gốc: 5 mục (old.txt là tệp ext2 kiểu gián tiếp).
    let mut names: Vec<(String, bool, u64)> = Vec::new();
    use vfs::FileSystem as _;
    fs.readdir(Inode::ROOT, &mut |_id, stat| {
        names.push((stat.name.text().to_string(), stat.is_dir, stat.size));
        Ok(())
    })
    .expect("readdir");
    names.sort();
    assert_eq!(
        names,
        vec![
            ("file.txt".to_string(), false, FILE_LEN),
            ("link.txt".to_string(), false, 8),
            ("old.txt".to_string(), false, 3072),
            ("sparse.bin".to_string(), false, SPARSE_LEN),
            ("subdir".to_string(), true, 0),
        ]
    );

    // lookup không phân biệt hoa thường → inode 11.
    let id = fs.lookup(Inode::ROOT, "FILE.TXT").expect("lookup");
    assert_eq!(id.index, 11);

    // Đọc file.txt (extent): đúng pattern từng byte.
    let mut buf = [0u8; 64];
    let n = fs.read_at(id, 100, &mut buf).expect("read extent");
    assert_eq!(n, 64);
    for (i, b) in buf.iter().enumerate() {
        assert_eq!(*b, ((100 + i) * 13 % 249) as u8);
    }

    // sparse.bin: khoảng thưa giữa 2 extent trả 0; biênextent đúng.
    let sparse = fs.lookup(Inode::ROOT, "sparse.bin").expect("lookup sparse");
    let mut buf = [0u8; 16];
    let n = fs.read_at(sparse, 10 * 1024 - 4, &mut buf).expect("read edge");
    assert_eq!(n, 16);
    for (i, b) in buf.iter().enumerate() {
        let off = 10 * 1024 - 4 + i;
        let expected = if off < 10 * 1024 {
            (off * 3 % 241) as u8
        } else {
            0
        };
        assert_eq!(*b, expected, "byte {} ", off);
    }

    // link.txt: symlink nhanh trả đích.
    let link = fs.lookup(Inode::ROOT, "link.txt").expect("lookup link");
    let mut buf = [0u8; 16];
    let n = fs.read_at(link, 0, &mut buf).expect("read link");
    assert_eq!(n, 8);
    assert_eq!(&buf[..8], b"file.txt");

    // old.txt: tệp ext2 kiểu gián tiếp (block trực tiếp).
    let old = fs.lookup(Inode::ROOT, "old.txt").expect("lookup old");
    let mut buf = [0u8; 32];
    let n = fs.read_at(old, 2000, &mut buf).expect("read indirect");
    assert_eq!(n, 32);
    for (i, b) in buf.iter().enumerate() {
        assert_eq!(*b, ((2000 + i) * 11 % 253) as u8);
    }

    // subdir → readdir con, deep.txt rỗng đọc 0 byte.
    let sub = fs.lookup(Inode::ROOT, "subdir").expect("lookup subdir");
    let mut sub_names = Vec::new();
    fs.readdir(sub, &mut |_id, stat| {
        sub_names.push(stat.name.text().to_string());
        Ok(())
    })
    .expect("readdir subdir");
    sub_names.sort();
    assert_eq!(sub_names, vec!["deep.txt".to_string()]);
    let deep = fs.lookup(sub, "deep.txt").expect("lookup deep");
    let mut buf = [0u8; 8];
    assert_eq!(fs.read_at(deep, 0, &mut buf).expect("read empty"), 0);

    // Ghi bị chặn.
    assert!(fs.write_at(id, 0, b"x").is_err());
    assert!(fs.create(Inode::ROOT, "moi", false).is_err());
}

// ============================================================================
// REGRESSION đĩa NAS thật (<A3> EXT lỗi LBA, <A4> BTRFS sập máy)
// ============================================================================

/// ext4 với cờ INCOMPAT_64BIT + desc_size 64: bảng inode nằm trên block
/// 2^32+5 (phần cao descriptor = 1). Nếu desc_block bỏ qua phần cao, inode
/// đọc từ block 5 sai hoàn toàn; ghép phần cao ĐÚNG chỗ thì mount + readdir
/// hoạt động. Mount truyền sectors thật để kiểm tra biên volume hoạt động.
#[test]
fn ext_64bit_group_descriptor_hi_bits() {
    let mut d = Disk::new(16);
    let base = 2048u64;
    // Superblock 64BIT: incompat thêm 0x80, desc_size @254 = 64.
    build_ext_image(&mut d, base);
    let mut sb = [0u8; 1024];
    for (i, s) in sb.chunks_mut(512).enumerate() {
        s.copy_from_slice(&d.data.get(&(base + 2 + i as u64)).copied().unwrap());
    }
    let incompat = u32::from_le_bytes(sb[96..100].try_into().unwrap()) | 0x80;
    sb[96..100].copy_from_slice(&incompat.to_le_bytes());
    sb[254..256].copy_from_slice(&64u16.to_le_bytes());
    for (i, s) in sb.chunks(512).enumerate() {
        d.put(base + 2 + i as u64, s);
    }
    // GDT 64 byte: inode table lo @8 = 5, hi @40 = 1 → block 2^32+5.
    const TABLE64: u64 = (1u64 << 32) + 5;
    let mut gdt = [0u8; 512];
    gdt[0..4].copy_from_slice(&(BITMAP_BLOCK as u32).to_le_bytes());
    gdt[4..8].copy_from_slice(&(IBITMAP_BLOCK as u32).to_le_bytes());
    gdt[8..12].copy_from_slice(&(ITABLE_BLOCK as u32).to_le_bytes());
    gdt[40..44].copy_from_slice(&1u32.to_le_bytes()); // bg_inode_table_hi
    d.put(base + GDT_BLOCK * 2, &gdt);
    // Toàn bộ inode dời sang bảng 64-bit (các block dữ liệu giữ nguyên).
    for ino in 2..=16u32 {
        let byte = base * 512 + ITABLE_BLOCK * 1024 + (ino as u64 - 1) * 256;
        // Sector chưa ghi (inode trống) = 0 — inode không dùng, sao chép vô hại.
        let it = d.data.get(&(byte / 512)).copied().unwrap_or([0u8; 512]);
        let off = (byte % 512) as usize;
        let mut raw = [0u8; 256];
        raw.copy_from_slice(&it[off..off + 256]);
        d.put_at_byte(base * 512 + TABLE64 * 1024 + (ino as u64 - 1) * 256, &raw);
    }
    let ds = ahci::DiskSource::install_map(21, &d.data);
    let mut fs = ExtFs::empty();
    // Volume 16 GiB sector — phủ bảng inode ở block 2^32 (4 GiB vào volume).
    fs.mount(ds, base, 1 << 34).expect("mount EXT 64BIT");
    let id = fs.lookup(Inode::ROOT, "FILE.TXT").expect("lookup qua bảng 64-bit");
    assert_eq!(id.index, 11);
}

/// Descriptor nhóm hỏng (inode table = 0xFFFFFFFF) phải trả lỗi biên RÕ RÀNG
/// từ ext thay vì đẩy LBA ra ngoài ổ ("AHCI: LBA vượt giới hạn ổ đĩa" chung
/// chung trên máy thật).
#[test]
fn ext_corrupt_descriptor_returns_bounds_error() {
    let mut d = Disk::new(16);
    let base = 2048u64;
    build_ext_image(&mut d, base);
    d.put_at_byte(base * 512 + GDT_BLOCK * 1024 + 8, &[0xff; 4]);
    let ds = ahci::DiskSource::install_map(22, &d.data);
    let mut fs = ExtFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("phải từ chối");
    assert!(
        err.contains("ngoài phạm vi"),
        "lỗi biên rõ ràng, nhận: {}",
        err
    );
}

/// BIGALLOC nằm trong s_feature_ro_compat @100 (0x64) — trước đây đọc ở 62
/// (s_minor_rev_level) nên BIGALLOC không bao giờ bị phát hiện.
#[test]
fn ext_bigalloc_at_ro_compat_offset_100_rejected() {
    let mut d = Disk::new(16);
    let base = 2048u64;
    build_ext_image(&mut d, base);
    d.put_at_byte(base * 512 + 1024 + 100, &(0x200u32).to_le_bytes());
    let ds = ahci::DiskSource::install_map(23, &d.data);
    let mut fs = ExtFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("BIGALLOC phải bị từ chối");
    assert!(err.contains("BIGALLOC"), "nhận: {}", err);
}

/// Chunk bootstrap trỏ physical ra ngoài ổ: read_node phải chặn bằng lỗi biên
/// ("node ngoài ổ đĩa") thay vì đọc LBA rác (trên máy thật = "LBA vượt giới
/// hạn ổ đĩa" từ AHCI, hoặc tệ hơn).
#[test]
fn btrfs_node_outside_disk_rejected() {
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
    // Sửa physical của chunk bootstrap trong superblock thành giá trị ngoài
    // ổ (căn 512B) rồi tính lại CRC superblock.
    let mut sb = [0u8; 4096];
    for (i, s) in sb.chunks_mut(512).enumerate() {
        s.copy_from_slice(&d.data.get(&(lv.start_lba + 128 + i as u64)).copied().unwrap());
    }
    let physical_at = 811 + 17 + 56; // sys_chunk_array: KEY + chunk.stripe[0].offset
    sb[physical_at..physical_at + 8].copy_from_slice(&0xFFFF_FFFF_FFFF_F000u64.to_le_bytes());
    let csum = crc32c(&sb[32..4096]);
    sb[0..4].copy_from_slice(&csum.to_le_bytes());
    for (i, s) in sb.chunks(512).enumerate() {
        let mut sec = [0u8; 512];
        sec[..s.len()].copy_from_slice(s);
        d.put(lv.start_lba + 128 + i as u64, &sec);
    }
    let ds = ahci::DiskSource::install_map(24, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, lv.start_lba, 0).err().expect("phải từ chối");
    assert!(err.contains("ngoài ổ đĩa"), "lỗi biên rõ ràng, nhận: {}", err);
}

// ============================================================================
// BTRFS-001..009: unit tests theo danh mục nhiệm vụ
// ============================================================================

/// Dựng chuỗi Synology (GPT → md → LVM) TRẦN — chưa ghi volume Btrfs.
fn build_btrfs_base() -> (Disk, u64) {
    let (mut d, part) = build_gpt();
    put_md_sb(&mut d, &part, 1, 2, 2048);
    let area = match mdadm::data_area(&mut d, part).unwrap() {
        mdadm::MdCheck::Ok(a) => a,
        _ => unreachable!(),
    };
    put_lvm(&mut d, area.start_lba, false);
    let lv = lvm::find_lv(&mut d, area.start_lba, area.sectors)
        .unwrap()
        .expect("LV");
    (d, lv.start_lba)
}

/// build_btrfs_base + volume Btrfs hoàn chỉnh (2 tệp + 1 thư mục).
fn build_btrfs_volume() -> (Disk, u64) {
    let (mut d, base) = build_btrfs_base();
    put_btrfs_tree(&mut d, base);
    (d, base)
}

/// Đọc superblock 8 sector, sửa theo `fix`, tính lại CRC, ghi xuống đĩa.
fn rewrite_sb(d: &mut Disk, base: u64, fix: impl FnOnce(&mut [u8; 4096])) {
    let mut sb = [0u8; 4096];
    for (i, s) in sb.chunks_mut(512).enumerate() {
        s.copy_from_slice(&d.data.get(&(base + 128 + i as u64)).copied().unwrap_or([0; 512]));
    }
    fix(&mut sb);
    let csum = crc32c(&sb[32..4096]);
    sb[0..4].copy_from_slice(&csum.to_le_bytes());
    for (i, s) in sb.chunks(512).enumerate() {
        let mut sec = [0u8; 512];
        sec[..s.len()].copy_from_slice(s);
        d.put(base + 128 + i as u64, &sec);
    }
}

/// BTRFS-001: superblock — magic sai (probe + mount từ chối), CRC sai,
/// nodesize không lũy thừa 2, sys_chunk_array_size > 2048 → lỗi rõ ràng.
#[test]
fn btrfs_001_superblock_validation() {
    // (a) magic sai → probe false, mount "Không phải phân vùng Btrfs".
    let (mut d, base) = build_btrfs_volume();
    {
        let mut sec = d.data.get(&(base + 128)).copied().unwrap();
        sec[64..72].copy_from_slice(b"XXXXXXXX");
        d.put(base + 128, &sec);
    }
    assert!(!btrfs::probe(&mut d, base), "magic sai phải bị từ chối");
    let ds = ahci::DiskSource::install_map(31, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("magic sai phải lỗi");
    assert!(err.contains("Không phải phân vùng Btrfs"), "nhận: {}", err);

    // (b) CRC sai (sửa superblock không tính lại checksum) → từ chối.
    let (mut d, base) = build_btrfs_volume();
    {
        let mut sec = d.data.get(&(base + 128)).copied().unwrap();
        sec[300] ^= 0xff; // byte trong vùng tính CRC — checksum lệch
        d.put(base + 128, &sec);
    }
    let ds = ahci::DiskSource::install_map(32, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("CRC sai phải lỗi");
    assert!(err.contains("CRC"), "nhận: {}", err);

    // (c) nodesize không lũy thừa 2 → từ chối.
    let (mut d, base) = build_btrfs_volume();
    rewrite_sb(&mut d, base, |sb| {
        sb[148..152].copy_from_slice(&3000u32.to_le_bytes());
    });
    let ds = ahci::DiskSource::install_map(33, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("nodesize sai phải lỗi");
    assert!(err.contains("nodesize"), "nhận: {}", err);

    // (d) sys_chunk_array_size > 2048 → ngoài giới hạn superblock.
    let (mut d, base) = build_btrfs_volume();
    rewrite_sb(&mut d, base, |sb| {
        sb[160..164].copy_from_slice(&3000u32.to_le_bytes());
    });
    let ds = ahci::DiskSource::install_map(34, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("array_size sai phải lỗi");
    assert!(err.contains("sys_chunk_array_size"), "nhận: {}", err);
}

/// BTRFS-002: sys_chunk_array — cắt giữa header/stripe, num_stripes=0 đều bị
/// từ chối; DEV_ITEM sau CHUNK_ITEM được parse và bỏ qua êm (mount Ok).
#[test]
fn btrfs_002_sys_chunk_array_parsing() {
    // (a) array_size cắt giữa chunk header (17 + 30) → "thiếu header chunk".
    let (mut d, base) = build_btrfs_volume();
    rewrite_sb(&mut d, base, |sb| {
        sb[160..164].copy_from_slice(&((17 + 30) as u32).to_le_bytes());
    });
    let ds = ahci::DiskSource::install_map(35, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("array cắt ngang phải lỗi");
    assert!(err.contains("thiếu header chunk"), "nhận: {}", err);

    // (b) array_size cắt giữa stripe (17 + 48 + 16) → "thiếu stripe".
    let (mut d, base) = build_btrfs_volume();
    rewrite_sb(&mut d, base, |sb| {
        sb[160..164].copy_from_slice(&((17 + 48 + 16) as u32).to_le_bytes());
    });
    let ds = ahci::DiskSource::install_map(36, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("thiếu stripe phải lỗi");
    assert!(err.contains("thiếu stripe"), "nhận: {}", err);

    // (c) num_stripes = 0 → array hỏng.
    let (mut d, base) = build_btrfs_volume();
    rewrite_sb(&mut d, base, |sb| {
        sb[811 + 17 + 44..811 + 17 + 46].copy_from_slice(&0u16.to_le_bytes());
    });
    let ds = ahci::DiskSource::install_map(37, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("num_stripes=0 phải lỗi");
    assert!(err.contains("sys_chunk_array hỏng"), "nhận: {}", err);

    // (d) DEV_ITEM (98B) ngay sau chunk item → parse, bỏ qua êm, mount Ok.
    let (mut d, base) = build_btrfs_volume();
    rewrite_sb(&mut d, base, |sb| {
        key_bytes(sb, 811 + 17 + 80, 1, 216, 1);
        sb[160..164].copy_from_slice(&((17 + 80 + 17 + 98) as u32).to_le_bytes());
    });
    let ds = ahci::DiskSource::install_map(38, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, base, 0).expect("DEV_ITEM phải được bỏ qua êm");
}

/// BTRFS-003: ánh xạ logic — bootstrap thiếu chunk chứa chunk tree phải trả
/// lỗi "tự quy chiếu" (trước đây đệ quy vô hạn → tràn stack sập máy); stripe
/// devid ≠ 1 (multi-device) bị từ chối rõ ràng.
#[test]
fn btrfs_003_logical_mapping_bootstrap_and_multi_device() {
    // (a) Chunk bootstrap khai báo logical ở 512 MiB — không phủ chunk tree
    // (2 MiB) → tra chunk tree cần đọc node cần tra → phải chặn ở trần depth.
    let (mut d, base) = build_btrfs_volume();
    rewrite_sb(&mut d, base, |sb| {
        sb[811 + 9..811 + 17].copy_from_slice(&(512u64 << 20).to_le_bytes()); // key.offset
    });
    let ds = ahci::DiskSource::install_map(39, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("phải lỗi thay vì treo");
    assert!(err.contains("tự quy chiếu"), "nhận: {}", err);

    // (b) stripe[0].devid = 2 → hệ tệp nhiều thiết bị, từ chối.
    let (mut d, base) = build_btrfs_volume();
    rewrite_sb(&mut d, base, |sb| {
        sb[811 + 17 + 48..811 + 17 + 56].copy_from_slice(&2u64.to_le_bytes());
    });
    let ds = ahci::DiskSource::install_map(50, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, base, 0).err().expect("devid ≠ 1 phải từ chối");
    assert!(err.contains("nhiều thiết bị"), "nhận: {}", err);
}

/// BTRFS-004: ROOT_ITEM — bytenr đọc @176 (bố cục chuẩn); mục bytenr rác và
/// mục payload < 184 byte bị bỏ qua; phải chọn được FS_TREE và đọc được cây.
#[test]
fn btrfs_004_root_item_layout_and_selection() {
    let (mut d, base) = build_btrfs_volume();
    // 3 ROOT_ITEM cho FS_TREE: hợp lệ (offset 0), bytenr rác (offset 999),
    // payload quá ngắn 100B (offset 555) — mục rác/ngắn phải bị bỏ qua.
    let ok = {
        let mut it = vec![0u8; 188];
        it[160..168].copy_from_slice(&1u64.to_le_bytes());
        it[176..184].copy_from_slice(&FS_TREE_BT.to_le_bytes());
        it
    };
    let mut junk = vec![0u8; 188];
    junk[160..168].copy_from_slice(&1u64.to_le_bytes());
    junk[176..184].copy_from_slice(&0x0900_0000u64.to_le_bytes()); // ngoài đĩa
    let short = vec![0u8; 100];
    put_leaf(
        &mut d,
        base,
        ROOT_TREE_BT,
        &[(5, 132, 0, &ok), (5, 132, 555, &short), (5, 132, 999, &junk)],
    );
    let ds = ahci::DiskSource::install_map(51, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, base, 0).expect("ROOT_ITEM hợp lệ phải được chọn");
    let mut names = 0usize;
    fs.readdir(Inode::ROOT, &mut |_id, _stat| {
        names += 1;
        Ok(())
    })
    .expect("readdir qua FS_TREE đúng");
    assert_eq!(names, 3, "FS_TREE bytenr @176 phải đọc đúng");
}

/// BTRFS-005: INODE_ITEM — payload < 160 byte bị từ chối rõ ràng (không panic).
#[test]
fn btrfs_005_inode_item_min_length() {
    let (mut d, base) = build_btrfs_base();
    put_btrfs_full(&mut d, base, "SYNOLOGY");
    let mut it = inode_item(5, 0o100644);
    it.truncate(159);
    put_leaf(
        &mut d,
        base,
        FS_TREE_BT,
        &[
            (256, 1, 0, &inode_item(0, 0o040755)),
            (256, 12, 256, &inode_ref(0)),
            (256, 96, 0, &dir_item(257, b"short.bin", 1)),
            (257, 1, 0, &it),
        ],
    );
    let ds = ahci::DiskSource::install_map(52, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, base, 0).expect("mount vẫn Ok (root inode đầy đủ)");
    let id = fs.lookup(Inode::ROOT, "short.bin").expect("lookup");
    let err = fs.stat(id).err().expect("payload < 160 phải lỗi");
    assert!(err.contains("inode"), "nhận: {}", err);
    // readdir cũng báo lỗi (stat con hỏng) nhưng không panic.
    assert!(fs.readdir(Inode::ROOT, &mut |_id, _s| Ok(())).is_err());
}

/// BTRFS-006: EXTENT_DATA — inline, regular, regular có extent_offset ≠ 0,
/// prealloc chưa ghi = zero, nén bị từ chối khi đọc tệp cụ thể.
#[test]
fn btrfs_006_extent_data_variants() {
    let (mut d, base) = build_btrfs_base();
    put_btrfs_full(&mut d, base, "SYNOLOGY");
    const OFF_EXTENT: u64 = 4096; // dữ liệu lệch 1 block trong vùng extent
    let inline: &[u8] = b"AB";
    let p1: Vec<u8> = (0..256usize).map(|i| (i * 5 % 241) as u8).collect();
    let p2: Vec<u8> = (0..256usize).map(|i| (i * 9 % 239) as u8).collect();
    put_leaf(
        &mut d,
        base,
        FS_TREE_BT,
        &[
            (256, 1, 0, &inode_item(0, 0o040755)),
            (256, 12, 256, &inode_ref(0)),
            (256, 96, 0, &dir_item(257, b"inline.bin", 1)),
            (256, 96, 1, &dir_item(258, b"regular.bin", 1)),
            (256, 96, 2, &dir_item(259, b"offset.bin", 1)),
            (256, 96, 3, &dir_item(260, b"prealloc.bin", 1)),
            (256, 96, 4, &dir_item(261, b"zlib.bin", 1)),
            (257, 1, 0, &inode_item(2, 0o100644)),
            (257, 108, 0, &file_extent_inline(inline)),
            (258, 1, 0, &inode_item(256, 0o100644)),
            (258, 108, 0, &file_extent_regular(DATA_LOGICAL, 256)),
            (259, 1, 0, &inode_item(256, 0o100644)),
            (
                259,
                108,
                0,
                &file_extent_regular_offset(DATA_LOGICAL, OFF_EXTENT, 256),
            ),
            (260, 1, 0, &inode_item(256, 0o100644)),
            (260, 108, 0, &file_extent_prealloc(256)),
            (261, 1, 0, &inode_item(256, 0o100644)),
            (261, 108, 0, &compressed_extent(256)),
        ],
    );
    let mut put = |d: &mut Disk, logical: u64, data: &[u8]| {
        let lba = base + logical / 512;
        for (i, s) in data.chunks(512).enumerate() {
            let mut sec = [0u8; 512];
            sec[..s.len()].copy_from_slice(s);
            d.put(lba + i as u64, &sec);
        }
    };
    put(&mut d, DATA_LOGICAL, &p1);
    // Chỉ ghi dữ liệu tại disk_bytenr + extent_offset: nếu kernel bỏ qua
    // extent_offset sẽ đọc HỐ (zero) thay vì p2.
    put(&mut d, DATA_LOGICAL + OFF_EXTENT, &p2);
    let ds = ahci::DiskSource::install_map(53, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, base, 0).expect("mount");

    let id_in = fs.lookup(Inode::ROOT, "inline.bin").expect("lookup inline");
    let mut buf = [0u8; 8];
    assert_eq!(fs.read_at(id_in, 0, &mut buf).expect("inline"), 2);
    assert_eq!(&buf[..2], &inline[..]);

    let id_reg = fs.lookup(Inode::ROOT, "regular.bin").expect("lookup regular");
    let mut buf = [0u8; 256];
    fs.read_at(id_reg, 0, &mut buf).expect("regular");
    assert_eq!(buf[..256], p1[..], "regular đọc tại disk_bytenr");

    let id_off = fs.lookup(Inode::ROOT, "offset.bin").expect("lookup offset");
    let mut buf = [0u8; 256];
    fs.read_at(id_off, 0, &mut buf).expect("regular + extent_offset");
    assert_eq!(buf[..256], p2[..], "phải đọc disk_bytenr + extent_offset");

    let id_pre = fs.lookup(Inode::ROOT, "prealloc.bin").expect("lookup prealloc");
    let mut buf = [0u8; 256];
    fs.read_at(id_pre, 0, &mut buf).expect("prealloc");
    assert!(buf.iter().all(|&b| b == 0), "prealloc chưa ghi đọc zero");

    let id_z = fs.lookup(Inode::ROOT, "zlib.bin").expect("lookup zlib");
    let mut buf = [0u8; 8];
    let err = fs
        .read_at(id_z, 0, &mut buf)
        .err()
        .expect("nén phải bị từ chối khi đọc");
    assert!(err.contains("nén"), "nhận: {}", err);
}

fn compressed_extent(num_bytes: u64) -> Vec<u8> {
    let mut e = vec![0u8; 53];
    e[8..16].copy_from_slice(&num_bytes.to_le_bytes()); // ram_bytes
    e[16] = 1; // compression = zlib
    e[20] = 1; // type regular
    e[21..29].copy_from_slice(&DATA_LOGICAL.to_le_bytes());
    e[45..53].copy_from_slice(&num_bytes.to_le_bytes());
    e
}

/// BTRFS-007: giới hạn phân vùng — mount với sectors nhỏ hơn volume phải từ
/// chối node ngoài phạm vi; sectors đủ thì mount + đọc Ok.
#[test]
fn btrfs_007_partition_bounds() {
    let (d, base) = build_btrfs_volume();
    // Chunk tree node tại logical 0x210000 → rel_lba 4224, +32 sector node
    // = 4256 > 4250 → lỗi biên phân vùng.
    let ds = ahci::DiskSource::install_map(54, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    let err = fs.mount(ds, base, 4250).err().expect("sectors nhỏ phải lỗi");
    assert!(err.contains("ngoài phạm vi phân vùng"), "nhận: {}", err);

    let ds = ahci::DiskSource::install_map(55, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, base, 1 << 30).expect("sectors đủ phải Ok");
    let id = fs.lookup(Inode::ROOT, "inline.txt").expect("lookup");
    let mut buf = [0u8; 16];
    assert_eq!(fs.read_at(id, 0, &mut buf).expect("đọc trong phạm vi"), 11);
}

/// BTRFS-008: chỉ đọc — mọi API ghi/rename/xoá từ chối với thông báo rõ ràng.
#[test]
fn btrfs_008_read_only() {
    let (d, base) = build_btrfs_volume();
    let ds = ahci::DiskSource::install_map(56, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, base, 0).expect("mount");
    let id = fs.lookup(Inode::ROOT, "inline.txt").expect("lookup");
    let mut buf = [0u8; 16];
    fs.read_at(id, 0, &mut buf).expect("read");
    fs.readdir(Inode::ROOT, &mut |_i, _s| Ok(())).expect("readdir");
    let err = fs.write_at(id, 0, b"x").err().expect("write phải từ chối");
    assert!(err.contains("chỉ hỗ trợ đọc"), "nhận: {}", err);
    assert!(fs.create(Inode::ROOT, "moi", false).is_err());
    assert!(fs.remove(id).is_err());
    assert!(fs.rename(id, "khac").is_err());
    assert!(fs.truncate(id, 0).is_err());
    assert!(fs.replace(id, b"x").is_err());
}

/// BTRFS-009: thư mục & tên — tên > 32 byte bị cắt tại biên an toàn (readdir
/// vẫn Ok), lookup theo tên cắt khớp chính xác, tên đầy đủ không còn trên VFS.
#[test]
fn btrfs_009_directory_name_limits() {
    let (mut d, base) = build_btrfs_base();
    put_btrfs_full(&mut d, base, "SYNOLOGY");
    let long40 = [b'a'; 40];
    put_leaf(
        &mut d,
        base,
        FS_TREE_BT,
        &[
            (256, 1, 0, &inode_item(0, 0o040755)),
            (256, 12, 256, &inode_ref(0)),
            (256, 96, 0, &dir_item(257, &long40[..], 1)),
            (257, 1, 0, &inode_item(2, 0o100644)),
            (257, 12, 256, &inode_ref(0)),
            (257, 108, 0, &file_extent_inline(b"ok")),
        ],
    );
    let ds = ahci::DiskSource::install_map(57, &d.data);
    let mut fs = btrfs::BtrfsFs::empty();
    fs.mount(ds, base, 0).expect("mount");
    let mut names: Vec<String> = Vec::new();
    fs.readdir(Inode::ROOT, &mut |_i, s| {
        names.push(s.name.text().to_string());
        Ok(())
    })
    .expect("readdir với tên dài phải Ok");
    assert_eq!(names, vec!["a".repeat(32)], "tên 40 byte bị cắt còn 32");
    assert!(
        fs.lookup(Inode::ROOT, &"a".repeat(40)).is_err(),
        "tên đầy đủ 40 byte không còn trên VFS"
    );
    let id = fs
        .lookup(Inode::ROOT, &"a".repeat(32))
        .expect("tên cắt 32 byte tra được");
    assert_eq!(id.index & ((1usize << 44) - 1), 257);
}

// ============================================================================
// HFS+: ảnh tổng hợp (block 4 KiB, node 512B, catalog + overflow B-tree)
// ============================================================================

use hfs::HfsFs;

const HFS_BLOCK: u64 = 4096;
const HFS_SPB: u64 = 8; // sector mỗi block
const CAT_BLOCK: u64 = 100; // catalog fork 32 block
const OVF_BLOCK: u64 = 400; // overflow fork 16 block (xa dữ liệu 300-308)

fn be16(v: u16) -> [u8; 2] {
    v.to_be_bytes()
}
fn be32(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}
fn be64(v: u64) -> [u8; 8] {
    v.to_be_bytes()
}

/// Node descriptor 14B + (tuỳ) trả vị trí ghi tiếp theo.
struct NodeBuilder {
    buf: [u8; 512],
    used: usize, // byte dữ liệu đã dùng (từ đầu node)
    nrec: usize,
}
impl NodeBuilder {
    fn new(flink: u32, kind: u8, height: u8) -> Self {
        let mut b = Self {
            buf: [0; 512],
            used: 14,
            nrec: 0,
        };
        b.buf[0..4].copy_from_slice(&be32(flink));
        b.buf[8] = kind;
        b.buf[9] = height;
        b
    }
    /// Ghi một bản ghi (kèm u16 keyLength nếu có khóa) và trả rec_off.
    fn put(&mut self, bytes: &[u8]) -> usize {
        assert!(self.used + bytes.len() <= 500, "node đầy");
        let off = self.used;
        self.buf[off..off + bytes.len()].copy_from_slice(bytes);
        self.used = (off + bytes.len() + 1) & !1; // giữ cân bằng 2 byte
        self.buf[512 - 2 * (self.nrec + 1)..512 - 2 * self.nrec]
            .copy_from_slice(&be16(off as u16));
        self.nrec += 1;
        off
    }
    fn finish(mut self) -> [u8; 512] {
        self.buf[10..12].copy_from_slice(&be16(self.nrec as u16));
        self.buf
    }
}

/// Khóa catalog: keyLength + parent + tên UTF-16BE. Trả về toàn bộ khóa.
fn cat_key(parent: u32, name: &str) -> Vec<u8> {
    let units: Vec<u8> = name.encode_utf16().flat_map(|u| be16(u)).collect();
    let klen = 4 + 2 + units.len();
    let mut v = Vec::with_capacity(2 + klen);
    v.extend_from_slice(&be16(klen as u16));
    v.extend_from_slice(&be32(parent));
    v.extend_from_slice(&be16(name.chars().count() as u16));
    v.extend_from_slice(&units);
    v
}

/// Bản ghi thư mục 88B: id, created, modified, accessed (giây HFS).
fn folder_rec(id: u32, created: u32) -> Vec<u8> {
    let mut v = vec![0u8; 88];
    v[0..2].copy_from_slice(&be16(1)); // kHFSPlusFolderRecord
    v[40..44].copy_from_slice(&be32(id));
    v[44..48].copy_from_slice(&be32(created));
    v[48..52].copy_from_slice(&be32(created + 100));
    v[56..60].copy_from_slice(&be32(created + 200));
    v
}

/// Bản ghi tệp 248B: id, size, extents data fork (tối đa 8 cặp).
fn file_rec(id: u32, size: u64, created: u32, extents: &[(u32, u32)]) -> Vec<u8> {
    assert!(extents.len() <= 8);
    let mut v = vec![0u8; 248];
    v[0..2].copy_from_slice(&be16(2)); // kHFSPlusFileRecord
    v[40..44].copy_from_slice(&be32(id));
    v[44..48].copy_from_slice(&be32(created));
    v[48..52].copy_from_slice(&be32(created + 100));
    v[56..60].copy_from_slice(&be32(created + 200));
    // dataFork @88: logicalSize u64, clump u32, totalBlocks u32, extents @16.
    v[88..96].copy_from_slice(&be64(size));
    for (i, (s, c)) in extents.iter().enumerate() {
        let at = 104 + i * 8;
        v[at..at + 4].copy_from_slice(&be32(*s));
        v[at + 4..at + 8].copy_from_slice(&be32(*c));
    }
    v
}

/// Bản ghi thread 522B (bị bỏ qua khi readdir).
fn thread_rec(kind: u16, parent: u32, name: &str) -> Vec<u8> {
    let units: Vec<u8> = name.encode_utf16().flat_map(|u| be16(u)).collect();
    let mut v = vec![0u8; 2 + 2 + 4 + 2 + units.len()];
    v[0..2].copy_from_slice(&be16(kind));
    v[4..8].copy_from_slice(&be32(parent));
    v[8..10].copy_from_slice(&be16(name.chars().count() as u16));
    v[10..].copy_from_slice(&units);
    v
}

fn fork_data(total_blocks: u32, extents: &[(u32, u32)]) -> Vec<u8> {
    let mut v = vec![0u8; 80];
    v[0..8].copy_from_slice(&be64(total_blocks as u64 * HFS_BLOCK));
    v[12..16].copy_from_slice(&be32(total_blocks));
    for (i, (s, c)) in extents.iter().enumerate() {
        let at = 16 + i * 8;
        v[at..at + 4].copy_from_slice(&be32(*s));
        v[at + 4..at + 8].copy_from_slice(&be32(*c));
    }
    v
}

/// Dựng phân vùng HFS+ tổng hợp ở LBA `base`.
fn build_hfs_image(d: &mut Disk, base: u64) {
    // Volume header tại byte 1024.
    let mut vh = [0u8; 512];
    vh[0..2].copy_from_slice(b"H+");
    vh[2..4].copy_from_slice(&be16(4)); // version
    vh[32..36].copy_from_slice(&be32(3)); // fileCount
    vh[36..40].copy_from_slice(&be32(2)); // folderCount
    vh[40..44].copy_from_slice(&be32(HFS_BLOCK as u32));
    vh[44..48].copy_from_slice(&be32(2048)); // totalBlocks (8 MiB)
    vh[48..52].copy_from_slice(&be32(500)); // freeBlocks
    // catalogFile fork @272, extentsFile fork @192.
    vh[192..272].copy_from_slice(&fork_data(16, &[(OVF_BLOCK as u32, 16)]));
    vh[272..352].copy_from_slice(&fork_data(32, &[(CAT_BLOCK as u32, 32)]));
    d.put_at_byte(base * 512 + 1024, &vh);

    // Catalog node 0 (header).
    let mut n = NodeBuilder::new(0, 1, 0);
    let mut h = vec![0u8; 106];
    h[0..2].copy_from_slice(&be16(1)); // treeDepth
    h[2..6].copy_from_slice(&be32(2)); // rootNode
    h[6..10].copy_from_slice(&be32(7)); // leafRecords
    h[10..14].copy_from_slice(&be32(1)); // firstLeafNode
    h[14..18].copy_from_slice(&be32(5)); // lastLeafNode
    h[18..22].copy_from_slice(&be32(512)); // nodeSize
    h[22..26].copy_from_slice(&be32(516)); // maxKeyLength
    h[26..30].copy_from_slice(&be32(32)); // totalNodes
    h[30..34].copy_from_slice(&be32(29)); // freeNodes
    n.put(&h);
    let n0 = n.finish();
    d.put(base + CAT_BLOCK * HFS_SPB, &n0);

    // Catalog node 1 (lá): MyDisk(root) + Docs. Chuỗi lá 1 → 2 → 3.
    let mut n = NodeBuilder::new(2, 0xFF, 1);
    let k = cat_key(1, "MyDisk");
    let mut r = k.clone();
    r.extend_from_slice(&folder_rec(2, 2_200_000_000));
    n.put(&r);
    let k = cat_key(2, "Docs");
    let mut r = k.clone();
    r.extend_from_slice(&folder_rec(10, 2_200_000_100));
    n.put(&r);
    let n1 = n.finish();
    d.put(base + CAT_BLOCK * HFS_SPB + 1, &n1);

    // Catalog node 2 (lá): hello.txt.
    let mut n = NodeBuilder::new(3, 0xFF, 1);
    let k = cat_key(2, "hello.txt");
    let mut r = k.clone();
    r.extend_from_slice(&file_rec(11, 3000, 2_200_000_200, &[(200, 1)]));
    n.put(&r);
    let n2 = n.finish();
    d.put(base + CAT_BLOCK * HFS_SPB + 2, &n2);

    // Catalog node 3 (lá): big.bin.
    let mut n = NodeBuilder::new(4, 0xFF, 1);
    let k = cat_key(2, "big.bin");
    let mut r = k.clone();
    r.extend_from_slice(&file_rec(12, 10_000, 2_200_000_300, &[(201, 1), (202, 2)]));
    n.put(&r);
    let n3 = n.finish();
    d.put(base + CAT_BLOCK * HFS_SPB + 3, &n3);

    // Catalog node 4 (lá): over.bin (8 extent chính).
    let mut n = NodeBuilder::new(5, 0xFF, 1);
    let extents: Vec<(u32, u32)> = (300..308).map(|b| (b, 1)).collect();
    let k = cat_key(2, "over.bin");
    let mut r = k.clone();
    r.extend_from_slice(&file_rec(14, 36_864, 2_200_000_400, &extents));
    n.put(&r);
    let n4 = n.finish();
    d.put(base + CAT_BLOCK * HFS_SPB + 4, &n4);

    // Catalog node 5 (lá cuối): deep.txt + thread của tệp 11.
    let mut n = NodeBuilder::new(0, 0xFF, 1);
    let k = cat_key(10, "deep.txt");
    let mut r = k.clone();
    r.extend_from_slice(&file_rec(13, 5, 2_200_000_500, &[(205, 1)]));
    n.put(&r);
    let k = cat_key(11, "");
    let mut r = k.clone();
    r.extend_from_slice(&thread_rec(4, 2, "hello.txt"));
    n.put(&r);
    let n5 = n.finish();
    d.put(base + CAT_BLOCK * HFS_SPB + 5, &n5);

    // Overflow node 0 (header) + node 1 (lá): extent thứ 9 của tệp 14.
    let mut n = NodeBuilder::new(0, 1, 0);
    let mut h = vec![0u8; 106];
    h[0..2].copy_from_slice(&be16(1)); // treeDepth
    h[2..6].copy_from_slice(&be32(1)); // rootNode
    h[10..14].copy_from_slice(&be32(1)); // firstLeafNode
    h[18..22].copy_from_slice(&be32(512)); // nodeSize
    n.put(&h);
    let o0 = n.finish();
    d.put(base + OVF_BLOCK * HFS_SPB, &o0);
    let mut n = NodeBuilder::new(0, 0xFF, 1);
    let mut k = Vec::new();
    k.extend_from_slice(&be16(9u16)); // keyLength: fileID+fork+startBlock
    k.extend_from_slice(&be32(14));
    k.push(0); // fork data
    k.extend_from_slice(&be32(8)); // startBlock (extent 9)
    let mut r = k;
    r.extend_from_slice(&be32(308));
    r.extend_from_slice(&be32(1));
    r.extend_from_slice(&[0u8; 56]);
    n.put(&r);
    let o1 = n.finish();
    d.put(base + OVF_BLOCK * HFS_SPB + 1, &o1);

    // Dữ liệu: block 200 (hello.txt 3000B), 201-203 (big.bin), 205 (deep.txt),
    // 300-308 (over.bin 9 block).
    for b in 0..1u64 {
        for h in 0..HFS_SPB {
            let mut sec = [0u8; 512];
            for (i, c) in sec.iter_mut().enumerate() {
                let off = b * HFS_BLOCK + h * 512 + i as u64;
                *c = if off < 3000 { (off * 7 % 251) as u8 } else { 0xEE };
            }
            d.put(base + (200 + b) * HFS_SPB + h, &sec);
        }
    }
    for b in 0..3u64 {
        for h in 0..HFS_SPB {
            let mut sec = [0u8; 512];
            for (i, c) in sec.iter_mut().enumerate() {
                let off = b * HFS_BLOCK + h * 512 + i as u64;
                *c = if off < 10_000 - 4096 {
                    (off * 11 % 253) as u8
                } else {
                    (off * 13 % 249) as u8
                };
            }
            d.put(base + (201 + b) * HFS_SPB + h, &sec);
        }
    }
    let mut sec = [0u8; 512];
    sec[..5].copy_from_slice(b"Xin c");
    d.put(base + 205 * HFS_SPB, &sec);
    for b in 0..9u64 {
        for h in 0..HFS_SPB {
            let mut sec = [0u8; 512];
            for (i, c) in sec.iter_mut().enumerate() {
                let off = b * HFS_BLOCK + h * 512 + i as u64;
                *c = (off * 17 % 249) as u8;
            }
            d.put(base + (300 + b) * HFS_SPB + h, &sec);
        }
    }
}

fn hfs_mount(d: &Disk, base_lba: u64) -> HfsFs {
    let ds = ahci::DiskSource::install_map(40, &d.data);
    let mut fs = HfsFs::empty();
    fs.mount(ds, base_lba, 0).expect("mount HFS+");
    fs
}

#[test]
fn hfs_probe_label_space() {
    let mut d = Disk::new(16);
    let base = 2048u64;
    build_hfs_image(&mut d, base);
    assert!(hfs::probe(&mut d, base));
    let mut label = [0u8; 32];
    let n = hfs::volume_label(&mut d, base, &mut label).expect("nhãn");
    assert_eq!(&label[..n], b"MyDisk");
    let (total, free) = hfs::space_usage(&mut d, base).expect("dung lượng");
    assert_eq!(total, 2048 * 4096);
    assert_eq!(free, 500 * 4096);
}

#[test]
fn hfs_mount_readdir_read_lookup() {
    let mut d = Disk::new(16);
    let base = 2048u64;
    build_hfs_image(&mut d, base);
    let mut fs = hfs_mount(&d, base);

    // readdir gốc: 4 mục (thread bị bỏ qua, bản ghi tên volume ở cha 1).
    let mut names: Vec<(String, bool, u64)> = Vec::new();
    use vfs::FileSystem as _;
    fs.readdir(Inode::ROOT, &mut |_id, stat| {
        names.push((stat.name.text().to_string(), stat.is_dir, stat.size));
        Ok(())
    })
    .expect("readdir");
    names.sort();
    assert_eq!(
        names,
        vec![
            ("Docs".to_string(), true, 0),
            ("big.bin".to_string(), false, 10_000),
            ("hello.txt".to_string(), false, 3000),
            ("over.bin".to_string(), false, 36_864),
        ]
    );

    // lookup không phân biệt hoa thường.
    let id = fs.lookup(Inode::ROOT, "HELLO.TXT").expect("lookup");
    assert_eq!(id.index, 11);

    // stat: ngày HFS → Unix (2_200_000_200 - 2_082_844_800).
    let st = fs.stat(id).expect("stat");
    assert_eq!(st.created, 2_200_000_200u64 - 2_082_844_800u64);
    assert_eq!(st.size, 3000);

    // Đọc hello.txt: pattern từng byte, không lộ byte rác 0xEE sau size.
    let mut buf = [0u8; 64];
    let n = fs.read_at(id, 2936, &mut buf).expect("read cuối");
    assert_eq!(n, 64);
    for (i, b) in buf.iter().enumerate() {
        assert_eq!(*b, ((2936 + i) * 7 % 251) as u8);
    }

    // big.bin: đọc vắt qua biên 2 extent (4096).
    let big = fs.lookup(Inode::ROOT, "big.bin").expect("lookup big");
    let mut buf = [0u8; 16];
    let n = fs.read_at(big, 4090, &mut buf).expect("read biên");
    assert_eq!(n, 16);
    for (i, b) in buf.iter().enumerate() {
        let off = 4090 + i;
        let expected = if off < 10_000 - 4096 {
            (off * 11 % 253) as u8
        } else {
            (off * 13 % 249) as u8
        };
        assert_eq!(*b, expected, "byte {}", off);
    }

    // over.bin: extent thứ 9 nằm trong B-tree overflow (biên 8 block).
    let over = fs.lookup(Inode::ROOT, "over.bin").expect("lookup over");
    let mut buf = [0u8; 16];
    let n = fs.read_at(over, 32_762, &mut buf).expect("read overflow");
    assert_eq!(n, 16);
    for (i, b) in buf.iter().enumerate() {
        let off = 32_762 + i;
        assert_eq!(*b, (off * 17 % 249) as u8, "byte {}", off);
    }

    // Thư mục con + tệp rỗng gần đúng (deep.txt 5B).
    let docs = fs.lookup(Inode::ROOT, "docs").expect("lookup docs");
    let deep = fs.lookup(docs, "deep.txt").expect("lookup deep");
    let mut buf = [0u8; 8];
    let n = fs.read_at(deep, 0, &mut buf).expect("read deep");
    assert_eq!(n, 5);
    assert_eq!(&buf[..5], b"Xin c");

    // Ghi bị chặn.
    assert!(fs.write_at(id, 0, b"x").is_err());
    assert!(fs.create(Inode::ROOT, "moi", false).is_err());
}
