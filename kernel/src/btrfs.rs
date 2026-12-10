//! Trình đọc Btrfs chỉ-đọc (chế độ cứu hộ) tích hợp vào VFS như một FileSystem.
//! Đủ cho đĩa dữ liệu Synology: superblock (CRC32C), chunk map (bootstrap từ
//! sys_chunk_array + tra(chunk tree) khi thiếu), B-tree (root/fs/chunk),
//! readdir qua DIR_INDEX, đọc tệp qua EXTENT_DATA (inline/regular/prealloc,
//! lỗ thưa = 0), subvolume qua root tree.
//! Không hỗ trợ: ghi, đọc tệp đã nén (zlib/lzo/zstd — mount vẫn chấp nhận cờ
//! superblock của Synology), RAID đa thiết bị/parity, default-subvolume khác
//! FS_TREE.
use crate::{
    ahci::DiskSource as Disk,
    block::BlockDevice,
    vfs::{FileSystem, Inode, Name, Result, Stat},
};
#[cfg(not(test))]
use spin::Mutex;
#[cfg(test)]
use host_sync::Mutex;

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

pub const MAGIC: [u8; 8] = *b"_BHRfS_M";

/// Superblock luôn tại +64 KiB (128 sector) so với đầu LV.
const SB_LBA: u64 = 128;
const MAX_NODES: usize = 16384;
const MAX_CHUNKS: usize = 32;
const MAX_SUBVOLS: usize = 8;
/// Giới hạn số mục mỗi thư mục (đồng bộ MAX_DIRECTORY_ENTRIES của VFS).
const MAX_LISTED: usize = 64;
const NAME_MAX: usize = 32;

// Objectid / loại key của Btrfs.
const FS_TREE: u64 = 5;
const ROOT_DIR_OBJECTID: u64 = 256;
const FIRST_CHUNK_TREE_OBJECTID: u64 = 256;
const KEY_INODE_ITEM: u8 = 1;
const KEY_INODE_REF: u8 = 12;
const KEY_DIR_INDEX: u8 = 96;
const KEY_EXTENT_DATA: u8 = 108;
const KEY_ROOT_ITEM: u8 = 132;
const KEY_DEV_ITEM: u8 = 216;
const KEY_CHUNK_ITEM: u8 = 228;
// Loại mục trong thư mục (btrfs_dir_item.type).
const FT_DIR: u8 = 2;
// Cờ không tương thích bị từ chối (nén/parity).
const INCOMPAT_COMPRESS_LZO: u64 = 1 << 3;
const INCOMPAT_COMPRESS_ZSTD: u64 = 1 << 4;
const INCOMPAT_RAID56: u64 = 1 << 7;

/// CRC-32C (Castagnoli, poly 0x82F63B78) — chuẩn btrfs dùng cho mọi node
/// và superblock. Bảng dựng lúc biên dịch.
const CRC32C_TABLE: [u32; 256] = build_crc32c_table();
const fn build_crc32c_table() -> [u32; 256] {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut crc = i as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0x82f6_3b78
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}
pub fn crc32c(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc = (crc >> 8) ^ CRC32C_TABLE[((crc ^ byte as u32) & 0xff) as usize];
    }
    !crc
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(b[o..o + 2].try_into().unwrap())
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
/// Ghi log Btrfs vào Nhật ký hệ thống (xem được trong Easy OS trên máy thật);
/// `warn` = log_error/log_warn, ngược lại log_info.
fn log_line(warn: bool, args: core::fmt::Arguments<'_>) {
    let mut buf = LogBuf([0; 160], 0);
    let _ = core::fmt::Write::write_fmt(&mut buf, args);
    let text = core::str::from_utf8(&buf.0[..buf.1]).unwrap_or("[BTRFS]");
    if warn {
        crate::log::log_error(text);
    } else {
        crate::log::log_info(text);
    }
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub objectid: u64,
    pub typ: u8,
    pub offset: u64,
}
impl Key {
    fn at(b: &[u8], o: usize) -> Self {
        Self {
            objectid: u64_at(b, o),
            typ: b[o + 8],
            offset: u64_at(b, o + 9),
        }
    }
    fn le(self, other: Self) -> bool {
        (self.objectid, self.typ, self.offset) <= (other.objectid, other.typ, other.offset)
    }
}

/// Ánh xạ một chunk: dải logic [logical, logical+length) nằm tại physical
/// trên thiết bị (chunk Synology: 1 stripe, devid 1).
#[derive(Clone, Copy)]
struct Chunk {
    logical: u64,
    length: u64,
    physical: u64,
}
#[derive(Clone, Copy)]
struct Subvol {
    id: u64,
    bytenr: u64,
}

/// Trạng thái "nóng" của BtrfsFs: đĩa + cache chunk/subvolume. Đặt trong Mutex
/// để stat(&self) đọc được (bám mẫu NtfsFs).
struct Core {
    disk: Option<Disk>,
    lv_lba: u64,
    fsid: [u8; 16],
    nodesize: u32,
    root_bytenr: u64,
    chunk_root_bytenr: u64,
    chunks: [Chunk; MAX_CHUNKS],
    chunk_count: usize,
    chunk_scan: usize,
    subvols: [Subvol; MAX_SUBVOLS],
    subvol_count: usize,
    subvol_scan: usize,
}

pub struct BtrfsFs {
    core: Mutex<Core>,
    total_bytes: u64,
    bytes_used: u64,
    mounted: bool,
}

impl BtrfsFs {
    pub const fn empty() -> Self {
        Self {
            core: Mutex::new(Core {
                disk: None,
                lv_lba: 0,
                fsid: [0; 16],
                nodesize: 0,
                root_bytenr: 0,
                chunk_root_bytenr: 0,
                chunks: [Chunk {
                    logical: 0,
                    length: 0,
                    physical: 0,
                }; MAX_CHUNKS],
                chunk_count: 0,
                chunk_scan: 0,
                subvols: [Subvol { id: 0, bytenr: 0 }; MAX_SUBVOLS],
                subvol_count: 0,
                subvol_scan: 0,
            }),
            total_bytes: 0,
            bytes_used: 0,
            mounted: false,
        }
    }
}

/// Nhận diện nhanh (cho danh sách ổ): superblock hợp lệ CRC + tham số hợp lý.
pub fn probe(d: &mut impl BlockDevice, base: u64) -> bool {
    let mut sb = [0u8; 4096];
    if read_sb(d, base, &mut sb).is_none() {
        return false;
    }
    if crc32c(&sb[32..4096]) != u32_at(&sb, 0) {
        return false;
    }
    let nodesize = u32_at(&sb, 148) as u64;
    u16_at(&sb, 196) == 0
        && u64_at(&sb, 136) > 0
        && u64_at(&sb, 112) > 0
        && nodesize.is_power_of_two()
        && (4096..=65536).contains(&nodesize)
}

/// Đọc superblock (4096 byte) từ thiết bị; None nếu không phải Btrfs.
fn read_sb(d: &mut impl BlockDevice, base: u64, sb: &mut [u8; 4096]) -> Option<()> {
    let mut s = [0u8; 512];
    for i in 0..8 {
        d.read(base + SB_LBA + i as u64, &mut s).ok()?;
        sb[i * 512..(i + 1) * 512].copy_from_slice(&s);
    }
    if sb[64..72] != MAGIC {
        return None;
    }
    Some(())
}

impl Core {
    fn push_chunk(&mut self, chunk: Chunk) {
        if self.chunk_count < MAX_CHUNKS {
            self.chunks[self.chunk_count] = chunk;
            self.chunk_count += 1;
        } else {
            // Đầy: chunk mới thay chỗ quay vòng (sẽ tra lại chunk tree khi cần).
            let i = self.chunk_scan % MAX_CHUNKS;
            self.chunks[i] = chunk;
            self.chunk_scan = self.chunk_scan.wrapping_add(1);
        }
    }

    fn push_subvol(&mut self, sub: Subvol) {
        if self.subvol_count < MAX_SUBVOLS {
            self.subvols[self.subvol_count] = sub;
            self.subvol_count += 1;
        } else {
            let i = self.subvol_scan % MAX_SUBVOLS;
            self.subvols[i] = sub;
            self.subvol_scan = self.subvol_scan.wrapping_add(1);
        }
    }

    /// Đổi địa chỉ logic sang LBA tuyệt đối trên đĩa: cache trước, thiếu thì
    /// tra chunk tree (mục CHUNK_ITEM (256, 228, offset) gần nhất ≤ logical).
    fn map_logical(&mut self, logical: u64) -> Result<u64> {
        for c in &self.chunks[..self.chunk_count] {
            if logical >= c.logical && logical < c.logical + c.length {
                return Ok(self.lv_lba + c.physical / 512 + (logical - c.logical) / 512);
            }
        }
        let mut node = [0u8; MAX_NODES];
        let mut found = None;
        let mut path = self.seek(
            self.chunk_root_bytenr,
            Key {
                objectid: FIRST_CHUNK_TREE_OBJECTID,
                typ: KEY_CHUNK_ITEM,
                offset: logical,
            },
        )?;
        // seek dừng ở slot đầu có offset >= logical; nếu logical nằm GIỮA một
        // chunk (offset < logical) thì chunk chứa nó là mục liền trước — lùi
        // một mục trước khi duyệt tới, nếu không sẽ bỏ sót chính chunk cần tìm.
        self.prev_item(&mut path, &mut node)?;
        loop {
            let Some((key, off, len)) = self.next_item(&mut path, &mut node)? else {
                break;
            };
            if key.typ != KEY_CHUNK_ITEM || key.objectid != FIRST_CHUNK_TREE_OBJECTID {
                continue;
            }
            if len < 48 || logical < key.offset {
                continue;
            }
            let num_stripes = u16_at(&node, off + 44) as usize;
            if num_stripes == 0 || len < 48 + num_stripes * 32 {
                continue;
            }
            if logical < key.offset + u64_at(&node, off) {
                // DUP (mọi stripe cùng devid 1) đọc được từ đĩa này; chunk có
                // stripe trên thiết bị khác → RAID nhiều đĩa, từ chối rõ ràng.
                for s in 0..num_stripes {
                    if u64_at(&node, off + 48 + s * 32) != 1 {
                        return Err(
                            "Btrfs: hệ tệp trải nhiều thiết bị (RAID0/5/6/10) chưa hỗ trợ.",
                        );
                    }
                }
                found = Some(Chunk {
                    logical: key.offset,
                    length: u64_at(&node, off),
                    physical: u64_at(&node, off + 56),
                });
                break;
            }
        }
        match found {
            Some(chunk) => {
                self.push_chunk(chunk);
                Ok(self.lv_lba + chunk.physical / 512 + (logical - chunk.logical) / 512)
            }
            None => Err("Btrfs: không ánh xạ được địa chỉ logic."),
        }
    }

    /// Đọc + xác minh một node B-tree (CRC32C, bytenr, fsid).
    fn read_node(&mut self, logical: u64, buf: &mut [u8]) -> Result<()> {
        let lba = self.map_logical(logical)?;
        let nodesize = self.nodesize as usize;
        if buf.len() < nodesize {
            return Err("Btrfs: bộ đệm node quá nhỏ.");
        }
        let disk = self.disk.as_mut().ok_or("Btrfs chưa gắn kết.")?;
        let mut s = [0u8; 512];
        for i in 0..nodesize / 512 {
            disk.read(lba + i as u64, &mut s)?;
            buf[i * 512..(i + 1) * 512].copy_from_slice(&s);
        }
        if crc32c(&buf[32..nodesize]) != u32_at(buf, 0) {
            return Err("Btrfs: node hỏng (CRC).");
        }
        if u64_at(buf, 48) != logical {
            return Err("Btrfs: node sai địa chỉ (chunk map lệch).");
        }
        if buf[32..48] != self.fsid {
            return Err("Btrfs: node thuộc volume khác (fsid lệch).");
        }
        Ok(())
    }

    /// Bytenr node gốc cây fs của một cây: tra ROOT_ITEM(tree) trong root
    /// tree (superblock.root chỉ là gốc CÂY ROOT, không phải cây FS).
    fn tree_root(&mut self, tree: u64) -> Result<u64> {
        for s in &self.subvols[..self.subvol_count] {
            if s.id == tree {
                return Ok(s.bytenr);
            }
        }
        let mut out = [0u8; 256];
        let got = self.find_item(
            self.root_bytenr,
            Key {
                objectid: tree,
                typ: KEY_ROOT_ITEM,
                offset: 0,
            },
            &mut out,
        )?;
        if got.is_none() || got.unwrap() < 215 {
            return Err("Btrfs: không tìm thấy subvolume.");
        }
        let bytenr = u64_at(&out, 152);
        self.push_subvol(Subvol { id: tree, bytenr });
        Ok(bytenr)
    }

    // ---- Duyệt B-tree -----------------------------------------------------

    /// Tìm mục đúng `key`; chép payload vào `out`, trả về độ dài.
    fn find_item(&mut self, tree_root: u64, key: Key, out: &mut [u8]) -> Result<Option<usize>> {
        let mut path = self.seek(tree_root, key)?;
        let mut node = [0u8; MAX_NODES];
        loop {
            let Some((k, off, len)) = self.next_item(&mut path, &mut node)? else {
                return Ok(None);
            };
            if !k.le(key) {
                return Ok(None);
            }
            if k == key && len <= out.len() {
                out[..len].copy_from_slice(&node[off..off + len]);
                return Ok(Some(len));
            }
        }
    }

    /// Đi từ gốc tới lá chứa `key`. Mức trong chọn con trỏ CUỐI có key ≤ mục
    /// tiêu (nếu trước tất cả thì con đầu). Lá: slot đầu có key ≥ target.
    fn seek(&mut self, tree_root: u64, target: Key) -> Result<Path> {
        let mut node = [0u8; MAX_NODES];
        self.read_node(tree_root, &mut node)?;
        let depth = node[100] as usize + 1;
        if depth > 8 {
            return Err("Btrfs: cây sâu quá 8 cấp.");
        }
        let mut path = Path {
            entries: [(0, 0); 8],
            depth,
        };
        let mut bytenr = tree_root;
        let mut level = depth - 1;
        while level > 0 {
            self.read_node(bytenr, &mut node)?;
            let n = u32_at(&node, 96) as usize;
            if n == 0 {
                return Err("Btrfs: node trong rỗng.");
            }
            let mut slot = 0usize;
            for i in 0..n {
                let (k, _) = internal_child(&node, i);
                if k.le(target) {
                    slot = i;
                }
            }
            path.entries[level] = (bytenr, slot as u16);
            bytenr = internal_child(&node, slot).1;
            level -= 1;
        }
        self.read_node(bytenr, &mut node)?;
        let n = u32_at(&node, 96) as usize;
        let mut slot = n;
        for i in 0..n {
            let (k, _, _) = leaf_item(&node, i);
            // Slot đầu có key >= target (kể cả trùng khớp chính xác).
            if (k.objectid, k.typ, k.offset) >= (target.objectid, target.typ, target.offset) {
                slot = i;
                break;
            }
        }
        path.entries[0] = (bytenr, slot as u16);
        Ok(path)
    }

    /// Mục kế tiếp trên lá hiện tại của path; hết lá thì chuyển lá phải
    /// (leo lên tìm cấp có slot kế, đi xuống hết nhánh trái; node trong được
    /// đọc lại theo nhu cầu — B-tree btrfs không có con trỏ sibling).
    fn next_item(&mut self, path: &mut Path, node: &mut [u8]) -> Result<Option<(Key, usize, usize)>> {
        loop {
            let (leaf, slot) = path.entries[0];
            self.read_node(leaf, node)?;
            let n = u32_at(node, 96) as usize;
            if (slot as usize) < n {
                let item = leaf_item(node, slot as usize);
                path.entries[0].1 = slot + 1;
                return Ok(Some(item));
            }
            if !self.advance(path)? {
                return Ok(None);
            }
        }
    }

    fn advance(&mut self, path: &mut Path) -> Result<bool> {
        for level in 1..path.depth {
            let (bytenr, slot) = path.entries[level];
            let mut node = [0u8; MAX_NODES];
            self.read_node(bytenr, &mut node)?;
            if slot as usize + 1 >= u32_at(&node, 96) as usize {
                continue;
            }
            let next = slot + 1;
            path.entries[level].1 = next;
            let mut child = internal_child(&node, next as usize).1;
            let mut l = level - 1;
            while l > 0 {
                self.read_node(child, &mut node)?;
                path.entries[l] = (child, 0);
                child = internal_child(&node, 0).1;
                l -= 1;
            }
            path.entries[0] = (child, 0);
            return Ok(true);
        }
        Ok(false)
    }

    /// Mục liền trước vị trí hiện tại của path (path được đặt đứng trên mục
    /// đó); None khi đã ở mục đầu tiên của cây. Đối xứng với `advance`:
    /// leo lên tìm cấp có slot > 0, lùi một slot rồi đi xuống hết nhánh phải.
    fn prev_item(&mut self, path: &mut Path, node: &mut [u8]) -> Result<Option<(Key, usize, usize)>> {
        let (leaf, slot) = path.entries[0];
        if slot > 0 {
            path.entries[0].1 = slot - 1;
            self.read_node(leaf, node)?;
            let n = u32_at(node, 96) as usize;
            if (slot - 1) as usize >= n {
                return Ok(None);
            }
            return Ok(Some(leaf_item(node, (slot - 1) as usize)));
        }
        for level in 1..path.depth {
            let (bytenr, slot) = path.entries[level];
            if slot == 0 {
                continue;
            }
            let mut inner = [0u8; MAX_NODES];
            self.read_node(bytenr, &mut inner)?;
            let prev = slot - 1;
            path.entries[level].1 = prev;
            let mut child = internal_child(&inner, prev as usize).1;
            let mut l = level - 1;
            while l > 0 {
                self.read_node(child, &mut inner)?;
                let n = u32_at(&inner, 96) as usize;
                if n == 0 {
                    return Err("Btrfs: node trong rỗng.");
                }
                path.entries[l] = (child, (n - 1) as u16);
                child = internal_child(&inner, n - 1).1;
                l -= 1;
            }
            self.read_node(child, node)?;
            let n = u32_at(node, 96) as usize;
            if n == 0 {
                return Ok(None);
            }
            path.entries[0] = (child, (n - 1) as u16);
            return Ok(Some(leaf_item(node, n - 1)));
        }
        Ok(None)
    }

    // ---- Inode ------------------------------------------------------------

    /// Thông tin inode: INODE_ITEM (size, mode, thời gian) + INODE_REF
    /// (thư mục cha = k.offset, tên riêng của inode trong thư mục cha).
    fn inode_info(
        &mut self,
        tree: u64,
        objid: u64,
    ) -> Result<(u64, u32, u64, u64, u64, u64, [u8; NAME_MAX], usize)> {
        let tree_root = self.tree_root(tree)?;
        let mut out = [0u8; 136];
        let got = self.find_item(
            tree_root,
            Key {
                objectid: objid,
                typ: KEY_INODE_ITEM,
                offset: 0,
            },
            &mut out,
        )?;
        if got.is_none() || got.unwrap() < 116 {
            return Err("Btrfs: inode không tồn tại hoặc hỏng.");
        }
        let mut parent = objid;
        let mut name_bytes = [0u8; NAME_MAX];
        let mut name_len = 0usize;
        if objid != ROOT_DIR_OBJECTID {
            // INODE_REF có offset = parent_dirid (không phải 0), nên không thể
            // find_item khớp chính xác: seek từ offset 0 rồi duyệt tới mục
            // INODE_REF đầu tiên của objectid này. Payload: index u64 tại
            // 0..8, name_len u16 tại 8..10, tên UTF-8 từ 10 — lấy tên để
            // stat() hiển thị đúng tên inode (đường dẫn thanh địa chỉ).
            let mut node = [0u8; MAX_NODES];
            let mut path = self.seek(
                tree_root,
                Key {
                    objectid: objid,
                    typ: KEY_INODE_REF,
                    offset: 0,
                },
            )?;
            loop {
                let Some((k, off, len)) = self.next_item(&mut path, &mut node)? else {
                    break;
                };
                if k.objectid != objid {
                    break;
                }
                if k.typ != KEY_INODE_REF {
                    continue;
                }
                parent = k.offset;
                if len > 10 {
                    let payload = &node[off..off + len];
                    let raw_len = u16_at(payload, 8) as usize;
                    if let Some(raw) = payload.get(10..10 + raw_len) {
                        let mut end = raw.len().min(NAME_MAX);
                        while end > 0 && raw[end - 1] & 0xc0 == 0x80 {
                            end -= 1;
                        }
                        if let Ok(name) = core::str::from_utf8(&raw[..end]) {
                            name_bytes[..name.len()].copy_from_slice(name.as_bytes());
                            name_len = name.len();
                        }
                    }
                }
                break;
            }
        }
        Ok((
            u64_at(&out, 0),  // size
            u32_at(&out, 28), // mode
            u64_at(&out, 88), // atime sec
            u64_at(&out, 100), // mtime sec
            u64_at(&out, 112), // ctime sec
            parent,           // thư mục cha (INODE_REF.offset)
            name_bytes,       // tên inode trong thư mục cha
            name_len,
        ))
    }

    fn stat_internal(&mut self, tree: u64, objid: u64) -> Result<Stat> {
        let (size, mode, atime, mtime, ctime, parent_dirid, name_bytes, name_len) =
            self.inode_info(tree, objid)?;
        let is_dir = mode & 0o170000 == 0o040000;
        let parent = if (tree, objid) == (FS_TREE, ROOT_DIR_OBJECTID) {
            Inode::ROOT
        } else {
            encode(tree, parent_dirid)
        };
        // Tên từ INODE_REF (readdir sẽ ghi đè bằng tên DIR_INDEX); trống nếu
        // inode không có INODE_REF (gốc subvolume).
        let name = if name_len > 0 {
            Name::new(core::str::from_utf8(&name_bytes[..name_len]).unwrap_or(""))?
        } else {
            Name::EMPTY
        };
        Ok(Stat {
            name,
            is_dir,
            size: if is_dir { 0 } else { size },
            readonly: true,
            parent,
            created: ctime,
            accessed: atime,
            modified: mtime,
        })
    }
}

fn internal_child(buf: &[u8], i: usize) -> (Key, u64) {
    let at = 101 + i * 33;
    (Key::at(buf, at), u64_at(buf, at + 17))
}
fn leaf_item(buf: &[u8], i: usize) -> (Key, usize, usize) {
    let at = 101 + i * 25;
    (
        Key::at(buf, at),
        u32_at(buf, at + 17) as usize,
        u32_at(buf, at + 21) as usize,
    )
}

#[derive(Clone, Copy)]
struct Path {
    /// (bytenr node, slot đang đứng) theo cấp: 0 = lá, depth-1 = gốc.
    entries: [(u64, u16); 8],
    depth: usize,
}

/// index = objectid | (tree << 44). generation cố định 1 (bám mẫu NTFS).
fn encode(tree: u64, objid: u64) -> Inode {
    Inode {
        index: (objid as usize) | ((tree as usize) << 44),
        generation: 1,
    }
}
fn decode(inode: Inode) -> (u64, u64) {
    if inode == Inode::ROOT {
        (FS_TREE, ROOT_DIR_OBJECTID)
    } else {
        (
            (inode.index >> 44) as u64,
            (inode.index & ((1usize << 44) - 1)) as u64,
        )
    }
}

impl BtrfsFs {
    /// Gắn một LV Btrfs (base = LBA đầu LV trên đĩa). Kiểm tra chặt chẽ
    /// superblock (CRC, cờ), dựng chunk map bootstrap, xác minh node gốc.
    pub fn mount(&mut self, disk: Disk, base: u64, _sectors: u64) -> Result<()> {
        let mut disk = disk;
        let mut sb = [0u8; 4096];
        read_sb(&mut disk, base, &mut sb).ok_or("Không phải phân vùng Btrfs hợp lệ.")?;
        if u16_at(&sb, 196) != 0 {
            return Err("Btrfs: kiểu checksum chưa hỗ trợ (chỉ CRC32C).");
        }
        // CRC của superblock tính trên phần sau trường checksum.
        if crc32c(&sb[32..4096]) != u32_at(&sb, 0) {
            return Err("Btrfs: superblock hỏng (CRC).");
        }
        let nodesize = u32_at(&sb, 148);
        let num_devices = u64_at(&sb, 136);
        let incompat = u64_at(&sb, 188);
        // SHR/RAID 1 rút 1 ổ vẫn ghi num_devices > 1 nhưng dữ liệu nguyên vẹn
        // trên thiết bị devid 1 — chấp nhận; chunk trải nhiều thiết bị bị chặn
        // ở kiểm tra stripe khi dựng chunk map (dưới đây và trong map_logical).
        if num_devices == 0 {
            return Err("Btrfs: superblock không hợp lệ (num_devices = 0).");
        }
        if nodesize == 0 || nodesize > MAX_NODES as u32 || !nodesize.is_power_of_two() {
            return Err("Btrfs: nodesize ngoài 1-16 KiB chưa hỗ trợ.");
        }
        // Synology DSM bật sẵn cờ nén LZO/ZSTD trên superblock dù phần lớn tệp
        // không nén (compression == 0 từng extent): chỉ cờ này không phải lý do
        // từ chối mount. Tệp nén cụ thể vẫn bị chặn an toàn trong read_at.
        if incompat & (INCOMPAT_COMPRESS_LZO | INCOMPAT_COMPRESS_ZSTD) != 0 {
            crate::serial_println!(
                "[BTRFS] volume bật cờ nén LZO/ZSTD: mount chỉ-đọc, tệp nén sẽ bị từ chối khi đọc."
            );
        }
        if incompat & INCOMPAT_RAID56 != 0 {
            return Err("Btrfs: volume dùng parity RAID56 chưa hỗ trợ.");
        }
        let root_bytenr = u64_at(&sb, 80);
        let chunk_root_bytenr = u64_at(&sb, 88);
        if root_bytenr == 0 || chunk_root_bytenr == 0 {
            return Err("Btrfs: superblock thiếu gốc cây.");
        }
        let mut fsid = [0u8; 16];
        fsid.copy_from_slice(&sb[32..48]);
        let mut core = Core {
            disk: Some(disk),
            lv_lba: base,
            fsid,
            nodesize,
            root_bytenr,
            chunk_root_bytenr,
            chunks: [Chunk {
                logical: 0,
                length: 0,
                physical: 0,
            }; MAX_CHUNKS],
            chunk_count: 0,
            chunk_scan: 0,
            subvols: [Subvol { id: 0, bytenr: 0 }; MAX_SUBVOLS],
            subvol_count: 0,
            subvol_scan: 0,
        };
        // Bootstrap chunk map từ sys_chunk_array (offset 2048, dài tới 2048
        // byte): chuỗi cặp (KEY 17B + item) của chunk khởi đầu.
        let array_size = (u32_at(&sb, 160) as usize).min(2048);
        let mut at = 2048usize;
        let end = 2048 + array_size;
        while at + 17 <= end {
            let key = Key::at(&sb, at);
            at += 17;
            // Vùng đệm 0 cuối sys_chunk_array (DSM ghi array_size trùm cả
            // phần đệm): dừng êm thay vì báo mục lạ.
            if key.objectid == 0 && key.typ == 0 && key.offset == 0 {
                break;
            }
            let item_len = match key.typ {
                KEY_CHUNK_ITEM => {
                    if at + 48 > end {
                        return Err("Btrfs: sys_chunk_array hỏng.");
                    }
                    let num_stripes = u16_at(&sb, at + 44) as usize;
                    if num_stripes == 0 || num_stripes > 16 {
                        // Lệch chuẩn (btrfs_chunk chỉ hợp lý tới vài stripe
                        // DUP/RAID1) → array hỏng, không đọc gần đúng.
                        log_line(
                            true,
                            format_args!(
                                "[BTRFS] sys_chunk_array: num_stripes={} lạ tại at={} end={}.",
                                num_stripes, at, end
                            ),
                        );
                        return Err("Btrfs: sys_chunk_array hỏng.");
                    }
                    if key.objectid == FIRST_CHUNK_TREE_OBJECTID
                        && at + 48 + num_stripes * 32 <= end
                    {
                        // DUP (2 stripe cùng devid 1) được phép; stripe trên
                        // thiết bị khác (RAID0/1/5/6/10 thật) → từ chối.
                        for s in 0..num_stripes {
                            if u64_at(&sb, at + 48 + s * 32) != 1 {
                                return Err(
                                    "Btrfs: hệ tệp trải nhiều thiết bị (RAID0/5/6/10) chưa hỗ trợ.",
                                );
                            }
                        }
                        core.push_chunk(Chunk {
                            logical: key.offset,
                            length: u64_at(&sb, at),
                            physical: u64_at(&sb, at + 56),
                        });
                    }
                    48 + num_stripes * 32
                }
                KEY_DEV_ITEM => 98,
                _ => {
                    // Mục không nhận ra: log đủ ngữ cảnh để chẩn đoán trên
                    // Nhật ký hệ thống (superblock Synology thật có thể có
                    // loại mục ngoài CHUNK_ITEM/DEV_ITEM).
                    log_line(
                        true,
                        format_args!(
                            "[BTRFS] sys_chunk_array mục lạ: at={} end={} key=({}, type={}, offset={}).",
                            at - 17,
                            end,
                            key.objectid,
                            key.typ,
                            key.offset
                        ),
                    );
                    crate::serial_println!(
                        "[BTRFS] sys_chunk_array mục lạ: at={} end={} key=({}, type={}, offset={}).",
                        at - 17,
                        end,
                        key.objectid,
                        key.typ,
                        key.offset
                    );
                    return Err("Btrfs: sys_chunk_array có mục lạ.");
                }
            };
            at += item_len;
        }
        // Xác minh: chunk tree, root tree và thư mục gốc FS_TREE đọc được.
        let mut node = [0u8; MAX_NODES];
        core.read_node(chunk_root_bytenr, &mut node)?;
        core.read_node(root_bytenr, &mut node)?;
        let fs_tree = core.tree_root(FS_TREE)?;
        core.read_node(fs_tree, &mut node)?;
        self.core = Mutex::new(core);
        self.total_bytes = u64_at(&sb, 112);
        self.bytes_used = u64_at(&sb, 120);
        self.mounted = true;
        Ok(())
    }
}

impl FileSystem for BtrfsFs {
    fn root(&self) -> Inode {
        Inode::ROOT
    }
    fn stat(&self, inode: Inode) -> Result<Stat> {
        if !self.mounted {
            return Err("Btrfs chưa gắn kết.");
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
        let (tree, objid) = decode(inode);
        if objid == 0 {
            return Err("Btrfs: inode không hợp lệ.");
        }
        let mut guard = self.core.lock();
        guard.stat_internal(tree, objid)
    }
    fn readdir(
        &mut self,
        inode: Inode,
        visit: &mut dyn FnMut(Inode, Stat) -> Result<()>,
    ) -> Result<()> {
        if !self.mounted {
            return Err("Btrfs chưa gắn kết.");
        }
        let (tree, dirid) = decode(inode);
        let mut guard = self.core.lock();
        let tree_root = guard.tree_root(tree)?;
        let stat_parent = if inode == Inode::ROOT { Inode::ROOT } else { inode };
        let mut node = [0u8; MAX_NODES];
        let mut path = guard.seek(
            tree_root,
            Key {
                objectid: dirid,
                typ: KEY_DIR_INDEX,
                offset: 0,
            },
        )?;
        let mut listed = 0usize;
        loop {
            let Some((key, off, len)) = guard.next_item(&mut path, &mut node)? else {
                break;
            };
            if !key.le(Key {
                objectid: dirid,
                typ: KEY_DIR_INDEX,
                offset: u64::MAX,
            }) {
                break;
            }
            if key.objectid != dirid || len < 30 {
                continue;
            }
            // btrfs_dir_item: location key 17B, transid 8B, data_len u16,
            // name_len u16, type u8, tên ở +30.
            let payload = &node[off..off + len];
            let name_len = u16_at(payload, 27) as usize;
            let Some(raw) = payload.get(30..30 + name_len) else {
                return Err("Btrfs: tên thư mục hỏng.");
            };
            // Cắt 32 byte tại ranh giới ký tự UTF-8.
            let mut end = raw.len().min(NAME_MAX);
            while end > 0 && raw[end - 1] & 0xc0 == 0x80 {
                end -= 1;
            }
            let name = core::str::from_utf8(&raw[..end]).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            listed += 1;
            if listed > MAX_LISTED {
                // Giới hạn 64 mục của VFS: dừng êm (như thư mục lớn NTFS/ext),
                // không báo lỗi vì nội dung còn lại vẫn nguyên vẹn trên đĩa.
                break;
            }
            let loc = Key::at(payload, 0);
            // Subvolume: location trỏ ROOT_ITEM → cây con, inode gốc 256.
            let (child_tree, child_objid) = if loc.typ == KEY_ROOT_ITEM {
                (loc.objectid, ROOT_DIR_OBJECTID)
            } else {
                (tree, loc.objectid)
            };
            if child_objid == 0 {
                continue;
            }
            let mut stat = guard.stat_internal(child_tree, child_objid)?;
            stat.name = Name::new(name)?;
            stat.parent = stat_parent;
            visit(encode(child_tree, child_objid), stat)?;
        }
        Ok(())
    }
    fn create(&mut self, _parent: Inode, _name: &str, _directory: bool) -> Result<Inode> {
        Err("Btrfs chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn remove(&mut self, _inode: Inode) -> Result<()> {
        Err("Btrfs chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn rename(&mut self, _inode: Inode, _name: &str) -> Result<()> {
        Err("Btrfs chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn read_at(&mut self, inode: Inode, offset: u64, out: &mut [u8]) -> Result<usize> {
        if !self.mounted {
            return Err("Btrfs chưa gắn kết.");
        }
        if out.is_empty() {
            return Ok(0);
        }
        let (tree, objid) = decode(inode);
        if objid == 0 {
            return Err("Btrfs: inode không hợp lệ.");
        }
        let mut guard = self.core.lock();
        let tree_root = guard.tree_root(tree)?;
        let (size, mode, _, _, _, _, _, _) = guard.inode_info(tree, objid)?;
        if mode & 0o170000 == 0o040000 {
            return Err("Không thể đọc thư mục như tệp.");
        }
        let want = (out.len() as u64).min(size.saturating_sub(offset)) as usize;
        let mut node = [0u8; MAX_NODES];
        let mut path = guard.seek(
            tree_root,
            Key {
                objectid: objid,
                typ: KEY_EXTENT_DATA,
                offset: 0,
            },
        )?;
        let mut produced = 0usize;
        let mut pos = offset;
        loop {
            if produced >= want {
                break;
            }
            let Some((key, off, len)) = guard.next_item(&mut path, &mut node)? else {
                break;
            };
            if key.objectid != objid || key.typ != KEY_EXTENT_DATA {
                break;
            }
            if len < 21 {
                return Err("Btrfs: EXTENT_DATA hỏng.");
            }
            let payload = &node[off..off + len];
            let compression = payload[16];
            let etype = payload[20];
            if compression != 0 {
                return Err("Btrfs: tệp nén (zlib/lzo/zstd) chưa hỗ trợ.");
            }
            let (num_bytes, disk_bytenr, inline) = match etype {
                0 => ((len - 21) as u64, 0u64, true),
                1 | 2 => {
                    if len < 53 {
                        return Err("Btrfs: EXTENT_DATA hỏng.");
                    }
                    (u64_at(payload, 45), u64_at(payload, 21), false)
                }
                _ => return Err("Btrfs: loại extent lạ."),
            };
            let file_off = key.offset;
            let ext_end = file_off + num_bytes;
            if ext_end <= pos {
                continue;
            }
            // Lỗ thưa trước extent: điền 0 (extent có thể bắt đầu trước pos).
            let gap = (file_off.saturating_sub(pos) as usize).min(want - produced);
            for b in out[produced..produced + gap].iter_mut() {
                *b = 0;
            }
            produced += gap;
            pos += gap as u64;
            if produced >= want || ext_end <= pos {
                continue;
            }
            let skip_in_extent = pos - file_off;
            let take = (((ext_end - pos) as usize).min(want - produced)) as usize;
            if inline {
                // Dữ liệu nằm ngay trong mục: bắt đầu tại payload+21.
                let bytes = &payload[21..];
                let s = (skip_in_extent as usize).min(bytes.len());
                let t = (s + take).min(bytes.len());
                out[produced..produced + (t - s)].copy_from_slice(&bytes[s..t]);
                produced += t - s;
                pos += (t - s) as u64;
            } else if disk_bytenr == 0 {
                // Lỗ thưa tường minh / prealloc chưa ghi: 0.
                for b in out[produced..produced + take].iter_mut() {
                    *b = 0;
                }
                produced += take;
                pos += take as u64;
            } else {
                let logical = disk_bytenr + skip_in_extent;
                let mut done = 0usize;
                while done < take {
                    let lba = guard.map_logical(logical + done as u64)?;
                    let disk = guard.disk.as_mut().ok_or("Btrfs chưa gắn kết.")?;
                    let mut s = [0u8; 512];
                    disk.read(lba, &mut s)?;
                    let in_off = ((logical + done as u64) % 512) as usize;
                    let n = (512 - in_off).min(take - done);
                    out[produced + done..produced + done + n].copy_from_slice(&s[in_off..in_off + n]);
                    done += n;
                }
                produced += take;
                pos += take as u64;
            }
        }
        // Phần sau extent cuối (tệp thưa toàn lỗ): 0.
        for b in out[produced..want].iter_mut() {
            *b = 0;
        }
        Ok(want)
    }
    fn write_at(&mut self, _inode: Inode, _offset: u64, _data: &[u8]) -> Result<usize> {
        Err("Btrfs chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn truncate(&mut self, _inode: Inode, _size: u64) -> Result<()> {
        Err("Btrfs chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn replace(&mut self, _inode: Inode, _data: &[u8]) -> Result<()> {
        Err("Btrfs chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Đọc Volume Label từ superblock (chuỗi UTF-8 tại offset 299, tối đa 255 byte)
/// mà không cần mount. Trả Some(0) nếu hợp lệ nhưng không đặt nhãn.
pub fn volume_label(d: &mut impl BlockDevice, base: u64, out: &mut [u8]) -> Option<usize> {
    let mut sb = [0u8; 4096];
    read_sb(d, base, &mut sb)?;
    if crc32c(&sb[32..4096]) != u32_at(&sb, 0) {
        return None;
    }
    let raw = &sb[299..299 + 256];
    let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
    let n = end.min(out.len());
    out[..n].copy_from_slice(&raw[..n]);
    Some(n)
}

/// Dung lượng từ superblock: (total, used) byte — cho hộp Thuộc tính.
pub fn space_usage(d: &mut impl BlockDevice, base: u64) -> Option<(u64, u64)> {
    let mut sb = [0u8; 4096];
    read_sb(d, base, &mut sb)?;
    if crc32c(&sb[32..4096]) != u32_at(&sb, 0) {
        return None;
    }
    Some((u64_at(&sb, 112), u64_at(&sb, 120)))
}
