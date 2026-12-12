//! Đọc siêu dữ liệu Linux md (mdadm) v1.x ở chế độ chỉ-đọc — phục vụ cứu hộ
//! đĩa NAS Synology (RAID 1 / SHR): mỗi thành viên RAID 1 chứa đủ bản dữ
//! liệu, đọc được lẻ từng đĩa. Chỉ đọc, không bao giờ ghi.

use crate::block::BlockDevice;
use crate::log::LogLevel;
use crate::partitions::Partition;
use spin::Mutex;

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

pub struct Volume {
    pub start_lba: u64,
    pub sectors: u64,
    pub kind: u8,
}

fn get64(b: &[u8; 512], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

fn parse_sb(b: &[u8; 512], part: &Partition) -> Option<Result<MdCheck, &'static str>> {
    if u32::from_le_bytes(b[0..4].try_into().unwrap()) != MD_MAGIC {
        return None;
    }
    let major = u32::from_le_bytes(b[4..8].try_into().unwrap());
    if major != 1 {
        return Some(Err("md: chỉ hỗ trợ siêu khối phiên bản 1.x."));
    }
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

static SCAN_VOLUME_LOG_STATE: Mutex<Option<u64>> = Mutex::new(None);

fn scan_volume_log_dedup(start_lba: u64) -> bool {
    let mut state = SCAN_VOLUME_LOG_STATE.lock();
    if *state == Some(start_lba) {
        return false;
    }
    *state = Some(start_lba);
    true
}

pub fn scan_volume_log_reset() {
    *SCAN_VOLUME_LOG_STATE.lock() = None;
}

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
        crate::log::log_raw(LogLevel::Warn, text);
    } else {
        crate::log::log_raw(LogLevel::Info, text);
    }
}

pub fn resolve_volume(
    d: &mut impl BlockDevice,
    part: Partition,
) -> Result<Option<Volume>, &'static str> {
    match data_area(d, part)? {
        MdCheck::None => {
            if let Some(kind) = probe_volume_kind(d, part.start) {
                log_line(
                    false,
                    format_args!("[SYNO] volume trần (không md) kind={:#x} tại {}.", kind, part.start),
                );
                return Ok(Some(Volume {
                    start_lba: part.start,
                    sectors: part.sectors,
                    kind,
                }));
            }
            Ok(None)
        }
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

fn scan_volume(d: &mut impl BlockDevice, area: DataArea) -> Option<Volume> {
    // Mở rộng quét từ 2048 MiB (32768 bước 64 KiB) lên 8192 MiB (131072 bước 64 KiB)
    // để bao phủ các volume DSM nằm sau vùng hệ thống/pool đầu đĩa.
    let steps = (area.sectors / 128).min(131072);
    let end_lba = area.start_lba.checked_add(area.sectors)?;
    let mut s = [0u8; 512];
    for k in 0..steps {
        let start = area.start_lba + k * 128;
        if start.checked_add(136).map_or(true, |e| e > end_lba) {
            break;
        }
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
        let ext_magic = start
            .checked_add(10)
            .map_or(false, |e| e <= end_lba)
            && d.read(start + 2, &mut s).is_ok()
            && u16::from_le_bytes([s[56], s[57]]) == 0xEF53;
        if ext_magic && crate::ext::probe(d, start) {
            log_line(
                false,
                format_args!(
                    "[SYNO] quét thấy volume EXT tại +{} KiB vùng dữ liệu md.",
                    (start - area.start_lba) / 2
                ),
            );
            return Some(Volume {
                start_lba: start,
                sectors: end_lba - start,
                kind: 0x83,
            });
        }
    }
    if scan_volume_log_dedup(area.start_lba) {
        log_line(
            true,
            format_args!(
                "[SYNO] không tìm thấy Btrfs/EXT trong 8192 MiB đầu vùng dữ liệu md tại {} (dài {} sector).",
                area.start_lba, area.sectors
            ),
        );
    }
    None
}
