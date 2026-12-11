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
/// 1024 của phân vùng (sector base+2), magic 0xEF53 tại offset 56, nhãn
/// s_volume_name 16 byte tại offset 120.
mod ext {
    use crate::block::BlockDevice;
    pub fn probe(d: &mut impl BlockDevice, base: u64) -> bool {
        let mut s = [0u8; 512];
        d.read(base + 2, &mut s).is_ok() && u16::from_le_bytes([s[56], s[57]]) == 0xEF53
    }
    pub fn volume_label(d: &mut impl BlockDevice, base: u64, out: &mut [u8]) -> Option<usize> {
        if !probe(d, base) {
            return None;
        }
        let mut s = [0u8; 512];
        d.read(base + 2, &mut s).ok()?;
        let end = s[120..136].iter().position(|&c| c == 0).unwrap_or(16);
        let n = end.min(out.len());
        out[..n].copy_from_slice(&s[120..120 + n]);
        Some(n)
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

const GUID_EFI_SP: [u8; 16] = [
    0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b,
];
const GUID_MSR: [u8; 16] = [
    0x16, 0xe3, 0xc9, 0xe3, 0x5c, 0x0b, 0xb8, 0x4d, 0x81, 0x7d, 0xf9, 0x2d, 0xf0, 0x02, 0x15, 0xae,
];
const GUID_BASIC_DATA: [u8; 16] = [
    0xa2, 0xa0, 0xd0, 0xeb, 0xe5, 0xb9, 0x33, 0x44, 0x87, 0xc0, 0x68, 0xb6, 0xb7, 0x26, 0x99, 0xc7,
];
const GUID_WINDOWS_RECOVERY: [u8; 16] = [
    0xa4, 0xbb, 0x94, 0xde, 0xaa, 0x06, 0xa4, 0x43, 0xbe, 0x80, 0xab, 0x6b, 0x4c, 0x9a, 0x5b, 0x0d,
];

/// Dựng GPT kiểu đĩa thật: luôn khai báo 128 mục × 128 byte (32 sector tại
/// LBA2) như Windows/Linux/macOS, dù số mục dùng thực tế ít hơn nhiều.
fn write_real_layout_gpt(d: &mut Disk, entries: &[([u8; 16], u64, u64)]) {
    let last = d.sectors - 1;
    let mut m = [0u8; 512];
    m[446 + 4] = 0xee;
    m[510..].copy_from_slice(&[0x55, 0xaa]);
    d.data.insert(0, {
        let mut s = [0u8; 512];
        s[..m.len()].copy_from_slice(&m);
        s
    });
    let mut table = [0u8; 128 * 128];
    for (i, (guid, first, entry_last)) in entries.iter().enumerate() {
        let o = i * 128;
        table[o..o + 16].copy_from_slice(guid);
        table[o + 32..o + 40].copy_from_slice(&first.to_le_bytes());
        table[o + 40..o + 48].copy_from_slice(&entry_last.to_le_bytes());
    }
    let mut h = [0u8; 512];
    h[..8].copy_from_slice(b"EFI PART");
    h[12..16].copy_from_slice(&92u32.to_le_bytes());
    h[24..32].copy_from_slice(&1u64.to_le_bytes()); // my_lba
    h[32..40].copy_from_slice(&last.to_le_bytes()); // alt_lba
    h[72..80].copy_from_slice(&2u64.to_le_bytes()); // entries_lba
    h[80..84].copy_from_slice(&128u32.to_le_bytes()); // num entries
    h[84..88].copy_from_slice(&128u32.to_le_bytes()); // entry size
    h[88..92].copy_from_slice(&install_disk::crc32(&table).to_le_bytes());
    h[16..20].fill(0);
    let header_crc = install_disk::crc32(&h[..92]);
    h[16..20].copy_from_slice(&header_crc.to_le_bytes());
    d.data.insert(1, h);
    for (i, chunk) in table.chunks(512).enumerate() {
        let mut s = [0u8; 512];
        s[..chunk.len()].copy_from_slice(chunk);
        d.data.insert(2 + i as u64, s);
    }
}

/// Đĩa Windows 11 (UEFI/GPT): EFI + MSR + C: (NTFS basic data) + Recovery
/// WinRE, còn lại 124 mục rỗng. Trước khi sửa, mục rỗng đầu tiên (GUID toàn
/// 0) gây lỗi "GPT: mục phân vùng không hợp lệ" và cụt danh sách phân vùng.
#[test]
fn windows_gpt_with_unused_entries_lists_all_partitions() {
    let mut disk = Disk::new(512);
    write_real_layout_gpt(
        &mut disk,
        &[
            (GUID_EFI_SP, 34, 2047),
            (GUID_MSR, 2048, 6143),
            (GUID_BASIC_DATA, 6144, 1_000_000),
            (GUID_WINDOWS_RECOVERY, 1_000_001, 1_047_000),
        ],
    );
    assert!(partitions::is_gpt(&mut disk));
    let mut seen = Vec::new();
    partitions::visit(&mut disk, |_, p| {
        seen.push((p.start, p.sectors, p.kind));
        Ok(())
    })
    .unwrap();
    // Chỉ EFI System và C: (basic data → 0x07) được duyệt; MSR/WinRE và các
    // mục rỗng bị bỏ qua, không còn lỗi ở mục rỗng.
    assert_eq!(
        seen,
        vec![(34, 2014, 0xef), (6144, 993_857, 0x07)]
    );
}

/// Mục rỗng nằm giữa bảng (công cụ chia đĩa khác để lại) không được chặn
/// các phân vùng nằm sau nó.
#[test]
fn gpt_partition_after_unused_slot_is_not_lost() {
    let mut disk = Disk::new(512);
    write_real_layout_gpt(
        &mut disk,
        &[
            (GUID_EFI_SP, 34, 2047),
            ([0u8; 16], 0, 0),
            (GUID_BASIC_DATA, 6144, 1_000_000),
        ],
    );
    let mut seen = Vec::new();
    partitions::visit(&mut disk, |_, p| {
        seen.push((p.start, p.sectors, p.kind));
        Ok(())
    })
    .unwrap();
    assert_eq!(
        seen,
        vec![(34, 2014, 0xef), (6144, 993_857, 0x07)]
    );
}

// Linux filesystem data: 0FC63DAF-8483-4772-8E79-3D69D8477DE4 (little-endian).
const GUID_LINUX_FS: [u8; 16] = [
    0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d, 0xe4,
];

/// Ghi superblock ext giả tại phân vùng `start`: magic 0xEF53 ở offset 56 của
/// sector base+2 (byte 1024 của phân vùng), nhãn s_volume_name ở offset 120.
fn write_fake_ext_sb(d: &mut Disk, start: u64, label: &[u8]) {
    let mut sb = [0u8; 512];
    sb[56..58].copy_from_slice(&0xEF53u16.to_le_bytes());
    let n = label.len().min(16);
    sb[120..120 + n].copy_from_slice(&label[..n]);
    d.data.insert(start + 2, sb);
}

/// Phân vùng Linux 0x83 trên đĩa MBR được trình cài đặt nhận diện là EXT kèm
/// nhãn s_volume_name thay vì "RAW PART"/0x83 (ảnh cài đặt thực: ARC2/ARC3).
#[test]
fn installer_detects_ext_partition_with_volume_label_on_mbr() {
    let mut disk = Disk::new(512);
    let mut m = [0u8; 512];
    m[446 + 4] = 0x83;
    m[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
    m[446 + 12..446 + 16].copy_from_slice(&102_400u32.to_le_bytes());
    m[510..].copy_from_slice(&[0x55, 0xaa]);
    disk.data.insert(0, m);
    write_fake_ext_sb(&mut disk, 2048, b"ARC3");

    let plan = install_disk::PartitionPlan::read_from_disk(&mut disk, None).unwrap();
    assert!(!plan.gpt_readonly);
    assert_eq!(plan.count, 1);
    let p = &plan.partitions[0];
    assert_eq!(p.part_type, 0x83);
    assert_eq!(p.fs_name, "EXT");
    assert_eq!(p.label_text(), "ARC3");
}

/// Đĩa GPT (ảnh cài đặt thực: ổ NAS 8 TB bị chặn vì "quá lớn cho MBR"):
/// read_from_disk trả plan chỉ xem, liệt kê phân vùng kèm FS/nhãn, không có
/// hàng vùng khởi động MBR.
#[test]
fn installer_plan_for_gpt_disk_is_readonly_and_lists_partitions() {
    let mut disk = Disk::new(512);
    write_real_layout_gpt(
        &mut disk,
        &[
            (GUID_EFI_SP, 34, 2047),
            (GUID_LINUX_FS, 6144, 110_000),
            (GUID_LINUX_FS, 112_640, 1_000_000),
        ],
    );
    // Phân vùng EFI có boot sector FAT32; phân vùng Linux đầu có nhãn ARC2.
    let mut efi = [0u8; 512];
    efi[11..13].copy_from_slice(&512u16.to_le_bytes());
    efi[82..90].copy_from_slice(b"FAT32   ");
    efi[510..].copy_from_slice(&[0x55, 0xaa]);
    disk.data.insert(34, efi);
    write_fake_ext_sb(&mut disk, 6144, b"ARC2");

    let mut plan = install_disk::PartitionPlan::read_from_disk(&mut disk, None).unwrap();
    assert!(plan.gpt_readonly);
    assert_eq!(plan.count, 3);
    // EFI: FAT32 có sẵn; ARC2: EXT + nhãn; phân vùng ext cuối không superblock
    // → RAW (fs_name rỗng).
    assert!(plan.partitions[0].existing_fat32);
    assert_eq!(plan.partitions[1].fs_name, "EXT");
    assert_eq!(plan.partitions[1].label_text(), "ARC2");
    assert_eq!(plan.partitions[2].fs_name, "");
    // Không có hàng "BIOS/MBR dành riêng" trên đĩa GPT.
    let mut rows = [install_disk::RowKind::BootReserved {
        installed: false,
        sectors: 0,
    }; install_disk::MAX_ROWS];
    let len = plan.rows(&mut rows);
    assert!(len >= 3);
    assert!(matches!(
        rows[0],
        install_disk::RowKind::Partition { index: 0 }
    ));
    // Mọi thao tác ghi bị chặn ngay tại tầng plan (phòng vệ ngoài GUI).
    assert!(plan.format_partition(0).is_err());
    assert!(plan.delete_partition(0).is_err());
    assert!(plan.create_partition(120_000, 800_000, 64).is_err());
}

/// Phân vùng GPT bắt đầu sau mốc 2 TiB (NAS 8 TB): visit trả LBA 64 bit đầy
/// đủ; plan chỉ xem của trình cài đặt liệt kê phân vùng với vị trí/kích thước
/// thật (trước đây bị bỏ vì bảng MBR 32-bit) và vùng trống cuối đĩa đúng
/// tổng (trước đây bị cắt còn ~2 TiB, mất hơn 6 TiB hiển thị).
#[test]
fn gpt_partition_beyond_2tib_keeps_full_64bit_lba() {
    let mut disk = Disk::new(7_812_500); // ~8 TB
    write_real_layout_gpt(
        &mut disk,
        &[(GUID_LINUX_FS, 5_000_000_000, 5_100_000_000)],
    );
    let mut seen = Vec::new();
    partitions::visit(&mut disk, |_, p| {
        seen.push((p.start, p.sectors, p.kind));
        Ok(())
    })
    .unwrap();
    assert_eq!(seen, vec![(5_000_000_000, 100_000_001, 0x83)]);

    let plan = install_disk::PartitionPlan::read_from_disk(&mut disk, None).unwrap();
    assert!(plan.gpt_readonly);
    assert_eq!(plan.count, 1);
    assert_eq!(plan.partitions[0].start, 5_000_000_000);
    assert_eq!(plan.partitions[0].sectors, 100_000_001);
    assert_eq!(plan.disk_sectors, 7_812_500 * 2048);
    // Hàng vùng trống cuối đĩa: từ hết phân vùng tới cuối ổ, đúng 64 bit.
    let mut rows = [install_disk::RowKind::BootReserved {
        installed: false,
        sectors: 0,
    }; install_disk::MAX_ROWS];
    let len = plan.rows(&mut rows);
    let tail = rows[..len].iter().rev().find_map(|r| match r {
        install_disk::RowKind::Unallocated { start, sectors } => Some((*start, *sectors)),
        _ => None,
    });
    let part_end: u64 = 5_000_000_000 + 100_000_001;
    let expected_start = part_end.div_ceil(2048) * 2048; // thẳng hàng 1 MiB
    assert_eq!(
        tail,
        Some((expected_start, plan.disk_sectors - expected_start)),
        "vùng trống cuối đĩa phải đủ 10,9 tỷ sector (~5,2 TiB), không bị cắt u32"
    );
    assert!(tail.unwrap().1 > u64::from(u32::MAX));
}
