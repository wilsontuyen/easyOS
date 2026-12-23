//! Windows Setup-style MBR/EBR partition planner, quick FAT32 formatter, and verified installer job.
use crate::block::{BlockDevice, Sector};

pub const SECTORS_PER_MIB: u32 = 2048;
pub const MIN_FAT32_MIB: u32 = 36;
pub const MIN_FAT32_SECTORS: u32 = MIN_FAT32_MIB * SECTORS_PER_MIB;
pub const DEFAULT_BOOT_SECTORS: u32 = 8 * SECTORS_PER_MIB;
pub const MAX_PARTITIONS: usize = 32;
pub const MAX_ROWS: usize = 66;

const SYSTEM_README: &[u8] = "Đã cài đặt Easy OS thành công.\r\nPhân vùng khởi động chứa bộ nạp BIOS (0x20) và UEFI (0xEF) trên 1 phân vùng FAT ESP chung.\r\nPhân vùng hệ thống được định dạng FAT32.\r\nTệp trong RAM sẽ mất khi tắt máy; hãy lưu vào ổ FAT32 để giữ dữ liệu.\r\nTháo ISO cài đặt trước khi khởi động từ ổ đĩa này.\r\n".as_bytes();
const DATA_README: &[u8] = "Phân vùng dữ liệu FAT32 của Easy OS.\r\nĐược tạo bằng trình cài đặt và quản lý phân vùng Easy OS.\r\n".as_bytes();

pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    !crc
}

fn get16(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}
fn get32(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}
fn put16(b: &mut [u8], o: usize, n: u16) {
    b[o..o + 2].copy_from_slice(&n.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, n: u32) {
    b[o..o + 4].copy_from_slice(&n.to_le_bytes());
}

/// Nhận diện hệ thống tệp của một phân vùng từ sector khởi động của nó.
/// Trả về tên rút gọn ("NTFS", "exFAT") nếu khớp chữ ký; None khi không
/// nhận ra (hiển thị RAW). Chỉ để báo tên chính xác, không đọc được dữ liệu.
pub fn detect_fs_name(s: &[u8; 512]) -> Option<&'static str> {
    if s[510..512] != [0x55, 0xaa] {
        return None;
    }
    // NTFS: OEM "NTFS    ". BPB đặc thù của NTFS: bytes/sector = 512,
    // reserved sectors = 0, không có bảng FAT, tổng sector 16/32-bit đều = 0
    // (dùng trường tổng sector 64-bit tại offset 40..48: kiểm tra cả 2 từ
    // 32-bit để không bỏ sót phân vùng có 4 byte thấp bằng 0),
    // media descriptor là 0xF8 (ổ cứng) hoặc 0xF0 (USB/ổ di động).
    if &s[3..11] == b"NTFS    "
        && get16(s, 11) == Some(512)
        && s[13] != 0
        && s[16] == 0
        && matches!(s[21], 0xf0 | 0xf8)
        && get16(s, 14) == Some(0)
        && get16(s, 17) == Some(0)
        && get16(s, 19) == Some(0)
        && get16(s, 22) == Some(0)
        && get32(s, 32) == Some(0)
        && (get32(s, 40) != Some(0) || get32(s, 44) != Some(0))
    {
        return Some("NTFS");
    }
    // exFAT: OEM "EXFAT   ". Dải 11..63 phải bằng 0; BytesPerSectorShift tại
    // 96 (2^9 = 512 byte/sector), SectorsPerClusterShift tại 97, số bảng FAT
    // tại 98 (1 hoặc 2).
    if &s[3..11] == b"EXFAT   "
        && s[11..64].iter().all(|&b| b == 0)
        && s[96] == 9
        && s[97] != 0
        && matches!(s[98], 1..=2)
    {
        return Some("exFAT");
    }
    // BitLocker: OEM "-FVE-FS-", sector boot có chữ ký 0x55AA. Phân vùng này
    // bị mã hóa bởi Windows — chỉ nhận diện tên, không mount và không giải mã.
    if &s[3..11] == b"-FVE-FS-" && s[510..512] == [0x55, 0xaa] {
        return Some("BitLocker");
    }
    None
}

pub const DISPLAY_LABEL_CAP: usize = 64;

/// Đọc Volume Label UTF-8 của phân vùng NTFS (uỷ quyền cho `ntfs::volume_label`,
/// đọc `$VOLUME_NAME` `0x60` của bản ghi MFT #3 `$Volume`).
pub fn ntfs_volume_label(d: &mut impl BlockDevice, start: u64, out: &mut [u8]) -> Option<usize> {
    crate::ntfs::volume_label(d, start, out)
}

fn write_mbr_entry(mbr: &mut [u8; 512], offset: usize, boot: u8, kind: u8, start: u32, sectors: u32) {
    mbr[offset..offset + 16].fill(0);
    if kind == 0 || sectors == 0 {
        return;
    }
    mbr[offset] = boot;
    mbr[offset + 1..offset + 4].copy_from_slice(&[0xfe, 0xff, 0xff]);
    mbr[offset + 4] = kind;
    mbr[offset + 5..offset + 8].copy_from_slice(&[0xfe, 0xff, 0xff]);
    put32(mbr, offset + 8, start);
    put32(mbr, offset + 12, sectors);
}

fn format_default_label(short9: &[u8; 9], compact8: &[u8; 8], n: usize) -> [u8; 11] {
    let mut out = *b"           ";
    if n < 10 {
        out[..9].copy_from_slice(short9);
        out[9] = b' ';
        out[10] = b'0' + n as u8;
    } else if n < 100 {
        out[..9].copy_from_slice(short9);
        out[9] = b'0' + (n / 10) as u8;
        out[10] = b'0' + (n % 10) as u8;
    } else {
        let clamped = n.min(999);
        out[..8].copy_from_slice(compact8);
        out[8] = b'0' + (clamped / 100) as u8;
        out[9] = b'0' + ((clamped / 10) % 10) as u8;
        out[10] = b'0' + (clamped % 10) as u8;
    }
    out
}

pub fn boot_reserved_sectors(image_len: usize) -> Result<u32, &'static str> {
    let aligned = (image_len as u64 / 512).div_ceil(SECTORS_PER_MIB as u64) * SECTORS_PER_MIB as u64;
    u32::try_from(aligned).map_err(|_| "Ảnh cài đặt quá lớn.")
}

pub fn payload(data: &[u8]) -> Option<&[u8]> {
    if data.get(..8)? != b"ESSETUP1" {
        return None;
    }
    let len = get32(data, 8)? as usize;
    let image = data.get(512..512usize.checked_add(len)?)?;
    if len % 512 != 0 || len < 1024 || len > 64 * 1024 * 1024 || crc32(image) != get32(data, 12)? {
        return None;
    }
    validate_image(image).ok()?;
    Some(image)
}

pub fn validate_image(image: &[u8]) -> Result<(), &'static str> {
    if image.len() < 1024
        || image.len() % 512 != 0
        || image.get(510..512) != Some(&[0x55, 0xaa])
        || image[450] != 0x20
        || (image[466] != 0xef && image[466] != 0x0c && image[466] != 0x0e)
    {
        return Err("Ảnh cài đặt không hợp lệ.");
    }
    let a = get32(image, 454).ok_or("Ảnh cài đặt bị cắt ngắn.")? as u64;
    let an = get32(image, 458).ok_or("Ảnh cài đặt bị cắt ngắn.")? as u64;
    let b = get32(image, 470).ok_or("Ảnh cài đặt bị cắt ngắn.")? as u64;
    let bn = get32(image, 474).ok_or("Ảnh cài đặt bị cắt ngắn.")? as u64;
    if a != 1 || an == 0 || a + an > b || bn == 0 || (b + bn) * 512 > image.len() as u64 {
        return Err("Phân vùng ảnh cài đặt không hợp lệ.");
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FatLayout {
    pub start: u32,
    pub sectors: u32,
    pub fat_sectors: u32,
    pub cluster_sectors: u8,
    pub clusters: u32,
}

impl FatLayout {
    pub fn new(start: u32, sectors: u32) -> Result<Self, &'static str> {
        if sectors < 66_600 {
            return Err("Phân vùng FAT32 cần tối thiểu 36 MiB.");
        }
        let cluster_sectors = if sectors < 1_048_576 {
            1
        } else if sectors < 16_777_216 {
            8
        } else {
            64
        };
        let fat_sectors = ((sectors - 32) / cluster_sectors as u32 + 2).div_ceil(128);
        let data_sectors = sectors
            .checked_sub(32 + 2 * fat_sectors)
            .ok_or("Phân vùng quá nhỏ cho bảng FAT32.")?;
        let clusters = data_sectors / cluster_sectors as u32;
        if !(65_525..0x0fff_fff5).contains(&clusters) {
            return Err("Số cluster nằm ngoài giới hạn chuẩn FAT32.");
        }
        Ok(Self {
            start,
            sectors,
            fat_sectors,
            cluster_sectors,
            clusters,
        })
    }

    pub fn data_start(self) -> u64 {
        self.start as u64 + 32 + 2 * self.fat_sectors as u64
    }

    pub fn boot(self, label: &[u8; 11], vol_id: u32) -> Sector {
        let mut b = [0; 512];
        b[..3].copy_from_slice(&[0xeb, 0x58, 0x90]);
        b[3..11].copy_from_slice(b"MSWIN4.1");
        put16(&mut b, 11, 512);
        b[13] = self.cluster_sectors;
        put16(&mut b, 14, 32);
        b[16] = 2;
        b[21] = 0xf8;
        put16(&mut b, 24, 63);
        put16(&mut b, 26, 255);
        put32(&mut b, 28, self.start);
        put32(&mut b, 32, self.sectors);
        put32(&mut b, 36, self.fat_sectors);
        put32(&mut b, 44, 2);
        put16(&mut b, 48, 1);
        put16(&mut b, 50, 6);
        b[64] = 0x80;
        b[66] = 0x29;
        put32(&mut b, 67, vol_id);
        b[71..82].copy_from_slice(label);
        b[82..90].copy_from_slice(b"FAT32   ");
        b[90..92].copy_from_slice(&[0xeb, 0xfe]);
        b[510..].copy_from_slice(&[0x55, 0xaa]);
        b
    }

    pub fn info(self) -> Sector {
        let mut b = [0; 512];
        put32(&mut b, 0, 0x4161_5252);
        put32(&mut b, 484, 0x6141_7272);
        put32(&mut b, 488, self.clusters - 2);
        put32(&mut b, 492, 4);
        put32(&mut b, 508, 0xaa55_0000);
        b
    }
}

/// FatLayout từ vị trí/kích thước 64 bit của plan. Đĩa MBR bị chặn ở 2 TiB nên
/// giá trị luôn nằm gọn trong 32 bit; nếu không, trả lỗi thay vì cắt cụt.
fn fat_layout(start: u64, sectors: u64) -> Result<FatLayout, &'static str> {
    let start = u32::try_from(start).map_err(|_| "Phân vùng vượt giới hạn FAT32 (2 TiB).")?;
    let sectors = u32::try_from(sectors).map_err(|_| "Phân vùng vượt giới hạn FAT32 (2 TiB).")?;
    FatLayout::new(start, sectors)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct UserPartition {
    /// u64 để bảng chỉ xem của đĩa GPT (NAS 8 TB) giữ nguyên vị trí/kích thước
    /// thật của các phân vùng vượt mốc 2 TiB; đĩa MBR vốn ≤ 2 TiB.
    pub start: u64,
    pub sectors: u64,
    pub part_type: u8,
    pub needs_format: bool,
    pub existing_fat32: bool,
    /// Hệ thống tệp nhận diện được từ boot sector ("NTFS", "exFAT"), rỗng nếu không nhận ra.
    pub fs_name: &'static str,
    pub label: [u8; 11],
    pub utf8_label: [u8; DISPLAY_LABEL_CAP],
    pub utf8_label_len: u8,
}

impl UserPartition {
    pub const fn empty() -> Self {
        Self {
            start: 0,
            sectors: 0,
            part_type: 0,
            needs_format: false,
            existing_fat32: false,
            fs_name: "",
            label: *b"           ",
            utf8_label: [0; DISPLAY_LABEL_CAP],
            utf8_label_len: 0,
        }
    }

    pub fn end(&self) -> u64 {
        self.start.saturating_add(self.sectors)
    }

    pub fn size_mib(&self) -> u64 {
        self.sectors / u64::from(SECTORS_PER_MIB)
    }

    pub fn label_text(&self) -> &str {
        if !self.needs_format && self.utf8_label_len > 0 {
            let n = (self.utf8_label_len as usize).min(self.utf8_label.len());
            if let Ok(s) = core::str::from_utf8(&self.utf8_label[..n]) {
                return s.trim();
            }
        }
        core::str::from_utf8(&self.label).unwrap_or("").trim()
    }

    pub fn is_fat32_type(&self) -> bool {
        matches!(self.part_type, 0x0b | 0x0c)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowKind {
    BootReserved { installed: bool, sectors: u32 },
    Partition { index: usize },
    /// Vị trí/số sector u64: đĩa GPT lớn (NAS 8 TB) có vùng trống vượt 2 TiB
    /// mà u32 không diễn tả được (trước đây bị cắt còn ~2 TiB khi hiển thị).
    Unallocated { start: u64, sectors: u64 },
}

#[derive(Clone, Copy)]
pub struct PartitionPlan {
    /// u64: đĩa GPT lớn hiển thị đúng tổng dung lượng (đĩa MBR bị chặn ở 2 TiB
    /// nên giá trị luôn nằm gọn trong 32 bit).
    pub disk_sectors: u64,
    pub boot_sectors: u32,
    pub boot_installed: bool,
    pub deleted_any: bool,
    pub partitions: [UserPartition; MAX_PARTITIONS],
    pub count: usize,
    /// Đĩa dùng bảng GPT: chỉ liệt kê để xem (kèm nhận diện FS/nhãn), khóa
    /// mọi thao tác ghi — Easy OS khởi động kiểu BIOS/MBR nên không cài được.
    pub gpt_readonly: bool,
}

impl PartitionPlan {
    pub const fn empty() -> Self {
        Self {
            disk_sectors: 0,
            boot_sectors: DEFAULT_BOOT_SECTORS,
            boot_installed: false,
            deleted_any: false,
            partitions: [UserPartition::empty(); MAX_PARTITIONS],
            count: 0,
            gpt_readonly: false,
        }
    }

    pub fn read_from_disk(
        disk: &mut impl BlockDevice,
        image_len: Option<usize>,
    ) -> Result<Self, &'static str> {
        let total = disk.sectors();
        // O nho hon 64 MiB khong du cho vung khoi dong + FAT32.
        if total < 131_072 {
            return Err("Ổ đĩa quá nhỏ (dưới 64 MiB) hoặc quá lớn cho bảng MBR (trên 2 TiB).");
        }
        let mut sector = [0u8; 512];
        disk.read(0, &mut sector)?;
        // Đĩa GPT (mục bảo vệ 0xEE trong MBR): liệt kê chỉ xem kèm nhận diện
        // FS/nhãn, không cho cài/sửa — bảng MBR lưu vị trí ở 32 bit nên đĩa
        // vượt 2 TiB cũng không thể cài kiểu BIOS/MBR.
        if (0..4).any(|i| sector[446 + i * 16 + 4] == 0xee) {
            return Self::read_gpt_readonly(disk, total);
        }
        // Bang phan vung MBR luu vi tri/so sector o o 32 bit, nen o toi da
        // duoc dia chi bang cac sector la 2^32 (~2 TiB). O 1 TB hoat dung
        // binh thuong; gioi han 128 GiB cu (LBA28) da bo.
        if total > u64::from(u32::MAX) {
            return Err("Ổ đĩa quá nhỏ (dưới 64 MiB) hoặc quá lớn cho bảng MBR (trên 2 TiB).");
        }
        let disk_sectors = total;

        let mut boot_installed = false;
        let mut detected_boot_end = DEFAULT_BOOT_SECTORS;
        if sector[510..512] == [0x55, 0xaa] {
            let t1 = sector[450];
            let s1 = get32(&sector, 454).unwrap_or(0);
            let n1 = get32(&sector, 458).unwrap_or(0);
            let t2 = sector[466];
            let s2 = get32(&sector, 470).unwrap_or(0);
            let n2 = get32(&sector, 474).unwrap_or(0);
            if t1 == 0x20
                && s1 == 1
                && n1 > 0
                && matches!(t2, 0x0c | 0x0e | 0xef)
                && s2 == s1.saturating_add(n1)
                && n2 > 0
            {
                let end = (s2 as u64 + n2 as u64).div_ceil(SECTORS_PER_MIB as u64) * SECTORS_PER_MIB as u64;
                if end < total {
                    boot_installed = true;
                    detected_boot_end = end as u32;
                }
            }
        }

        let boot_sectors = match image_len {
            Some(len) => boot_reserved_sectors(len)?.max(if boot_installed { detected_boot_end } else { 0 }),
            None => detected_boot_end,
        };
        if disk_sectors <= u64::from(boot_sectors) + u64::from(MIN_FAT32_SECTORS) {
            return Err("Ổ đĩa quá nhỏ cho vùng khởi động và FAT32.");
        }

        let mut plan = Self {
            disk_sectors,
            boot_sectors,
            boot_installed,
            deleted_any: false,
            partitions: [UserPartition::empty(); MAX_PARTITIONS],
            count: 0,
            gpt_readonly: false,
        };

        if sector[510..512] != [0x55, 0xaa] {
            return Ok(plan);
        }

        let first_slot = if boot_installed { 2 } else { 0 };
        let mut primary_entries = [(0u8, 0u32, 0u32); 4];
        for slot in first_slot..4 {
            let off = 446 + slot * 16;
            primary_entries[slot] = (
                sector[off + 4],
                get32(&sector, off + 8).unwrap_or(0),
                get32(&sector, off + 12).unwrap_or(0),
            );
        }
        for &(kind, start, len) in &primary_entries[first_slot..4] {
            if kind == 0 || start == 0 || len == 0 {
                continue;
            }
            if plan.count >= MAX_PARTITIONS {
                return Err("Trên 32 phân vùng: hãy dùng Trình quản lý tệp. Trình cài đặt không sửa bảng này.");
            }
            if matches!(kind, 0x05 | 0x0f) {
                let ext_base = start;
                let ext_end = start
                    .saturating_add(len)
                    .min(u32::try_from(disk_sectors).unwrap_or(u32::MAX));
                let mut cur_ebr = ext_base;
                for _ in 0..MAX_PARTITIONS {
                    if cur_ebr < 1 || cur_ebr >= ext_end || plan.count >= MAX_PARTITIONS {
                        break;
                    }
                    if disk.read(cur_ebr as u64, &mut sector).is_err()
                        || sector[510..512] != [0x55, 0xaa]
                    {
                        break;
                    }
                    let lk = sector[446 + 4];
                    let ls = get32(&sector, 446 + 8).unwrap_or(0);
                    let ln = get32(&sector, 446 + 12).unwrap_or(0);
                    let nk = sector[462 + 4];
                    let ns = get32(&sector, 462 + 8).unwrap_or(0);
                    if lk != 0 && ls > 0 && ln > 0 {
                        let abs_start = cur_ebr.saturating_add(ls);
                        plan.try_insert_discovered(
                            disk,
                            u64::from(abs_start),
                            u64::from(ln),
                            lk,
                            &mut sector,
                        );
                    }
                    if matches!(nk, 0x05 | 0x0f) && ns > 0 {
                        if plan.count >= MAX_PARTITIONS {
                            return Err("Trên 32 phân vùng: hãy dùng Trình quản lý tệp. Trình cài đặt không sửa bảng này.");
                        }
                        let next_ebr = ext_base.saturating_add(ns);
                        if next_ebr <= cur_ebr || next_ebr >= ext_end {
                            break;
                        }
                        cur_ebr = next_ebr;
                    } else {
                        break;
                    }
                }
            } else {
                plan.try_insert_discovered(disk, u64::from(start), u64::from(len), kind, &mut sector);
            }
        }
        Ok(plan)
    }

    /// Đĩa GPT: dựng plan chỉ xem từ bảng GPT (tái dùng trình đọc CRC của
    /// partitions::visit — ánh xạ GUID → loại 0x07/0x83/0xEF/0xFD...). Phân
    /// vùng giữ nguyên LBA/kích thước 64 bit: các mục vượt mốc 2 TiB (NAS 8 TB)
    /// hiển thị đúng thay vì bị bỏ/cắt; mọi thao tác ghi vẫn bị khóa.
    fn read_gpt_readonly(
        disk: &mut impl BlockDevice,
        total: u64,
    ) -> Result<Self, &'static str> {
        let mut plan = Self {
            disk_sectors: total,
            boot_sectors: 0,
            boot_installed: false,
            deleted_any: false,
            partitions: [UserPartition::empty(); MAX_PARTITIONS],
            count: 0,
            gpt_readonly: true,
        };
        let mut sector = [0u8; 512];
        crate::partitions::visit(disk, |d, p| {
            plan.try_insert_discovered(d, p.start, p.sectors, p.kind, &mut sector);
            Ok(())
        })?;
        Ok(plan)
    }

    fn try_insert_discovered(
        &mut self,
        disk: &mut impl BlockDevice,
        start: u64,
        sectors: u64,
        part_type: u8,
        buf: &mut Sector,
    ) {
        if self.count >= MAX_PARTITIONS || start == 0 || sectors == 0 {
            return;
        }
        let end = match start.checked_add(sectors) {
            Some(e) if e <= self.disk_sectors => e,
            _ => return,
        };
        for existing in &self.partitions[..self.count] {
            if start < existing.end() && end > existing.start {
                return;
            }
        }
        let mut existing_fat32 = false;
        let mut fs_name = "";
        let mut label = *b"RAW PART   ";
        let mut utf8_label = [0u8; DISPLAY_LABEL_CAP];
        let mut utf8_label_len = 0u8;
        if disk.read(start, buf).is_ok() && buf[510..512] == [0x55, 0xaa] {
            if &buf[82..90] == b"FAT32   " && get16(buf, 11) == Some(512) {
                existing_fat32 = true;
                label.copy_from_slice(&buf[71..82]);
                for b in &mut label {
                    if !b.is_ascii_graphic() && *b != b' ' {
                        *b = b' ';
                    }
                }
            } else if let Some(name) = detect_fs_name(buf) {
                // NTFS/exFAT: cột Định dạng đã hiển thị `fs_name`; cột Nhãn chỉ
                // hiển thị Volume Label thật (để trống nếu phân vùng không đặt nhãn).
                fs_name = name;
                label = *b"           ";
                if name == "NTFS" {
                    if let Some(n) = ntfs_volume_label(disk, start, &mut utf8_label) {
                        utf8_label_len = n as u8;
                    }
                }
            }
        }
        if !existing_fat32 && fs_name.is_empty() && crate::ext::probe(disk, start) {
            // ext2/3/4: sector đầu là vùng boot trống, KHÔNG có chữ ký 0x55AA,
            // nên phải dò superblock tại byte 1024 của phân vùng (sector base+2,
            // magic 0xEF53) bất chấp sector đầu; nhãn = s_volume_name 16 byte.
            fs_name = "EXT";
            label = *b"           ";
            if let Some(n) = crate::ext::volume_label(disk, start, &mut utf8_label) {
                utf8_label_len = n as u8;
            }
        }
        if !existing_fat32 && fs_name.is_empty() && crate::btrfs::probe(disk, start) {
            // Btrfs (phân vùng trần hoặc superblock Btrfs tại +64 KiB của
            // volume Synology): chỉ đọc — hiển thị đúng loại thay vì
            // "RAW PART" để Installer không gợi ý format đè lên dữ liệu.
            fs_name = "BTRFS";
            label = *b"           ";
            if let Some(n) = crate::btrfs::volume_label(disk, start, &mut utf8_label) {
                utf8_label_len = n as u8;
            }
        }
        let pos = self.partitions[..self.count]
            .iter()
            .position(|p| p.start > start)
            .unwrap_or(self.count);
        self.partitions.copy_within(pos..self.count, pos + 1);
        self.partitions[pos] = UserPartition {
            start,
            sectors,
            part_type,
            needs_format: false,
            existing_fat32,
            fs_name,
            label,
            utf8_label,
            utf8_label_len,
        };
        self.count += 1;
    }

    pub fn uses_extended(&self) -> bool {
        // Logic khe EBR 1 MiB trước phân vùng logic chỉ áp dụng cho MBR/EBR;
        // đĩa GPT chỉ xem thì không tạo hàng "vùng trống" ảo.
        !self.gpt_readonly
            && (self.count > 2
                || (self.count == 2
                    && self.partitions[1].start
                        >= self.partitions[0].end().saturating_add(u64::from(SECTORS_PER_MIB))))
    }

    pub fn has_boot_conflict(&self) -> bool {
        self.partitions[..self.count]
            .iter()
            .any(|p| p.start < u64::from(self.boot_sectors))
    }

    pub fn rows(&self, out: &mut [RowKind; MAX_ROWS]) -> usize {
        let mut len = 0;
        let mut cursor = if self.has_boot_conflict() || self.gpt_readonly {
            0
        } else {
            out[len] = RowKind::BootReserved {
                installed: self.boot_installed,
                sectors: self.boot_sectors,
            };
            len += 1;
            u64::from(self.boot_sectors)
        };

        for idx in 0..self.count {
            let p = &self.partitions[idx];
            // Logical partitions (idx >= 1 when extended container is active) keep a 1 MiB EBR header right before p.start.
            let logical_meta = if self.uses_extended() && idx >= 1 {
                u64::from(SECTORS_PER_MIB)
            } else {
                0
            };
            let gap_end = p.start.saturating_sub(logical_meta);
            if gap_end > cursor && gap_end - cursor >= u64::from(SECTORS_PER_MIB) && len < MAX_ROWS
            {
                let aligned_start =
                    cursor.div_ceil(u64::from(SECTORS_PER_MIB)) * u64::from(SECTORS_PER_MIB);
                if gap_end > aligned_start
                    && gap_end - aligned_start >= u64::from(SECTORS_PER_MIB)
                {
                    out[len] = RowKind::Unallocated {
                        start: aligned_start,
                        sectors: gap_end - aligned_start,
                    };
                    len += 1;
                }
            }
            if len < MAX_ROWS {
                out[len] = RowKind::Partition { index: idx };
                len += 1;
            }
            cursor = cursor.max(p.end());
        }

        let aligned_tail = cursor.div_ceil(u64::from(SECTORS_PER_MIB)) * u64::from(SECTORS_PER_MIB);
        if self.disk_sectors > aligned_tail
            && self.disk_sectors - aligned_tail >= u64::from(SECTORS_PER_MIB)
            && len < MAX_ROWS
        {
            out[len] = RowKind::Unallocated {
                start: aligned_tail,
                sectors: self.disk_sectors - aligned_tail,
            };
            len += 1;
        }
        len
    }

    /// Returns maximum creatable partition size in MiB inside the given Unallocated region.
    /// Toán học 64 bit (vùng trống trên đĩa GPT lớn có thể vượt 2 TiB); kết quả
    /// kẹp ở u32 vì đây là số MiB nhập qua hộp thoại tạo phân vùng.
    pub fn max_new_mib(&self, unalloc_start: u64, unalloc_sectors: u64) -> u32 {
        if self.count >= MAX_PARTITIONS {
            return 0;
        }
        let start = unalloc_start
            .max(u64::from(self.boot_sectors))
            .div_ceil(u64::from(SECTORS_PER_MIB))
            * u64::from(SECTORS_PER_MIB);
        let end = unalloc_start.saturating_add(unalloc_sectors);
        if end <= start {
            return 0;
        }
        let new_count = self.count + 1;
        let pos = self.partitions[..self.count]
            .iter()
            .position(|p| p.start >= end)
            .unwrap_or(self.count);
        let need_ebr_here = new_count >= 2 && pos >= 1;
        let prev_end = if pos == 0 {
            u64::from(self.boot_sectors)
        } else {
            self.partitions[pos - 1].end()
        };
        let extra_gap = if need_ebr_here
            && start < prev_end.saturating_add(u64::from(SECTORS_PER_MIB))
        {
            u64::from(SECTORS_PER_MIB)
        } else {
            0
        };
        let mib = end.saturating_sub(start.saturating_add(extra_gap)) / u64::from(SECTORS_PER_MIB);
        mib.min(u64::from(u32::MAX)) as u32
    }

    pub fn create_partition(
        &mut self,
        unalloc_start: u64,
        unalloc_sectors: u64,
        size_mib: u32,
    ) -> Result<usize, &'static str> {
        if self.gpt_readonly {
            return Err("Ổ GPT chỉ xem được, không tạo phân vùng trong trình cài đặt.");
        }
        if self.count >= MAX_PARTITIONS {
            return Err("Tối đa 32 phân vùng trên 1 ổ đĩa.");
        }
        if self.has_boot_conflict() {
            return Err("Hãy xóa phân vùng cũ đè lên vùng khởi động đầu đĩa trước.");
        }
        let max_mib = self.max_new_mib(unalloc_start, unalloc_sectors);
        if max_mib < MIN_FAT32_MIB {
            return Err("Vùng trống không đủ 36 MiB để tạo phân vùng FAT32.");
        }
        if size_mib < MIN_FAT32_MIB {
            return Err("Dung lượng phân vùng FAT32 tối thiểu là 36 MiB.");
        }
        let chosen_mib = size_mib.min(max_mib);
        let region_end = unalloc_start.saturating_add(unalloc_sectors);
        let pos = self.partitions[..self.count]
            .iter()
            .position(|p| p.start >= region_end)
            .unwrap_or(self.count);

        // Ensure all logical partitions (idx >= 1 when count + 1 > 2) have a 1 MiB EBR header slot before them.
        if self.count + 1 > 2 {
            // Check existing partitions that will end up at index >= 1.
            for idx in 0..self.count {
                let final_idx = if idx >= pos { idx + 1 } else { idx };
                if final_idx >= 1 {
                    let prev_end = if idx == 0 {
                        // Partition 0 shifts to final_idx == 1 because pos == 0; new partition at 0 will end <= p[0].start.
                        // Make sure new partition leaves 2048 sectors before p[0] if p[0] cannot shift.
                        continue;
                    } else {
                        self.partitions[idx - 1].end()
                    };
                    if self.partitions[idx].start
                        < prev_end.saturating_add(u64::from(SECTORS_PER_MIB))
                    {
                        if self.partitions[idx].needs_format
                            && self.partitions[idx].sectors
                                >= u64::from(MIN_FAT32_SECTORS) + u64::from(SECTORS_PER_MIB)
                        {
                            self.partitions[idx].start += u64::from(SECTORS_PER_MIB);
                            self.partitions[idx].sectors -= u64::from(SECTORS_PER_MIB);
                        } else {
                            return Err("Cần xóa và tạo lại phân vùng 2 để chia trên 2 phân vùng (MBR/EBR).");
                        }
                    }
                }
            }
        }

        let mut start = unalloc_start
            .max(u64::from(self.boot_sectors))
            .div_ceil(u64::from(SECTORS_PER_MIB))
            * u64::from(SECTORS_PER_MIB);
        let new_count = self.count + 1;
        if new_count >= 2 && pos >= 1 {
            let prev_end = self.partitions[pos - 1].end();
            if start < prev_end.saturating_add(u64::from(SECTORS_PER_MIB)) {
                start = prev_end.saturating_add(u64::from(SECTORS_PER_MIB));
            }
        }

        let mut avail_end = region_end;
        if new_count >= 2 && pos == 0 && self.count > 0 {
            let next_start = self.partitions[0].start;
            if avail_end > next_start.saturating_sub(u64::from(SECTORS_PER_MIB)) {
                if self.partitions[0].needs_format
                    && self.partitions[0].sectors
                        >= u64::from(MIN_FAT32_SECTORS) + u64::from(SECTORS_PER_MIB)
                {
                    self.partitions[0].start += u64::from(SECTORS_PER_MIB);
                    self.partitions[0].sectors -= u64::from(SECTORS_PER_MIB);
                } else {
                    avail_end = next_start.saturating_sub(u64::from(SECTORS_PER_MIB));
                }
            }
        }

        let avail_sectors = avail_end.checked_sub(start).ok_or("Không đủ không gian tạo phân vùng.")?;
        let sectors = if size_mib >= max_mib {
            (avail_sectors / u64::from(SECTORS_PER_MIB)) * u64::from(SECTORS_PER_MIB)
        } else {
            (u64::from(chosen_mib) * u64::from(SECTORS_PER_MIB)).min(avail_sectors)
        };
        fat_layout(start, sectors)?;

        self.partitions.copy_within(pos..self.count, pos + 1);
        let label = format_default_label(b"EASY PART", b"EASY PRT", pos + 1);
        self.partitions[pos] = UserPartition {
            start,
            sectors,
            part_type: 0x0c,
            needs_format: true,
            existing_fat32: false,
            fs_name: "",
            label,
            utf8_label: [0; DISPLAY_LABEL_CAP],
            utf8_label_len: 0,
        };
        self.count += 1;
        Ok(pos)
    }

    pub fn delete_partition(&mut self, index: usize) -> Result<(), &'static str> {
        if self.gpt_readonly {
            return Err("Ổ GPT chỉ xem được, không xóa phân vùng trong trình cài đặt.");
        }
        if index >= self.count {
            return Err("Phân vùng không tồn tại.");
        }
        self.partitions.copy_within(index + 1..self.count, index);
        self.count -= 1;
        self.partitions[self.count] = UserPartition::empty();
        self.deleted_any = true;
        Ok(())
    }

    pub fn format_partition(&mut self, index: usize) -> Result<(), &'static str> {
        if self.gpt_readonly {
            return Err("Ổ GPT chỉ xem được, không đánh dấu định dạng trong trình cài đặt.");
        }
        if index >= self.count {
            return Err("Phân vùng không tồn tại.");
        }
        if self.partitions[index].start < u64::from(self.boot_sectors) {
            return Err("Phân vùng nay chồng lên vùng khởi động. Hãy Xóa [D] và Tạo mới [N].");
        }
        fat_layout(self.partitions[index].start, self.partitions[index].sectors)?;
        self.partitions[index].part_type = 0x0c;
        self.partitions[index].needs_format = true;
        self.partitions[index].utf8_label_len = 0;
        if !self.partitions[index].existing_fat32 {
            self.partitions[index].label = format_default_label(b"EASY PART", b"EASY PRT", index + 1);
        }
        Ok(())
    }

    pub fn prepare_install(&mut self, selected: RowKind) -> Result<usize, &'static str> {
        if self.gpt_readonly {
            return Err("Ổ GPT chỉ xem được: Easy OS khởi động kiểu BIOS/MBR.");
        }
        if self.has_boot_conflict() {
            return Err("Có phân vùng cũ chồng lên vùng khởi động đầu đĩa. Hãy Xóa [D] trước.");
        }
        match selected {
            RowKind::BootReserved { .. } => {
                Err("Đây là vùng khởi động BIOS. Hãy chọn Phân vùng hoặc Vùng trống bên dưới.")
            }
            RowKind::Unallocated { start, sectors } => {
                let max_mib = self.max_new_mib(start, sectors);
                let idx = self.create_partition(start, sectors, max_mib)?;
                self.partitions[idx].label = *b"EASY OS    ";
                Ok(idx)
            }
            RowKind::Partition { index } => {
                if index >= self.count {
                    return Err("Phân vùng đã chọn không hợp lệ.");
                }
                let p = &mut self.partitions[index];
                if p.start < u64::from(self.boot_sectors) {
                    return Err("Phân vùng chọn nằm trong vùng khởi động đầu đĩa.");
                }
                fat_layout(p.start, p.sectors)?;
                if !p.existing_fat32 {
                    p.needs_format = true;
                }
                p.part_type = 0x0c;
                if p.needs_format {
                    p.label = *b"EASY OS    ";
                    p.utf8_label_len = 0;
                }
                Ok(index)
            }
        }
    }

    pub fn validate_for_commit(&self) -> Result<(), &'static str> {
        if self.gpt_readonly {
            return Err("Ổ GPT chỉ xem được: Easy OS khởi động kiểu BIOS/MBR.");
        }
        if self.count == 0 {
            return Err("Chưa có phân vùng nào để cài đặt.");
        }
        if self.has_boot_conflict() {
            return Err("Phân vùng chồng lên vùng khởi động BIOS.");
        }
        for i in 0..self.count {
            let p = &self.partitions[i];
            if p.sectors == 0 || p.end() > self.disk_sectors {
                return Err("Phân vùng vượt quá giới hạn ổ đĩa.");
            }
            if i > 0 && p.start < self.partitions[i - 1].end() {
                return Err("Các phân vùng bị chồng lấn nhau.");
            }
            if p.needs_format {
                fat_layout(p.start, p.sectors)?;
            }
            if self.uses_extended() && i >= 1 {
                let prev_end = self.partitions[i - 1].end();
                if p.start < prev_end.saturating_add(u64::from(SECTORS_PER_MIB)) {
                    return Err("Thiếu khoảng EBR 1 MiB cho phân vùng mở rộng.");
                }
            }
        }
        Ok(())
    }

    pub fn build_ebr(&self, index: usize) -> Sector {
        let mut ebr = [0u8; 512];
        let p = &self.partitions[index];
        write_mbr_entry(&mut ebr, 446, 0, p.part_type, SECTORS_PER_MIB, p.sectors as u32);
        if index + 1 < self.count {
            let ext_base = self.partitions[1].start - u64::from(SECTORS_PER_MIB);
            let next_p = &self.partitions[index + 1];
            let next_ebr = next_p.start - u64::from(SECTORS_PER_MIB);
            write_mbr_entry(
                &mut ebr,
                462,
                0,
                0x05,
                (next_ebr - ext_base) as u32,
                (u64::from(SECTORS_PER_MIB) + next_p.sectors) as u32,
            );
        }
        ebr[510..512].copy_from_slice(&[0x55, 0xaa]);
        ebr
    }

    pub fn build_mbr(&self, image_mbr: &[u8]) -> Sector {
        let mut mbr = [0u8; 512];
        mbr.copy_from_slice(&image_mbr[..512]);
        mbr[446] = 0;
        mbr[462] = 0x80;
        mbr[478..510].fill(0);
        if self.count >= 1 {
            let p0 = &self.partitions[0];
            write_mbr_entry(&mut mbr, 478, 0, p0.part_type, p0.start as u32, p0.sectors as u32);
        }
        if self.uses_extended() {
            let ext_base = self.partitions[1].start - u64::from(SECTORS_PER_MIB);
            let ext_end = self.partitions[self.count - 1].end();
            write_mbr_entry(&mut mbr, 494, 0, 0x0f, ext_base as u32, (ext_end - ext_base) as u32);
        } else if self.count == 2 {
            let p1 = &self.partitions[1];
            write_mbr_entry(&mut mbr, 494, 0, p1.part_type, p1.start as u32, p1.sectors as u32);
        }
        mbr[510..512].copy_from_slice(&[0x55, 0xaa]);
        mbr
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum WipeTarget {
    /// Xóa sector 0 (MBR / bảng phân vùng và bộ nạp BIOS).
    Mbr,
    /// Xóa MBR và sector boot (sector đầu) của mỗi phân vùng đã phát hiện.
    /// Nhanh, giống quick-format: dữ liệu cũ vẫn còn trong ổ, có thể khôi phục.
    Quick,
    /// Ghi 0 vào MỌI sector của ổ đĩa. Dữ liệu không thể khôi phục sau khi chạy xong.
    WholeDisk,
}

impl core::fmt::Display for WipeTarget {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            WipeTarget::Mbr => f.write_str("Mbr"),
            WipeTarget::Quick => f.write_str("Quick"),
            WipeTarget::WholeDisk => f.write_str("WholeDisk"),
        }
    }
}

/// Xóa sector 0 (MBR / bảng phân vùng và bộ nạp BIOS). Dữ liệu phân vùng còn lại
/// trên ổ nhưng ổ sẽ không thể khởi động cho đến khi tạo bảng phân vùng mới.
pub fn wipe_mbr(disk: &mut impl BlockDevice) -> Result<(), &'static str> {
    let mut buf = [0u8; 512];
    disk.write(0, &buf)?;
    disk.flush()?;
    Ok(())
}

/// Ghi 0 vào MỌI sector của ổ đĩa. Dữ liệu không thể khôi phục sau khi chạy xong.
pub fn wipe_whole_disk(disk: &mut impl BlockDevice) -> Result<(), &'static str> {
    let mut buf = [0u8; 512];
    buf.fill(0);
    let total = disk.sectors();
    for s in 0..total {
        disk.write(s as u64, &buf)?;
        if s % 128 == 0 {
            disk.flush()?;
        }
    }
    disk.flush()?;
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Phase {
    Invalidate,
    CopyBoot,
    FormatReserved(usize),
    FormatFats(usize),
    FormatRoot(usize),
    WriteEbr(usize),
    WipeTail,
    VerifyBoot,
    VerifyPartition(usize),
    VerifyEbr(usize),
    CommitMbr,
    Done,
}

impl core::fmt::Display for Phase {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Phase::Invalidate => f.write_str("Invalidate"),
            Phase::CopyBoot => f.write_str("CopyBoot"),
            Phase::FormatReserved(idx) => write!(f, "FormatReserved({})", idx),
            Phase::FormatFats(idx) => write!(f, "FormatFats({})", idx),
            Phase::FormatRoot(idx) => write!(f, "FormatRoot({})", idx),
            Phase::WriteEbr(idx) => write!(f, "WriteEbr({})", idx),
            Phase::WipeTail => f.write_str("WipeTail"),
            Phase::VerifyBoot => f.write_str("VerifyBoot"),
            Phase::VerifyPartition(idx) => write!(f, "VerifyPartition({})", idx),
            Phase::VerifyEbr(idx) => write!(f, "VerifyEbr({})", idx),
            Phase::CommitMbr => f.write_str("CommitMbr"),
            Phase::Done => f.write_str("Done"),
        }
    }
}

pub struct Job {
    pub plan: PartitionPlan,
    pub target_index: usize,
    image: &'static [u8],
    pub phase: Phase,
    pub(crate) cursor: u64,
    pub(crate) completed: u64,
    pub(crate) total: u64,
    wipe_tail: bool,
}

impl Job {
    pub fn new(
        image: &'static [u8],
        mut plan: PartitionPlan,
        target_index: usize,
    ) -> Result<Self, &'static str> {
        validate_image(image)?;
        let required_boot = boot_reserved_sectors(image.len())?;
        if plan.boot_sectors < required_boot {
            return Err("Vùng khởi động nhỏ hơn kích thước ảnh cài đặt.");
        }
        if target_index >= plan.count {
            return Err("Phân vùng cài đặt không hợp lệ.");
        }
        plan.validate_for_commit()?;

        let mut data_num = 1usize;
        for i in 0..plan.count {
            if plan.partitions[i].needs_format {
                if i == target_index {
                    plan.partitions[i].label = *b"EASY OS    ";
                } else {
                    plan.partitions[i].label =
                        format_default_label(b"EASY DATA", b"EASY DAT", data_num);
                    data_num = data_num.saturating_add(1);
                }
            }
        }

        let tail_start = plan.disk_sectors.saturating_sub(33);
        let wipe_tail = !plan.partitions[..plan.count]
            .iter()
            .any(|p| !p.needs_format && p.end() > tail_start);

        let boot_copy_sectors = image.len() as u64 / 512 - 1;
        let mut total = 1 + 2 * boot_copy_sectors + 1;
        if wipe_tail {
            total += 33;
        }
        if plan.uses_extended() {
            total += 2 * (plan.count as u64 - 1);
        }
        for i in 0..plan.count {
            if plan.partitions[i].needs_format {
                let layout = fat_layout(plan.partitions[i].start, plan.partitions[i].sectors)?;
                total += 32 + 2 * layout.fat_sectors as u64 + 2 * layout.cluster_sectors as u64 + 6;
            }
        }

        Ok(Self {
            plan,
            target_index,
            image,
            phase: Phase::Invalidate,
            cursor: 0,
            completed: 0,
            total,
            wipe_tail,
        })
    }

    pub fn percent(&self) -> usize {
        if self.phase == Phase::Done {
            100
        } else {
            (self.completed * 99 / self.total.max(1)) as usize
        }
    }

    pub fn label(&self) -> &'static str {
        match self.phase {
            Phase::Invalidate | Phase::CopyBoot => "Đang chép Easy OS và bộ nạp khởi động BIOS + UEFI...",
            Phase::FormatReserved(_) | Phase::FormatFats(_) | Phase::FormatRoot(_) => {
                "Đang định dạng nhanh phân vùng FAT32..."
            }
            Phase::WriteEbr(_) | Phase::WipeTail => "Đang cập nhật cấu trúc phân vùng...",
            Phase::VerifyBoot | Phase::VerifyPartition(_) | Phase::VerifyEbr(_) => {
                "Đang đọc kiểm tra dữ liệu trên ổ đĩa..."
            }
            Phase::CommitMbr => "Đang ghi bảng phân vùng MBR và kích hoạt khởi động...",
            Phase::Done => "Cài đặt hoàn tất! Hãy tháo ISO và khởi động lại.",
        }
    }

    fn next(&mut self, phase: Phase) {
        self.phase = phase;
        self.cursor = 0;
    }

    fn next_format_from(&self, start_idx: usize) -> Phase {
        for idx in start_idx..self.plan.count {
            if self.plan.partitions[idx].needs_format {
                return Phase::FormatReserved(idx);
            }
        }
        if self.plan.uses_extended() {
            Phase::WriteEbr(1)
        } else if self.wipe_tail {
            Phase::WipeTail
        } else {
            Phase::VerifyBoot
        }
    }

    fn next_verify_from(&self, start_idx: usize) -> Phase {
        for idx in start_idx..self.plan.count {
            if self.plan.partitions[idx].needs_format {
                return Phase::VerifyPartition(idx);
            }
        }
        if self.plan.uses_extended() {
            Phase::VerifyEbr(1)
        } else {
            Phase::CommitMbr
        }
    }

    fn part_layout(&self, idx: usize) -> Result<(FatLayout, [u8; 11], u32), &'static str> {
        let p = &self.plan.partitions[idx];
        let layout = fat_layout(p.start, p.sectors)?;
        let vol_id = 0x4541_5350u32.wrapping_add(idx as u32);
        Ok((layout, p.label, vol_id))
    }

    pub fn step(&mut self, disk: &mut impl BlockDevice) -> Result<(), &'static str> {
        if disk.sectors() != self.plan.disk_sectors {
            return Err("Dung lượng ổ đĩa đã thay đổi trong lúc ghi.");
        }
        let mut buffer = [0u8; 512];
        for _ in 0..128 {
            let c = self.cursor;
            match self.phase {
                Phase::Invalidate => {
                    disk.write(0, &buffer)?;
                    disk.flush()?;
                    crate::log_info!(
                        "[SETUP] phase=Invalidate cursor={} wiped sector 0",
                        self.cursor
                    );
                    self.next(Phase::CopyBoot);
                }
                Phase::CopyBoot => {
                    let sector = c + 1;
                    let src = &self.image[sector as usize * 512..(sector as usize + 1) * 512];
                    buffer.copy_from_slice(src);
                    disk.write(sector, &buffer)?;
                    self.cursor += 1;
                    if self.cursor + 1 >= self.image.len() as u64 / 512 {
                        // Flush vùng khởi động về ổ trước khi rời phase, tránh dữ liệu
                        // còn lunte trong write cache gây verify đọc lại lệch trên AHCI
                        // (VirtualBox SATA/AHCI nghiêm ngặt về cache coherency).
                        disk.flush()?;
                        crate::log_info!(
                            "[SETUP] CopyBoot done cursor={} image_sectors={}",
                            self.cursor,
                            self.image.len() as u64 / 512
                        );
                        let next_phase = self.next_format_from(0);
                        self.next(next_phase);
                    }
                }
                Phase::FormatReserved(idx) => {
                    let (layout, label, vol_id) = self.part_layout(idx)?;
                    buffer = match c {
                        0 | 6 => layout.boot(&label, vol_id),
                        1 | 7 => layout.info(),
                        _ => [0; 512],
                    };
                    disk.write(layout.start as u64 + c, &buffer)?;
                    self.cursor += 1;
                    if self.cursor == 32 {
                        self.next(Phase::FormatFats(idx));
                    }
                }
                Phase::FormatFats(idx) => {
                    let (layout, _, _) = self.part_layout(idx)?;
                    buffer.fill(0);
                    if c % layout.fat_sectors as u64 == 0 {
                        put32(&mut buffer, 0, 0x0fff_fff8);
                        put32(&mut buffer, 4, 0xffff_ffff);
                        put32(&mut buffer, 8, 0x0fff_ffff);
                        put32(&mut buffer, 12, 0x0fff_ffff);
                    }
                    disk.write(layout.start as u64 + 32 + c, &buffer)?;
                    self.cursor += 1;
                    if self.cursor == 2 * layout.fat_sectors as u64 {
                        self.next(Phase::FormatRoot(idx));
                    }
                }
                Phase::FormatRoot(idx) => {
                    let (layout, label, _) = self.part_layout(idx)?;
                    let readme = if idx == self.target_index {
                        SYSTEM_README
                    } else {
                        DATA_README
                    };
                    buffer.fill(0);
                    if c == 0 {
                        let now = crate::timestamp::now();
                        let (date, time) = crate::timestamp::to_fat(now);
                        let tenths = if now == 0 { 0 } else { ((now % 2) * 100) as u8 };
                        buffer[..11].copy_from_slice(&label);
                        buffer[11] = 0x08;
                        buffer[13] = tenths;
                        put16(&mut buffer, 14, time);
                        put16(&mut buffer, 16, date);
                        put16(&mut buffer, 18, date);
                        put16(&mut buffer, 22, time);
                        put16(&mut buffer, 24, date);
                        buffer[32..43].copy_from_slice(b"README  TXT");
                        buffer[32 + 11] = 0x20;
                        buffer[32 + 13] = tenths;
                        put16(&mut buffer, 32 + 14, time);
                        put16(&mut buffer, 32 + 16, date);
                        put16(&mut buffer, 32 + 18, date);
                        put16(&mut buffer, 32 + 22, time);
                        put16(&mut buffer, 32 + 24, date);
                        put16(&mut buffer, 32 + 26, 3);
                        put32(&mut buffer, 32 + 28, readme.len() as u32);
                    } else if c == layout.cluster_sectors as u64 {
                        buffer[..readme.len()].copy_from_slice(readme);
                    }
                    disk.write(layout.data_start() + c, &buffer)?;
                    self.cursor += 1;
                    if self.cursor == 2 * layout.cluster_sectors as u64 {
                        disk.flush()?;
                        crate::log_info!(
                            "[SETUP] phase=FormatRoot idx={} cursor={} done",
                            idx, self.cursor
                        );
                        let next_phase = self.next_format_from(idx + 1);
                        self.next(next_phase);
                    }
                }
                Phase::WriteEbr(idx) => {
                    let ebr = self.plan.build_ebr(idx);
                    let lba = self.plan.partitions[idx].start - u64::from(SECTORS_PER_MIB);
                    disk.write(lba, &ebr)?;
                    disk.flush()?;
                    crate::log_info!(
                        "[SETUP] phase=WriteEbr idx={} lba={} cursor={}",
                        idx, lba, self.cursor
                    );
                    if idx + 1 < self.plan.count {
                        self.next(Phase::WriteEbr(idx + 1));
                    } else if self.wipe_tail {
                        self.next(Phase::WipeTail);
                    } else {
                        self.next(Phase::VerifyBoot);
                    }
                }
                Phase::WipeTail => {
                    buffer.fill(0);
                    disk.write(self.plan.disk_sectors - 33 + c, &buffer)?;
                    self.cursor += 1;
                    if self.cursor == 33 {
                        disk.flush()?;
                        crate::log_info!(
                            "[SETUP] phase=WipeTail cursor={} disk_sectors={} done",
                            self.cursor,
                            self.plan.disk_sectors
                        );
                        self.next(Phase::VerifyBoot);
                    }
                }
                Phase::VerifyBoot => {
                    let sector = c + 1;
                    disk.read(sector, &mut buffer)?;
                    if buffer != self.image[sector as usize * 512..(sector as usize + 1) * 512] {
                        crate::log_error!(
                            "[SETUP] phase=VerifyBoot FAIL sector={} cursor={}",
                            sector, self.cursor
                        );
                        return Err("Dữ liệu vùng khởi động đọc lại không khớp.");
                    }
                    self.cursor += 1;
                    if self.cursor + 1 >= self.image.len() as u64 / 512 {
                        crate::log_info!(
                            "[SETUP] phase=VerifyBoot done cursor={}",
                            self.cursor
                        );
                        let next_phase = self.next_verify_from(0);
                        self.next(next_phase);
                    }
                }
                Phase::VerifyPartition(idx) => {
                    let (layout, label, vol_id) = self.part_layout(idx)?;
                    let (lba, expected) = match c {
                        0 => (layout.start as u64, layout.boot(&label, vol_id)),
                        1 => (layout.start as u64 + 6, layout.boot(&label, vol_id)),
                        2 => (layout.start as u64 + 1, layout.info()),
                        3 => (layout.start as u64 + 7, layout.info()),
                        _ => {
                            let mut fat = [0u8; 512];
                            put32(&mut fat, 0, 0x0fff_fff8);
                            put32(&mut fat, 4, 0xffff_ffff);
                            put32(&mut fat, 8, 0x0fff_ffff);
                            put32(&mut fat, 12, 0x0fff_ffff);
                            (
                                layout.start as u64 + 32 + (c - 4) * layout.fat_sectors as u64,
                                fat,
                            )
                        }
                    };
                    disk.read(lba, &mut buffer)?;
                    if buffer != expected {
                        crate::log_error!(
                            "[SETUP] phase=VerifyPartition idx={} c={} lba={} cursor={} FAIL",
                            idx, c, lba, self.cursor
                        );
                        return Err("Dữ liệu FAT32 đọc kiểm tra không khớp.");
                    }
                    self.cursor += 1;
                    if self.cursor == 6 {
                        crate::log_info!(
                            "[SETUP] phase=VerifyPartition idx={} done",
                            idx
                        );
                        let next_phase = self.next_verify_from(idx + 1);
                        self.next(next_phase);
                    }
                }
                Phase::VerifyEbr(idx) => {
                    let expected = self.plan.build_ebr(idx);
                    let lba = self.plan.partitions[idx].start - u64::from(SECTORS_PER_MIB);
                    disk.read(lba, &mut buffer)?;
                    if buffer != expected {
                        crate::log_error!(
                            "[SETUP] phase=VerifyEbr idx={} lba={} cursor={} FAIL",
                            idx, lba, self.cursor
                        );
                        return Err("Bảng phân vùng mở rộng EBR đọc lại không khớp.");
                    }
                    crate::log_info!(
                        "[SETUP] phase=VerifyEbr idx={} lba={} cursor={} ok",
                        idx, lba, self.cursor
                    );
                    if idx + 1 < self.plan.count {
                        self.next(Phase::VerifyEbr(idx + 1));
                    } else {
                        self.next(Phase::CommitMbr);
                    }
                }
                Phase::CommitMbr => {
                    if self.plan.deleted_any && self.plan.count > 0 {
                        let tail_ebr = (self.plan.partitions[self.plan.count - 1].end() as u64)
                            .div_ceil(SECTORS_PER_MIB as u64)
                            * SECTORS_PER_MIB as u64;
                        if tail_ebr < self.plan.disk_sectors {
                            buffer.fill(0);
                            disk.write(tail_ebr, &buffer)?;
                            crate::log_info!(
                                "[SETUP] phase=CommitMbr tail_ebr={} disk_sectors={} wiped",
                                tail_ebr, self.plan.disk_sectors
                            );
                        }
                    }
                    let expected = self.plan.build_mbr(&self.image[..512]);
                    disk.write(0, &expected)?;
                    disk.flush()?;
                    disk.read(0, &mut buffer)?;
                    if buffer != expected {
                        crate::log_error!(
                            "[SETUP] phase=CommitMbr FAIL MBR readback mismatch cursor={}",
                            self.cursor
                        );
                        return Err("MBR đọc kiểm tra lại không khớp.");
                    }
                    crate::log_info!(
                        "[SETUP] phase=CommitMbr done disk_sectors={}",
                        self.plan.disk_sectors
                    );
                    self.plan.boot_installed = true;
                    for i in 0..self.plan.count {
                        if self.plan.partitions[i].needs_format {
                            self.plan.partitions[i].needs_format = false;
                            self.plan.partitions[i].existing_fat32 = true;
                        }
                    }
                    self.next(Phase::Done);
                    return Ok(());
                }
                Phase::Done => return Ok(()),
            }
            self.completed += 1;
        }
        Ok(())
    }
}
