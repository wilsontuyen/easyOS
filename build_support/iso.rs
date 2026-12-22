//! Dual-boot ISO 9660 + Joliet + El Torito + Hybrid MBR writer for BIOS (GRUB4DOS) and UEFI.
//! BIOS: GRUB4DOS chainloads BIOS.IMG (El Torito BIOS + Rufus MBR/ISO mode)
//! UEFI:
//!   - Extracts files from UEFI.IMG (GPT/MBR/FAT12/16/32) and repacks them into a compact,
//!     2048-byte-cluster-aligned FAT12/FAT16 ESP image (eliminating ~33 MiB of empty FAT32 padding).
//!   - El Torito UEFI (CD/DVD & VMs) and Hybrid MBR 0xEF (Rufus DD mode) point to that compact ESP.
//!   - ISO 9660 + Joliet directory entries (/EFI/BOOT/BOOTX64.EFI, kernel, ramdisk, ...) share
//!     the exact 2048-byte block extents inside the compact ESP with zero duplicate file data.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

const BLOCK: usize = 2048;
const SECTOR_512: usize = 512;

fn both16(data: &mut [u8], offset: usize, value: u16) {
    data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
    data[offset + 2..offset + 4].copy_from_slice(&value.to_be_bytes());
}

fn both32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
    data[offset + 4..offset + 8].copy_from_slice(&value.to_be_bytes());
}

fn descriptor(data: &mut [u8], kind: u8) {
    data[0] = kind;
    data[1..6].copy_from_slice(b"CD001");
    data[6] = 1;
}

fn field(data: &mut [u8], offset: usize, len: usize, value: &[u8]) {
    data[offset..offset + len].fill(b' ');
    let copy_len = value.len().min(len);
    data[offset..offset + copy_len].copy_from_slice(&value[..copy_len]);
}

fn field_utf16be(data: &mut [u8], offset: usize, len: usize, value: &str) {
    let pairs = len / 2;
    for i in 0..pairs {
        data[offset + i * 2] = 0x00;
        data[offset + i * 2 + 1] = b' ';
    }
    if len % 2 == 1 {
        data[offset + len - 1] = 0x00;
    }
    for (i, unit) in value.encode_utf16().take(pairs).enumerate() {
        data[offset + i * 2..offset + i * 2 + 2].copy_from_slice(&unit.to_be_bytes());
    }
}

fn record(name: &[u8], extent: u32, len: u32, directory: bool) -> Vec<u8> {
    let size = 33 + name.len() + usize::from(name.len() % 2 == 0);
    let mut data = vec![0; size];
    data[0] = size as u8;
    both32(&mut data, 2, extent);
    both32(&mut data, 10, len);
    // Reproducible ISO timestamps: 1970-01-01 00:00 UTC.
    data[18..25].copy_from_slice(&[70, 1, 1, 0, 0, 0, 0]);
    data[25] = if directory { 2 } else { 0 };
    both16(&mut data, 28, 1);
    data[32] = name.len() as u8;
    data[33..33 + name.len()].copy_from_slice(name);
    data
}

// ============================================================================
// ESP Extraction (GPT / MBR / Raw FAT12/16/32) & FAT Directory Tree Reader
// ============================================================================

fn is_fat_bpb(buf: &[u8]) -> bool {
    if buf.len() < SECTOR_512 || buf[510] != 0x55 || buf[511] != 0xAA {
        return false;
    }
    let bps = u16::from_le_bytes([buf[11], buf[12]]) as usize;
    if !(SECTOR_512..=4096).contains(&bps) || !bps.is_power_of_two() {
        return false;
    }
    let spc = buf[13] as usize;
    if spc == 0 || !spc.is_power_of_two() {
        return false;
    }
    let reserved = u16::from_le_bytes([buf[14], buf[15]]) as usize;
    if reserved == 0 {
        return false;
    }
    let num_fats = buf[16] as usize;
    if num_fats == 0 || num_fats > 2 {
        return false;
    }
    let tot16 = u16::from_le_bytes([buf[19], buf[20]]) as u32;
    let tot32 = u32::from_le_bytes([buf[32], buf[33], buf[34], buf[35]]);
    if tot16 == 0 && tot32 == 0 {
        return false;
    }
    let fat16 = u16::from_le_bytes([buf[22], buf[23]]) as u32;
    let fat32 = u32::from_le_bytes([buf[36], buf[37], buf[38], buf[39]]);
    if fat16 == 0 && fat32 == 0 {
        return false;
    }
    let has_jump = buf[0] == 0xEB || buf[0] == 0xE9;
    let has_fat_label = &buf[54..57] == b"FAT" || &buf[82..85] == b"FAT";
    has_jump || has_fat_label
}

fn extract_gpt_esp(data: &[u8]) -> Option<&[u8]> {
    if data.len() < 1024 || &data[512..520] != b"EFI PART" {
        return None;
    }
    let entries_lba = u64::from_le_bytes(data[512 + 72..512 + 80].try_into().ok()?);
    let num_entries = u32::from_le_bytes(data[512 + 80..512 + 84].try_into().ok()?) as usize;
    let entry_size = u32::from_le_bytes(data[512 + 84..512 + 88].try_into().ok()?) as usize;
    if entry_size < 128 || num_entries == 0 {
        return None;
    }
    // EFI System Partition GUID: C12A7328-F81F-11D2-BA4B-00A0C93EC93B
    const ESP_GUID: [u8; 16] = [
        0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E, 0xC9,
        0x3B,
    ];
    let entries_base = usize::try_from(entries_lba).ok()?.checked_mul(SECTOR_512)?;
    let mut fallback: Option<&[u8]> = None;

    for i in 0..num_entries.min(1024) {
        let off = entries_base.checked_add(i.checked_mul(entry_size)?)?;
        let Some(entry) = data.get(off..off + 128) else {
            break;
        };
        let type_guid = &entry[0..16];
        if type_guid.iter().all(|&b| b == 0) {
            continue;
        }
        let first_lba = u64::from_le_bytes(entry[32..40].try_into().ok()?);
        let last_lba = u64::from_le_bytes(entry[40..48].try_into().ok()?);
        if first_lba == 0 || last_lba < first_lba {
            continue;
        }
        let Some(start) = usize::try_from(first_lba)
            .ok()
            .and_then(|l| l.checked_mul(SECTOR_512))
        else {
            continue;
        };
        let Some(end_raw) = last_lba
            .checked_add(1)
            .and_then(|l| usize::try_from(l).ok())
            .and_then(|l| l.checked_mul(SECTOR_512))
        else {
            continue;
        };
        let end = end_raw.min(data.len());
        if start >= end {
            continue;
        }
        let slice = &data[start..end];
        if !is_fat_bpb(slice) {
            continue;
        }
        if type_guid == ESP_GUID {
            return Some(slice);
        }
        if fallback.is_none() {
            fallback = Some(slice);
        }
    }
    fallback
}

fn extract_mbr_esp(data: &[u8]) -> Option<&[u8]> {
    if data.len() < SECTOR_512 || data[510] != 0x55 || data[511] != 0xAA {
        return None;
    }
    let mut fallback: Option<&[u8]> = None;
    for i in 0..4 {
        let off = 446 + i * 16;
        let ptype = data[off + 4];
        if ptype == 0x00 || ptype == 0xEE {
            continue;
        }
        let start_lba = u32::from_le_bytes(data[off + 8..off + 12].try_into().ok()?) as usize;
        let count = u32::from_le_bytes(data[off + 12..off + 16].try_into().ok()?) as usize;
        if start_lba == 0 || count == 0 {
            continue;
        }
        let Some(start) = start_lba.checked_mul(SECTOR_512) else {
            continue;
        };
        let Some(end) = count
            .checked_mul(SECTOR_512)
            .and_then(|len| start.checked_add(len))
            .map(|e| e.min(data.len()))
        else {
            continue;
        };
        if start >= end {
            continue;
        }
        let slice = &data[start..end];
        if !is_fat_bpb(slice) {
            continue;
        }
        if ptype == 0xEF {
            return Some(slice);
        }
        if matches!(ptype, 0x01 | 0x04 | 0x06 | 0x0B | 0x0C | 0x0E) && fallback.is_none() {
            fallback = Some(slice);
        }
    }
    fallback
}

fn extract_esp_image(data: &[u8]) -> &[u8] {
    if let Some(esp) = extract_gpt_esp(data) {
        return esp;
    }
    if is_fat_bpb(data) {
        return data;
    }
    if let Some(esp) = extract_mbr_esp(data) {
        return esp;
    }
    data
}

enum FatNode {
    File { name: String, data: Vec<u8> },
    Dir { name: String, children: Vec<FatNode> },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FatKind {
    Fat12,
    Fat16,
    Fat32,
}

struct FatFs<'a> {
    img: &'a [u8],
    kind: FatKind,
    bytes_per_sector: usize,
    sectors_per_cluster: usize,
    reserved_sectors: usize,
    root_dir_start_sector: usize,
    root_dir_sectors: usize,
    first_data_sector: usize,
    cluster_count: usize,
    root_cluster: u32,
}

impl<'a> FatFs<'a> {
    fn parse(img: &'a [u8]) -> Option<Self> {
        if !is_fat_bpb(img) {
            return None;
        }
        let bytes_per_sector = u16::from_le_bytes([img[11], img[12]]) as usize;
        let sectors_per_cluster = img[13] as usize;
        let reserved_sectors = u16::from_le_bytes([img[14], img[15]]) as usize;
        let num_fats = img[16] as usize;
        let root_entry_count = u16::from_le_bytes([img[17], img[18]]) as usize;
        let tot16 = u16::from_le_bytes([img[19], img[20]]) as u32;
        let tot32 = u32::from_le_bytes([img[32], img[33], img[34], img[35]]);
        let total_sectors = (if tot16 != 0 { tot16 } else { tot32 }) as usize;
        let fat16 = u16::from_le_bytes([img[22], img[23]]) as u32;
        let fat32 = u32::from_le_bytes([img[36], img[37], img[38], img[39]]);
        let fat_size_sectors = (if fat16 != 0 { fat16 } else { fat32 }) as usize;

        let root_dir_sectors = (root_entry_count * 32).div_ceil(bytes_per_sector);
        let root_dir_start_sector =
            reserved_sectors.checked_add(num_fats.checked_mul(fat_size_sectors)?)?;
        let first_data_sector = root_dir_start_sector.checked_add(root_dir_sectors)?;
        if total_sectors <= first_data_sector {
            return None;
        }
        let data_sectors = total_sectors - first_data_sector;
        let cluster_count = data_sectors / sectors_per_cluster;
        if cluster_count == 0 {
            return None;
        }

        let kind = if fat16 == 0 && root_entry_count == 0 {
            FatKind::Fat32
        } else if cluster_count < 4085 {
            FatKind::Fat12
        } else if cluster_count < 65525 {
            FatKind::Fat16
        } else {
            FatKind::Fat32
        };

        let root_cluster = if kind == FatKind::Fat32 {
            u32::from_le_bytes([img[44], img[45], img[46], img[47]])
        } else {
            0
        };

        Some(Self {
            img,
            kind,
            bytes_per_sector,
            sectors_per_cluster,
            reserved_sectors,
            root_dir_start_sector,
            root_dir_sectors,
            first_data_sector,
            cluster_count,
            root_cluster,
        })
    }

    fn next_cluster(&self, cluster: u32) -> Option<u32> {
        let fat_base = self.reserved_sectors * self.bytes_per_sector;
        match self.kind {
            FatKind::Fat12 => {
                let off = fat_base + (cluster as usize) + (cluster as usize) / 2;
                let raw = u16::from_le_bytes([*self.img.get(off)?, *self.img.get(off + 1)?]);
                let next = if cluster & 1 != 0 {
                    raw >> 4
                } else {
                    raw & 0x0FFF
                } as u32;
                if next >= 0x0FF8 || next < 2 {
                    None
                } else {
                    Some(next)
                }
            }
            FatKind::Fat16 => {
                let off = fat_base + (cluster as usize) * 2;
                let next = u16::from_le_bytes([*self.img.get(off)?, *self.img.get(off + 1)?]) as u32;
                if next >= 0xFFF8 || next < 2 {
                    None
                } else {
                    Some(next)
                }
            }
            FatKind::Fat32 => {
                let off = fat_base + (cluster as usize) * 4;
                let raw = u32::from_le_bytes([
                    *self.img.get(off)?,
                    *self.img.get(off + 1)?,
                    *self.img.get(off + 2)?,
                    *self.img.get(off + 3)?,
                ]);
                let next = raw & 0x0FFF_FFFF;
                if next >= 0x0FFF_FFF8 || next < 2 {
                    None
                } else {
                    Some(next)
                }
            }
        }
    }

    fn read_chain(&self, start_cluster: u32, max_bytes: Option<usize>) -> Vec<u8> {
        if start_cluster < 2 || max_bytes == Some(0) {
            return Vec::new();
        }
        let cluster_bytes = self.sectors_per_cluster * self.bytes_per_sector;
        let mut out = Vec::new();
        let mut current = Some(start_cluster);
        let max_steps = self.cluster_count.saturating_add(2);
        let mut steps = 0usize;

        while let Some(c) = current {
            if steps >= max_steps {
                break;
            }
            steps += 1;
            let sector = self.first_data_sector + (c as usize - 2) * self.sectors_per_cluster;
            let start = sector.saturating_mul(self.bytes_per_sector);
            let end = start.saturating_add(cluster_bytes).min(self.img.len());
            if start >= end {
                break;
            }
            out.extend_from_slice(&self.img[start..end]);
            if let Some(limit) = max_bytes {
                if out.len() >= limit {
                    out.truncate(limit);
                    break;
                }
            }
            current = self.next_cluster(c);
        }
        if let Some(limit) = max_bytes {
            out.truncate(limit);
        }
        out
    }

    fn read_root(&self) -> Vec<FatNode> {
        if self.kind == FatKind::Fat32 {
            let raw = self.read_chain(self.root_cluster, None);
            self.read_dir_bytes(&raw, 0)
        } else {
            let start = self.root_dir_start_sector * self.bytes_per_sector;
            let end = (start + self.root_dir_sectors * self.bytes_per_sector).min(self.img.len());
            if start >= end {
                return Vec::new();
            }
            self.read_dir_bytes(&self.img[start..end], 0)
        }
    }

    fn read_dir_bytes(&self, raw: &[u8], depth: usize) -> Vec<FatNode> {
        if depth > 32 {
            return Vec::new();
        }
        let mut nodes = Vec::new();
        let mut lfn_parts: Vec<(u8, u8, [u16; 13])> = Vec::new();

        for entry in raw.chunks_exact(32) {
            if entry[0] == 0x00 {
                break;
            }
            if entry[0] == 0xE5 {
                lfn_parts.clear();
                continue;
            }
            let attr = entry[11];
            if attr == 0x0F {
                let seq = entry[0];
                if seq & 0x40 != 0 {
                    lfn_parts.clear();
                }
                let order = seq & 0x1F;
                let checksum = entry[13];
                let mut chars = [0u16; 13];
                for i in 0..5 {
                    chars[i] = u16::from_le_bytes([entry[1 + i * 2], entry[2 + i * 2]]);
                }
                for i in 0..6 {
                    chars[5 + i] = u16::from_le_bytes([entry[14 + i * 2], entry[15 + i * 2]]);
                }
                for i in 0..2 {
                    chars[11 + i] = u16::from_le_bytes([entry[28 + i * 2], entry[29 + i * 2]]);
                }
                lfn_parts.push((order, checksum, chars));
                continue;
            }
            if attr & 0x08 != 0 {
                lfn_parts.clear();
                continue;
            }

            let short_checksum = entry[0..11]
                .iter()
                .fold(0u8, |acc, &b| acc.rotate_right(1).wrapping_add(b));

            let name = if !lfn_parts.is_empty()
                && lfn_parts.iter().all(|&(_, cs, _)| cs == short_checksum)
            {
                lfn_parts.sort_by_key(|&(order, _, _)| order);
                let mut units = Vec::new();
                'outer: for &(_, _, chunk) in &lfn_parts {
                    for u in chunk {
                        if u == 0x0000 || u == 0xFFFF {
                            break 'outer;
                        }
                        units.push(u);
                    }
                }
                String::from_utf16_lossy(&units)
            } else {
                parse_short_name(entry)
            };
            lfn_parts.clear();

            if name.is_empty() || name == "." || name == ".." {
                continue;
            }

            let cluster_hi = if self.kind == FatKind::Fat32 {
                u16::from_le_bytes([entry[20], entry[21]]) as u32
            } else {
                0
            };
            let cluster_lo = u16::from_le_bytes([entry[26], entry[27]]) as u32;
            let first_cluster = (cluster_hi << 16) | cluster_lo;
            let file_size = u32::from_le_bytes([entry[28], entry[29], entry[30], entry[31]]) as usize;

            if attr & 0x10 != 0 {
                let dir_data = self.read_chain(first_cluster, None);
                let children = self.read_dir_bytes(&dir_data, depth + 1);
                nodes.push(FatNode::Dir { name, children });
            } else {
                let data = self.read_chain(first_cluster, Some(file_size));
                nodes.push(FatNode::File { name, data });
            }
        }
        nodes
    }
}

fn parse_short_name(entry: &[u8]) -> String {
    let mut base_bytes = entry[0..8].to_vec();
    if base_bytes[0] == 0x05 {
        base_bytes[0] = 0xE5;
    }
    while base_bytes.last() == Some(&b' ') {
        base_bytes.pop();
    }
    let mut ext_bytes = entry[8..11].to_vec();
    while ext_bytes.last() == Some(&b' ') {
        ext_bytes.pop();
    }
    let nt_res = entry[12];
    let mut base = String::from_utf8_lossy(&base_bytes).into_owned();
    let mut ext = String::from_utf8_lossy(&ext_bytes).into_owned();
    if nt_res & 0x08 != 0 {
        base.make_ascii_lowercase();
    }
    if nt_res & 0x10 != 0 {
        ext.make_ascii_lowercase();
    }
    if ext.is_empty() {
        base
    } else {
        format!("{base}.{ext}")
    }
}

// ============================================================================
// Compact FAT12/FAT16 ESP Builder (2048-byte aligned contiguous clusters)
// ============================================================================

struct PackedEspFile {
    path: Vec<String>,
    block_offset: u32, // Offset in 2048-byte blocks from start of compact ESP image
    size: u32,
}

struct CompactEsp {
    image: Vec<u8>,
    files: Vec<PackedEspFile>,
}

fn is_valid_fat_short_char(c: char) -> bool {
    c.is_ascii_uppercase()
        || c.is_ascii_digit()
        || matches!(
            c,
            '$' | '%' | '\'' | '-' | '_' | '@' | '~' | '`' | '!' | '(' | ')' | '{' | '}' | '^' | '#' | '&'
        )
}

/// Kiểm tra xem `name` có phải là tên FAT 8.3 hợp lệ (không phân biệt hoa/thường):
/// base ≤ 8 ký tự, ext ≤ 3 ký tự, không chứa dấu chấm thừa, mọi ký tự khi viết
/// hoa đều nằm trong tập hợp hợp lệ.
fn is_valid_fat_83(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." {
        return false;
    }
    let (base, ext) = match name.rsplit_once('.') {
        Some((b, e)) => {
            if b.is_empty() || e.is_empty() || b.contains('.') {
                return false;
            }
            (b, e)
        }
        None => (name, ""),
    };
    if base.len() > 8 || ext.len() > 3 {
        return false;
    }
    base.chars().all(|c| is_valid_fat_short_char(c.to_ascii_uppercase()))
        && ext.chars().all(|c| is_valid_fat_short_char(c.to_ascii_uppercase()))
}

fn make_fat_83_name(name: &str, used: &mut HashSet<[u8; 11]>) -> ([u8; 11], bool) {
    // Kiểm tra tên 8.3 không phân biệt hoa/thường. Nếu hợp lệ và chưa trùng,
    // giữ tên viết hoa sạch, đặt needs_lfn nếu tên gốc có chữ thường để các
    // bộ đọc LFN (UEFI/Stage 4) nhìn thấy tên đầy đủ, đồng thời bộ đọc 8.3
    // thuần (BIOS stage-2) vẫn tìm được qua tên ngắn viết hoa.
    if is_valid_fat_83(name) {
        let (base, ext) = match name.rsplit_once('.') {
            Some((b, e)) => (b.to_ascii_uppercase(), e.to_ascii_uppercase()),
            None => (name.to_ascii_uppercase(), String::new()),
        };
        let mut buf = [b' '; 11];
        buf[..base.len()].copy_from_slice(base.as_bytes());
        if !ext.is_empty() {
            buf[8..8 + ext.len()].copy_from_slice(ext.as_bytes());
        }
        let needs_lfn = name.chars().any(|c| c.is_ascii_lowercase());
        if used.insert(buf) {
            return (buf, needs_lfn);
        }
    }

    let (base_raw, ext_raw) = match name.rsplit_once('.') {
        Some((b, e)) if !b.is_empty() => (b, e),
        _ => (name, ""),
    };
    let clean = |s: &str| -> Vec<u8> {
        s.chars()
            .filter(|&c| c != ' ' && c != '.')
            .map(|c| {
                let u = c.to_ascii_uppercase();
                if is_valid_fat_short_char(u) {
                    u as u8
                } else {
                    b'_'
                }
            })
            .collect()
    };
    let mut base = clean(base_raw);
    if base.is_empty() {
        base.push(b'_');
    }
    let mut ext = clean(ext_raw);
    ext.truncate(3);

    for n in 1u32..9999 {
        let tilde = format!("~{n}");
        let keep = 8usize.saturating_sub(tilde.len()).max(1);
        let mut short = [b' '; 11];
        let b_len = base.len().min(keep);
        short[..b_len].copy_from_slice(&base[..b_len]);
        short[b_len..b_len + tilde.len()].copy_from_slice(tilde.as_bytes());
        short[8..8 + ext.len()].copy_from_slice(&ext);
        if used.insert(short) {
            return (short, true);
        }
    }
    let fallback = *b"FILE~999   ";
    used.insert(fallback);
    (fallback, true)
}

fn push_fat_dir_entry(
    dir_buf: &mut Vec<u8>,
    name: &str,
    attr: u8,
    first_cluster: u16,
    file_size: u32,
    used_83: &mut HashSet<[u8; 11]>,
) {
    let (short, needs_lfn) = make_fat_83_name(name, used_83);
    if needs_lfn {
        let checksum = short
            .iter()
            .fold(0u8, |acc, &b| acc.rotate_right(1).wrapping_add(b));
        let units: Vec<u16> = name.encode_utf16().collect();
        let num_lfn = units.len().div_ceil(13).max(1);
        for seq_idx in (0..num_lfn).rev() {
            let mut slot = [0u8; 32];
            let order = (seq_idx + 1) as u8;
            slot[0] = if seq_idx + 1 == num_lfn {
                order | 0x40
            } else {
                order
            };
            slot[11] = 0x0F;
            slot[13] = checksum;

            let start = seq_idx * 13;
            let mut chunk = [0xFFFFu16; 13];
            for j in 0..13 {
                if start + j < units.len() {
                    chunk[j] = units[start + j];
                } else if start + j == units.len() {
                    chunk[j] = 0x0000;
                }
            }
            for j in 0..5 {
                slot[1 + j * 2..3 + j * 2].copy_from_slice(&chunk[j].to_le_bytes());
            }
            for j in 0..6 {
                slot[14 + j * 2..16 + j * 2].copy_from_slice(&chunk[5 + j].to_le_bytes());
            }
            for j in 0..2 {
                slot[28 + j * 2..30 + j * 2].copy_from_slice(&chunk[11 + j].to_le_bytes());
            }
            dir_buf.extend_from_slice(&slot);
        }
    }

    let mut entry = [0u8; 32];
    entry[0..11].copy_from_slice(&short);
    entry[11] = attr;
    entry[26..28].copy_from_slice(&first_cluster.to_le_bytes());
    entry[28..32].copy_from_slice(&file_size.to_le_bytes());
    dir_buf.extend_from_slice(&entry);
}

fn dot_dir_entry(label: &[u8; 11], cluster: u16) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[0..11].copy_from_slice(label);
    e[11] = 0x10;
    e[26..28].copy_from_slice(&cluster.to_le_bytes());
    e
}

/// Đóng gói lại cây file ESP thành ảnh FAT12 hoặc FAT16 siêu gọn, với mọi cluster
/// căn lề bội số của 2048 byte (`BLOCK`) để ISO 9660/Joliet dùng chung trực tiếp.
fn build_compact_fat_esp(nodes: &[FatNode], min_clusters: usize) -> Option<CompactEsp> {
    if nodes.is_empty() {
        return None;
    }

    // Tinh tong dung luong file de chon sectors_per_cluster (boi so cua 4 = 2048B)
    fn sum_bytes(nodes: &[FatNode]) -> usize {
        nodes
            .iter()
            .map(|n| match n {
                FatNode::File { data, .. } => data.len().div_ceil(BLOCK) * BLOCK + BLOCK,
                FatNode::Dir { children, .. } => BLOCK + sum_bytes(children),
            })
            .sum()
    }
    let est_bytes = sum_bytes(nodes);
    let mut sectors_per_cluster = 4usize; // 4 * 512 = 2048 bytes = 1 ISO block
    while sectors_per_cluster < 64
        && est_bytes / (sectors_per_cluster * SECTOR_512) > 60_000
    {
        sectors_per_cluster *= 2;
    }
    let cluster_bytes = sectors_per_cluster * SECTOR_512;
    let blocks_per_cluster = (cluster_bytes / BLOCK) as u32;

    // Thu thap danh sach cac item can cap phat cluster lien tuc:
    // Item 0..N: moi thu muc con (serialized directory bytes) va moi file.
    struct AllocItem<'a> {
        path: Vec<String>,
        is_dir: bool,
        file_data: Option<&'a [u8]>,
        dir_bytes: Vec<u8>,
        first_cluster: u16,
        cluster_count: u16,
    }

    let mut items: Vec<AllocItem<'_>> = Vec::new();

    fn collect_dir<'a>(
        nodes: &'a [FatNode],
        prefix: &[String],
        parent_cluster: u16,
        cluster_bytes: usize,
        items: &mut Vec<AllocItem<'a>>,
    ) -> Vec<u8> {
        let mut dir_buf = Vec::new();
        let mut used_83 = HashSet::new();

        for node in nodes {
            match node {
                FatNode::Dir { name, children } => {
                    let mut child_path = prefix.to_vec();
                    child_path.push(name.clone());
                    let placeholder_idx = items.len();
                    items.push(AllocItem {
                        path: child_path.clone(),
                        is_dir: true,
                        file_data: None,
                        dir_bytes: Vec::new(),
                        first_cluster: 0,
                        cluster_count: 1,
                    });

                    // Tam thoi chua biet `my_cluster`, se cap nhat "." va ".." sau khi phan bo cluster
                    let mut sub_bytes = Vec::new();
                    sub_bytes.extend_from_slice(&dot_dir_entry(b".          ", 0));
                    sub_bytes.extend_from_slice(&dot_dir_entry(b"..         ", parent_cluster));
                    let inner =
                        collect_dir(children, &child_path, 0, cluster_bytes, items);
                    sub_bytes.extend_from_slice(&inner);

                    let c_cnt = sub_bytes.len().div_ceil(cluster_bytes).max(1) as u16;
                    items[placeholder_idx].dir_bytes = sub_bytes;
                    items[placeholder_idx].cluster_count = c_cnt;

                    push_fat_dir_entry(
                        &mut dir_buf,
                        name,
                        0x10,
                        placeholder_idx as u16, // tam luu item_idx, se thay bang first_cluster
                        0,
                        &mut used_83,
                    );
                }
                FatNode::File { name, data } => {
                    let mut file_path = prefix.to_vec();
                    file_path.push(name.clone());
                    let item_idx = items.len();
                    let c_cnt = if data.is_empty() {
                        0u16
                    } else {
                        data.len().div_ceil(cluster_bytes).max(1) as u16
                    };
                    items.push(AllocItem {
                        path: file_path,
                        is_dir: false,
                        file_data: Some(data.as_slice()),
                        dir_bytes: Vec::new(),
                        first_cluster: 0,
                        cluster_count: c_cnt,
                    });
                    push_fat_dir_entry(
                        &mut dir_buf,
                        name,
                        0x20,
                        item_idx as u16,
                        data.len() as u32,
                        &mut used_83,
                    );
                }
            }
        }
        dir_buf
    }

    let mut root_dir_bytes = collect_dir(nodes, &[], 0, cluster_bytes, &mut items);

    // Phan bo cluster lien tuc bat dau tu cluster 2
    let mut next_cluster = 2u32;
    for item in &mut items {
        if item.cluster_count == 0 {
            item.first_cluster = 0;
        } else {
            item.first_cluster = u16::try_from(next_cluster).ok()?;
            next_cluster = next_cluster.checked_add(item.cluster_count as u32)?;
        }
    }

    // Sua lai truong first_cluster trong root_dir_bytes va tung subdir
    fn patch_dir_clusters(dir_bytes: &mut [u8], items: &[AllocItem<'_>], self_cluster: Option<u16>) {
        for entry in dir_bytes.chunks_exact_mut(32) {
            if entry[0] == 0x00 {
                break;
            }
            if entry[11] == 0x0F || entry[0] == 0xE5 {
                continue;
            }
            if &entry[0..11] == b".          " {
                if let Some(sc) = self_cluster {
                    entry[26..28].copy_from_slice(&sc.to_le_bytes());
                }
                continue;
            }
            if &entry[0..11] == b"..         " {
                continue;
            }
            let item_idx = u16::from_le_bytes([entry[26], entry[27]]) as usize;
            if let Some(it) = items.get(item_idx) {
                entry[26..28].copy_from_slice(&it.first_cluster.to_le_bytes());
            }
        }
    }

    patch_dir_clusters(&mut root_dir_bytes, &items, None);
    let item_clusters: Vec<u16> = items.iter().map(|it| it.first_cluster).collect();

    // Collect all directory indices first to avoid borrow conflicts
    let dir_indices: Vec<usize> = items.iter().enumerate().filter_map(|(i, it)| if it.is_dir { Some(i) } else { None }).collect();

    for idx in dir_indices {
        let sc = item_clusters[idx];
        // Cap nhat ".." cho cac thu muc con truc tiep trong item nay
        let mut snapshot: Vec<(usize, u16)> = Vec::new();
        {
            let item = &items[idx];
            for entry in item.dir_bytes.chunks_exact(32) {
                if entry[0] == 0x00 {
                    break;
                }
                if entry[11] == 0x10 && &entry[0..11] != b".          " && &entry[0..11] != b"..         " {
                    let child_idx = u16::from_le_bytes([entry[26], entry[27]]) as usize;
                    snapshot.push((child_idx, sc));
                }
            }
        }
        // Patch entries cua thu muc nay
        {
            let item = &mut items[idx];
            for entry in item.dir_bytes.chunks_exact_mut(32) {
                if entry[0] == 0x00 {
                    break;
                }
                if entry[11] == 0x0F || entry[0] == 0xE5 {
                    continue;
                }
                if &entry[0..11] == b".          " {
                    entry[26..28].copy_from_slice(&sc.to_le_bytes());
                    continue;
                }
                if &entry[0..11] == b"..         " {
                    continue;
                }
                let child_idx = u16::from_le_bytes([entry[26], entry[27]]) as usize;
                if let Some(&c_clus) = item_clusters.get(child_idx) {
                    entry[26..28].copy_from_slice(&c_clus.to_le_bytes());
                }
            }
        }
        for (child_idx, parent_c) in snapshot {
            if let Some(child_item) = items.get_mut(child_idx) {
                for entry in child_item.dir_bytes.chunks_exact_mut(32) {
                    if &entry[0..11] == b"..         " {
                        entry[26..28].copy_from_slice(&parent_c.to_le_bytes());
                        break;
                    }
                }
            }
        }
    }

    let data_clusters = (next_cluster - 2).max(min_clusters as u32) as usize;
    if data_clusters > 65524 {
        return None;
    }
    let is_fat16 = data_clusters >= 4085;
    let raw_fat_bytes = if is_fat16 {
        (data_clusters + 2) * 2
    } else {
        ((data_clusters + 2) * 3).div_ceil(2)
    };
    // Lam tron fat_size_sectors thanh boi so cua 4 de data region luon can le 2048 byte
    let fat_size_sectors = raw_fat_bytes.div_ceil(SECTOR_512).div_ceil(4) * 4;
    let reserved_sectors = 4usize; // 2048 bytes
    let num_fats = 2usize;
    let root_entry_count = 512usize; // 32 sectors = 16384 bytes (boi so cua 2048B)
    let root_dir_sectors = (root_entry_count * 32) / SECTOR_512;
    let first_data_sector = reserved_sectors + num_fats * fat_size_sectors + root_dir_sectors;
    let total_sectors = first_data_sector + data_clusters * sectors_per_cluster;

    let mut image = vec![0u8; total_sectors * SECTOR_512];

    // Boot Sector / BPB
    image[0..3].copy_from_slice(&[0xEB, 0x3C, 0x90]);
    image[3..11].copy_from_slice(b"EASYOS  ");
    image[11..13].copy_from_slice(&(SECTOR_512 as u16).to_le_bytes());
    image[13] = sectors_per_cluster as u8;
    image[14..16].copy_from_slice(&(reserved_sectors as u16).to_le_bytes());
    image[16] = num_fats as u8;
    image[17..19].copy_from_slice(&(root_entry_count as u16).to_le_bytes());
    if total_sectors <= 0xFFFF {
        image[19..21].copy_from_slice(&(total_sectors as u16).to_le_bytes());
    } else {
        image[32..36].copy_from_slice(&(total_sectors as u32).to_le_bytes());
    }
    image[21] = 0xF8;
    image[22..24].copy_from_slice(&(fat_size_sectors as u16).to_le_bytes());
    image[24..26].copy_from_slice(&63u16.to_le_bytes());
    image[26..28].copy_from_slice(&255u16.to_le_bytes());
    image[36] = 0x80;
    image[38] = 0x29;
    image[39..43].copy_from_slice(&0x2026_1212u32.to_le_bytes());
    image[43..54].copy_from_slice(b"EASYOS ESP ");
    image[54..62].copy_from_slice(if is_fat16 { b"FAT16   " } else { b"FAT12   " });
    image[510] = 0x55;
    image[511] = 0xAA;

    // Ghi bang FAT (ca 2 ban sao)
    let set_fat_entry = |fat: &mut [u8], cluster: usize, val: u16, fat16: bool| {
        if fat16 {
            let off = cluster * 2;
            fat[off..off + 2].copy_from_slice(&val.to_le_bytes());
        } else {
            let off = cluster + cluster / 2;
            let v = val & 0x0FFF;
            if cluster & 1 == 0 {
                fat[off] = (v & 0xFF) as u8;
                fat[off + 1] = (fat[off + 1] & 0xF0) | ((v >> 8) as u8 & 0x0F);
            } else {
                fat[off] = (fat[off] & 0x0F) | (((v & 0x0F) as u8) << 4);
                fat[off + 1] = (v >> 4) as u8;
            }
        }
    };

    let mut fat_table = vec![0u8; fat_size_sectors * SECTOR_512];
    set_fat_entry(&mut fat_table, 0, if is_fat16 { 0xFFF8 } else { 0x0FF8 }, is_fat16);
    set_fat_entry(&mut fat_table, 1, if is_fat16 { 0xFFFF } else { 0x0FFF }, is_fat16);
    let eoc = if is_fat16 { 0xFFFF } else { 0x0FFF };
    for item in &items {
        if item.cluster_count == 0 {
            continue;
        }
        let start = item.first_cluster as usize;
        let cnt = item.cluster_count as usize;
        for k in 0..cnt {
            let next = if k + 1 < cnt {
                (start + k + 1) as u16
            } else {
                eoc
            };
            set_fat_entry(&mut fat_table, start + k, next, is_fat16);
        }
    }

    for f_idx in 0..num_fats {
        let off = (reserved_sectors + f_idx * fat_size_sectors) * SECTOR_512;
        image[off..off + fat_table.len()].copy_from_slice(&fat_table);
    }

    // Ghi Root Directory
    let root_off = (reserved_sectors + num_fats * fat_size_sectors) * SECTOR_512;
    let root_max = root_dir_sectors * SECTOR_512;
    if root_dir_bytes.len() > root_max {
        return None;
    }
    image[root_off..root_off + root_dir_bytes.len()].copy_from_slice(&root_dir_bytes);

    // Ghi du lieu file & thu muc con, dong thoi tinh block_offset (2048B) trong ESP
    let first_data_block = ((first_data_sector * SECTOR_512) / BLOCK) as u32;
    let mut packed_files = Vec::new();
    for item in &items {
        if item.cluster_count == 0 {
            if !item.is_dir {
                packed_files.push(PackedEspFile {
                    path: item.path.clone(),
                    block_offset: first_data_block,
                    size: 0,
                });
            }
            continue;
        }
        let clus_idx = (item.first_cluster as u32) - 2;
        let block_offset = first_data_block + clus_idx * blocks_per_cluster;
        let byte_off = block_offset as usize * BLOCK;

        if item.is_dir {
            image[byte_off..byte_off + item.dir_bytes.len()].copy_from_slice(&item.dir_bytes);
        } else if let Some(fdata) = item.file_data {
            image[byte_off..byte_off + fdata.len()].copy_from_slice(fdata);
            packed_files.push(PackedEspFile {
                path: item.path.clone(),
                block_offset,
                size: fdata.len() as u32,
            });
        }
    }

    Some(CompactEsp {
        image,
        files: packed_files,
    })
}

/// Gộp hai ảnh FAT (`primary_fat` và `secondary_fat`) thành một cây FatNode duy nhất,
/// rồi đóng gói bằng `build_compact_fat_esp` với `min_clusters` (ví dụ `4096` để luôn
/// sinh FAT16 cho ảnh ổ cứng).
///
/// Thứ tự ưu tiên: tệp/thư mục của `primary_fat` giữ nguyên; nếu `secondary_fat` có
/// tên trùng (không phân biệt hoa/thường), giữ bản của `primary`.
/// Trích xuất toàn bộ slice phân vùng FAT ESP từ ảnh GPT (`hdd_uefi.img`).
///
/// GPT Header nằm ở LBA 1 (offset 512) với chữ ký "EFI PART". Partition Entry #0
/// nằm ở LBA 2 (offset 1024, entry 128 byte): `first_lba` ở +32, `last_lba` ở +40.
/// Trả về slice `image[first_lba*512 .. (last_lba+1)*512]`.
pub fn read_uefi_fat_esp(image: &[u8]) -> Option<&[u8]> {
    if image.len() < 1024 || &image[512..520] != b"EFI PART" {
        return None;
    }
    let entry = image.get(1024..1152)?;
    let first_lba = u64::from_le_bytes(entry[32..40].try_into().ok()?) as usize;
    let last_lba = u64::from_le_bytes(entry[40..48].try_into().ok()?) as usize;
    let start = first_lba.checked_mul(512)?;
    let end = last_lba.checked_add(1)?.checked_mul(512)?;
    image.get(start..end)
}

/// Gộp hai ảnh FAT (`primary_fat` và `secondary_fat`) thành một cây FatNode duy nhất,
/// rồi đóng gói bằng `build_compact_fat_esp` với `min_clusters` (ví dụ `4096` để luôn
/// sinh FAT16 cho ảnh ổ cứng).
///
/// Thứ tự ưu tiên: tệp/thư mục của `primary_fat` giữ nguyên; nếu `secondary_fat` có
/// tên trùng (không phân biệt hoa/thường), giữ bản của `primary`.
pub fn merge_fat_images(
    primary_fat: &[u8],
    secondary_fat: &[u8],
    min_clusters: usize,
) -> Option<Vec<u8>> {
    let primary_fs = FatFs::parse(primary_fat)?;
    let secondary_fs = FatFs::parse(secondary_fat)?;

    let mut merged = primary_fs.read_root();
    let secondary = secondary_fs.read_root();
    merge_nodes_recursive(&mut merged, secondary);

    build_compact_fat_esp(&merged, min_clusters).map(|c| c.image)
}

/// Gộp đệ quy các nút `secondary` vào `primary`. Tên so sánh không phân biệt hoa/thường.
/// Nếu tên trùng, giữ nút của `primary`.
fn merge_nodes_recursive(primary: &mut Vec<FatNode>, secondary: Vec<FatNode>) {
    for sec_node in secondary {
        match sec_node {
            FatNode::File { name, data } => {
                // Tệp trùng tên (không phân biệt hoa/thường): phải byte-identical,
                // giữ bản của primary; nếu khác bytes thì báo rõ thay vì bỏ qua âm thầm.
                if let Some(pos) = primary.iter().position(|p| match p {
                    FatNode::File { name: pname, .. } => pname.eq_ignore_ascii_case(&name),
                    _ => false,
                }) {
                    if let FatNode::File { data: pdata, .. } = &primary[pos] {
                        if pdata != &data {
                            panic!(
                                "merge_fat_images: tệp trùng tên '{name}' khác bytes giữa hai ảnh FAT \
                                 (BIOS vs UEFI); không thể gộp an toàn"
                            );
                        }
                    }
                    // Giữ bản của primary, bỏ qua bản secondary trùng tên
                } else {
                    primary.push(FatNode::File { name, data });
                }
            }
            FatNode::Dir { name, children } => {
                if let Some(pos) = primary.iter().position(|p| match p {
                    FatNode::Dir { name: pname, .. } => pname.eq_ignore_ascii_case(&name),
                    _ => false,
                }) {
                    if let FatNode::Dir {
                        children: pchildren,
                        ..
                    } = &mut primary[pos]
                    {
                        merge_nodes_recursive(pchildren, children);
                    }
                } else {
                    primary.push(FatNode::Dir { name, children });
                }
            }
        }
    }
}

/// Xác nhận ảnh FAT `fat` chứa các tệp bắt buộc sau khi gộp (không phân biệt hoa/thường):
/// `efi/boot/bootx64.efi` (UEFI), `kernel-x86_64` (BIOS kernel), và ít nhất một tệp
/// boot BIOS (`boot-stage-3` / `boot-stage-4`). Trả về `true` nếu tất cả có mặt.
pub fn verify_merged_fat_contents(fat: &[u8]) -> bool {
    let fs = match FatFs::parse(fat) {
        Some(fs) => fs,
        None => return false,
    };
    let root = fs.read_root();

    let mut paths: HashSet<String> = HashSet::new();

    fn collect(nodes: &[FatNode], prefix: &str, paths: &mut HashSet<String>) {
        for node in nodes {
            match node {
                FatNode::File { name, .. } => {
                    let full = if prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{}/{}", prefix, name)
                    };
                    paths.insert(full.to_ascii_lowercase());
                }
                FatNode::Dir { name, children } => {
                    let full = if prefix.is_empty() {
                        name.clone()
                    } else {
                        format!("{}/{}", prefix, name)
                    };
                    collect(children, &full, paths);
                }
            }
        }
    }

    collect(&root, "", &mut paths);

    let required = ["efi/boot/bootx64.efi", "kernel-x86_64"];
    for &req in &required {
        if !paths.contains(req) {
            return false;
        }
    }

    // Có ít nhất một tệp boot BIOS (tên có chứa stage-3 / stage-4).
    paths.iter().any(|p| p.contains("stage-3") || p.contains("stage-4"))
}

// ============================================================================
// ISO 9660 + Joliet Tree Construction, El Torito Boot Catalog & Hybrid MBR
// ============================================================================

#[derive(Clone, Copy)]
enum FileBacking {
    BootCat,
    Blob(usize),
    EspSubRange {
        esp_blob_idx: usize,
        block_offset: u32,
        size: u32,
    },
}

struct BuildFile {
    name: String,
    backing: FileBacking,
}

struct BuildDir {
    name: String,
    files: Vec<BuildFile>,
    subdirs: Vec<BuildDir>,
}

impl BuildDir {
    fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            files: Vec::new(),
            subdirs: Vec::new(),
        }
    }

    fn has_child_case_insensitive(&self, name: &str) -> bool {
        self.files
            .iter()
            .any(|f| f.name.eq_ignore_ascii_case(name))
            || self
                .subdirs
                .iter()
                .any(|d| d.name.eq_ignore_ascii_case(name))
    }

    fn insert_esp_file(&mut self, path: &[String], backing: FileBacking) {
        let Some((head, tail)) = path.split_first() else {
            return;
        };
        if tail.is_empty() {
            if !self.has_child_case_insensitive(head) {
                self.files.push(BuildFile {
                    name: head.clone(),
                    backing,
                });
            }
            return;
        }
        if let Some(existing) = self
            .subdirs
            .iter_mut()
            .find(|d| d.name.eq_ignore_ascii_case(head))
        {
            existing.insert_esp_file(tail, backing);
        } else if !self.has_child_case_insensitive(head) {
            let mut sub = BuildDir::new(head.clone());
            sub.insert_esp_file(tail, backing);
            self.subdirs.push(sub);
        }
    }

    fn merge_fat_nodes(&mut self, nodes: Vec<FatNode>, blobs: &mut Vec<Vec<u8>>) {
        for node in nodes {
            match node {
                FatNode::File { name, data } => {
                    if self.has_child_case_insensitive(&name) {
                        continue;
                    }
                    let idx = blobs.len();
                    blobs.push(data);
                    self.files.push(BuildFile {
                        name,
                        backing: FileBacking::Blob(idx),
                    });
                }
                FatNode::Dir { name, children } => {
                    if let Some(existing) = self
                        .subdirs
                        .iter_mut()
                        .find(|d| d.name.eq_ignore_ascii_case(&name))
                    {
                        existing.merge_fat_nodes(children, blobs);
                    } else if !self.has_child_case_insensitive(&name) {
                        let mut sub = BuildDir::new(name);
                        sub.merge_fat_nodes(children, blobs);
                        self.subdirs.push(sub);
                    }
                }
            }
        }
    }
}

fn sanitize_iso_char(c: char) -> u8 {
    let up = c.to_ascii_uppercase();
    if up.is_ascii_uppercase() || up.is_ascii_digit() || up == '_' {
        up as u8
    } else {
        b'_'
    }
}

fn make_iso_ident(name: &str, is_dir: bool, used: &mut HashSet<Vec<u8>>) -> Vec<u8> {
    let (base_raw, ext_raw) = if is_dir {
        (name, "")
    } else if let Some((b, e)) = name.rsplit_once('.') {
        if b.is_empty() {
            (name, "")
        } else {
            (b, e)
        }
    } else {
        (name, "")
    };

    let mut base: Vec<u8> = base_raw.chars().map(sanitize_iso_char).collect();
    let mut ext: Vec<u8> = ext_raw.chars().map(sanitize_iso_char).collect();
    if base.is_empty() {
        base.push(b'_');
    }

    let max_total = 30usize;
    if ext.len() > 8 {
        ext.truncate(8);
    }
    let max_base = if ext.is_empty() {
        max_total
    } else {
        max_total.saturating_sub(ext.len() + 1)
    };
    if base.len() > max_base {
        base.truncate(max_base.max(1));
    }

    let format_cand = |b: &[u8], e: &[u8]| -> Vec<u8> {
        let mut out = Vec::with_capacity(b.len() + e.len() + 3);
        out.extend_from_slice(b);
        if !e.is_empty() {
            out.push(b'.');
            out.extend_from_slice(e);
        }
        if !is_dir {
            out.extend_from_slice(b";1");
        }
        out
    };

    let mut cand = format_cand(&base, &ext);
    let mut counter = 1u32;
    while !used.insert(cand.clone()) {
        let suffix = format!("_{counter}");
        let keep = max_base.saturating_sub(suffix.len()).max(1);
        let mut b = base[..base.len().min(keep)].to_vec();
        b.extend_from_slice(suffix.as_bytes());
        cand = format_cand(&b, &ext);
        counter += 1;
    }
    cand
}

fn make_joliet_ident(name: &str, is_dir: bool, used: &mut HashSet<Vec<u8>>) -> Vec<u8> {
    let max_units = if is_dir { 64 } else { 62 };
    let mut units: Vec<u16> = name.encode_utf16().take(max_units).collect();
    if units.is_empty() {
        units.push(b'_' as u16);
    }

    let encode = |u: &[u16]| -> Vec<u8> {
        let mut out = Vec::with_capacity(u.len() * 2);
        for &code in u {
            out.extend_from_slice(&code.to_be_bytes());
        }
        out
    };

    let mut cand = encode(&units);
    let mut counter = 1u32;
    while !used.insert(cand.clone()) {
        let suffix: Vec<u16> = format!("_{counter}").encode_utf16().collect();
        let keep = max_units.saturating_sub(suffix.len()).max(1);
        let mut u = units[..units.len().min(keep)].to_vec();
        u.extend_from_slice(&suffix);
        cand = encode(&u);
        counter += 1;
    }
    cand
}

struct FlatFile {
    iso_name: Vec<u8>,
    joliet_name: Vec<u8>,
    backing: FileBacking,
    extent: u32,
    size: u32,
}

struct FlatDir {
    parent: usize,
    iso_name: Vec<u8>,
    joliet_name: Vec<u8>,
    files: Vec<FlatFile>,
    subdirs: Vec<usize>,
    iso_extent: u32,
    iso_size: u32,
    joliet_extent: u32,
    joliet_size: u32,
}

fn flatten_tree(root: &BuildDir) -> Vec<FlatDir> {
    let mut dirs = Vec::new();
    let mut queue: VecDeque<(&BuildDir, usize, Vec<u8>, Vec<u8>)> = VecDeque::new();
    queue.push_back((root, 0, vec![0], vec![0]));

    let mut pending_children: Vec<Vec<usize>> = Vec::new();

    while let Some((node, parent_idx, iso_name, joliet_name)) = queue.pop_front() {
        let my_idx = dirs.len();
        if my_idx != 0 {
            pending_children[parent_idx].push(my_idx);
        }
        let mut used_iso = HashSet::new();
        let mut used_joliet = HashSet::new();

        let mut files = Vec::with_capacity(node.files.len());
        for f in &node.files {
            files.push(FlatFile {
                iso_name: make_iso_ident(&f.name, false, &mut used_iso),
                joliet_name: make_joliet_ident(&f.name, false, &mut used_joliet),
                backing: f.backing,
                extent: 0,
                size: 0,
            });
        }

        let mut child_entries: Vec<(&BuildDir, Vec<u8>, Vec<u8>)> = node
            .subdirs
            .iter()
            .map(|d| {
                let iso_id = make_iso_ident(&d.name, true, &mut used_iso);
                let joliet_id = make_joliet_ident(&d.name, true, &mut used_joliet);
                (d, iso_id, joliet_id)
            })
            .collect();
        child_entries.sort_by(|a, b| a.1.cmp(&b.1));

        for (child, iso_id, joliet_id) in child_entries {
            queue.push_back((child, my_idx, iso_id, joliet_id));
        }

        dirs.push(FlatDir {
            parent: parent_idx,
            iso_name,
            joliet_name,
            files,
            subdirs: Vec::new(),
            iso_extent: 0,
            iso_size: 0,
            joliet_extent: 0,
            joliet_size: 0,
        });
        pending_children.push(Vec::new());
    }

    for (dir, children) in dirs.iter_mut().zip(pending_children) {
        dir.subdirs = children;
    }
    dirs
}

fn append_dir_record(buf: &mut Vec<u8>, rec: &[u8]) {
    let rem = BLOCK - (buf.len() % BLOCK);
    if buf.len() % BLOCK != 0 && rec.len() > rem {
        buf.resize(buf.len() + rem, 0);
    }
    buf.extend_from_slice(rec);
}

fn serialize_directory(dirs: &[FlatDir], dir_idx: usize, joliet: bool) -> Vec<u8> {
    let dir = &dirs[dir_idx];
    let parent = &dirs[dir.parent];
    let (my_extent, my_size) = if joliet {
        (dir.joliet_extent, dir.joliet_size)
    } else {
        (dir.iso_extent, dir.iso_size)
    };
    let (parent_extent, parent_size) = if joliet {
        (parent.joliet_extent, parent.joliet_size)
    } else {
        (parent.iso_extent, parent.iso_size)
    };

    let mut buf = Vec::new();
    append_dir_record(&mut buf, &record(&[0], my_extent, my_size, true));
    append_dir_record(&mut buf, &record(&[1], parent_extent, parent_size, true));

    let mut entries: Vec<(&[u8], u32, u32, bool)> =
        Vec::with_capacity(dir.subdirs.len() + dir.files.len());
    for &sub_idx in &dir.subdirs {
        let sub = &dirs[sub_idx];
        if joliet {
            entries.push((&sub.joliet_name, sub.joliet_extent, sub.joliet_size, true));
        } else {
            entries.push((&sub.iso_name, sub.iso_extent, sub.iso_size, true));
        }
    }
    for f in &dir.files {
        if joliet {
            entries.push((&f.joliet_name, f.extent, f.size, false));
        } else {
            entries.push((&f.iso_name, f.extent, f.size, false));
        }
    }
    entries.sort_by(|a, b| a.0.cmp(b.0));

    for (id, extent, size, is_dir) in entries {
        append_dir_record(&mut buf, &record(id, extent, size, is_dir));
    }

    let target_len = buf.len().div_ceil(BLOCK).max(1) * BLOCK;
    buf.resize(target_len, 0);
    buf
}

fn build_path_tables(dirs: &[FlatDir], joliet: bool) -> (Vec<u8>, Vec<u8>) {
    let mut order: Vec<(usize, u16)> = Vec::with_capacity(dirs.len());
    let mut queue = VecDeque::new();
    queue.push_back((0usize, 1u16));

    while let Some((dir_idx, parent_pt)) = queue.pop_front() {
        let my_pt = (order.len() + 1) as u16;
        order.push((dir_idx, parent_pt));

        let mut children = dirs[dir_idx].subdirs.clone();
        children.sort_by(|&a, &b| {
            if joliet {
                dirs[a].joliet_name.cmp(&dirs[b].joliet_name)
            } else {
                dirs[a].iso_name.cmp(&dirs[b].iso_name)
            }
        });
        for child_idx in children {
            queue.push_back((child_idx, my_pt));
        }
    }

    let mut lsb = Vec::new();
    let mut msb = Vec::new();
    for (dir_idx, parent_pt) in order {
        let dir = &dirs[dir_idx];
        let (id, extent) = if joliet {
            (&dir.joliet_name, dir.joliet_extent)
        } else {
            (&dir.iso_name, dir.iso_extent)
        };
        let len = id.len() as u8;
        lsb.push(len);
        lsb.push(0);
        lsb.extend_from_slice(&extent.to_le_bytes());
        lsb.extend_from_slice(&parent_pt.to_le_bytes());
        lsb.extend_from_slice(id);
        if id.len() % 2 == 1 {
            lsb.push(0);
        }

        msb.push(len);
        msb.push(0);
        msb.extend_from_slice(&extent.to_be_bytes());
        msb.extend_from_slice(&parent_pt.to_be_bytes());
        msb.extend_from_slice(id);
        if id.len() % 2 == 1 {
            msb.push(0);
        }
    }
    (lsb, msb)
}

/// Ghi bảng El Torito Boot Catalog cho dual-boot BIOS (0x00) + UEFI (0xEF).
fn write_boot_catalog(catalog: &mut [u8], grldr_lba: u32, uefi_lba: u32, uefi_len: usize) {
    // 1. Validation Entry (bytes 0..32) — Platform ID = 0x00 (80x86 BIOS)
    catalog[0] = 0x01;
    catalog[1] = 0x00;
    catalog[30] = 0x55;
    catalog[31] = 0xAA;
    let sum = catalog[..32].chunks_exact(2).fold(0u16, |s, b| {
        s.wrapping_add(u16::from_le_bytes([b[0], b[1]]))
    });
    catalog[28..30].copy_from_slice(&0u16.wrapping_sub(sum).to_le_bytes());

    // 2. Initial/Default Entry (bytes 32..64) — BIOS (GRUB4DOS, no emulation)
    let bios_entry = &mut catalog[32..64];
    bios_entry[0] = 0x88;
    bios_entry[1] = 0x00;
    bios_entry[2..4].copy_from_slice(&0u16.to_le_bytes());
    bios_entry[4] = 0x00;
    bios_entry[5] = 0x00;
    bios_entry[6..8].copy_from_slice(&4u16.to_le_bytes());
    bios_entry[8..12].copy_from_slice(&grldr_lba.to_le_bytes());

    // 3. Section Header Entry (bytes 64..96) — Platform ID = 0xEF (UEFI)
    let uefi_header = &mut catalog[64..96];
    uefi_header[0] = 0x91;
    uefi_header[1] = 0xEF;
    uefi_header[2..4].copy_from_slice(&1u16.to_le_bytes());

    // 4. Section Entry (bytes 96..128) — UEFI boot image (no emulation)
    let uefi_sectors = u16::try_from(uefi_len.div_ceil(SECTOR_512)).unwrap_or(0);
    let uefi_entry = &mut catalog[96..128];
    uefi_entry[0] = 0x88;
    uefi_entry[1] = 0x00;
    uefi_entry[2..4].copy_from_slice(&0u16.to_le_bytes());
    uefi_entry[4] = 0x00;
    uefi_entry[5] = 0x00;
    uefi_entry[6..8].copy_from_slice(&uefi_sectors.to_le_bytes());
    uefi_entry[8..12].copy_from_slice(&uefi_lba.to_le_bytes());
}

fn lba_to_chs(lba: u32) -> [u8; 3] {
    const HEADS: u32 = 255;
    const SECTORS: u32 = 63;
    let cyl = lba / (HEADS * SECTORS);
    if cyl >= 1024 {
        return [0xFE, 0xFF, 0xFF];
    }
    let temp = lba % (HEADS * SECTORS);
    let head = (temp / SECTORS) as u8;
    let sec = ((temp % SECTORS) + 1) as u8;
    let c_lo = (cyl & 0xFF) as u8;
    let c_hi = ((cyl >> 8) & 0x03) as u8;
    [head, (c_hi << 6) | (sec & 0x3F), c_lo]
}

/// Ghi Hybrid MBR ở sector 0 với phân vùng 0xEF trỏ thẳng tới ảnh FAT ESP (cho Rufus DD mode / USB).
fn write_hybrid_mbr(sector0: &mut [u8], uefi_iso_lba: u32, esp_len: usize) {
    let Some(start_lba) = uefi_iso_lba.checked_mul(4) else {
        return;
    };
    let Ok(sector_count) = u32::try_from(esp_len.div_ceil(SECTOR_512)) else {
        return;
    };
    if sector_count == 0 {
        return;
    }
    let end_lba = start_lba.saturating_add(sector_count - 1);

    sector0[440..444].copy_from_slice(b"EOS\x01");
    let p1 = &mut sector0[446..462];
    p1[0] = 0x00;
    p1[1..4].copy_from_slice(&lba_to_chs(start_lba));
    p1[4] = 0xEF;
    p1[5..8].copy_from_slice(&lba_to_chs(end_lba));
    p1[8..12].copy_from_slice(&start_lba.to_le_bytes());
    p1[12..16].copy_from_slice(&sector_count.to_le_bytes());
    sector0[510] = 0x55;
    sector0[511] = 0xAA;
}

/// Tạo ISO dual-boot dung lượng gọn nhẹ:
/// - BIOS: El Torito no-emulation GRUB4DOS (`GRLDR` + `MENU.LST` + `BIOS.IMG`)
/// - UEFI: El Torito EFI + Hybrid MBR `0xEF` trỏ vào ảnh FAT12/16 ESP nén gọn;
///   các file `/EFI/BOOT/BOOTX64.EFI`, kernel, ramdisk trên ISO 9660/Joliet dùng chung trực tiếp
///   các block bên trong ESP nên không bị nhân đôi dữ liệu.
/// Nếu có `uefi_splash.efi`, đổi tên `/EFI/BOOT/BOOTX64.EFI` gốc thành `EASYBOOT.EFI`
/// và chèn `uefi_splash.efi` làm `BOOTX64.EFI` mới để vẽ logo ngay khi UEFI khởi động.
fn inject_uefi_splash(nodes: &mut Vec<FatNode>, splash_bytes: Vec<u8>) {
    for node in nodes.iter_mut() {
        if let FatNode::Dir { name, children } = node {
            if name.eq_ignore_ascii_case("EFI") {
                for sub in children.iter_mut() {
                    if let FatNode::Dir { name: sub_name, children: boot_files } = sub {
                        if sub_name.eq_ignore_ascii_case("BOOT") {
                            let mut renamed = false;
                            for f in boot_files.iter_mut() {
                                if let FatNode::File { name: fname, .. } = f {
                                    if fname.eq_ignore_ascii_case("BOOTX64.EFI") {
                                        *fname = "EASYBOOT.EFI".to_string();
                                        renamed = true;
                                        break;
                                    }
                                }
                            }
                            if renamed {
                                boot_files.push(FatNode::File {
                                    name: "BOOTX64.EFI".to_string(),
                                    data: splash_bytes,
                                });
                            }
                            return;
                        }
                    }
                }
            }
        }
    }
}

pub fn create_dual_boot(
    bios_image: &Path,
    uefi_image: &Path,
    assets: &Path,
    output: &Path,
) -> io::Result<()> {
    let menu = b"default 0\ntimeout 0\ntitle Easy OS\nfind --set-root /BIOS.IMG\nmap --mem --heads=64 --sectors-per-track=32 /BIOS.IMG (hd0)\nmap --hook\nrootnoverify (hd0)\nchainloader (hd0)+1\nboot\n";
    let readme = b"Easy OS BIOS + UEFI dual-boot installation CD\r\n\r\nLegacy BIOS: UEFI off, x86-64 CPU with PAE/NX.\r\nUEFI: x86_64 UEFI 2.0+.\r\nVirtualBox: Other/Unknown (64-bit), Long Mode and PAE/NX enabled.\r\nOpen 'Easy OS Setup' on the desktop or System Menu to partition and install Easy OS (FAT32) onto an IDE or SATA/AHCI disk (512-byte logical sectors).\r\nExplorer supports persistent files on mounted FAT32 disk volumes; the RAM filesystem is temporary.\r\n\r\nBIOS.IMG embeds the Easy OS BIOS image and verified ESSETUP1 installer ramdisk.\r\nGRUB4DOS 0.4.6a 2020-08-09 loads it into RAM and chainloads it.\r\nGRUB4DOS is GPL v2: see COPYING.TXT and SOURCE.ZIP.\r\nMatching source: https://github.com/chenall/grub4dos/tree/0da21fe58ac4df19ecb84608a6aa81b14326a9fb\r\n";

    let bios_img = fs::read(bios_image)?;
    let raw_uefi_file = fs::read(uefi_image)?;
    let extracted_esp = extract_esp_image(&raw_uefi_file);

    // Đọc cây file từ ESP gốc (thường là FAT32 ~34 MiB dư nhiều khoảng trống)
    // và đóng gói lại thành ảnh FAT12/FAT16 ESP vừa khít dữ liệu với cluster căn lề 2048B.
    let mut parsed_nodes = FatFs::parse(extracted_esp).map(|fs| fs.read_root());
    let splash_path = assets.join("uefi_splash.efi");
    if splash_path.is_file() {
        if let (Some(ref mut nodes), Ok(splash_bytes)) = (&mut parsed_nodes, fs::read(&splash_path)) {
            inject_uefi_splash(nodes, splash_bytes);
        }
    }
    let compact_esp = parsed_nodes
        .as_deref()
        .and_then(|nodes| build_compact_fat_esp(nodes, 16));

    let esp_bytes = if let Some(ref c) = compact_esp {
        c.image.clone()
    } else {
        extracted_esp.to_vec()
    };
    let esp_is_fat = is_fat_bpb(&esp_bytes);

    let mut blobs: Vec<Vec<u8>> = vec![
        fs::read(assets.join("grldr"))?,
        bios_img,
        esp_bytes,
        menu.to_vec(),
        readme.to_vec(),
        fs::read(assets.join("COPYING"))?,
        fs::read(assets.join("../fonts/JetBrainsMono-OFL.txt"))?,
        fs::read(assets.join("source.zip"))?,
    ];

    let mut root = BuildDir::new("");
    root.files.push(BuildFile {
        name: "BOOT.CAT".to_string(),
        backing: FileBacking::BootCat,
    });
    for (idx, name) in [
        (0usize, "GRLDR"),
        (1, "BIOS.IMG"),
        (3, "menu.lst"),
        (4, "README.TXT"),
        (5, "COPYING.TXT"),
        (6, "FONTLIC.TXT"),
        (7, "SOURCE.ZIP"),
    ] {
        root.files.push(BuildFile {
            name: name.to_string(),
            backing: FileBacking::Blob(idx),
        });
    }

    if let Some(compact) = compact_esp {
        // Dùng chung trực tiếp các block 2048B bên trong `blobs[2]` (compact ESP) — 0 byte trùng lặp!
        for pf in compact.files {
            root.insert_esp_file(
                &pf.path,
                FileBacking::EspSubRange {
                    esp_blob_idx: 2,
                    block_offset: pf.block_offset,
                    size: pf.size,
                },
            );
        }
    } else {
        root.files.push(BuildFile {
            name: "UEFI.IMG".to_string(),
            backing: FileBacking::Blob(2),
        });
        if let Some(fat_nodes) = parsed_nodes {
            root.merge_fat_nodes(fat_nodes, &mut blobs);
        }
    }

    for blob in &blobs {
        u32::try_from(blob.len()).map_err(|_| io::Error::other("ISO file exceeds 4 GiB"))?;
    }

    let mut dirs = flatten_tree(&root);

    for i in 0..dirs.len() {
        let iso_sz = serialize_directory(&dirs, i, false).len() as u32;
        let joliet_sz = serialize_directory(&dirs, i, true).len() as u32;
        dirs[i].iso_size = iso_sz;
        dirs[i].joliet_size = joliet_sz;
    }

    let mut next: u32 = 20;
    let boot_cat_lba = next;
    next += 1;

    // Thư mục ISO 9660
    for d in &mut dirs {
        d.iso_extent = next;
        next += d.iso_size / BLOCK as u32;
    }
    let (iso_pt_lsb, iso_pt_msb) = build_path_tables(&dirs, false);
    let iso_pt_sectors = iso_pt_lsb.len().div_ceil(BLOCK).max(1) as u32;
    let iso_pt_lsb_lba = next;
    next += iso_pt_sectors;
    let iso_pt_msb_lba = next;
    next += iso_pt_sectors;

    // Thư mục Joliet
    for d in &mut dirs {
        d.joliet_extent = next;
        next += d.joliet_size / BLOCK as u32;
    }
    let (joliet_pt_lsb, joliet_pt_msb) = build_path_tables(&dirs, true);
    let joliet_pt_sectors = joliet_pt_lsb.len().div_ceil(BLOCK).max(1) as u32;
    let joliet_pt_lsb_lba = next;
    next += joliet_pt_sectors;
    let joliet_pt_msb_lba = next;
    next += joliet_pt_sectors;

    // Dữ liệu blob (dùng chung cho ISO 9660, Joliet, El Torito và Hybrid MBR)
    let mut blob_extents = Vec::with_capacity(blobs.len());
    for blob in &blobs {
        let start = next;
        next += blob.len().div_ceil(BLOCK) as u32;
        blob_extents.push(start);
    }

    for d in &mut dirs {
        for f in &mut d.files {
            match f.backing {
                FileBacking::BootCat => {
                    f.extent = boot_cat_lba;
                    f.size = BLOCK as u32;
                }
                FileBacking::Blob(idx) => {
                    f.extent = blob_extents[idx];
                    f.size = blobs[idx].len() as u32;
                }
                FileBacking::EspSubRange {
                    esp_blob_idx,
                    block_offset,
                    size,
                } => {
                    f.extent = blob_extents[esp_blob_idx] + block_offset;
                    f.size = size;
                }
            }
        }
    }

    let sectors = next + 16;
    let mut iso = vec![0u8; sectors as usize * BLOCK];

    // Sector 0: Hybrid MBR
    if esp_is_fat {
        write_hybrid_mbr(&mut iso[0..SECTOR_512], blob_extents[2], blobs[2].len());
    }

    // Sector 16: Primary Volume Descriptor (ISO 9660)
    {
        let pvd = &mut iso[16 * BLOCK..17 * BLOCK];
        descriptor(pvd, 1);
        field(pvd, 8, 32, b"EASY OS");
        field(pvd, 40, 32, b"EASY_OS");
        both32(pvd, 80, sectors);
        both16(pvd, 120, 1);
        both16(pvd, 124, 1);
        both16(pvd, 128, BLOCK as u16);
        both32(pvd, 132, iso_pt_lsb.len() as u32);
        pvd[140..144].copy_from_slice(&iso_pt_lsb_lba.to_le_bytes());
        pvd[148..152].copy_from_slice(&iso_pt_msb_lba.to_be_bytes());
        pvd[156..190].copy_from_slice(&record(&[0], dirs[0].iso_extent, dirs[0].iso_size, true));
        for offset in [190, 318, 446, 574] {
            field(pvd, offset, 128, b"EASY OS");
        }
        for offset in [702, 739, 776] {
            field(pvd, offset, 37, b"");
        }
        for offset in [813, 830, 847, 864] {
            pvd[offset..offset + 16].fill(b'0');
        }
        pvd[881] = 1;
    }

    // Sector 17: El Torito Boot Record Volume Descriptor
    {
        let boot = &mut iso[17 * BLOCK..18 * BLOCK];
        descriptor(boot, 0);
        boot[7..30].copy_from_slice(b"EL TORITO SPECIFICATION");
        boot[71..75].copy_from_slice(&boot_cat_lba.to_le_bytes());
    }

    // Sector 18: Joliet Supplementary Volume Descriptor (UCS-2 Level 3)
    {
        let svd = &mut iso[18 * BLOCK..19 * BLOCK];
        descriptor(svd, 2);
        field_utf16be(svd, 8, 32, "EASY OS");
        field_utf16be(svd, 40, 32, "EASY_OS");
        both32(svd, 80, sectors);
        svd[88..91].copy_from_slice(&[0x25, 0x2F, 0x45]);
        both16(svd, 120, 1);
        both16(svd, 124, 1);
        both16(svd, 128, BLOCK as u16);
        both32(svd, 132, joliet_pt_lsb.len() as u32);
        svd[140..144].copy_from_slice(&joliet_pt_lsb_lba.to_le_bytes());
        svd[148..152].copy_from_slice(&joliet_pt_msb_lba.to_be_bytes());
        svd[156..190].copy_from_slice(&record(
            &[0],
            dirs[0].joliet_extent,
            dirs[0].joliet_size,
            true,
        ));
        for offset in [190, 318, 446, 574] {
            field_utf16be(svd, offset, 128, "EASY OS");
        }
        for offset in [813, 830, 847, 864] {
            svd[offset..offset + 16].fill(b'0');
        }
        svd[881] = 1;
    }

    // Sector 19: Volume Descriptor Set Terminator
    descriptor(&mut iso[19 * BLOCK..20 * BLOCK], 255);

    // Sector 20: Boot Catalog (BIOS + UEFI)
    write_boot_catalog(
        &mut iso[boot_cat_lba as usize * BLOCK..(boot_cat_lba as usize + 1) * BLOCK],
        blob_extents[0],
        blob_extents[2],
        blobs[2].len(),
    );

    // Ghi các thư mục & path table ISO 9660
    for i in 0..dirs.len() {
        let bytes = serialize_directory(&dirs, i, false);
        debug_assert_eq!(bytes.len() as u32, dirs[i].iso_size);
        let start = dirs[i].iso_extent as usize * BLOCK;
        iso[start..start + bytes.len()].copy_from_slice(&bytes);
    }
    {
        let lsb_start = iso_pt_lsb_lba as usize * BLOCK;
        iso[lsb_start..lsb_start + iso_pt_lsb.len()].copy_from_slice(&iso_pt_lsb);
        let msb_start = iso_pt_msb_lba as usize * BLOCK;
        iso[msb_start..msb_start + iso_pt_msb.len()].copy_from_slice(&iso_pt_msb);
    }

    // Ghi các thư mục & path table Joliet
    for i in 0..dirs.len() {
        let bytes = serialize_directory(&dirs, i, true);
        debug_assert_eq!(bytes.len() as u32, dirs[i].joliet_size);
        let start = dirs[i].joliet_extent as usize * BLOCK;
        iso[start..start + bytes.len()].copy_from_slice(&bytes);
    }
    {
        let lsb_start = joliet_pt_lsb_lba as usize * BLOCK;
        iso[lsb_start..lsb_start + joliet_pt_lsb.len()].copy_from_slice(&joliet_pt_lsb);
        let msb_start = joliet_pt_msb_lba as usize * BLOCK;
        iso[msb_start..msb_start + joliet_pt_msb.len()].copy_from_slice(&joliet_pt_msb);
    }

    // Ghi dữ liệu toàn bộ blob
    for (blob, &extent) in blobs.iter().zip(&blob_extents) {
        let start = extent as usize * BLOCK;
        iso[start..start + blob.len()].copy_from_slice(blob);
    }

    fs::write(output, iso)
}

fn version(path: &Path) -> Option<(u64, u64)> {
    if path.extension()?.to_str()? != "iso" {
        return None;
    }
    let (major, minor) = path
        .file_stem()?
        .to_str()?
        .strip_prefix("EasyOS v")?
        .split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

pub fn export_versioned(source: &Path, directory: &Path) -> io::Result<PathBuf> {
    fs::create_dir_all(directory)?;
    let latest = fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter_map(|entry| version(&entry.path()))
        .max()
        .unwrap_or((0, 0));
    let (mut major, mut minor) = latest;
    let data = fs::read(source)?;
    loop {
        if minor >= 99 {
            major = major
                .checked_add(1)
                .ok_or_else(|| io::Error::other("ISO version overflow"))?;
            minor = 1;
        } else {
            minor = minor
                .checked_add(1)
                .ok_or_else(|| io::Error::other("ISO version overflow"))?;
        }
        let path = directory.join(format!("EasyOS v{major}.{minor}.iso"));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                if let Err(error) = file.write_all(&data).and_then(|_| file.sync_all()) {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(error);
                }
                return Ok(path);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tạo ảnh phân vùng FAT32 lớn (34 MiB) giống `bootloader::UefiBoot` để kiểm tra khả năng nén gọn.
    fn make_bloated_fat32_esp(bootx64: &[u8], extra_file: &[u8]) -> Vec<u8> {
        let total_sectors = 70_000usize; // ~34.1 MiB (FAT32)
        let reserved = 32usize;
        let fat_sectors = 544usize;
        let num_fats = 2usize;
        let first_data = reserved + num_fats * fat_sectors;
        let mut img = vec![0u8; total_sectors * SECTOR_512];

        img[0..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
        img[3..11].copy_from_slice(b"MSDOS5.0");
        img[11..13].copy_from_slice(&512u16.to_le_bytes());
        img[13] = 1;
        img[14..16].copy_from_slice(&(reserved as u16).to_le_bytes());
        img[16] = num_fats as u8;
        img[32..36].copy_from_slice(&(total_sectors as u32).to_le_bytes());
        img[36..40].copy_from_slice(&(fat_sectors as u32).to_le_bytes());
        img[44..48].copy_from_slice(&2u32.to_le_bytes());
        img[82..90].copy_from_slice(b"FAT32   ");
        img[510] = 0x55;
        img[511] = 0xAA;

        let set_fat = |buf: &mut [u8], cluster: u32, val: u32| {
            let off = reserved * SECTOR_512 + (cluster as usize) * 4;
            buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
        };
        let cluster_off = |c: u32| (first_data + (c as usize - 2)) * SECTOR_512;

        for c in 0..=6 {
            set_fat(&mut img, c, if c == 0 { 0x0FFF_FFF8 } else { 0x0FFF_FFFF });
        }

        let root_off = cluster_off(2);
        img[root_off..root_off + 11].copy_from_slice(b"EFI        ");
        img[root_off + 11] = 0x10;
        img[root_off + 26..root_off + 28].copy_from_slice(&3u16.to_le_bytes());

        let short = *b"EASYOS~1BIN";
        let cs = short
            .iter()
            .fold(0u8, |acc, &b| acc.rotate_right(1).wrapping_add(b));
        let lfn_chars: Vec<u16> = "easyos-kernel.bin".encode_utf16().collect();
        let write_lfn = |slot: &mut [u8], seq: u8, slice: &[u16]| {
            slot[0] = seq;
            slot[11] = 0x0F;
            slot[13] = cs;
            let mut buf13 = [0xFFFFu16; 13];
            for (i, &ch) in slice.iter().take(13).enumerate() {
                buf13[i] = ch;
            }
            if slice.len() < 13 {
                buf13[slice.len()] = 0x0000;
            }
            for i in 0..5 {
                slot[1 + i * 2..3 + i * 2].copy_from_slice(&buf13[i].to_le_bytes());
            }
            for i in 0..6 {
                slot[14 + i * 2..16 + i * 2].copy_from_slice(&buf13[5 + i].to_le_bytes());
            }
            for i in 0..2 {
                slot[28 + i * 2..30 + i * 2].copy_from_slice(&buf13[11 + i].to_le_bytes());
            }
        };
        write_lfn(&mut img[root_off + 32..root_off + 64], 0x42, &lfn_chars[13..]);
        write_lfn(&mut img[root_off + 64..root_off + 96], 0x01, &lfn_chars[..13]);
        let sf = &mut img[root_off + 96..root_off + 128];
        sf[0..11].copy_from_slice(&short);
        sf[11] = 0x20;
        sf[26..28].copy_from_slice(&6u16.to_le_bytes());
        sf[28..32].copy_from_slice(&(extra_file.len() as u32).to_le_bytes());

        let efi_off = cluster_off(3);
        img[efi_off..efi_off + 11].copy_from_slice(b"BOOT       ");
        img[efi_off + 11] = 0x10;
        img[efi_off + 26..efi_off + 28].copy_from_slice(&4u16.to_le_bytes());

        let boot_off = cluster_off(4);
        img[boot_off..boot_off + 11].copy_from_slice(b"BOOTX64 EFI");
        img[boot_off + 11] = 0x20;
        img[boot_off + 26..boot_off + 28].copy_from_slice(&5u16.to_le_bytes());
        img[boot_off + 28..boot_off + 32].copy_from_slice(&(bootx64.len() as u32).to_le_bytes());

        let f5 = cluster_off(5);
        img[f5..f5 + bootx64.len()].copy_from_slice(bootx64);
        let f6 = cluster_off(6);
        img[f6..f6 + extra_file.len()].copy_from_slice(extra_file);

        img
    }

    fn wrap_in_gpt(esp: &[u8]) -> Vec<u8> {
        let first_lba = 34u64;
        let esp_sectors = esp.len().div_ceil(SECTOR_512) as u64;
        let last_lba = first_lba + esp_sectors - 1;
        let total_lbas = last_lba + 34;
        let mut disk = vec![0u8; total_lbas as usize * SECTOR_512];

        disk[446 + 4] = 0xEE;
        disk[446 + 8..446 + 12].copy_from_slice(&1u32.to_le_bytes());
        disk[446 + 12..446 + 16].copy_from_slice(&((total_lbas - 1) as u32).to_le_bytes());
        disk[510] = 0x55;
        disk[511] = 0xAA;

        let hdr = &mut disk[512..1024];
        hdr[0..8].copy_from_slice(b"EFI PART");
        hdr[72..80].copy_from_slice(&2u64.to_le_bytes());
        hdr[80..84].copy_from_slice(&128u32.to_le_bytes());
        hdr[84..88].copy_from_slice(&128u32.to_le_bytes());

        let pe = &mut disk[1024..1152];
        pe[0..16].copy_from_slice(&[
            0x28, 0x73, 0x2A, 0xC1, 0x1F, 0xF8, 0xD2, 0x11, 0xBA, 0x4B, 0x00, 0xA0, 0xC9, 0x3E,
            0xC9, 0x3B,
        ]);
        pe[32..40].copy_from_slice(&first_lba.to_le_bytes());
        pe[40..48].copy_from_slice(&last_lba.to_le_bytes());

        let start = first_lba as usize * SECTOR_512;
        disk[start..start + esp.len()].copy_from_slice(esp);
        disk
    }

    fn find_iso_record(iso: &[u8], dir_lba: u32, dir_len: u32, target: &[u8]) -> Option<(u32, u32, bool)> {
        let base = dir_lba as usize * BLOCK;
        let end = base + dir_len as usize;
        let mut pos = base;
        while pos < end {
            let rec_len = iso[pos] as usize;
            if rec_len == 0 {
                pos = (pos / BLOCK + 1) * BLOCK;
                continue;
            }
            let name_len = iso[pos + 32] as usize;
            let name = &iso[pos + 33..pos + 33 + name_len];
            if name == target {
                let ext = u32::from_le_bytes(iso[pos + 2..pos + 6].try_into().ok()?);
                let len = u32::from_le_bytes(iso[pos + 10..pos + 14].try_into().ok()?);
                let is_dir = iso[pos + 25] & 2 != 0;
                return Some((ext, len, is_dir));
            }
            pos += rec_len;
        }
        None
    }

    #[test]
    fn compact_dual_boot_iso_eliminates_padding_and_shares_extents() {
        let base_dir = std::env::current_dir()
            .unwrap()
            .join("Logs")
            .join(format!("iso_compact_test_{}", std::process::id()));
        let assets = base_dir.join("assets");
        let fonts = base_dir.join("fonts");
        fs::create_dir_all(&assets).unwrap();
        fs::create_dir_all(&fonts).unwrap();

        fs::write(assets.join("grldr"), b"GRLDR_BINARY_DATA").unwrap();
        fs::write(assets.join("COPYING"), b"GPLv2").unwrap();
        fs::write(assets.join("source.zip"), b"PK\x03\x04").unwrap();
        fs::write(fonts.join("JetBrainsMono-OFL.txt"), b"OFL").unwrap();

        let bios_path = base_dir.join("bios.img");
        let uefi_path = base_dir.join("uefi.img");
        let out_iso = base_dir.join("out.iso");

        let efi_payload = vec![0x5Au8; 64 * 1024]; // 64 KiB
        let extra_payload = vec![0xA5u8; 256 * 1024]; // 256 KiB
        let bloated_fat32 = make_bloated_fat32_esp(&efi_payload, &extra_payload);
        let gpt_uefi = wrap_in_gpt(&bloated_fat32);
        assert!(gpt_uefi.len() > 34 * 1024 * 1024);

        fs::write(&bios_path, vec![0x11u8; 512 * 1024]).unwrap();
        fs::write(&uefi_path, &gpt_uefi).unwrap();

        create_dual_boot(&bios_path, &uefi_path, &assets, &out_iso).unwrap();
        let iso = fs::read(&out_iso).unwrap();

        // 34 MiB GPT+FAT32 image nen lai chi con ~1 MiB ISO!
        assert!(
            iso.len() < 2 * 1024 * 1024,
            "ISO qua lon ({} bytes), chua duoc compact",
            iso.len()
        );

        // 1. Kiem tra Hybrid MBR tro dung toi compact FAT ESP
        assert_eq!(&iso[510..512], &[0x55, 0xAA]);
        assert_eq!(iso[446 + 4], 0xEF);
        let mbr_start_lba = u32::from_le_bytes(iso[446 + 8..446 + 12].try_into().unwrap());
        let mbr_sectors = u32::from_le_bytes(iso[446 + 12..446 + 16].try_into().unwrap());
        let esp_start_byte = mbr_start_lba as usize * SECTOR_512;
        let esp_slice = &iso[esp_start_byte..esp_start_byte + mbr_sectors as usize * SECTOR_512];
        assert!(is_fat_bpb(esp_slice));

        // 2. Kiem tra El Torito Boot Catalog
        let boot_cat_lba =
            u32::from_le_bytes(iso[17 * BLOCK + 71..17 * BLOCK + 75].try_into().unwrap());
        let cat = &iso[boot_cat_lba as usize * BLOCK..(boot_cat_lba as usize + 1) * BLOCK];
        assert_eq!(cat[64], 0x91);
        assert_eq!(cat[65], 0xEF);
        let uefi_iso_lba = u32::from_le_bytes(cat[104..108].try_into().unwrap());
        assert_eq!(uefi_iso_lba * 4, mbr_start_lba);

        // 3. Kiem tra ISO 9660 /EFI/BOOT/BOOTX64.EFI;1 nam ben trong vung ESP (zero-copy)
        let pvd = &iso[16 * BLOCK..17 * BLOCK];
        let root_lba = u32::from_le_bytes(pvd[158..162].try_into().unwrap());
        let root_len = u32::from_le_bytes(pvd[166..170].try_into().unwrap());
        let (efi_lba, efi_len, efi_dir) =
            find_iso_record(&iso, root_lba, root_len, b"EFI").expect("EFI dir missing");
        assert!(efi_dir);
        let (boot_lba, boot_len, boot_dir) =
            find_iso_record(&iso, efi_lba, efi_len, b"BOOT").expect("BOOT dir missing");
        assert!(boot_dir);
        let (x64_lba, x64_len, _) =
            find_iso_record(&iso, boot_lba, boot_len, b"BOOTX64.EFI;1")
                .expect("BOOTX64.EFI missing");
        assert!(x64_lba > uefi_iso_lba);
        assert_eq!(
            &iso[x64_lba as usize * BLOCK..x64_lba as usize * BLOCK + x64_len as usize],
            efi_payload.as_slice()
        );

        // 4. Kiem tra Joliet LFN "easyos-kernel.bin" cung dung chung vung ESP
        let svd = &iso[18 * BLOCK..19 * BLOCK];
        let j_root_lba = u32::from_le_bytes(svd[158..162].try_into().unwrap());
        let j_root_len = u32::from_le_bytes(svd[166..170].try_into().unwrap());
        let target_lfn: Vec<u8> = "easyos-kernel.bin"
            .encode_utf16()
            .flat_map(u16::to_be_bytes)
            .collect();
        let (k_lba, k_len, _) = find_iso_record(&iso, j_root_lba, j_root_len, &target_lfn)
            .expect("Joliet LFN file missing");
        assert!(k_lba > uefi_iso_lba);
        assert_eq!(
            &iso[k_lba as usize * BLOCK..k_lba as usize * BLOCK + k_len as usize],
            extra_payload.as_slice()
        );

        fs::remove_dir_all(&base_dir).unwrap();
    }

    #[test]
    fn merge_fat_images_contains_required_files_and_clean_83_names() {
        // Ảnh FAT kiểu BIOS: boot-stage-3/4 + kernel-x86_64 trong thư mục gốc
        let bios_nodes = vec![
            FatNode::File {
                name: "STAGE-3".to_string(),
                data: b"stage3 payload".to_vec(),
            },
            FatNode::File {
                name: "STAGE-4".to_string(),
                data: b"stage4 payload".to_vec(),
            },
            FatNode::File {
                name: "KERNEL-X86_64".to_string(),
                data: b"kernel payload".to_vec(),
            },
        ];
        let bios_fat = build_compact_fat_esp(&bios_nodes, 16).unwrap().image;

        // Ảnh FAT kiểu UEFI: EFI/BOOT/BOOTX64.EFI
        let uefi_nodes = vec![FatNode::Dir {
            name: "EFI".to_string(),
            children: vec![FatNode::Dir {
                name: "BOOT".to_string(),
                children: vec![FatNode::File {
                    name: "BOOTX64.EFI".to_string(),
                    data: b"efi payload".to_vec(),
                }],
            }],
        }];
        let uefi_fat = build_compact_fat_esp(&uefi_nodes, 16).unwrap().image;

        // Gộp: UEFI làm primary, BIOS làm secondary
        let merged = merge_fat_images(&uefi_fat, &bios_fat, 4096).unwrap();

        // Xác nhận có đủ tệp bắt buộc
        assert!(
            verify_merged_fat_contents(&merged),
            "Merged FAT thiếu tệp bắt buộc (efi/boot/bootx64.efi, kernel-x86_64, boot-stage-3/4)"
        );

        // Xác nhận tên 8.3 không bị đổi thành ~1
        let fs = FatFs::parse(&merged).unwrap();
        let root = fs.read_root();
        let mut names: Vec<String> = Vec::new();

        fn collect_names(nodes: &[FatNode], out: &mut Vec<String>) {
            for node in nodes {
                match node {
                    FatNode::File { name, .. } => out.push(name.clone()),
                    FatNode::Dir { name, children } => {
                        out.push(name.clone());
                        collect_names(children, out);
                    }
                }
            }
        }

        collect_names(&root, &mut names);
        for name in &names {
            assert!(!name.contains('~'), "Tên 8.3 không được chứa ~: {name}");
        }
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("stage-3")));
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("stage-4")));
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("kernel-x86_64")));
        assert!(names.iter().any(|n| n.eq_ignore_ascii_case("bootx64.efi")));
    }
}
