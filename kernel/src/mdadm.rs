//! Đọc siêu dữ liệu Linux md (mdadm) v1.x ở chế độ chỉ-đọc — phục vụ cứu hộ
//! đĩa NAS Synology (RAID 1 / SHR): mỗi thành viên RAID 1 chứa đủ bản dữ
//! liệu, đọc được lẻ từng đĩa. Chỉ đọc, không bao giờ ghi.

use crate::block::BlockDevice;
use crate::partitions::Partition;

const MD_MAGIC: u32 = 0xa92b_4efc;

pub struct DataArea {
    /// LBA tuyệt đối trên đĩa nơi vùng dữ liệu md bắt đầu.
    pub start_lba: u64,
    /// Số sector (512B) của vùng dữ liệu.
    pub sectors: u64,
    /// Mức RAID của mảng (1 = RAID1/SHR, mỗi đĩa chứa đủ dữ liệu).
    pub level: i32,
    /// Số đĩa thành viên của mảng.
    pub raid_disks: u32,
}

pub enum MdCheck {
    /// Không có siêu dữ liệu md tại các vị trí siêu khối chuẩn.
    None,
    /// Có md nhưng mức RAID cần nhiều đĩa (0/5/6/10) — không đọc được từ 1 đĩa.
    Unsupported { level: i32, raid_disks: u32 },
    Ok(DataArea),
}

/// Volume hệ tệp tìm thấy bên trong phân vùng thành viên md (Synology/Linux):
/// `start_lba` là LBA tuyệt đối nơi superblock nằm tại offset chuẩn của nó
/// (Btrfs +64 KiB, EXT byte 1024) — dùng làm `start` khi mount.
pub struct Volume {
    pub start_lba: u64,
    /// Số sector (512B) của volume, từ start_lba tới cuối vùng dữ liệu md/LV.
    pub sectors: u64,
    /// Loại hệ tệp khớp bảng kind của drive_manager: 0xfd = Btrfs, 0x83 = EXT.
    pub kind: u8,
}

fn get64(b: &[u8; 512], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Phân tích một siêu khối md; None nếu magic không khớp.
fn parse_sb(b: &[u8; 512], part: &Partition) -> Option<Result<MdCheck, &'static str>> {
    if u32::from_le_bytes(b[0..4].try_into().unwrap()) != MD_MAGIC {
        return None;
    }
    let major = u32::from_le_bytes(b[4..8].try_into().unwrap());
    if major != 1 {
        return Some(Err("md: chỉ hỗ trợ siêu khối phiên bản 1.x."));
    }
    // Bố cục mdp_superblock_1 (include/uapi/linux/raid/md_p.h):
    // magic 0, major 4, set_uuid 16, ctime 64, level 72, layout 76, size 80,
    // chunksize 88, raid_disks 92, bitmap_offset 96; khối "this-device":
    // data_offset 128, data_size 136, super_offset 144; khối state: utime 192,
    // events 200. Đọc data_offset/data_size sai sẽ thấy utime/events.
    let level = i32::from_le_bytes(b[72..76].try_into().unwrap());
    let raid_disks = u32::from_le_bytes(b[92..96].try_into().unwrap());
    let data_offset = get64(b, 128);
    let data_size = get64(b, 136);
    let part_sectors = part.sectors as u64;
    if data_offset >= part_sectors {
        return Some(Err("md: offset dữ liệu vượt phân vùng."));
    }
    let remaining = part_sectors - data_offset;
    let sectors = if data_size == 0 {
        remaining
    } else if data_size <= remaining {
        data_size
    } else {
        return Some(Err("md: kích thước dữ liệu vượt phân vùng."));
    };
    if sectors == 0 {
        return Some(Err("md: vùng dữ liệu rỗng."));
    }
    if level == 1 || raid_disks <= 1 {
        // RAID 1: mỗi đĩa chứa đủ dữ liệu; 1 đĩa (SHR/Basic): dữ liệu nguyên vẹn.
        Some(Ok(MdCheck::Ok(DataArea {
            start_lba: part.start as u64 + data_offset,
            sectors,
            level,
            raid_disks,
        })))
    } else {
        Some(Ok(MdCheck::Unsupported { level, raid_disks }))
    }
}

/// Dò siêu khối md v1.x trên một phân vùng thành viên:
/// v1.2 ở +8 sector, v1.1 ở cuối trừ 8 sector, v1.0 ở sector cuối.
pub fn data_area(d: &mut impl BlockDevice, part: Partition) -> Result<MdCheck, &'static str> {
    let mut b = [0u8; 512];
    let part_sectors = part.sectors as u64;
    for offset in [
        8u64,
        part_sectors.saturating_sub(8),
        part_sectors.saturating_sub(1),
    ] {
        if offset >= part_sectors {
            continue;
        }
        d.read(part.start as u64 + offset, &mut b)?;
        if let Some(parsed) = parse_sb(&b, &part) {
            return parsed;
        }
    }
    Ok(MdCheck::None)
}

// ---- Dò volume bên trong thành viên md (chuỗi Synology) --------------------
//
// Trình cài đặt và danh sách ổ cùng dùng `resolve_volume`: phân vùng dữ liệu
// Synology (thường type 0x07/0xFD, nhìn như "RAW PART") bọc md superblock 1.2
// (+8 sector) → LVM2 tuyến tính (nếu có) → hệ tệp Btrfs/EXT. DSM cũng có cấu
// hình md TRỰC TIẾP không qua LVM (md3 cũ, volume basic): khi không đọc được
// LVM, quét bước 1 MiB trong 64 MiB đầu của vùng dữ liệu md tìm superblock
// Btrfs (+64 KiB) hoặc EXT (byte 1024).
//
// Chẩn đoán ghi vào Nhật ký hệ thống (ring RAM, xem được trong Easy OS) —
// cổng serial thường không nối máy nào khi chạy từ ISO trên máy thật.

struct LogBuf([u8; 160], usize);
impl core::fmt::Write for LogBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let b = s.as_bytes();
        let n = b.len().min(self.0.len() - self.1);
        self.0[self.1..self.1 + n].copy_from_slice(&b[..n]);
        self.1 += n;
        Ok(())
    }
}
fn log_line(warn: bool, args: core::fmt::Arguments<'_>) {
    let mut buf = LogBuf([0; 160], 0);
    let _ = core::fmt::Write::write_fmt(&mut buf, args);
    let text = core::str::from_utf8(&buf.0[..buf.1]).unwrap_or("[SYNO]");
    if warn {
        crate::log::log_warn(text);
    } else {
        crate::log::log_info(text);
    }
}

/// Dò volume hệ tệp trên một phân vùng thành viên md. Ok(None) khi không có
/// md hoặc không tìm thấy volume; Err chỉ khi đọc đĩa lỗi.
pub fn resolve_volume(
    d: &mut impl BlockDevice,
    part: Partition,
) -> Result<Option<Volume>, &'static str> {
    // Volume KHÔNG bọc md (DSM volume Basic, phân vùng Btrfs/EXT trần):
    // superblock ngay tại offset chuẩn của phân vùng — thử trước, chỉ tốn
    // 2 lần đọc mồi khi trượt.
    if let Some(kind) = probe_volume_kind(d, part.start) {
        return Ok(Some(Volume {
            start_lba: part.start,
            sectors: part.sectors,
            kind,
        }));
    }
    match data_area(d, part)? {
        MdCheck::None => Ok(None),
        MdCheck::Unsupported { level, raid_disks } => {
            log_line(
                true,
                format_args!(
                    "[SYNO] md phân vùng {}: RAID mức {} với {} đĩa chưa đọc được từ 1 đĩa.",
                    part.start, level, raid_disks
                ),
            );
            Ok(None)
        }
        MdCheck::Ok(area) => {
            log_line(
                false,
                format_args!(
                    "[SYNO] md phân vùng {}: level={} disks={} data_offset={} data_size={}",
                    part.start,
                    area.level,
                    area.raid_disks,
                    area.start_lba - part.start,
                    area.sectors
                ),
            );
            Ok(find_volume(d, area))
        }
    }
}

/// Trong vùng dữ liệu md `area`: thử LVM trước (LV tuyến tính); LV tìm thấy
/// mà không phải Btrfs/EXT, hoặc không có/lỗi LVM thì quét bước 64 KiB.
fn find_volume(d: &mut impl BlockDevice, area: DataArea) -> Option<Volume> {
    match crate::lvm::find_lv(d, area.start_lba, area.sectors) {
        Ok(Some(lv)) => match probe_volume_kind(d, lv.start_lba) {
            Some(kind) => Some(Volume {
                start_lba: lv.start_lba,
                sectors: lv.sectors,
                kind,
            }),
            None => {
                log_line(
                    true,
                    format_args!(
                        "[SYNO] LVM trả LV tại {} dài {} nhưng không phải Btrfs/EXT — quét vùng dữ liệu md.",
                        lv.start_lba, lv.sectors
                    ),
                );
                scan_volume(d, area)
            }
        },
        Ok(None) => {
            log_line(
                false,
                format_args!(
                    "[SYNO] không có nhãn LVM2 tại {} — quét vùng dữ liệu md.",
                    area.start_lba
                ),
            );
            scan_volume(d, area)
        }
        Err(e) => {
            log_line(
                true,
                format_args!("[SYNO] LVM tại {}: {} — quét vùng dữ liệu md.", area.start_lba, e),
            );
            scan_volume(d, area)
        }
    }
}

/// Nhận diện loại hệ tệp tại đầu LV: Btrfs (superblock tại +64 KiB) hay EXT
/// (superblock tại byte 1024). None khi cả hai không khớp.
fn probe_volume_kind(d: &mut impl BlockDevice, start: u64) -> Option<u8> {
    if crate::btrfs::probe(d, start) {
        log_line(false, format_args!("[SYNO] volume Btrfs tại {}.", start));
        return Some(0xfd);
    }
    if crate::ext::probe(d, start) {
        log_line(false, format_args!("[SYNO] volume EXT tại {}.", start));
        return Some(0x83);
    }
    None
}

/// Quét vùng dữ liệu md tìm superblock Btrfs/EXT: bước 64 KiB (128 sector —
/// superblock Btrfs luôn căn 64 KiB, pe_start của LVM cũng căn 64 KiB) trong
/// 2048 MiB đầu (PE của LVM Synology có thể nằm sau mốc 256 MiB trên ổ 8 TB).
/// Mỗi ứng viên chỉ đọc MỘT sector mồi (magic của superblock) rồi probe đầy
/// đủ (CRC32C trọn superblock) khi magic khớp; EXT kiểm tra ở MỌI bước 64 KiB
/// (trước đây chỉ mỗi 1 MiB → có thể bỏ lỡ EXT nằm ở offset không chia 1 MiB).
/// Quét chạy một lần rồi được cache ở tầng DriveManager — lần liệt kê sau
/// không quét lại.
fn scan_volume(d: &mut impl BlockDevice, area: DataArea) -> Option<Volume> {
    // 2048 MiB = 32768 bước 64 KiB.
    let steps = (area.sectors / 128).min(32768);
    // Biên cuối vùng dữ liệu md: mọi lần đọc mồi phải nằm trọn trong vùng —
    // superblock Btrfs 8 sector tại +128 (cần start+136 ≤ end), superblock
    // EXT 8 sector tại +2 (cần start+10 ≤ end). Thiếu biên, bước cuối của
    // vùng nhỏ có thể đọc vượt cuối phân vùng (lỗi AHCI "LBA vượt giới hạn").
    let end_lba = area.start_lba.checked_add(area.sectors)?;
    let mut s = [0u8; 512];
    for k in 0..steps {
        let start = area.start_lba + k * 128;
        if start.checked_add(136).map_or(true, |e| e > end_lba) {
            break; // hết chỗ cho một superblock Btrfs — không quét tiếp.
        }
        // Mồi Btrfs: magic `_BHRfS_M` tại byte 64 của sector +128 (đầu superblock).
        let btrfs_magic = d.read(start + 128, &mut s).is_ok() && s[64..72] == crate::btrfs::MAGIC;
        if btrfs_magic && crate::btrfs::probe(d, start) {
            log_line(
                false,
                format_args!(
                    "[SYNO] quét thấy volume Btrfs tại +{} KiB vùng dữ liệu md.",
                    (start - area.start_lba) / 2
                ),
            );
            return Some(Volume {
                start_lba: start,
                sectors: end_lba - start,
                kind: 0xfd,
            });
        }
        // Mồi EXT: magic 0xEF53 tại byte 56 của sector +2 (byte 1024 của vùng).
        // Kiểm tra ở MỌI bước 64 KiB (không chỉ mỗi 1 MiB) để không bỏ lỡ EXT
        // nằm ở offset không chia 1 MiB trong vùng dữ liệu md.
        let ext_magic = start
            .checked_add(10)
            .map_or(false, |e| e <= end_lba)
            && d.read(start + 2, &mut s).is_ok()
            && u16::from_le_bytes([s[56], s[57]]) == 0xEF53;
        if ext_magic && crate::ext::probe(d, start) {
            return Some(Volume {
                start_lba: start,
                sectors: end_lba - start,
                kind: 0x83,
            });
        }
    }
    log_line(
        true,
        format_args!(
            "[SYNO] không tìm thấy Btrfs/EXT trong 2048 MiB đầu vùng dữ liệu md tại {} (dài {} sector).",
            area.start_lba, area.sectors
        ),
    );
    None
}
