//! Trình đọc HFS+ chỉ-đọc (chế độ cứu hộ) tích hợp vào VFS như một FileSystem.
//! - Volume header tại byte 1024 ("H+" / "HX"), block 512 B – 1 MiB.
//! - Catalog B-tree: duyệt lá tuần tự (không cần khóa nhị phân) cho readdir,
//!   lookup và stat theo CNID; ghi đè tên Unicode (UTF-16BE → UTF-8, cắt 32B).
//! - File data: 8 extent của data fork trong bản ghi + B-tree extent tràn
//!   (overflow) cho tệp phân mảnh; tài nguyên (resource fork) không hiển thị.
//! - Ngày giờ HFS (giây từ 1904) đổi sang Unix. Journal KHÔNG phát lại.
//! Không hỗ trợ: ghi, nén, mã hóa (FileVault), HFS (hệ cũ "BD").
use crate::{
    ahci::DiskSource as Disk,
    block::BlockDevice,
    vfs::{FileSystem, Inode, Name, Result, Stat},
};
#[cfg(not(test))]
use spin::Mutex;

#[cfg(test)]
mod host_sync {
    use core::{
        cell::UnsafeCell,
        ops::{Deref, DerefMut},
    };
    pub struct Mutex<T>(UnsafeCell<T>);
    unsafe impl<T> Sync for Mutex<T> {}
    impl<T> Mutex<T> {
        pub const fn new(v: T) -> Self {
            Self(UnsafeCell::new(v))
        }
        pub fn lock(&self) -> Guard<'_, T> {
            Guard(self)
        }
    }
    pub struct Guard<'a, T>(&'a Mutex<T>);
    impl<T> Deref for Guard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            unsafe { &*self.0.0.get() }
        }
    }
    impl<T> DerefMut for Guard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            unsafe { &mut *self.0.0.get() }
        }
    }
}
#[cfg(test)]
use host_sync::Mutex;

// ============================================================================
// HẰNG SỐ & ĐỌC VOLUME HEADER
// ============================================================================

/// Volume header tại byte 1024 (sector LBA +2).
const VH_SECTOR: u64 = 2;
const MAX_BLOCK: u64 = 1 << 20;
/// Node catalog lớn nhất đọc được (đệm trong Core, tránh stack lớn).
const MAX_NODE: usize = 32768;
const MAX_LISTED: usize = 64;
const NAME_MAX: usize = 32;
/// Số extent tối đa gom cho một tệp (mỗi bản ghi overflow có 8).
const MAX_EXTENTS: usize = 96;

const SIG_HFS_PLUS: u16 = 0x482B; // "H+" (u16_at đọc big-endian)
const SIG_HFSX: u16 = 0x4858; // "HX" — biến thể phân biệt hoa thường

// CNID đặc biệt.
const ROOT_PARENT_ID: u32 = 1;
const ROOT_ID: u32 = 2;
const EXTENTS_FILE_ID: u32 = 3;
const CATALOG_FILE_ID: u32 = 4;

// Loại bản ghi catalog.
const REC_FOLDER: u16 = 1;
const REC_FILE: u16 = 2;
const REC_FOLDER_THREAD: u16 = 3;
const REC_FILE_THREAD: u16 = 4;

// Loại node B-tree.
const NODE_LEAF: i8 = -1;

// Loại fork trong key overflow.
const FORK_DATA: u8 = 0;

const JOURNALED_MASK: u32 = 1 << 29;

const HFS_EPOCH_UNIX: i64 = 2_082_844_800; // 1904 → 1970

/// Ngày HFS (u32 giây từ 1904) → Unix giây.
fn hfs_time(v: u32) -> u64 {
    (v as i64 - HFS_EPOCH_UNIX).max(0) as u64
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_be_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_be_bytes([
        b[o],
        b[o + 1],
        b[o + 2],
        b[o + 3],
        b[o + 4],
        b[o + 5],
        b[o + 6],
        b[o + 7],
    ])
}

/// Đọc volume header (512 byte tại byte 1024). Trả None nếu không phải HFS+.
fn read_vh(d: &mut impl BlockDevice, base: u64, vh: &mut [u8; 512]) -> Option<()> {
    let mut s = [0u8; 512];
    d.read(base + VH_SECTOR, &mut s).ok()?;
    *vh = s;
    let sig = u16_at(vh, 0);
    (sig == SIG_HFS_PLUS || sig == SIG_HFSX).then_some(())
}

pub fn probe(d: &mut impl BlockDevice, base: u64) -> bool {
    let mut vh = [0u8; 512];
    if read_vh(d, base, &mut vh).is_none() {
        return false;
    }
    let bs = u32_at(&vh, 40) as u64;
    (512..=MAX_BLOCK).contains(&bs) && bs.is_power_of_two()
}


// ============================================================================
// CHUYỂN TÊN UTF-16BE → UTF-8 (giới hạn 32 byte, cắt tại biên ký tự)
// ============================================================================

fn utf16_to_utf8(units: &[u16], out: &mut [u8; NAME_MAX]) -> usize {
    let mut n = 0usize;
    let mut i = 0usize;
    while i < units.len() {
        let u = units[i];
        let ch = if (0xD800..0xDC00).contains(&u) {
            // Cặp thay thế: ghép nếu số tiếp theo hợp lệ, ngược lại U+FFFD.
            if i + 1 < units.len() && (0xDC00..0xE000).contains(&units[i + 1]) {
                let c = 0x10000u32 + ((u as u32 - 0xD800) << 10) + (units[i + 1] as u32 - 0xDC00);
                i += 2;
                c
            } else {
                i += 1;
                0xFFFD
            }
        } else if (0xDC00..0xE000).contains(&u) {
            i += 1;
            0xFFFD
        } else {
            i += 1;
            u as u32
        };
        let len = if ch < 0x80 {
            1
        } else if ch < 0x800 {
            2
        } else if ch < 0x10000 {
            3
        } else {
            4
        };
        if n + len > out.len() {
            break;
        }
        match len {
            1 => {
                out[n] = ch as u8;
            }
            2 => {
                out[n] = 0xC0 | (ch >> 6) as u8;
                out[n + 1] = 0x80 | (ch & 0x3F) as u8;
            }
            3 => {
                out[n] = 0xE0 | (ch >> 12) as u8;
                out[n + 1] = 0x80 | ((ch >> 6) & 0x3F) as u8;
                out[n + 2] = 0x80 | (ch & 0x3F) as u8;
            }
            _ => {
                out[n] = 0xF0 | (ch >> 18) as u8;
                out[n + 1] = 0x80 | ((ch >> 12) & 0x3F) as u8;
                out[n + 2] = 0x80 | ((ch >> 6) & 0x3F) as u8;
                out[n + 3] = 0x80 | (ch & 0x3F) as u8;
            }
        }
        n += len;
    }
    n
}

fn ascii_lower(b: &[u8]) -> [u8; NAME_MAX] {
    let mut out = [0u8; NAME_MAX];
    for (i, &c) in b.iter().enumerate().take(NAME_MAX) {
        out[i] = c.to_ascii_lowercase();
    }
    out
}

// ============================================================================
// ĐỌC NODE B-TREE (dùng chung cho mount / nhãn / Core)
// ============================================================================

/// Đọc một node B-tree qua danh sách extent vào buf. Trả độ dài đã đọc.
fn read_node_into(
    d: &mut impl BlockDevice,
    base: u64,
    block_size: u64,
    f: &ForkExt,
    node_size: u32,
    index: u64,
    buf: &mut [u8],
) -> Result<usize> {
    let ns = node_size as usize;
    if ns == 0 || ns > buf.len() || ns % 512 != 0 {
        return Err("HFS+: kích thước node không hỗ trợ.");
    }
    let spb = block_size / 512;
    let node_off = index * ns as u64;
    let mut pos = 0u64;
    let mut done = 0usize;
    while done < ns {
        let byte = node_off + done as u64;
        // Tìm extent chứa byte này.
        let mut found = None;
        let mut acc = 0u64;
        for e in &f.list[..f.count] {
            let len = e.count * block_size;
            if byte < acc + len {
                let in_ext = byte - acc;
                found = Some(base + (e.start * spb + in_ext / 512));
                break;
            }
            acc += len;
        }
        let lba = found.ok_or("HFS+: đọc ngoài phạm vi fork.")?;
        let mut s = [0u8; 512];
        d.read(lba, &mut s).map_err(|_| "HFS+: lỗi đọc đĩa.")?;
        buf[done..done + 512].copy_from_slice(&s);
        done += 512;
        pos += 512;
    }
    let _ = pos;
    Ok(ns)
}

/// Phân tích fork 80 byte từ volume header (tại offset ).
fn vh_fork(vh: &[u8; 512], at: usize, base: &ForkExt) -> ForkExt {
    let mut me = ForkExt::EMPTY;
    me.logical_size = u64_at(vh, at);
    for i in 0..8 {
        let e = at + 16 + i * 8;
        let (start, count) = (u32_at(vh, e) as u64, u32_at(vh, e + 4) as u64);
        if start == 0 && count == 0 {
            break;
        }
        if me.count >= MAX_EXTENTS {
            me.truncated = true;
            break;
        }
        me.list[me.count] = Ext { start, count };
        me.count += 1;
    }
    for e in &base.list[..base.count] {
        if me.count >= MAX_EXTENTS {
            me.truncated = true;
            break;
        }
        me.list[me.count] = *e;
        me.count += 1;
    }
    me
}

/// Tên Unicode từ khóa catalog (u16 độ dài + UTF-16BE) → UTF-8.
fn key_name(node: &[u8], at: usize, out: &mut [u8; NAME_MAX]) -> usize {
    let n = u16_at(node, at) as usize;
    let units_end = (at + 2 + n * 2).min(node.len());
    let cnt = (units_end - at - 2) / 2;
    let mut units = [0u16; 256];
    for i in 0..cnt.min(256) {
        units[i] = u16_at(node, at + 2 + i * 2);
    }
    utf16_to_utf8(&units[..cnt.min(256)], out)
}

/// Nhãn volume: bản ghi thư mục gốc dưới cha = 1 (CNID 2 mang tên đĩa).
pub fn volume_label(d: &mut impl BlockDevice, base: u64, out: &mut [u8]) -> Option<usize> {
    let mut vh = [0u8; 512];
    read_vh(d, base, &mut vh)?;
    let block_size = u32_at(&vh, 40) as u64;
    let cat = vh_fork(&vh, 272, &ForkExt::EMPTY);
    // Node 0 = descriptor 14B + BTHeaderRec: nodeSize @32, firstLeafNode @24.
    let mut head = [0u8; 512];
    {
        let mut s = [0u8; 512];
        let mut acc = 0u64;
        let mut lba = None;
        for e in &cat.list[..cat.count] {
            let len = e.count * block_size;
            if acc + len > 0 {
                lba = Some(base + e.start * (block_size / 512));
                break;
            }
            acc += len;
        }
        let lba = lba?;
        d.read(lba, &mut s).ok()?;
        head.copy_from_slice(&s);
    }
    let node_size = u32_at(&head, 32);
    let first_leaf = u32_at(&head, 24);
    if !(512..=MAX_NODE as u32).contains(&node_size) || node_size % 512 != 0 {
        return None;
    }
    let mut node = [0u8; MAX_NODE];
    let mut cur = first_leaf;
    let mut hops = 0u32;
    while cur != 0 && hops < 65536 {
        hops += 1;
        let len = read_node_into(d, base, block_size, &cat, node_size, cur as u64, &mut node).ok()?;
        let node = &node[..len];
        if node[8] != NODE_LEAF as u8 {
            return None; // chuỗi lá bắt đầu sai cấu trúc
        }
        let nrec = u16_at(node, 10) as usize;
        for r in 0..nrec {
            let rec_off = u16_at(node, len - 2 * (r + 1)) as usize;
            if rec_off + 8 > len {
                continue;
            }
            let parent = u32_at(node, rec_off + 2);
            if parent != ROOT_PARENT_ID {
                continue;
            }
            let klen = u16_at(node, rec_off) as usize;
            if klen < 6 {
                continue;
            }
            let rect = rec_off + 2 + klen;
            if rect + 2 > len {
                continue;
            }
            // Chỉ nhận bản ghi thư mục (loại 1); thread (3) của gốc tên rỗng.
            if u16_at(node, rect) != REC_FOLDER {
                continue;
            }
            let mut name = [0u8; NAME_MAX];
            let n = key_name(node, rec_off + 6, &mut name);
            let n = n.min(out.len());
            out[..n].copy_from_slice(&name[..n]);
            return Some(n);
        }
        cur = u32_at(node, 0); // fLink
    }
    None
}

// ============================================================================
// EXTENT & FORK
// ============================================================================

#[derive(Clone, Copy)]
struct Ext {
    start: u64,
    count: u64,
}

/// Danh sách extent của một fork (catalog / overflow / tệp thường).
#[derive(Clone, Copy)]
struct ForkExt {
    logical_size: u64,
    list: [Ext; MAX_EXTENTS],
    count: usize,
    truncated: bool,
}

impl ForkExt {
    const EMPTY: Self = Self {
        logical_size: 0,
        list: [Ext { start: 0, count: 0 }; MAX_EXTENTS],
        count: 0,
        truncated: false,
    };

    /// Phân tích ForkData 80 byte (logicalSize @0, 8 extent @16) và nối thêm
    /// extent tràn đã gom sẵn trong `base` (cho fork hệ thống hoặc tệp).
    fn parse(f: &[u8], base: &Self) -> Option<Self> {
        if f.len() < 80 {
            return None;
        }
        let mut me = Self::EMPTY;
        me.logical_size = u64_at(f, 0);
        for i in 0..8 {
            let at = 16 + i * 8;
            let (start, count) = (u32_at(f, at) as u64, u32_at(f, at + 4) as u64);
            if start == 0 && count == 0 {
                break;
            }
            if me.count >= MAX_EXTENTS {
                me.truncated = true;
                break;
            }
            me.list[me.count] = Ext { start, count };
            me.count += 1;
        }
        for e in &base.list[..base.count] {
            if me.count >= MAX_EXTENTS {
                me.truncated = true;
                break;
            }
            me.list[me.count] = *e;
            me.count += 1;
        }
        Some(me)
    }
}

/// Block 512B (tính trong phân vùng) chứa byte offset `byte` của fork.
fn fork_lba(f: &ForkExt, block_size: u64, byte: u64) -> Option<u64> {
    let spb = block_size / 512;
    let mut acc = 0u64;
    for e in &f.list[..f.count] {
        let len = e.count * block_size;
        if byte < acc + len {
            let in_ext = byte - acc;
            return Some(e.start * spb + in_ext / 512);
        }
        acc += len;
    }
    None
}

// ============================================================================
// CORE
// ============================================================================

struct Core {
    disk: Option<Disk>,
    part_lba: u64,
    block_size: u64,
    /// HFSX phân biệt hoa thường; HFS+ thường thì không.
    case_sensitive: bool,
    cat: ForkExt,
    cat_node_size: u32,
    cat_first_leaf: u32,
    ovf: ForkExt,
    ovf_node_size: u32,
    ovf_first_leaf: u32,
    label: [u8; NAME_MAX],
    label_len: usize,
    /// Đệm node dùng chung (tránh mảng lớn trên stack).
    node_buf: [u8; MAX_NODE],
}

/// Bản ghi catalog đã sao chép (thư mục 88B / tệp 200B).
#[derive(Clone, Copy)]
struct CatRec {
    parent: u32,
    id: u32,
    rect: u16,
    name: [u8; NAME_MAX],
    name_len: usize,
    data: [u8; 248],
    data_len: usize,
}

impl Core {
    /// Đọc một node B-tree vào node_buf; trả độ dài dữ liệu.
    fn read_node(&mut self, f: &ForkExt, node_size: u32, index: u64) -> Result<usize> {
        let Core {
            disk,
            part_lba,
            block_size,
            node_buf,
            ..
        } = self;
        let disk = match disk.as_mut() {
            Some(d) => d,
            None => return Err("HFS+ chưa gắn kết."),
        };
        read_node_into(disk, *part_lba, *block_size, f, node_size, index, node_buf)
    }

    /// Gom extent tràn của (fileID, forkType) từ B-tree overflow vào `out`.
    fn collect_overflow(&mut self, file_id: u32, fork: u8, out: &mut ForkExt) -> Result<()> {
        if self.ovf.count == 0 || self.ovf_node_size == 0 || self.ovf_first_leaf == 0 {
            return Ok(());
        }
        let ovf = self.ovf;
        let ns = self.ovf_node_size;
        let mut cur = self.ovf_first_leaf;
        let mut hops = 0u32;
        while cur != 0 && hops < 65536 {
            hops += 1;
            let len = self.read_node(&ovf, ns, cur as u64)?;
            let flink = u32_at(&self.node_buf, 0);
            if self.node_buf[8] as i8 != NODE_LEAF {
                return Err("HFS+: cấu trúc overflow hỏng.");
            }
            let nrec = u16_at(&self.node_buf, 10) as usize;
            for r in 0..nrec {
                let rec_off = u16_at(&self.node_buf, len - 2 * (r + 1)) as usize;
                if rec_off + 8 > len {
                    continue;
                }
                let klen = u16_at(&self.node_buf, rec_off) as usize;
                if klen < 7 {
                    continue;
                }
                if u32_at(&self.node_buf, rec_off + 2) != file_id
                    || self.node_buf[rec_off + 6] != fork
                {
                    continue;
                }
                let rect = rec_off + 2 + klen;
                for i in 0..8 {
                    let at = rect + i * 8;
                    if at + 8 > len {
                        break;
                    }
                    let (start, count) = (
                        u32_at(&self.node_buf, at) as u64,
                        u32_at(&self.node_buf, at + 4) as u64,
                    );
                    if start == 0 && count == 0 {
                        break;
                    }
                    if out.count >= MAX_EXTENTS {
                        out.truncated = true;
                        return Ok(());
                    }
                    out.list[out.count] = Ext { start, count };
                    out.count += 1;
                }
            }
            cur = flink;
        }
        Ok(())
    }

    /// Bản ghi thư mục/tệp tại một offset của node lá hiện hành; None với
    /// các loại bản ghi khác (thread record...). Dùng chung cho scan/find.
    fn rec_at(&self, rec_off: usize, len: usize) -> Option<CatRec> {
        let klen = u16_at(&self.node_buf, rec_off) as usize;
        if klen < 6 {
            return None;
        }
        let rect_at = rec_off + 2 + klen;
        if rect_at + 2 > len {
            return None;
        }
        let rect = u16_at(&self.node_buf, rect_at);
        if rect != REC_FOLDER && rect != REC_FILE {
            return None;
        }
        if rect_at + 44 > len {
            return None;
        }
        let mut e = CatRec {
            parent: u32_at(&self.node_buf, rec_off + 2),
            // Thư mục & tệp đều lưu id (folderID/fileID) tại offset 40.
            id: u32_at(&self.node_buf, rect_at + 40),
            rect,
            name: [0; NAME_MAX],
            name_len: 0,
            data: [0; 248],
            data_len: 0,
        };
        e.name_len = key_name(&self.node_buf, rec_off + 6, &mut e.name);
        let end = (rect_at + 248).min(len);
        e.data_len = end - rect_at;
        e.data[..e.data_len].copy_from_slice(&self.node_buf[rect_at..end]);
        Some(e)
    }

    /// Duyệt lá catalog, gom bản ghi khớp bộ lọc (một trong hai Some).
    /// Dừng sớm khi `out` đầy (không đọc tiếp chuỗi lá).
    fn scan_catalog(
        &mut self,
        want_parent: Option<u32>,
        want_id: Option<u32>,
        out: &mut [Option<CatRec>],
    ) -> Result<usize> {
        let cat = self.cat;
        let ns = self.cat_node_size;
        if ns == 0 {
            return Err("HFS+ chưa gắn kết.");
        }
        let mut cur = self.cat_first_leaf;
        let mut hops = 0u32;
        let mut count = 0usize;
        while cur != 0 && hops < 65536 {
            hops += 1;
            let len = self.read_node(&cat, ns, cur as u64)?;
            let flink = u32_at(&self.node_buf, 0);
            if self.node_buf[8] as i8 != NODE_LEAF {
                return Err("HFS+: cấu trúc catalog hỏng.");
            }
            let nrec = u16_at(&self.node_buf, 10) as usize;
            for r in 0..nrec {
                let rec_off = u16_at(&self.node_buf, len - 2 * (r + 1)) as usize;
                if rec_off + 8 > len {
                    continue;
                }
                let Some(e) = self.rec_at(rec_off, len) else {
                    continue;
                };
                let matched = match (want_parent, want_id) {
                    (Some(p), _) => e.parent == p,
                    (_, Some(i)) => e.id == i,
                    _ => false,
                };
                if !matched {
                    continue;
                }
                if count >= out.len() {
                    return Ok(count); // đã đầy — caller xử lý phần dư
                }
                out[count] = Some(e);
                count += 1;
            }
            cur = flink;
        }
        Ok(count)
    }

    /// Tìm con trực tiếp theo tên trên TOÀN chuỗi lá (không giới hạn 64 mục
    /// đầu) — tệp nằm sau vị trí 64 của thư mục lớn vẫn tra được, dừng ngay
    /// khi gặp tên khớp.
    fn find_child(
        &mut self,
        dir_id: u32,
        target: &[u8; NAME_MAX],
        tlen: usize,
        fold: bool,
    ) -> Result<Option<CatRec>> {
        let cat = self.cat;
        let ns = self.cat_node_size;
        if ns == 0 {
            return Err("HFS+ chưa gắn kết.");
        }
        let mut cur = self.cat_first_leaf;
        let mut hops = 0u32;
        while cur != 0 && hops < 65536 {
            hops += 1;
            let len = self.read_node(&cat, ns, cur as u64)?;
            let flink = u32_at(&self.node_buf, 0);
            if self.node_buf[8] as i8 != NODE_LEAF {
                return Err("HFS+: cấu trúc catalog hỏng.");
            }
            let nrec = u16_at(&self.node_buf, 10) as usize;
            for r in 0..nrec {
                let rec_off = u16_at(&self.node_buf, len - 2 * (r + 1)) as usize;
                if rec_off + 8 > len {
                    continue;
                }
                let Some(e) = self.rec_at(rec_off, len) else {
                    continue;
                };
                if e.parent != dir_id {
                    continue;
                }
                let hit = if fold {
                    ascii_lower(&e.name[..e.name_len]) == ascii_lower(&target[..tlen])
                } else {
                    e.name[..e.name_len] == target[..tlen]
                };
                if hit {
                    return Ok(Some(e));
                }
            }
            cur = flink;
        }
        Ok(None)
    }

    /// Thống kê một CNID (quét catalog); `name` rỗng → lấy tên thật từ bản
    /// ghi (stat trước readdir vẫn hiện đúng tên).
    fn stat_internal(&mut self, id: u32, name: &str) -> Result<Stat> {
        let mut recs = [None, None];
        self.scan_catalog(None, Some(id), &mut recs)?;
        let e = recs.iter().flatten().next().ok_or("HFS+: không tìm thấy mục.")?;
        // Cha lấy từ bản ghi catalog (CNID cha); trước đây gán parent = chính
        // nó làm Vfs::path đi lên không dừng. Bản ghi gốc có cha =
        // kHFSRootParentID (1) → trả handle ROOT của VFS.
        let parent = if e.parent <= ROOT_PARENT_ID || e.parent == ROOT_ID {
            Inode::ROOT
        } else {
            Inode {
                index: e.parent as usize,
                generation: 1,
            }
        };
        let name = if name.is_empty() {
            core::str::from_utf8(&e.name[..e.name_len]).unwrap_or("")
        } else {
            name
        };
        let is_dir = e.rect == REC_FOLDER;
        let data = &e.data[..e.data_len];
        let (size, created, modified, accessed) = if is_dir {
            (
                0u64,
                hfs_time(u32_at(data, 44)),
                hfs_time(u32_at(data, 48)),
                hfs_time(u32_at(data, 56)),
            )
        } else {
            (
                u64_at(data, 88),
                hfs_time(u32_at(data, 44)),
                hfs_time(u32_at(data, 48)),
                hfs_time(u32_at(data, 56)),
            )
        };
        Ok(Stat {
            name: Name::new(name)?,
            is_dir,
            size: if is_dir { 0 } else { size },
            readonly: true,
            parent,
            created,
            accessed,
            modified,
        })
    }

    /// Danh sách extent data fork của tệp (8 trong bản ghi + overflow).
    fn file_fork(&mut self, id: u32, data: &[u8]) -> Result<ForkExt> {
        let mut ovf = ForkExt::EMPTY;
        self.collect_overflow(id, FORK_DATA, &mut ovf)?;
        // dataFork nằm ở offset 88 của bản ghi tệp (80 byte; sau permissions
        // 16B @64 + textEncoding @80 + reserved2 @84).
        let mut fb = [0u8; 80];
        let n = data.len().saturating_sub(88).min(80);
        fb[..n].copy_from_slice(&data[88..88 + n]);
        ForkExt::parse(&fb, &ovf).ok_or("HFS+: fork tệp hỏng.")
    }
}

// ============================================================================
// MOUNT & THÔNG TIN VOLUME
// ============================================================================

/// (total, free) byte từ volume header — cho hộp Thuộc tính.
pub fn space_usage(d: &mut impl BlockDevice, base: u64) -> Option<(u64, u64)> {
    let mut vh = [0u8; 512];
    read_vh(d, base, &mut vh)?;
    let bs = u32_at(&vh, 40) as u64;
    let total = u32_at(&vh, 44) as u64 * bs;
    let free = u32_at(&vh, 48) as u64 * bs;
    Some((total, free))
}

/// Đọc 512 byte đầu của fork (node 0) và trả (nodeSize, firstLeafNode).
fn fork_head(d: &mut impl BlockDevice, base: u64, f: &ForkExt, block_size: u64) -> Option<(u32, u32)> {
    let lba = base + fork_lba(f, block_size, 0)?;
    let mut s = [0u8; 512];
    d.read(lba, &mut s).ok()?;
    let node_size = u32_at(&s, 32);
    let first_leaf = u32_at(&s, 24);
    Some((node_size, first_leaf))
}

/// Hệ thống tệp HFS+ chỉ-đọc.
pub struct HfsFs {
    core: Mutex<Core>,
    mounted: bool,
}

impl HfsFs {
    pub const fn empty() -> Self {
        Self {
            core: Mutex::new(Core {
                disk: None,
                part_lba: 0,
                block_size: 0,
                case_sensitive: false,
                cat: ForkExt::EMPTY,
                cat_node_size: 0,
                cat_first_leaf: 0,
                ovf: ForkExt::EMPTY,
                ovf_node_size: 0,
                ovf_first_leaf: 0,
                label: [0; NAME_MAX],
                label_len: 0,
                node_buf: [0; MAX_NODE],
            }),
            mounted: false,
        }
    }

    pub fn mount(&mut self, mut disk: Disk, base: u64, _sectors: u64) -> Result<()> {
        let mut vh = [0u8; 512];
        read_vh(&mut disk, base, &mut vh).ok_or("Không phải phân vùng HFS+ hợp lệ.")?;
        let block_size = u32_at(&vh, 40) as u64;
        if !(512..=MAX_BLOCK).contains(&block_size) || !block_size.is_power_of_two() {
            return Err("HFS+: kích thước block không hỗ trợ.");
        }
        if u32_at(&vh, 44) == 0 {
            return Err("HFS+: volume không có block nào.");
        }
        if u32_at(&vh, 4) & JOURNALED_MASK != 0 {
            crate::serial_println!("[HFS+] journal chưa phát lại (fs chưa unmount sạch?).");
        }
        let case_sensitive = u16_at(&vh, 0) == SIG_HFSX;
        // Catalog B-tree: fork từ VH; node 0 cho nodeSize + lá đầu.
        let cat0 = vh_fork(&vh, 272, &ForkExt::EMPTY);
        if cat0.count == 0 {
            return Err("HFS+: catalog trống.");
        }
        let (cat_node_size, cat_first_leaf) =
            fork_head(&mut disk, base, &cat0, block_size).ok_or("HFS+: không đọc được catalog.")?;
        if !(512..=MAX_NODE as u32).contains(&cat_node_size) || cat_node_size % 512 != 0 {
            return Err("HFS+: node catalog không hỗ trợ.");
        }
        // B-tree extent tràn (nếu có).
        let ovf0 = vh_fork(&vh, 192, &ForkExt::EMPTY);
        let (ovf_node_size, ovf_first_leaf) = if ovf0.count > 0 && ovf0.logical_size > 0 {
            fork_head(&mut disk, base, &ovf0, block_size).unwrap_or((0, 0))
        } else {
            (0, 0)
        };
        let ovf = if ovf_node_size >= 512 && ovf_node_size as usize <= MAX_NODE {
            ovf0
        } else {
            ForkExt::EMPTY
        };
        let mut core = Core {
            disk: Some(disk),
            part_lba: base,
            block_size,
            case_sensitive,
            cat: ForkExt::EMPTY,
            cat_node_size,
            cat_first_leaf,
            ovf,
            ovf_node_size: if ovf.count > 0 { ovf_node_size } else { 0 },
            ovf_first_leaf: if ovf.count > 0 { ovf_first_leaf } else { 0 },
            label: [0; NAME_MAX],
            label_len: 0,
            node_buf: [0; MAX_NODE],
        };
        // Catalog bị phân mảnh quá 8 extent: nối extent tràn của CNID 4.
        let mut extra = ForkExt::EMPTY;
        core.collect_overflow(CATALOG_FILE_ID, FORK_DATA, &mut extra)?;
        core.cat = vh_fork(&vh, 272, &extra);
        // Xác minh: thư mục gốc (CNID 2) tồn tại → đồng thời lấy nhãn volume.
        let mut recs = [None; 4];
        let n = core.scan_catalog(Some(ROOT_PARENT_ID), None, &mut recs)?;
        let root = recs[..n]
            .iter()
            .flatten()
            .find(|e| e.rect == REC_FOLDER && e.id == ROOT_ID)
            .ok_or("HFS+: thư mục gốc không hợp lệ.")?;
        core.label = root.name;
        core.label_len = root.name_len;
        self.core = Mutex::new(core);
        self.mounted = true;
        Ok(())
    }
}

/// Dựng Stat từ bản ghi catalog đã sao chép.
fn stat_of_rec(e: &CatRec, parent: Inode) -> Result<Stat> {
    let is_dir = e.rect == REC_FOLDER;
    let data = &e.data[..e.data_len];
    let (size, created, modified, accessed) = if is_dir {
        (
            0u64,
            hfs_time(u32_at(data, 44)),
            hfs_time(u32_at(data, 48)),
            hfs_time(u32_at(data, 56)),
        )
    } else {
        (
            u64_at(data, 88),
            hfs_time(u32_at(data, 44)),
            hfs_time(u32_at(data, 48)),
            hfs_time(u32_at(data, 56)),
        )
    };
    Ok(Stat {
        name: Name::new(core::str::from_utf8(&e.name[..e.name_len]).unwrap_or(""))?,
        is_dir,
        size: if is_dir { 0 } else { size },
        readonly: true,
        parent,
        created,
        accessed,
        modified,
    })
}

impl FileSystem for HfsFs {
    fn root(&self) -> Inode {
        Inode::ROOT
    }
    fn stat(&self, inode: Inode) -> Result<Stat> {
        if !self.mounted {
            return Err("HFS+ chưa gắn kết.");
        }
        if inode == Inode::ROOT {
            return Ok(Stat {
                name: Name::EMPTY,
                is_dir: true,
                size: 0,
                readonly: true,
                parent: Inode::ROOT,
                created: 0,
                accessed: 0,
                modified: 0,
            });
        }
        let id = inode.index as u32;
        if inode.index != id as usize || id < 2 {
            return Err("HFS+: CNID không hợp lệ.");
        }
        let mut guard = self.core.lock();
        guard.stat_internal(id, "")
    }
    fn readdir(
        &mut self,
        inode: Inode,
        visit: &mut dyn FnMut(Inode, Stat) -> Result<()>,
    ) -> Result<()> {
        if !self.mounted {
            return Err("HFS+ chưa gắn kết.");
        }
        let dir_id = if inode == Inode::ROOT {
            ROOT_ID
        } else {
            let v = inode.index as u32;
            if inode.index != v as usize || v < 2 {
                return Err("HFS+: CNID không hợp lệ.");
            }
            v
        };
        let stat_parent = if inode == Inode::ROOT { Inode::ROOT } else { inode };
        let mut guard = self.core.lock();
        // Thư mục lớn hơn 64 mục: hiện 64 mục ĐẦU TIÊN thay vì trả lỗi
        // (lỗi làm danh sách trắng hoàn toàn); scan_catalog dừng sớm khi đầy.
        let mut recs = [None; MAX_LISTED];
        let n = guard.scan_catalog(Some(dir_id), None, &mut recs)?;
        for e in recs[..n].iter().flatten() {
            let st = stat_of_rec(e, stat_parent)?;
            visit(
                Inode {
                    index: e.id as usize,
                    generation: 1,
                },
                st,
            )?;
        }
        Ok(())
    }
    fn lookup(&mut self, parent: Inode, name: &str) -> Result<Inode> {
        if !self.mounted {
            return Err("HFS+ chưa gắn kết.");
        }
        let dir_id = if parent == Inode::ROOT {
            ROOT_ID
        } else {
            let v = parent.index as u32;
            if parent.index != v as usize || v < 2 {
                return Err("HFS+: CNID không hợp lệ.");
            }
            v
        };
        let mut guard = self.core.lock();
        let fold = !guard.case_sensitive;
        let mut target = [0u8; NAME_MAX];
        let tb = name.as_bytes();
        let tlen = tb.len().min(NAME_MAX);
        target[..tlen].copy_from_slice(&tb[..tlen]);
        // Tra tên trên toàn chuỗi lá — thư mục lớn (hơn 64 mục) vẫn tìm được
        // tệp nằm sau vị trí 64.
        match guard.find_child(dir_id, &target, tlen, fold)? {
            Some(e) => Ok(Inode {
                index: e.id as usize,
                generation: 1,
            }),
            None => Err("Không tìm thấy mục."),
        }
    }
    fn create(&mut self, _parent: Inode, _name: &str, _directory: bool) -> Result<Inode> {
        Err("HFS+ chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn remove(&mut self, _inode: Inode) -> Result<()> {
        Err("HFS+ chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn rename(&mut self, _inode: Inode, _name: &str) -> Result<()> {
        Err("HFS+ chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn read_at(&mut self, inode: Inode, offset: u64, out: &mut [u8]) -> Result<usize> {
        if !self.mounted {
            return Err("HFS+ chưa gắn kết.");
        }
        if out.is_empty() {
            return Ok(0);
        }
        let id = inode.index as u32;
        if inode.index != id as usize || id < 2 {
            return Err("HFS+: CNID không hợp lệ.");
        }
        let mut guard = self.core.lock();
        let mut recs = [None, None];
        guard.scan_catalog(None, Some(id), &mut recs)?;
        let e = recs
            .iter()
            .flatten()
            .next()
            .ok_or("HFS+: không tìm thấy mục.")?;
        if e.rect != REC_FILE {
            return Err("Không thể đọc thư mục như tệp.");
        }
        let fork = guard.file_fork(id, &e.data[..e.data_len])?;
        let want = (out.len() as u64).min(fork.logical_size.saturating_sub(offset)) as usize;
        let bs = guard.block_size;
        let part = guard.part_lba;
        let mut done = 0usize;
        while done < want {
            let byte = offset + done as u64;
            let rel = fork_lba(&fork, bs, byte).ok_or("HFS+: extent thiếu.")?;
            let in_off = (byte % 512) as usize;
            let mut s = [0u8; 512];
            {
                let disk = guard.disk.as_mut().ok_or("HFS+ chưa gắn kết.")?;
                disk.read(part + rel, &mut s)
                    .map_err(|_| "HFS+: lỗi đọc đĩa.")?;
            }
            let n = (512 - in_off).min(want - done);
            out[done..done + n].copy_from_slice(&s[in_off..in_off + n]);
            done += n;
        }
        Ok(want)
    }
    fn write_at(&mut self, _inode: Inode, _offset: u64, _data: &[u8]) -> Result<usize> {
        Err("HFS+ chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn truncate(&mut self, _inode: Inode, _size: u64) -> Result<()> {
        Err("HFS+ chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn replace(&mut self, _inode: Inode, _data: &[u8]) -> Result<()> {
        Err("HFS+ chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}
