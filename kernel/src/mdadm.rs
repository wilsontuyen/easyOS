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
}

pub enum MdCheck {
    /// Không có siêu dữ liệu md tại các vị trí siêu khối chuẩn.
    None,
    /// Có md nhưng mức RAID cần nhiều đĩa (0/5/6/10) — không đọc được từ 1 đĩa.
    Unsupported { level: i32, raid_disks: u32 },
    Ok(DataArea),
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
    let level = i32::from_le_bytes(b[72..76].try_into().unwrap());
    let raid_disks = u32::from_le_bytes(b[92..96].try_into().unwrap());
    let data_offset = get64(b, 192);
    let data_size = get64(b, 200);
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
