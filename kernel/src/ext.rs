//! Trình đọc ext2/ext3/ext4 chỉ-đọc (chế độ cứu hộ) tích hợp vào VFS như một
//! FileSystem. Đủ cho đĩa Linux phổ biến:
//! - Superblock (magic 0xEF53 tại byte 1024), block 1-4 KiB, 32/64-bit.
//! - Group descriptor đọc theo nhu cầu (hỗ trợ 64BIT + FLEX_BG).
//! - File data: extent tree (ext4) và khối gián tiếp (ext2/3), lỗ thưa = 0,
//!   extent chưa ghi (uninit) = 0.
//! - Thư mục: tuyến tính và htree (index 0-2 cấp); symlink nhanh/chậm.
//! - Journal KHÔNG phát lại (đọc như-nghỉ-ngơi; fs chưa unmount sạch có thể
//!   chứa dữ liệu cũ) — báo rõ khi gắn.
//! Không hỗ trợ: ghi, BIGALLOC, META_BG, MMP, INLINE_DATA, ENCRYPT.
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

pub const MAGIC: u16 = 0xEF53;

/// Superblock nằm tại byte 1024 (sector LBA +2), dài 1024 byte.
const SB_SECTOR: u64 = 2;
const MAX_BLOCK: usize = 4096;
/// Giới hạn số mục mỗi thư mục (đồng bộ MAX_DIRECTORY_ENTRIES của VFS).
const MAX_LISTED: usize = 64;
const NAME_MAX: usize = 32;
/// Trần block quét tuyến tính cho một thư mục — đồng bộ với trần 64 mục
/// hiển thị (mỗi block chứa ≥ 1 mục thật): quá trần nghĩa là size hỏng.
const MAX_LINEAR_DIR_BLOCKS: u64 = 64;
// Feature cờ phải TỪ CHỐI.
const INCOMPAT_COMPRESSION: u32 = 1 << 0;
const INCOMPAT_JOURNAL_DEV: u32 = 1 << 3;
const INCOMPAT_META_BG: u32 = 1 << 4;
const INCOMPAT_MMP: u32 = 1 << 8;
const INCOMPAT_INLINE_DATA: u32 = 1 << 15;
const INCOMPAT_ENCRYPT: u32 = 1 << 16;
const RO_COMPAT_BIGALLOC: u32 = 1 << 9;
// Cờ inode.
const INDEX_FL: u32 = 1 << 12; // thư mục htree
const EXTENTS_FL: u32 = 1 << 19; // inode dùng extent tree
const ET_HEADER_MAGIC: u16 = 0xF30A;
const ROOT_INO: u32 = 2;
// Loại dirent khi có FILETYPE.
const FT_REG: u8 = 1;
const FT_DIR: u8 = 2;
const FT_SYMLINK: u8 = 7;

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Thời gian ext4: giây 32-bit + "extra" (2 bit cao giây, nsec = extra >> 2).
fn ext_time(lo: u32, extra: u32) -> u64 {
    (lo as u64 | (((extra & 0x3) as u64) << 32)) as u64
}

/// Hợp lệ hóa tên: cắt 32 byte tại ranh giới UTF-8.
fn clamp_name(raw: &[u8]) -> &str {
    let mut end = raw.len().min(NAME_MAX);
    while end > 0 && raw[end - 1] & 0xc0 == 0x80 {
        end -= 1;
    }
    core::str::from_utf8(&raw[..end]).unwrap_or("")
}

struct Core {
    disk: Option<Disk>,
    part_lba: u64,
    /// Số sector 512B của volume (mount truyền vào): biên cứng khi kiểm tra
    /// block trước khi đọc — descriptor/extent hỏng phải trả lỗi rõ ràng thay
    /// vì đẩy LBA ra ngoài ổ đĩa. 0 = chưa biết (giới hạn theo số block mà
    /// superblock tuyên bố).
    part_sectors: u64,
    block_size: u64,
    sectors_per_block: u64,
    first_data_block: u64,
    blocks_per_group: u64,
    inodes_per_group: u64,
    inode_size: usize,
    group_count: u64,
    desc_size: usize,
    gdt_block: u64,
    total_bytes: u64,
    free_bytes: u64,
    label: [u8; 16],
    /// Bộ đệm group descriptor gần nhất (mỗi lần tra inode/block chỉ cần 1).
    cached_group: u32,
    cached_desc: [u8; 64],
    /// (thư mục cha, tên) gần nhất theo inode — readdir là nơi duy nhất gặp
    /// cả hai (inode ext không lưu cha); stat() trực tiếp tra lại đây.
    name_cache: [(u32, u32, [u8; NAME_MAX]); MAX_LISTED],
    name_scan: usize,
    /// Hai buffer block dùng chung cho duyệt thư mục/cây extent/gián tiếp.
    /// Stack syscall của GUI chỉ 16 KiB — các mảng [u8; MAX_BLOCK] cục bộ ở
    /// mỗi tầng đệ quy (extents_node × 5, htree_node × 3, for_each_entry...)
    /// cộng dồn tràn stack ngay khi mở thư mục ext4 trên đĩa lớn.
    /// `sel=false` → `blk_buf`, `sel=true` → `scratch_buf`.
    blk_buf: [u8; MAX_BLOCK],
    scratch_buf: [u8; MAX_BLOCK],
}

pub struct ExtFs {
    core: Mutex<Core>,
    mounted: bool,
}

/// Đọc superblock (1024 byte tại byte 1024 của phân vùng) từ thiết bị.
/// Trả về None nếu không phải ext.
fn read_sb(d: &mut impl BlockDevice, base: u64, sb: &mut [u8; 1024]) -> Option<()> {
    let mut s = [0u8; 512];
    for i in 0..2 {
        d.read(base + SB_SECTOR + i as u64, &mut s).ok()?;
        sb[i * 512..(i + 1) * 512].copy_from_slice(&s);
    }
    if u16_at(sb, 56) != MAGIC {
        return None;
    }
    Some(())
}

fn sb_u32(sb: &[u8; 1024], o: usize) -> u32 {
    u32_at(sb, o)
}

/// Ghép trường 32-bit thấp với trường cao (64BIT) của superblock.
fn super64(lo: u32, hi: u32, incompat: u32) -> u64 {
    if incompat & (1 << 7) != 0 {
        lo as u64 | ((hi as u64) << 32)
    } else {
        lo as u64
    }
}

/// Nhận diện nhanh cho danh sách ổ: magic 0xEF53 + block size hợp lý.
pub fn probe(d: &mut impl BlockDevice, base: u64) -> bool {
    let mut sb = [0u8; 1024];
    if read_sb(d, base, &mut sb).is_none() {
        return false;
    }
    let log = sb[24] as u64;
    (1024 << log) <= MAX_BLOCK as u64
}

/// Nhãn volume (s_volume_name, 16 byte tại offset 120 của superblock).
pub fn volume_label(d: &mut impl BlockDevice, base: u64, out: &mut [u8]) -> Option<usize> {
    let mut sb = [0u8; 1024];
    read_sb(d, base, &mut sb)?;
    let raw = &sb[120..136];
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    let n = end.min(out.len());
    out[..n].copy_from_slice(&raw[..n]);
    Some(n)
}

/// (total, free) byte từ superblock — cho hộp Thuộc tính.
pub fn space_usage(d: &mut impl BlockDevice, base: u64) -> Option<(u64, u64)> {
    let mut sb = [0u8; 1024];
    read_sb(d, base, &mut sb)?;
    let log = sb[24] as u64;
    let bs = 1024u64 << log;
    let incompat = sb_u32(&sb, 96);
    let total = super64(sb_u32(&sb, 4), sb_u32(&sb, 336), incompat) * bs;
    // s_free_blocks_count_hi @344 (0x158); 340 là s_r_blocks_count_hi.
    let free = super64(sb_u32(&sb, 12), sb_u32(&sb, 344), incompat) * bs;
    Some((total, free))
}

impl ExtFs {
    pub const fn empty() -> Self {
        Self {
            core: Mutex::new(Core {
                disk: None,
                part_lba: 0,
                part_sectors: 0,
                block_size: 0,
                sectors_per_block: 0,
                first_data_block: 0,
                blocks_per_group: 0,
                inodes_per_group: 0,
                inode_size: 0,
                group_count: 0,
                desc_size: 0,
                gdt_block: 0,
                total_bytes: 0,
                free_bytes: 0,
                label: [0; 16],
                cached_group: u32::MAX,
                cached_desc: [0; 64],
                name_cache: [(0, 0, [0; NAME_MAX]); MAX_LISTED],
                name_scan: 0,
                blk_buf: [0; MAX_BLOCK],
                scratch_buf: [0; MAX_BLOCK],
            }),
            mounted: false,
        }
    }

    /// Gắn một phân vùng ext2/3/4 (base = LBA đầu phân vùng, sectors = số
    /// sector 512B của volume).
    pub fn mount(&mut self, disk: Disk, base: u64, sectors: u64) -> Result<()> {
        let mut disk = disk;
        let mut sb = [0u8; 1024];
        read_sb(&mut disk, base, &mut sb).ok_or("Không phải phân vùng EXT hợp lệ.")?;
        let log = sb[24] as u64;
        let block_size = 1024u64 << log;
        if block_size > MAX_BLOCK as u64 {
            return Err("EXT: block lớn hơn 4 KiB chưa hỗ trợ.");
        }
        let incompat = sb_u32(&sb, 96);
        // s_feature_ro_compat @100 (0x64). Trước đây đọc ở 62 — đó là
        // s_minor_rev_level, nên BIGALLOC không bao giờ bị phát hiện.
        let ro_compat = sb_u32(&sb, 100);
        if incompat
            & (INCOMPAT_COMPRESSION
                | INCOMPAT_JOURNAL_DEV
                | INCOMPAT_META_BG
                | INCOMPAT_MMP
                | INCOMPAT_INLINE_DATA
                | INCOMPAT_ENCRYPT)
            != 0
        {
            return Err("EXT: phân vùng dùng tính năng chưa hỗ trợ (nén/MMP/inline/mã hóa).");
        }
        if ro_compat & RO_COMPAT_BIGALLOC != 0 {
            return Err("EXT: BIGALLOC chưa hỗ trợ.");
        }
        let blocks_per_group = sb_u32(&sb, 32) as u64;
        let inodes_per_group = sb_u32(&sb, 40) as u64;
        if blocks_per_group == 0 || inodes_per_group == 0 {
            return Err("EXT: superblock sai tham số nhóm.");
        }
        let inode_size = if sb_u32(&sb, 76) >= 1 {
            (u16_at(&sb, 88) as usize).max(128)
        } else {
            128
        };
        if inode_size > 512 || !inode_size.is_power_of_two() {
            return Err("EXT: kích thước inode không hợp lệ.");
        }
        let first_data_block = sb_u32(&sb, 20) as u64;
        // INCOMPAT_64BIT: tổng số block có trường cao riêng (s_blocks_count_hi
        // @336) — đĩa ext4 lớn (> 16 TiB) đọc thấp thôi là sai số nhóm.
        let blocks_count = if incompat & (1 << 7) != 0 {
            sb_u32(&sb, 4) as u64 | ((sb_u32(&sb, 336) as u64) << 32)
        } else {
            sb_u32(&sb, 4) as u64
        };
        let group_count = blocks_count.saturating_sub(first_data_block).div_ceil(blocks_per_group);
        if group_count == 0 || group_count > 1 << 26 {
            return Err("EXT: số nhóm block không hợp lệ.");
        }
        let desc_size = if incompat & (1 << 7) != 0 {
            // 64BIT: kích thước descriptor nằm ở s_desc_size (0xFE). Hợp lệ:
            // lũy thừa của 2 từ 64 đến block size. Trước đây ép cứng về 64 nên
            // descriptor lớn hơn làm lệch TOÀN BỘ bảng group descriptor từ
            // group 1 trở đi (đọc nhầm inode table trên phân vùng lớn).
            let s = u16_at(&sb, 254) as usize;
            if s.is_power_of_two() && s >= 64 && s <= block_size as usize {
                s
            } else {
                64
            }
        } else {
            32
        };
        // Journal chưa phát lại: dữ liệu có thể cũ hơn nếu fs chưa unmount sạch.
        if incompat & (1 << 2) != 0 {
            crate::serial_println!("[EXT] journal chưa phát lại (fs chưa unmount sạch?).");
        }
        let free_blocks = if incompat & (1 << 7) != 0 {
            // s_free_blocks_count_hi @344 (0x158); 340 là s_r_blocks_count_hi.
            sb_u32(&sb, 12) as u64 | ((sb_u32(&sb, 344) as u64) << 32)
        } else {
            sb_u32(&sb, 12) as u64
        };
        let mut label = [0u8; 16];
        label.copy_from_slice(&sb[120..136]);
        // Khởi tạo TRỰC TIẾP các trường trong self.core (mutation tại chỗ)
        // thay vì dựng Core cục bộ ~11 KiB rồi move qua Mutex: struct Core
        // chứa name_cache + 2 buffer 4 KiB — đặt cả struct trên stack syscall
        // 16 KiB của GUI là tràn stack ngay khi mount.
        let mut g = self.core.lock();
        g.disk = Some(disk);
        g.part_lba = base;
        g.part_sectors = sectors;
        g.block_size = block_size;
        g.sectors_per_block = block_size / 512;
        g.first_data_block = first_data_block;
        g.blocks_per_group = blocks_per_group;
        g.inodes_per_group = inodes_per_group;
        g.inode_size = inode_size;
        g.group_count = group_count;
        g.desc_size = desc_size;
        g.gdt_block = first_data_block + 1;
        // Saturating: superblock hỏng (blocks_count ~ 2^64) không được phép
        // tràn số rồi panic (fatal_screen) — các lần đọc sau bị chặn bởi biên
        // volume_end_lba().
        g.total_bytes = blocks_count.saturating_mul(block_size);
        g.free_bytes = free_blocks.saturating_mul(block_size);
        g.label = label;
        g.cached_group = u32::MAX;
        g.cached_desc = [0; 64];
        g.name_cache = [(0, 0, [0; NAME_MAX]); MAX_LISTED];
        g.name_scan = 0;
        // Xác minh: thư mục gốc (inode 2) đọc được và là thư mục.
        let (root_mode, _) = g.inode_head(ROOT_INO)?;
        if root_mode & 0o170000 != 0o040000 {
            return Err("EXT: thư mục gốc không hợp lệ.");
        }
        drop(g);
        self.mounted = true;
        Ok(())
    }
}

// ============================================================================
// ĐỌC BLOCK / GROUP DESCRIPTOR / INODE
// ============================================================================

/// Đọc `count` sector 512B vào `buf`. Hàm tự do (không mượn `self`) để nạp
/// vào buffer của `Core` với split-borrow: `disk` và buffer là hai trường
/// khác nhau của cùng struct.
fn read_sectors(disk: &mut impl BlockDevice, lba: u64, count: u64, buf: &mut [u8]) -> Result<()> {
    let mut s = [0u8; 512];
    for i in 0..count {
        disk.read(lba + i, &mut s)?;
        buf[i as usize * 512..(i as usize + 1) * 512].copy_from_slice(&s);
    }
    Ok(())
}

impl Core {
    fn disk_mut(&mut self) -> Result<&mut Disk> {
        self.disk.as_mut().ok_or("EXT chưa gắn kết.")
    }

    /// LBA của một block logic trong phân vùng.
    fn block_lba(&self, block: u64) -> u64 {
        self.part_lba + block * self.sectors_per_block
    }

    /// Nạp block vào một trong hai buffer dùng chung của `Core`
    /// (`sel=false` → `blk_buf`, `sel=true` → `scratch_buf`).
    /// Không cấp phát gì trên stack; buffer là trường nên split-borrow với
    /// `disk` được hợp lệ.
    fn load(&mut self, block: u64, sel: bool) -> Result<()> {
        let bs = self.block_size as usize;
        let lba = self.part_lba + block * self.sectors_per_block;
        let spb = self.sectors_per_block;
        // Biên trước khi đọc: descriptor/extent hỏng phải trả lỗi rõ ràng thay
        // vì đẩy LBA ra ngoài ổ (AHCI sẽ chặn nhưng với thông báo chung chung).
        if lba + spb > self.volume_end_lba() {
            return Err("EXT: block ngoài phạm vi phân vùng (descriptor/extent hỏng).");
        }
        let disk = self.disk.as_mut().ok_or("EXT chưa gắn kết.")?;
        let target: &mut [u8] = match sel {
            false => &mut self.blk_buf[..bs],
            true => &mut self.scratch_buf[..bs],
        };
        read_sectors(disk, lba, spb, target)
    }

    /// Đọc-only view của buffer dùng chung. Chỉ số hóa từng lần ngắn (mượn
    /// kết thúc ở cuối biểu thức) — không giữ mượn qua lời gọi `&mut self`.
    fn buf(&self, sel: bool) -> &[u8] {
        if sel {
            &self.scratch_buf
        } else {
            &self.blk_buf
        }
    }

    /// Group descriptor của một nhóm (đọc theo nhu cầu, cache 1 mục).
    fn group_desc(&mut self, group: u32) -> Result<[u8; 64]> {
        if group as u64 >= self.group_count {
            return Err("EXT: nhóm block vượt bảng.");
        }
        if self.cached_group == group {
            return Ok(self.cached_desc);
        }
        // Tính theo BYTE offset trong GDT: descriptor là lũy thừa của 2 (≥ 64)
        // nên không vắt qua ranh giới sector; cách chia/trước đây (% 512) chỉ
        // đúng khi desc_size là ước của 512.
        let byte_off = self.gdt_block * self.block_size + group as u64 * self.desc_size as u64;
        let at = self.part_lba + byte_off / 512;
        let off = (byte_off % 512) as usize;
        if at >= self.volume_end_lba() {
            return Err("EXT: bảng descriptor ngoài phạm vi phân vùng (superblock hỏng?).");
        }
        let disk = self.disk.as_mut().ok_or("EXT chưa gắn kết.")?;
        let mut s = [0u8; 512];
        disk.read(at, &mut s)?;
        let mut desc = [0u8; 64];
        // Các trường ta đọc (block bitmap/inode table lo+hi) nằm trong 64 byte
        // đầu; phần đuôi của descriptor lớn hơn không cần.
        let take = self.desc_size.min(64).min(512 - off);
        desc[..take].copy_from_slice(&s[off..off + take]);
        self.cached_group = group;
        self.cached_desc = desc;
        Ok(desc)
    }

    /// Block (lo | hi<<32) theo group desc: trường *_hi nằm cách *_lo đúng
    /// 32 byte (bg_block_bitmap_hi @32, bg_inode_table_hi @40...). Trước đây
    /// đọc hi ở +20 — đó là bg_exclude_bitmap/itable_unused+checksum, có thể
    /// khác 0 trên fs hiện đại (metadata_csum) → LBA inode table sai.
    fn desc_block(&self, desc: &[u8], at: usize) -> u64 {
        // Trường cao CHỈ tồn tại trên descriptor 64 byte (cờ INCOMPAT_64BIT
        // → desc_size ≥ 64). Descriptor 32 byte: 4 byte tại at+32 nằm NGOÀI
        // descriptor — ghép chúng vào bit cao LBA tạo LBA rác (lỗi "LBA vượt
        // giới hạn ổ đĩa" khi mở ổ).
        if self.desc_size >= 64 {
            u32_at(desc, at) as u64 | ((u32_at(desc, at + 32) as u64) << 32)
        } else {
            u32_at(desc, at) as u64
        }
    }

    fn inode_table_block(&mut self, group: u32) -> Result<u64> {
        let desc = self.group_desc(group)?;
        Ok(self.desc_block(&desc, 8))
    }

    /// LBA cuối (loại trừ) của vùng đọc được: từ sectors mount truyền vào;
    /// chưa biết (0) thì suy từ số block superblock tuyên bố.
    fn volume_end_lba(&self) -> u64 {
        if self.part_sectors > 0 {
            self.part_lba + self.part_sectors
        } else {
            self.part_lba + self.total_bytes / 512
        }
    }

    /// Đọc inode (đủ 152 byte đầu: mode/size/times/i_block/flags/size_high/extra).
    fn read_inode(&mut self, ino: u32, out: &mut [u8; 152]) -> Result<()> {
        if ino < 1 || ino as u64 > self.inodes_per_group * self.group_count {
            return Err("EXT: số inode ngoài phạm vi.");
        }
        let group = ((ino - 1) as u64 / self.inodes_per_group) as u32;
        let index = (ino - 1) as u64 % self.inodes_per_group;
        let table = self.inode_table_block(group)?;
        let byte = index * self.inode_size as u64;
        let lba = self.block_lba(table) + byte / 512;
        let off = (byte % 512) as usize;
        let take = self.inode_size.min(512 - off).min(152);
        // inode vắt qua sector kế khi inode_size + off > 512 → cần 2 sector.
        let need = if take < 152 { 2 } else { 1 };
        if lba + need > self.volume_end_lba() {
            return Err("EXT: bảng inode ngoài phạm vi phân vùng (descriptor hỏng).");
        }
        let disk = self.disk.as_mut().ok_or("EXT chưa gắn kết.")?;
        let mut s = [0u8; 512];
        disk.read(lba, &mut s)?;
        out[..take].copy_from_slice(&s[off..off + take]);
        if take < 152 {
            // inode vắt qua sector kế (khi inode_size + off > 512): phần còn
            // lại nằm ở đầu sector tiếp theo.
            disk.read(lba + 1, &mut s)?;
            out[take..152].copy_from_slice(&s[..152 - take]);
        }
        if self.inode_size < 152 {
            // ext2/inode ngắn: không có trường "extra" — coi như 0 (giây lo).
            out[self.inode_size..152].fill(0);
        }
        Ok(())
    }

    /// (mode, size) của inode — dùng kiểm tra gốc khi mount.
    fn inode_head(&mut self, ino: u32) -> Result<(u32, u64)> {
        let mut it = [0u8; 152];
        self.read_inode(ino, &mut it)?;
        Ok((u16_at(&it, 0) as u32, u32_at(&it, 4) as u64))
    }
}

// ============================================================================
// ĐỌC DỮ LIỆU: EXTENT TREE (EXT4) & KHỐI GIÁN TIẾP (EXT2/3)
// ============================================================================

impl Core {
    /// Ghi (cha, tên) của inode vào cache (readdir gọi; stat trực tiếp tra lại).
    fn remember_name(&mut self, dir_ino: u32, ino: u32, name: &[u8; NAME_MAX]) {
        for (_, ino2, buf2) in &mut self.name_cache {
            if *ino2 == ino {
                *buf2 = *name;
                return;
            }
        }
        let i = self.name_scan % self.name_cache.len();
        self.name_scan = self.name_scan.wrapping_add(1);
        self.name_cache[i] = (dir_ino, ino, *name);
    }

    /// (cha, tên) đã nhớ của `ino`; tên ghi vào `out`, trả (cha, độ dài tên).
    /// ext không lưu tên/cha trong inode — readdir là nơi duy nhất gặp, nên
    /// stat() phải tra lại cache: không có tên thì danh sách tệp hiện toàn
    /// icon trống; không có cha thì fs.path() đi lên không dừng (address bar
    /// và phím "thư mục cha" hỏng).
    fn cached_name(&self, ino: u32, out: &mut [u8; NAME_MAX]) -> (u32, usize) {
        for (dir2, ino2, buf) in &self.name_cache {
            if *ino2 == ino {
                let end = buf
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(buf.len())
                    .min(out.len());
                out[..end].copy_from_slice(&buf[..end]);
                return (*dir2, end);
            }
        }
        (0, 0)
    }
}

#[derive(Clone, Copy)]
struct ExtHit {
    /// Vị trí bắt đầu dải trong tệp (byte).
    file_off: u64,
    /// Độ dài dải (byte).
    len: u64,
    /// Block đĩa đầu dải; 0 = lỗ thưa (đọc thành 0).
    block: u64,
}

impl Core {
    /// Tìm các dải extent giao với [pos, pos+want) trên cây extent (ext4).
    /// Trả tối đa số ô trong `hits`; vượt quá → lỗi rõ ràng.
    /// Block đĩa chứa block logic `fb` của tệp (0 = thưa / không có).
    fn file_block_disk(&mut self, it: &[u8; 152], fb: u64) -> Result<u64> {
        let pos = fb * self.block_size;
        let mut hits = [None; 16];
        let count = if u32_at(it, 32) & EXTENTS_FL != 0 {
            self.extents_intersect(it, pos, self.block_size, &mut hits)?
        } else {
            self.indirect_intersect(it, pos, self.block_size, &mut hits)?
        };
        for h in hits[..count].iter().flatten() {
            if h.file_off <= pos && pos < h.file_off + h.len {
                // Block đĩa = đầu extent + khoảng cách trong extent. Trước đây
                // trả đầu extent cho MỌI block logic trong extent nên thư mục/
                // tệp nằm trên extent nhiều block đọc toàn block đầu.
                return Ok(h.block + (pos - h.file_off) / self.block_size);
            }
        }
        Ok(0)
    }

    fn extents_intersect(
        &mut self,
        it: &[u8; 152],
        pos: u64,
        want: u64,
        hits: &mut [Option<ExtHit>; 16],
    ) -> Result<usize> {
        let mut count = 0usize;
        let end_need = pos + want;
        if u16_at(it, 40) != ET_HEADER_MAGIC {
            return Err("EXT: extent header hỏng.");
        }
        let entries = u16_at(it, 42) as usize;
        let depth = u16_at(it, 46) as usize;
        // Header gốc nằm trong i_block 60 byte: tối đa (60-12)/12 = 4 mục.
        // Chặn sớm để không đọc ra ngoài mảng inode 152 byte.
        if entries > 4 {
            return Err("EXT: extent header hỏng (số mục).");
        }
        if depth == 0 {
            for i in 0..entries {
                let at = 52 + i * 12;
                self.push_leaf_extent(it, at, pos, end_need, hits, &mut count)?;
            }
            return Ok(count);
        }
        // Mức trong: ei_block @0, ei_leaf @4 (lo|hi).
        for i in 0..entries {
            let at = 52 + i * 12;
            let ei_block = u32_at(it, at) as u64;
            if ei_block * self.block_size >= end_need {
                break;
            }
            let leaf = u32_at(it, at + 4) as u64 | ((u16_at(it, at + 8) as u64) << 32);
            self.extents_node(leaf, pos, end_need, hits, &mut count, 5, false)?;
        }
        Ok(count)
    }

    fn push_leaf_extent(
        &mut self,
        node: &[u8],
        at: usize,
        pos: u64,
        end_need: u64,
        hits: &mut [Option<ExtHit>; 16],
        count: &mut usize,
    ) -> Result<()> {
        let file_off = u32_at(node, at) as u64 * self.block_size;
        if file_off >= end_need {
            return Ok(());
        }
        let raw_len = u16_at(node, at + 4) as u64;
        let uninit = raw_len & 0x8000 != 0;
        let len = (raw_len & 0x7fff) * self.block_size;
        if file_off + len <= pos {
            return Ok(());
        }
        if *count >= hits.len() {
            return Err("EXT: tệp quá phân mảnh cho một lần đọc.");
        }
        // ee_start: lo 4 byte @8, hi 2 byte @6 (block = lo | hi<<32).
        let block = u32_at(node, at + 8) as u64 | ((u16_at(node, at + 6) as u64) << 32);
        hits[*count] = Some(ExtHit {
            file_off,
            len,
            block: if uninit { 0 } else { block },
        });
        *count += 1;
        Ok(())
    }

    /// Đọc một node extent (mọi depth) và gom dải giao với vùng đọc.
    /// Node trên block KHÁC với header trong inode: header 12 byte ở đầu block
    /// (magic @0, entries @2, max @4, depth @6), mục ngay sau @12. (Trước đây
    /// dùng chìa offset của inode 40/42/46/52 nên mọi cây extent sâu ≥ 2 mức
    /// đọc ra rác: tệp/thư mục thành toàn 0 hoặc trỏ sai block.)
    #[allow(clippy::too_many_arguments)]
    fn extents_node(
        &mut self,
        leaf: u64,
        pos: u64,
        end_need: u64,
        hits: &mut [Option<ExtHit>; 16],
        count: &mut usize,
        depth_budget: usize,
        sel: bool,
    ) -> Result<()> {
        if depth_budget == 0 {
            return Err("EXT: cây extent sâu quá giới hạn.");
        }
        // Node nằm trong buffer dùng chung của Core (không [u8; 4096] trên
        // stack); con nạp vào buffer KIA, cháu trở lên đè lại buffer của TA
        // → nạp lại node hiện tại sau đệ quy nếu còn mục để duyệt tiếp.
        self.load(leaf, sel)?;
        let (c_entries, c_depth) = {
            let b = self.buf(sel);
            if u16_at(b, 0) != ET_HEADER_MAGIC {
                return Err("EXT: node extent con hỏng.");
            }
            (u16_at(b, 2) as usize, u16_at(b, 6) as usize)
        };
        if c_entries > (MAX_BLOCK - 12) / 12 {
            return Err("EXT: node extent hỏng (số mục).");
        }
        let mut j = 0usize;
        while j < c_entries {
            let a = 12 + j * 12;
            // Chép 12 byte mục ra local nhỏ: mượn buffer kết thúc ngay, không
            // vắt qua lời gọi &mut self (đệ quy/đọc đĩa) bên dưới.
            let mut ent = [0u8; 12];
            ent.copy_from_slice(&self.buf(sel)[a..a + 12]);
            let file_off = u32_at(&ent, 0) as u64 * self.block_size;
            if file_off >= end_need {
                return Ok(());
            }
            if c_depth == 0 {
                self.push_leaf_extent(&ent, 0, pos, end_need, hits, count)?;
            } else {
                let sub = u32_at(&ent, 4) as u64 | ((u16_at(&ent, 8) as u64) << 32);
                self.extents_node(sub, pos, end_need, hits, count, depth_budget - 1, !sel)?;
                if j + 1 < c_entries {
                    self.load(leaf, sel)?;
                }
            }
            j += 1;
        }
        Ok(())
    }

    /// Các dải block giao với [pos, pos+want) theo sơ đồ gián tiếp ext2/3.
    fn indirect_intersect(
        &mut self,
        it: &[u8; 152],
        pos: u64,
        want: u64,
        hits: &mut [Option<ExtHit>; 16],
    ) -> Result<usize> {
        let bpp = self.block_size / 4; // số con trỏ mỗi block
        let mut count = 0usize;
        let end_need = pos + want;
        // Trực tiếp: 12 block đầu.
        for i in 0..12usize {
            let file_off = i as u64 * self.block_size;
            if file_off >= end_need {
                return Ok(count);
            }
            if file_off + self.block_size <= pos {
                continue;
            }
            if count >= hits.len() {
                return Err("EXT: tệp quá phân mảnh cho một lần đọc.");
            }
            let block = u32_at(it, 40 + i * 4) as u64;
            hits[count] = Some(ExtHit { file_off, len: self.block_size, block });
            count += 1;
        }
        // Ba mức gián tiếp: i_block[12..15], vùng file của từng mức.
        let l1 = 12u64 * self.block_size;
        let l2 = l1 + bpp * self.block_size;
        let l3 = l2 + bpp * bpp * self.block_size;
        let levels: [(u64, usize, u32); 3] = [
            (l1, 40 + 12 * 4, 1),
            (l2, 40 + 13 * 4, 2),
            (l3, 40 + 14 * 4, 3),
        ];
        for (range_off, ptr_at, depth) in levels {
            let span = bpp.pow(depth) * self.block_size;
            if range_off >= end_need {
                return Ok(count);
            }
            if range_off + span <= pos {
                continue;
            }
            let ptr_block = u32_at(it, ptr_at) as u64;
            self.indirect_walk(ptr_block, range_off, bpp, depth, pos, end_need, hits, &mut count, false)?;
        }
        Ok(count)
    }

    /// Duyệt khối con trỏ: phần tử là block con (0 = lỗ thưa cả dải con).
    #[allow(clippy::too_many_arguments)]
    fn indirect_walk(
        &mut self,
        block: u64,
        range_off: u64,
        bpp: u64,
        depth: u32,
        pos: u64,
        end_need: u64,
        hits: &mut [Option<ExtHit>; 16],
        count: &mut usize,
        sel: bool,
    ) -> Result<()> {
        if block == 0 {
            let len = bpp.pow(depth) * self.block_size;
            if range_off + len > pos && range_off < end_need && *count < hits.len() {
                hits[*count] = Some(ExtHit {
                    file_off: range_off,
                    len,
                    block: 0,
                });
                *count += 1;
            }
            return Ok(());
        }
        // Khối con trỏ nằm trong buffer dùng chung của Core (sel); khối con
        // nạp vào buffer KIA, cháu đè lại buffer của TA → nạp lại sau đệ quy.
        self.load(block, sel)?;
        let sub_span = bpp.pow(depth - 1) * self.block_size;
        let n = bpp as usize;
        let mut i = 0usize;
        while i < n {
            let file_off = range_off + i as u64 * sub_span;
            if file_off >= end_need {
                return Ok(());
            }
            if file_off + sub_span <= pos {
                i += 1;
                continue;
            }
            // Đọc con trỏ ra local — mượn buffer kết thúc trước khi đệ quy.
            let b = u32_at(self.buf(sel), i * 4) as u64;
            if depth == 1 {
                if *count >= hits.len() {
                    return Err("EXT: tệp quá phân mảnh cho một lần đọc.");
                }
                hits[*count] = Some(ExtHit { file_off, len: sub_span, block: b });
                *count += 1;
            } else {
                self.indirect_walk(b, file_off, bpp, depth - 1, pos, end_need, hits, count, !sel)?;
                if i + 1 < n {
                    self.load(block, sel)?;
                }
            }
            i += 1;
        }
        Ok(())
    }
}

// ============================================================================
// THƯ MỤC: TUYẾN TÍNH & HTREE
// ============================================================================

/// Duyệt một block thư mục theo chuỗi rec_len; gọi với mỗi mục thật (inode ≠ 0).
/// Trả false khi chuỗi hỏng (rec_len 0/lệch).
fn scan_dirent_block(
    block: &[u8],
    bs: usize,
    at_start: usize,
    visit: &mut dyn FnMut(u32, u8, &[u8]) -> Result<()>,
) -> Result<bool> {
    let mut at = at_start;
    while at + 8 <= bs {
        let ino = u32_at(block, at);
        let rec_len = u16_at(block, at + 4) as usize;
        if rec_len < 8 || at + rec_len > bs {
            return Ok(false);
        }
        if ino != 0 {
            let name_len = block[at + 6] as usize;
            let ftype = block[at + 7];
            if name_len > 0 && at + 8 + name_len <= at + rec_len {
                visit(ino, ftype, &block[at + 8..at + 8 + name_len])?;
            }
        }
        at += rec_len;
    }
    Ok(true)
}

/// Thu các block LÁ của thư mục htree (dx_root → dx_node 0-2 cấp).
fn htree_leaves(
    core: &mut Core,
    it: &[u8; 152],
    dir_blocks: u64,
    out: &mut [u32; 128],
    count: &mut usize,
) -> Result<()> {
    let bs = core.block_size as usize;
    let b0 = core.file_block_disk(it, 0)?;
    if b0 == 0 {
        return Err("EXT: thư mục htree thiếu block gốc.");
    }
    // dx_root nằm trong blk_buf (sel=false); htree_node CHỈ nạp scratch_buf
    // nên block gốc còn nguyên xuyên suốt vòng lặp dưới (không cần nạp lại).
    core.load(b0, false)?;
    let levels = core.buf(false)[30] as usize;
    if levels > 2 {
        return Err("EXT: htree sâu quá 3 cấp.");
    }
    // Con trỏ của dx_root: countlimit @32 (limit,count), entries từ @36.
    let (n, limit) = {
        let b = core.buf(false);
        (u16_at(b, 34) as usize, u16_at(b, 32) as usize)
    };
    if n == 0 || n > limit || 36 + n * 8 > bs {
        return Err("EXT: cây htree hỏng (countlimit).");
    }
    for i in 0..n {
        // dx_entry dài 8 byte: block @0, hash @4 — mục thứ i tại 36 + i*8.
        let child = u32_at(core.buf(false), 36 + i * 8) as u64;
        if child == 0 {
            // Block 0 là dx_root — mục trỏ về đây là bảng hỏng.
            return Err("EXT: cây htree hỏng (mục trỏ về block 0).");
        }
        if levels == 0 {
            if *count < out.len() {
                out[*count] = child as u32;
                *count += 1;
            }
        } else {
            htree_node(core, it, child, dir_blocks, levels - 1, out, count)?;
        }
    }
    Ok(())
}

fn htree_node(
    core: &mut Core,
    it: &[u8; 152],
    block_no: u64,
    dir_blocks: u64,
    levels: usize,
    out: &mut [u32; 128],
    count: &mut usize,
) -> Result<()> {
    if block_no >= dir_blocks {
        return Err("EXT: htree trỏ ngoài thư mục.");
    }
    let bs = core.block_size as usize;
    let disk_b = core.file_block_disk(it, block_no)?;
    if disk_b == 0 {
        return Err("EXT: node htree nằm trên block thưa.");
    }
    // Node htree nằm trong scratch_buf; node con CŨNG nạp vào scratch_buf
    // (đè node cha) → nạp lại node hiện tại sau mỗi lần đệ quy nếu còn mục.
    core.load(disk_b, true)?;
    // dx_node: fake dirent "." rec_len = block_size, countlimit @8, entries @12.
    let (n, limit) = {
        let b = core.buf(true);
        (u16_at(b, 10) as usize, u16_at(b, 8) as usize)
    };
    if n > limit || 12 + n * 8 > bs {
        return Err("EXT: node htree hỏng.");
    }
    for i in 0..n {
        // dx_entry dài 8 byte từ @12: block @0, hash @4 — mục thứ i tại 12+i*8.
        let child = u32_at(core.buf(true), 12 + i * 8) as u64;
        if child == 0 {
            return Err("EXT: cây htree hỏng (mục trỏ về block 0).");
        }
        if levels == 0 {
            if *count < out.len() {
                out[*count] = child as u32;
                *count += 1;
            }
        } else {
            htree_node(core, it, child, dir_blocks, levels - 1, out, count)?;
            if i + 1 < n {
                core.load(disk_b, true)?;
            }
        }
    }
    Ok(())
}

impl Core {
    /// Duyệt mọi mục (ino, type, tên) của thư mục; cap MAX_LISTED.
    fn for_each_entry(
        &mut self,
        ino: u32,
        visit: &mut dyn FnMut(u32, u8, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut it = [0u8; 152];
        self.read_inode(ino, &mut it)?;
        if u16_at(&it, 0) as u32 & 0o170000 != 0o040000 {
            return Err("Không thể đọc thư mục như tệp.");
        }
        let flags = u32_at(&it, 32);
        let bs = self.block_size as usize;
        let size = u32_at(&it, 4) as u64; // thư mục chỉ dùng size_lo
        let dir_blocks = size.div_ceil(self.block_size);
        if dir_blocks == 0 {
            return Ok(());
        }
        let mut listed = 0usize;
        // Thư mục htree: block 0 chỉ chứa . và .. — thật mục nằm ở các lá.
        let b0 = self.file_block_disk(&it, 0)?;
        if b0 != 0 {
            self.load(b0, false)?; // blk_buf
        }
        let indexed = dir_blocks > 1
            && (u32_at(&it, 32) & INDEX_FL != 0 || {
                // ".." rec_len phủ hết block 0 = dấu hiệu dx_root (thư mục
                // tuyến tính thì ".." có rec_len 12). Block 0 thưa thì không
                // phải dx_root (blk_buf còn giữ dữ liệu cũ — không được đọc).
                b0 != 0 && u16_at(self.buf(false), 16) as usize == bs - 12
            });
        if flags & INDEX_FL != 0 || indexed {
            let mut leaves = [0u32; 128];
            let mut count = 0usize;
            // Cấu trúc htree hỏng (thư mục 1 block mang INDEX_FL, đĩa dở dang
            // chưa unmount sạch...) → rơi về quét tuyến tính như Linux
            // (ERR_BAD_DX_DIR)
            // thay vì báo lỗi mất luôn danh sách.
            if htree_leaves(self, &it, dir_blocks, &mut leaves, &mut count).is_ok() {
                // Thư mục lớn hơn 64 mục (System32, /usr/bin...): hiện 64 mục
                // ĐẦU TIÊN rồi dừng êm — trả lỗi làm danh sách trắng hoàn toàn.
                for &leaf in &leaves[..count] {
                    if listed >= MAX_LISTED {
                        break;
                    }
                    let lb = self.file_block_disk(&it, leaf as u64)?;
                    if lb == 0 {
                        continue; // lá thưa — bỏ qua
                    }
                    self.load(lb, true)?; // scratch_buf
                    let mut listed_ref = listed;
                    {
                        let buf = &self.buf(true)[..bs];
                        scan_dirent_block(buf, bs, 0, &mut |ino2, ftype, name| {
                            if listed_ref >= MAX_LISTED {
                                return Ok(()); // đủ trần — bỏ qua phần còn lại của block
                            }
                            if name == b"." || name == b".." {
                                return Ok(());
                            }
                            listed_ref += 1;
                            visit(ino2, ftype, name)
                        })?;
                    }
                    listed = listed_ref;
                }
                return Ok(());
            }
        }
        // Tuyến tính: quét toàn bộ block theo chuỗi rec_len.
        for b in 0..dir_blocks {
            // Trần quét: 64 mục hiển thị cần tối đa 64 block; quá trần nghĩa là
            // size hỏng — dừng thay vì đọc đĩa hàng giờ.
            if b >= MAX_LINEAR_DIR_BLOCKS {
                return Err("Thư mục EXT quá lớn hoặc hỏng (size không hợp lệ).");
            }
            if listed >= MAX_LISTED {
                break; // đủ 64 mục đầu — dừng êm, không đọc thêm block
            }
            let db = self.file_block_disk(&it, b)?;
            if db == 0 {
                continue; // block thưa — không có mục nào
            }
            self.load(db, true)?; // scratch_buf
            let mut listed_ref = listed;
            let ok = {
                let buf = &self.buf(true)[..bs];
                scan_dirent_block(buf, bs, 0, &mut |ino2, ftype, name| {
                    if listed_ref >= MAX_LISTED {
                        return Ok(()); // đủ trần — bỏ qua phần còn lại của block
                    }
                    if name == b"." || name == b".." {
                        return Ok(());
                    }
                    listed_ref += 1;
                    visit(ino2, ftype, name)
                })?
            };
            listed = listed_ref;
            if !ok {
                break; // chuỗi kết thúc sớm (block cuối chưa dùng hết)
            }
        }
        Ok(())
    }
}

// ============================================================================
// IMPL TRAIT FileSystem
// ============================================================================

/// (mode, size, times) gộp từ inode.
fn stat_of_inode(it: &[u8; 152], is_dir: bool) -> (u64, u64, u64, u64, u64) {
    let size = if is_dir {
        u32_at(it, 4) as u64
    } else {
        u32_at(it, 4) as u64 | ((u32_at(it, 108) as u64) << 32)
    };
    // Thứ tự trên đĩa: ctime_extra @132, mtime_extra @136, atime_extra @140.
    let atime = ext_time(u32_at(it, 8), u32_at(it, 140));
    let mtime = ext_time(u32_at(it, 16), u32_at(it, 136));
    let ctime = ext_time(u32_at(it, 12), u32_at(it, 132));
    // crtime @144 + extra @148.
    let crtime = ext_time(u32_at(it, 144), u32_at(it, 148));
    (size, atime, mtime, ctime, crtime)
}

impl Core {
    fn stat_internal(&mut self, ino: u32, name: &str) -> Result<Stat> {
        let mut it = [0u8; 152];
        self.read_inode(ino, &mut it)?;
        let mode = u16_at(&it, 0) as u32;
        let is_dir = mode & 0o170000 == 0o040000;
        let (size, atime, mtime, ctime, crtime) = stat_of_inode(&it, is_dir);
        Ok(Stat {
            name: Name::new(name)?,
            is_dir,
            size: if is_dir { 0 } else { size },
            readonly: true,
            // EXT không lưu cha trong inode: caller (readdir) gán cha đúng;
            // tra trực tiếp trả về chính nó (điều hướng vẫn qua readdir).
            parent: Inode {
                index: ino as usize,
                generation: 1,
            },
            created: crtime,
            accessed: atime,
            modified: mtime,
        })
    }
}

impl FileSystem for ExtFs {
    fn root(&self) -> Inode {
        Inode::ROOT
    }
    fn stat(&self, inode: Inode) -> Result<Stat> {
        if !self.mounted {
            return Err("EXT chưa gắn kết.");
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
        let ino = inode.index as u32;
        if inode.index != ino as usize || ino < 2 {
            return Err("EXT: inode không hợp lệ.");
        }
        let mut guard = self.core.lock();
        // (Cha, tên) từ cache readdir — readdir ghi trước khi Explorer vẽ;
        // inode chưa qua readdir thì tên rỗng, cha = chính nó (hành vi cũ).
        let mut name_buf = [0u8; NAME_MAX];
        let (parent_ino, name_len) = guard.cached_name(ino, &mut name_buf);
        let name = core::str::from_utf8(&name_buf[..name_len]).unwrap_or("");
        let mut st = guard.stat_internal(ino, name)?;
        if parent_ino >= 2 {
            // Cha là thư mục gốc (inode 2) → trả handle ROOT của VFS để
            // is_root()/phím "thư mục cha" hoạt động đúng.
            st.parent = if parent_ino == ROOT_INO {
                Inode::ROOT
            } else {
                Inode {
                    index: parent_ino as usize,
                    generation: 1,
                }
            };
        } else {
            // Không có (cha, tên) trong cache (inode chưa qua readdir): trỏ về
            // gốc thay vì chính nó — parent == chính nó làm Vfs::path đi lên
            // không dừng (64 vòng rồi cắt cụt đường dẫn).
            st.parent = Inode::ROOT;
        }
        Ok(st)
    }
    fn readdir(
        &mut self,
        inode: Inode,
        visit: &mut dyn FnMut(Inode, Stat) -> Result<()>,
    ) -> Result<()> {
        if !self.mounted {
            return Err("EXT chưa gắn kết.");
        }
        let dir_ino = if inode == Inode::ROOT { ROOT_INO } else { inode.index as u32 };
        if inode != Inode::ROOT && inode.index != dir_ino as usize {
            return Err("EXT: inode không hợp lệ.");
        }
        let mut guard = self.core.lock();
        let stat_parent = if inode == Inode::ROOT { Inode::ROOT } else { inode };
        let mut names: [([u8; NAME_MAX], u8); MAX_LISTED] = [([0; NAME_MAX], 0); MAX_LISTED];
        let mut inos = [0u32; MAX_LISTED];
        let mut count = 0usize;
        guard.for_each_entry(dir_ino, &mut |ino, ftype, name| {
            if count >= MAX_LISTED {
                return Ok(()); // for_each_entry đã cap — phòng vệ, không lỗi
            }
            // Cắt 32 byte tại ranh giới UTF-8: cắt giữa ký tự đa byte sẽ làm
            // from_utf8 fail ở dưới và mục bị bỏ hẳn khỏi danh sách.
            let mut buf = [0u8; NAME_MAX];
            let mut end = name.len().min(NAME_MAX);
            while end > 0 && name[end - 1] & 0xc0 == 0x80 {
                end -= 1;
            }
            buf[..end].copy_from_slice(&name[..end]);
            names[count] = (buf, ftype);
            inos[count] = ino;
            count += 1;
            Ok(())
        })?;
        for i in 0..count {
            let (buf, ftype) = names[i];
            let end = buf.iter().position(|&c| c == 0).unwrap_or(NAME_MAX);
            let name = core::str::from_utf8(&buf[..end]).unwrap_or("");
            // ext2/3/4 lưu "." và ".." trên đĩa; các backend khác không
            // liệt kê chúng nên bỏ để thống nhất với VFS.
            if name.is_empty() || name == "." || name == ".." {
                continue;
            }
            guard.remember_name(dir_ino, inos[i], &buf);
            let mut st = guard.stat_internal(inos[i], name)?;
            // Ưu tiên loại từ dirent (đúng cả khi FILETYPE tắt và inode lỗi).
            let is_dir = match ftype {
                FT_DIR => true,
                FT_REG | FT_SYMLINK => false,
                _ => st.is_dir,
            };
            st.is_dir = is_dir;
            if is_dir {
                st.size = 0;
            }
            st.parent = stat_parent;
            visit(
                Inode {
                    index: inos[i] as usize,
                    generation: 1,
                },
                st,
            )?;
        }
        Ok(())
    }
    fn create(&mut self, _parent: Inode, _name: &str, _directory: bool) -> Result<Inode> {
        Err("EXT chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn remove(&mut self, _inode: Inode) -> Result<()> {
        Err("EXT chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn rename(&mut self, _inode: Inode, _name: &str) -> Result<()> {
        Err("EXT chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn read_at(&mut self, inode: Inode, offset: u64, out: &mut [u8]) -> Result<usize> {
        if !self.mounted {
            return Err("EXT chưa gắn kết.");
        }
        if out.is_empty() {
            return Ok(0);
        }
        let ino = inode.index as u32;
        if inode.index != ino as usize || ino < 2 {
            return Err("EXT: inode không hợp lệ.");
        }
        let mut guard = self.core.lock();
        let mut it = [0u8; 152];
        guard.read_inode(ino, &mut it)?;
        let mode = u16_at(&it, 0) as u32;
        if mode & 0o170000 == 0o040000 {
            return Err("Không thể đọc thư mục như tệp.");
        }
        let size = u32_at(&it, 4) as u64 | ((u32_at(&it, 108) as u64) << 32);
        let want = (out.len() as u64).min(size.saturating_sub(offset)) as usize;
        // Symlink nhanh: đích nằm ngay trong i_block. Điều kiện: i_blocks chỉ
        // gồm block Extended Attributes (i_file_acl @104) hoặc bằng 0 — symlink
        // có xattr thì i_blocks = 1 (block xattr) dù đích vẫn nằm trong i_block.
        if mode & 0o170000 == 0o120000 {
            let ea_blocks = if u32_at(&it, 104) != 0 {
                guard.block_size / 512
            } else {
                0
            };
            if u32_at(&it, 28) as u64 == ea_blocks {
                let avail = (60usize).min(size as usize);
                let s = (offset as usize).min(avail);
                let e = (s + want).min(avail);
                out[..e - s].copy_from_slice(&it[40 + s..40 + e]);
                return Ok(e - s);
            }
        }
        let mut hits = [None; 16];
        let count = if u32_at(&it, 32) & EXTENTS_FL != 0 {
            guard.extents_intersect(&it, offset, want as u64, &mut hits)?
        } else {
            guard.indirect_intersect(&it, offset, want as u64, &mut hits)?
        };
        let mut produced = 0usize;
        let mut pos = offset;
        for hit in hits[..count].iter().flatten() {
            if produced >= want {
                break;
            }
            let hit_end = hit.file_off + hit.len;
            if hit_end <= pos {
                continue;
            }
            // Lỗ trước dải: 0.
            let gap = (hit.file_off.saturating_sub(pos) as usize).min(want - produced);
            for b in out[produced..produced + gap].iter_mut() {
                *b = 0;
            }
            produced += gap;
            pos += gap as u64;
            if produced >= want || hit_end <= pos {
                continue;
            }
            let take = ((hit_end - pos) as usize).min(want - produced);
            if hit.block == 0 {
                // Lỗ thưa / extent chưa ghi: 0.
                for b in out[produced..produced + take].iter_mut() {
                    *b = 0;
                }
            } else {
                let start_in_block = (pos - hit.file_off) as usize;
                let bs = guard.block_size as usize;
                let mut done = 0usize;
                while done < take {
                    // Vị trí byte trong extent → block đĩa + offset trong block.
                    let w = start_in_block + done;
                    let b = hit.block + (w / bs) as u64;
                    let in_blk = w % bs; // byte trong block
                    let lba = guard.block_lba(b) + (in_blk / 512) as u64;
                    if lba >= guard.volume_end_lba() {
                        return Err("EXT: dữ liệu ngoài phạm vi phân vùng (extent hỏng).");
                    }
                    let in_off = in_blk % 512;
                    let mut s = [0u8; 512];
                    {
                        let disk = guard.disk.as_mut().ok_or("EXT chưa gắn kết.")?;
                        disk.read(lba, &mut s)?;
                    }
                    let n = (512 - in_off).min(take - done);
                    out[produced + done..produced + done + n].copy_from_slice(&s[in_off..in_off + n]);
                    done += n;
                }
            }
            produced += take;
            pos += take as u64;
        }
        // Phần sau dải cuối (thưa): 0.
        for b in out[produced..want].iter_mut() {
            *b = 0;
        }
        Ok(want)
    }
    fn write_at(&mut self, _inode: Inode, _offset: u64, _data: &[u8]) -> Result<usize> {
        Err("EXT chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn truncate(&mut self, _inode: Inode, _size: u64) -> Result<()> {
        Err("EXT chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn replace(&mut self, _inode: Inode, _data: &[u8]) -> Result<()> {
        Err("EXT chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}
