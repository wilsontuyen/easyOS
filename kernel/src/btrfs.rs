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
/// Cache chunk/subvolume nằm trong static VFS (không tốn stack). Volume 8 TB
/// có ~700 data chunk + metadata — trần 32 gây quay vòng đè cache → quét lại
/// chunk tree vô ích khi duyệt thư mục lớn/đọc tệp nhiều extent.
const MAX_CHUNKS: usize = 128;
const MAX_SUBVOLS: usize = 32;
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
const KEY_ROOT_BACKREF: u8 = 144;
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
/// Physical của stripe `s` trong mục CHUNK_ITEM tại `off`: đọc TỪ HAI vị trí
/// có thể (+48+s*32+8 — vị trí trường physical offset trong btrfs_stripe) và
/// chọn giá trị CĂN 512B. Physical luôn căn sector; giá trị lệch căn là dev_uuid
/// (UUID ngẫu nhiên), KHÔNG được dùng làm physical.
fn stripe_physical(buf: &[u8], off: usize, s: usize) -> Option<u64> {
    let base = off + 48 + s * 32;
    // physical offset nằm tại +8..16 trong stripe (32 byte/stripe):
    // devid(+0..8), physical(+8..16), dev_uuid(+16..32).
    let physical = u64_at(buf, base + 8);
    if physical % 512 == 0 {
        Some(physical)
    } else {
        None
    }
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
    /// Số sector 512B của volume (mount truyền vào) — biên cứng mọi lần đọc.
    /// 0 = chưa biết (giới hạn theo kích thước đĩa).
    part_sectors: u64,
    fsid: [u8; 16],
    nodesize: u32,
    /// generation của superblock (@72): ROOT_ITEM có generation lớn hơn là
    /// dữ liệu giao dịch chưa hoàn tất — không tin.
    super_generation: u64,
    root_bytenr: u64,
    chunk_root_bytenr: u64,
    chunks: [Chunk; MAX_CHUNKS],
    chunk_count: usize,
    chunk_scan: usize,
    subvols: [Subvol; MAX_SUBVOLS],
    subvol_count: usize,
    subvol_scan: usize,
    /// Độ sâu tra chunk hiện tại (chống map_logical tự quy chiếu — xem bên dưới).
    map_depth: u32,
    /// Số CHUNK_ITEM lần quét chunk tree gần nhất nhìn thấy (chẩn đoán log).
    last_scan_chunks: u32,
    /// Ba buffer node 16 KiB dùng chung, đặt trong Core (nằm trong static VFS)
    /// thay vì trên stack: một cặp map_logical→seek đã 32 KiB trên stack,
    /// readdir→stat_internal→find_item→seek→map_logical cộng dồn quá trần
    /// stack syscall → tràn stack, sập máy khi mở volume Btrfs.
    /// `node_buf`: node đang duyệt của tầng gọi (find_item/map_logical/
    /// readdir/read_at — payload được chép/scalar hoá ra local trước bất kỳ
    /// lần đi cây nào đè lên nó); `seek_buf`: node từng cấp khi seek đi từ
    /// gốc xuống lá; `aux_buf`: node cấp trong khi advance/prev_item leo cây.
    /// `dfs_buf`: buffer RIÊNG cho `scan_chunk_tree_dfs`, KHÔNG chia sẻ với
    /// `seek_buf` — nếu không, `read_node`→`map_logical` gọi lại DFS khi
    /// `seek()` đang giữ `seek_buf` sẽ ghi đè con trỏ cây của tầng gọi.
    node_buf: [u8; MAX_NODES],
    seek_buf: [u8; MAX_NODES],
    aux_buf: [u8; MAX_NODES],
    dfs_buf: [u8; MAX_NODES],
}

/// Chọn buffer node dùng chung cho `read_node` (bám mẫu `sel` của ext.rs).
#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeSel {
    /// `node_buf` — node đang duyệt của tầng gọi.
    Work,
    /// `seek_buf` — đi từ gốc xuống lá trong seek.
    Seek,
    /// `aux_buf` — leo ngang cây trong advance/prev_item.
    Aux,
    /// `dfs_buf` — quét DFS toàn cây trong `scan_chunk_tree_dfs`, KHÔNG chia
    /// sẻ với `seek_buf`.
    Dfs,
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
                part_sectors: 0,
                fsid: [0; 16],
                nodesize: 0,
                super_generation: 0,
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
                map_depth: 0,
                last_scan_chunks: 0,
                node_buf: [0; MAX_NODES],
                seek_buf: [0; MAX_NODES],
                aux_buf: [0; MAX_NODES],
                dfs_buf: [0; MAX_NODES],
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
/// Nhận slice để mount có thể đọc thẳng vào buffer dùng chung của Core
/// (mount chạy trên stack kernel 16 KiB — không được đặt mảng lớn trên stack).
fn read_sb(d: &mut impl BlockDevice, base: u64, sb: &mut [u8]) -> Option<()> {
    let mut s = [0u8; 512];
    for i in 0..8 {
        d.read(base + SB_LBA + i as u64, &mut s).ok()?;
        let at = i * 512;
        sb[at..at + 512].copy_from_slice(&s);
    }
    if sb[64..72] != MAGIC {
        return None;
    }
    Some(())
}

/// Ghi một chunk vào cache (field riêng để mount bootstrap gọi trong khi
/// `sb` đang mượn `seek_buf` của cùng Core — split-borrow theo field).
fn push_chunk_slot(
    chunks: &mut [Chunk; MAX_CHUNKS],
    count: &mut usize,
    scan: &mut usize,
    chunk: Chunk,
) {
    if *count < MAX_CHUNKS {
        chunks[*count] = chunk;
        *count += 1;
    } else {
        // Đầy: chunk mới thay chỗ quay vòng (sẽ tra lại chunk tree khi cần).
        let i = *scan % MAX_CHUNKS;
        chunks[i] = chunk;
        *scan = scan.wrapping_add(1);
    }
}

impl Core {
    fn push_chunk(&mut self, chunk: Chunk) {
        push_chunk_slot(
            &mut self.chunks,
            &mut self.chunk_count,
            &mut self.chunk_scan,
            chunk,
        );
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

    /// View chỉ-đọc của buffer node dùng chung theo lựa chọn.
    fn node(&self, sel: NodeSel) -> &[u8] {
        match sel {
            NodeSel::Work => &self.node_buf,
            NodeSel::Seek => &self.seek_buf,
            NodeSel::Aux => &self.aux_buf,
            NodeSel::Dfs => &self.dfs_buf,
        }
    }
    /// Số mục của node trong buffer `sel` (nritems @96).
    fn n_items(&self, sel: NodeSel) -> usize {
        u32_at(self.node(sel), 96) as usize
    }
    fn child_at(&self, sel: NodeSel, i: usize) -> (Key, u64) {
        internal_child(self.node(sel), i)
    }
    fn item_at(&self, sel: NodeSel, i: usize) -> (Key, usize, usize) {
        leaf_item(self.node(sel), i)
    }

    /// Đổi địa chỉ logic sang LBA tuyệt đối trên đĩa: cache trước, thiếu thì
    /// tra chunk tree (mục CHUNK_ITEM (256, 228, offset) gần nhất ≤ logical).
    /// Trần 2 mức đệ quy: đọc node của chính chunk tree là tra tự quy chiếu
    /// (map_logical cho LBA của node chunk tree cần map_logical cho chính nó)
    /// — chunk map hỏng/thiếu bootstrap sẽ lặp vô hạn tới tràn stack, sập máy;
    /// quá trần → lỗi rõ ràng. Chỉ chạy khi giữ lock Core nên không đụng độ.
    fn map_logical(&mut self, logical: u64) -> Result<u64> {
        if self.map_depth >= 2 {
            return Err("Btrfs: chunk map tự quy chiếu (thiếu chunk bootstrap chứa chunk tree).");
        }
        self.map_depth += 1;
        let result = self.map_logical_inner(logical);
        self.map_depth -= 1;
        result
    }

    fn map_logical_inner(&mut self, logical: u64) -> Result<u64> {
        for c in &self.chunks[..self.chunk_count] {
            if logical >= c.logical && logical < c.logical + c.length {
                return Ok(self.lv_lba + c.physical / 512 + (logical - c.logical) / 512);
            }
        }
        // Quét nhanh: seek tới mục đầu có offset ≥ logical rồi lùi một mục —
        // chunk chứa logical có offset NGAY TRƯỚC. Trên volume lớn thật
        // (hàng trăm chunk, chunk tree nhiều lá) đường này có thể trượt —
        // thất bại thì DFS toàn cây từ gốc (không phụ thuộc seek/advance).
        match self.scan_chunk_tree(logical)? {
            Some(chunk) => {
                self.push_chunk(chunk);
                return Ok(self.lv_lba + chunk.physical / 512 + (logical - chunk.logical) / 512);
            }
            None => {
                log_line(
                    true,
                    format_args!(
                        "[BTRFS] quét nhanh không thấy chunk phủ logical={:#x} — quét DFS toàn cây.",
                        logical
                    ),
                );
            }
        }
        match self.scan_chunk_tree_dfs(logical)? {
            Some(chunk) => {
                self.push_chunk(chunk);
                Ok(self.lv_lba + chunk.physical / 512 + (logical - chunk.logical) / 512)
            }
            None => {
                log_line(
                    true,
                    format_args!(
                        "[BTRFS] không ánh xạ được logical={:#x}: chunk tree có {} CHUNK_ITEM không phủ; cache={} chunk.",
                        logical,
                        self.last_scan_chunks,
                        self.chunk_count
                    ),
                );
                Err("Btrfs: không ánh xạ được địa chỉ logic (xem [BTRFS] trong Nhật ký).")
            }
        }
    }

    /// Quét nhanh chunk tree tìm CHUNK_ITEM (256, 228, offset) phủ `logical`:
    /// seek tới mục đầu có offset ≥ logical rồi lùi một mục trước khi duyệt
    /// tới. Trả số CHUNK_ITEM đã nhìn thấy qua `self.last_scan_chunks`
    /// (chẩn đoán); trượt thì tầng trên quét DFS toàn cây.
    fn scan_chunk_tree(&mut self, logical: u64) -> Result<Option<Chunk>> {
        let mut path = self.seek(
            self.chunk_root_bytenr,
            Key {
                objectid: FIRST_CHUNK_TREE_OBJECTID,
                typ: KEY_CHUNK_ITEM,
                offset: logical,
            },
        )?;
        // seek dừng ở slot đầu có offset ≥ logical; chunk chứa logical có
        // offset < logical — lùi một mục trước khi duyệt tới, nếu không sẽ
        // bỏ sót chính chunk cần tìm.
        self.prev_item(&mut path, NodeSel::Work)?;
        let mut scans = 0u32;
        let mut seen_chunks = 0u32;
        let mut seen_items = 0u32;
        let mut first_chunk: Option<(u64, u64)> = None;
        let mut last_chunk: Option<(u64, u64)> = None;
        let mut found = None;
        loop {
            scans += 1;
            if scans > 4096 {
                return Err("Btrfs: chunk tree hỏng (quá nhiều mục).");
            }
            let Some((key, off, len)) = self.next_item(&mut path, NodeSel::Work)? else {
                break;
            };
            if key.typ != KEY_CHUNK_ITEM || key.objectid != FIRST_CHUNK_TREE_OBJECTID {
                continue;
            }
            seen_items += 1;
            if len < 48 || logical < key.offset {
                if len < 48 && seen_items <= 3 {
                    log_line(
                        true,
                        format_args!(
                            "[BTRFS] chunk tree: mục quá ngắn len={} key_offset={:#x}.",
                            len, key.offset
                        ),
                    );
                }
                continue;
            }
            let num_stripes = u16_at(self.node(NodeSel::Work), off + 44) as usize;
            if num_stripes == 0 || len < 48 + num_stripes * 32 {
                if seen_items <= 3 {
                    log_line(
                        true,
                        format_args!(
                            "[BTRFS] chunk tree: mục lạ num_stripes={} len={} key_offset={:#x}.",
                            num_stripes, len, key.offset
                        ),
                    );
                }
                continue;
            }
            let length = u64_at(self.node(NodeSel::Work), off);
            seen_chunks += 1;
            if first_chunk.is_none() {
                first_chunk = Some((key.offset, length));
            }
            last_chunk = Some((key.offset, length));
            if logical < key.offset + length {
                // DUP (mọi stripe cùng devid 1) đọc được từ đĩa này; chunk có
                // stripe trên thiết bị khác → RAID nhiều đĩa, từ chối rõ ràng.
                for s in 0..num_stripes {
                    if u64_at(self.node(NodeSel::Work), off + 48 + s * 32) != 1 {
                        return Err(
                            "Btrfs: hệ tệp trải nhiều thiết bị (RAID0/5/6/10) chưa hỗ trợ.",
                        );
                    }
                }
                let physical = stripe_physical(self.node(NodeSel::Work), off, 0)
                    .ok_or("Btrfs: chunk physical không căn sector 512B.")?;
                found = Some(Chunk {
                    logical: key.offset,
                    length,
                    physical,
                });
                break;
            }
        }
        self.last_scan_chunks = seen_chunks;
        if found.is_none() && seen_chunks > 0 {
            log_line(
                true,
                format_args!(
                    "[BTRFS] scan nhanh logical={:#x}: {} chunk, đầu=({:#x}+{:#x}), cuối=({:#x}+{:#x}) — quét DFS toàn cây.",
                    logical,
                    seen_chunks,
                    first_chunk.map_or(0, |c| c.0),
                    first_chunk.map_or(0, |c| c.1),
                    last_chunk.map_or(0, |c| c.0),
                    last_chunk.map_or(0, |c| c.1)
                ),
            );
        }
        Ok(found)
    }

    /// Duyệt mọi mục của node LÁ trong buffer `sel`; chunk phủ `logical` nạp
    /// vào `found`. Mục rác (quá ngắn, stripe lạ) bỏ qua êm; stripe trên
    /// thiết bị khác → lỗi RAID đa đĩa rõ ràng.
    fn leaf_scan(&mut self, sel: NodeSel, logical: u64, found: &mut Option<Chunk>) -> Result<()> {
        let n = self.n_items(sel);
        for i in 0..n {
            let (key, off, len) = self.item_at(sel, i);
            if key.typ != KEY_CHUNK_ITEM
                || key.objectid != FIRST_CHUNK_TREE_OBJECTID
                || len < 48
                || logical < key.offset
                || !self.item_in_node(off, len)
            {
                continue;
            }
            let num_stripes = u16_at(self.node(sel), off + 44) as usize;
            if num_stripes == 0 || len < 48 + num_stripes * 32 {
                continue;
            }
            let length = u64_at(self.node(sel), off);
            if logical >= key.offset + length {
                continue;
            }
            for s in 0..num_stripes {
                if u64_at(self.node(sel), off + 48 + s * 32) != 1 {
                    return Err("Btrfs: hệ tệp trải nhiều thiết bị (RAID0/5/6/10) chưa hỗ trợ.");
                }
            }
            let physical = stripe_physical(self.node(sel), off, 0)
                .ok_or("Btrfs: chunk physical không căn sector 512B.")?;
            *found = Some(Chunk {
                logical: key.offset,
                length,
                physical,
            });
            return Ok(());
        }
        Ok(())
    }

    /// Quét TOÀN BỘ chunk tree bằng DFS từ gốc — KHÔNG dùng seek/advance/prev
    /// nên không phụ thuộc đường định vị trên cây nhiều lá (volume 8 TB có
    /// hàng trăm chunk = nhiều lá; đường seek/lùi từng trượt ở đây). Gốc vào
    /// aux_buf, con vào node_buf, cháu vào dfs_buf: đủ cho gốc cấp ≤ 2 —
    /// volume thật chỉ cần cấp ≤ 2 (vài trăm mục). Thấy chunk phủ → dừng.
    fn scan_chunk_tree_dfs(&mut self, logical: u64) -> Result<Option<Chunk>> {
        self.read_node(self.chunk_root_bytenr, NodeSel::Aux)?;
        let root_level = self.node(NodeSel::Aux)[100];
        let mut found: Option<Chunk> = None;
        if root_level == 0 {
            self.leaf_scan(NodeSel::Aux, logical, &mut found)?;
        } else {
            if root_level > 2 {
                return Err("Btrfs: chunk tree sâu quá 3 cấp chưa hỗ trợ.");
            }
            let n_root = self.n_items(NodeSel::Aux);
            for i in 0..n_root {
                let (_, child) = self.child_at(NodeSel::Aux, i);
                self.read_node(child, NodeSel::Work)?;
                if self.node(NodeSel::Work)[100] == 0 {
                    self.leaf_scan(NodeSel::Work, logical, &mut found)?;
                } else {
                    // Gốc cấp 2: con là node trong, cháu là lá — dùng dfs_buf
                    // thay vì seek_buf để không làm hỏng con trỏ của seek().
                    let n_child = self.n_items(NodeSel::Work);
                    for j in 0..n_child {
                        let (_, grand) = self.child_at(NodeSel::Work, j);
                        self.read_node(grand, NodeSel::Dfs)?;
                        self.leaf_scan(NodeSel::Dfs, logical, &mut found)?;
                    }
                }
                if found.is_some() {
                    break;
                }
            }
        }
        Ok(found)
    }

    /// Đọc + xác minh một node B-tree (CRC32C, bytenr, fsid) vào buffer dùng
    /// chung `sel`. Không đặt [u8; 16 KiB] trên stack (xem `Core::node_buf`).
    fn read_node(&mut self, logical: u64, sel: NodeSel) -> Result<()> {
        let lba = self.map_logical(logical)?;
        let nodesize = self.nodesize as usize;
        if nodesize == 0 || nodesize % 512 != 0 {
            return Err("Btrfs: nodesize không căn theo sector 512B.");
        }
        let count = nodesize / 512;
        // Biên PHÂN VÙNG: physical của chunk phải nằm trong volume mount —
        // chunk map lệch trả lỗi rõ ràng, tuyệt đối không đọc sang phân vùng
        // khác. sectors = 0 (chưa biết) thì bỏ kiểm tra này.
        if self.part_sectors > 0 {
            let end = self
                .lv_lba
                .checked_add(self.part_sectors)
                .ok_or("Btrfs: biên phân vùng tràn số.")?;
            if lba < self.lv_lba || lba + count as u64 > end {
                return Err("Btrfs: node ngoài phạm vi phân vùng (chunk map lệch).");
            }
        }
        let disk = self.disk.as_mut().ok_or("Btrfs chưa gắn kết.")?;
        // Biên ổ đĩa trước khi đọc: chunk map lệch phải trả lỗi rõ ràng thay
        // vì đẩy LBA ra ngoài ổ (AHCI chặn với thông báo chung chung).
        if lba + count as u64 > disk.sectors() {
            return Err("Btrfs: node ngoài ổ đĩa (chunk map lệch).");
        }
        let target: &mut [u8] = match sel {
            NodeSel::Work => &mut self.node_buf,
            NodeSel::Seek => &mut self.seek_buf,
            NodeSel::Aux => &mut self.aux_buf,
            NodeSel::Dfs => &mut self.dfs_buf,
        };
        let mut s = [0u8; 512];
        for i in 0..count {
            disk.read(lba + i as u64, &mut s)?;
            target[i * 512..(i + 1) * 512].copy_from_slice(&s);
        }
        if crc32c(&target[32..nodesize]) != u32_at(target, 0) {
            return Err("Btrfs: node hỏng (CRC).");
        }
        if u64_at(target, 48) != logical {
            return Err("Btrfs: node sai địa chỉ (chunk map lệch).");
        }
        if target[32..48] != self.fsid {
            return Err("Btrfs: node thuộc volume khác (fsid lệch).");
        }
        // nritems đọc từ đĩa: chặn trần theo BỘ MỤC của cấp node (lá 25B/mục
        // tối đa (nodesize-101)/25 mục, node trong 33B/mục) để phép tính
        // offset mục 101+i*25/33 không thể tràn buffer node. Trần cũ áp
        // stride 33 cho CẢ lá → chặn nhầm lá đầy hợp lệ (651 mục) của cây
        // lớn thật → lỗi "node hỏng" ảo.
        let max_items = if target[100] == 0 {
            (nodesize - 101) / 25
        } else {
            (nodesize - 101) / 33
        };
        if u32_at(target, 96) as usize > max_items {
            return Err("Btrfs: node hỏng (nritems quá lớn).");
        }
        Ok(())
    }

    /// (off, len) của mục phải nằm trọn trong node — off/len đọc từ đĩa, giá
    /// trị rác không được phép tràn buffer (panic = fatal_screen).
    fn item_in_node(&self, off: usize, len: usize) -> bool {
        let ns = self.nodesize as usize;
        len <= ns && off <= ns - len
    }

    /// Bytenr node gốc cây fs của một cây: duyệt mọi ROOT_ITEM(tree) trong
    /// root tree (superblock.root chỉ là gốc CÂY ROOT, không phải cây FS).
    /// btrfs_root_item: inode_item 160B, generation @160, root_dirid @168,
    /// bytenr @176 — trước đây đọc @152 (nằm GIỮA inode_item) nên đọc rác.
    /// Key offset của ROOT_ITEM có thể ≠ 0 (subvolume/snapshot) — duyệt hết
    /// các mục cùng objectid, chọn generation lớn nhất chưa vượt generation
    /// superblock (bản ghi giao dịch chưa hoàn tất không tin được). Root hỏng
    /// (bytenr 0) không được đưa vào cache.
    fn tree_root(&mut self, tree: u64) -> Result<u64> {
        for s in &self.subvols[..self.subvol_count] {
            if s.id == tree {
                return Ok(s.bytenr);
            }
        }
        let mut path = self.seek(
            self.root_bytenr,
            Key {
                objectid: tree,
                typ: KEY_ROOT_ITEM,
                offset: 0,
            },
        )?;
        let mut best: Option<(u64, u64)> = None; // (generation, bytenr)
        let mut scans = 0u32;
        loop {
            scans += 1;
            if scans > 4096 {
                return Err("Btrfs: root tree hỏng (quá nhiều ROOT_ITEM).");
            }
            let Some((k, off, len)) = self.next_item(&mut path, NodeSel::Work)? else {
                break;
            };
            if k.objectid != tree || k.typ != KEY_ROOT_ITEM {
                break;
            }
            // Payload phải đủ tới bytenr @176..184 trước khi đọc trường nào.
            if len < 184 {
                continue;
            }
            let generation = u64_at(self.node(NodeSel::Work), off + 160);
            let bytenr = u64_at(self.node(NodeSel::Work), off + 176);
            if bytenr == 0 || generation > self.super_generation {
                continue;
            }
            if best.map_or(true, |(g, _)| generation > g) {
                best = Some((generation, bytenr));
            }
        }
        let Some((_, bytenr)) = best else {
            return Err("Btrfs: không tìm thấy subvolume.");
        };
        self.push_subvol(Subvol { id: tree, bytenr });
        Ok(bytenr)
    }

    /// Thư mục cha của gốc subvolume `tree`: tra ROOT_BACKREF (tree, 144, *)
    /// trong root tree — OFFSET của key là objectid thư mục cha. Thư mục cha
    /// của subvolume top-level thuộc FS_TREE. Không tra được → gốc FS_TREE
    /// (parent = chính nó làm Vfs::path đi lên không dừng).
    fn subvol_parent(&mut self, tree: u64) -> Result<Inode> {
        let mut path = self.seek(
            self.root_bytenr,
            Key {
                objectid: tree,
                typ: KEY_ROOT_BACKREF,
                offset: 0,
            },
        )?;
        if let Some((k, _, _)) = self.next_item(&mut path, NodeSel::Work)? {
            if k.objectid == tree && k.typ == KEY_ROOT_BACKREF && k.offset >= ROOT_DIR_OBJECTID {
                return Ok(encode(FS_TREE, k.offset));
            }
        }
        Ok(Inode::ROOT)
    }

    // ---- Duyệt B-tree -----------------------------------------------------

    /// Tìm mục đúng `key`; chép payload vào `out`, trả về độ dài.
    fn find_item(&mut self, tree_root: u64, key: Key, out: &mut [u8]) -> Result<Option<usize>> {
        let mut path = self.seek(tree_root, key)?;
        loop {
            let Some((k, off, len)) = self.next_item(&mut path, NodeSel::Work)? else {
                return Ok(None);
            };
            if !k.le(key) {
                return Ok(None);
            }
            if k == key && len <= out.len() {
                out[..len].copy_from_slice(&self.node(NodeSel::Work)[off..off + len]);
                return Ok(Some(len));
            }
        }
    }

    /// Đi từ gốc tới lá chứa `key`. Mức trong chọn con trỏ CUỐI có key ≤ mục
    /// tiêu (nếu trước tất cả thì con đầu). Lá: slot đầu có key ≥ target.
    /// Node từng cấp nạp vào `seek_buf` — dữ liệu cấp CHA không cần giữ (path
    /// chỉ lưu bytenr + slot); payload không được dùng sau khi seek trả về.
    fn seek(&mut self, tree_root: u64, target: Key) -> Result<Path> {
        self.read_node(tree_root, NodeSel::Seek)?;
        let depth = self.node(NodeSel::Seek)[100] as usize + 1;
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
            self.read_node(bytenr, NodeSel::Seek)?;
            let n = self.n_items(NodeSel::Seek);
            if n == 0 {
                return Err("Btrfs: node trong rỗng.");
            }
            let mut slot = 0usize;
            for i in 0..n {
                let (k, _) = self.child_at(NodeSel::Seek, i);
                if k.le(target) {
                    slot = i;
                }
            }
            path.entries[level] = (bytenr, slot as u16);
            bytenr = self.child_at(NodeSel::Seek, slot).1;
            level -= 1;
        }
        self.read_node(bytenr, NodeSel::Seek)?;
        let n = self.n_items(NodeSel::Seek);
        let mut slot = n;
        for i in 0..n {
            let (k, _, _) = self.item_at(NodeSel::Seek, i);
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
    /// Lá nạp vào buffer `sel`; advance nội bộ dùng `aux_buf` riêng nên caller
    /// được phép parse payload sau mỗi lần gọi (lá đọc lại từ đầu mỗi vòng).
    fn next_item(&mut self, path: &mut Path, sel: NodeSel) -> Result<Option<(Key, usize, usize)>> {
        // Trần lặp: cây hỏng có con trỏ trỏ NGƯỢC (chu kỳ) làm advance quay
        // lại lá cũ mãi — không có trần thì máy treo bất động (trông như sập).
        let mut spins = 0u32;
        loop {
            spins += 1;
            if spins > 4096 {
                return Err("Btrfs: cây B-tree hỏng (duyệt lặp vô hạn).");
            }
            let (leaf, slot) = path.entries[0];
            self.read_node(leaf, sel)?;
            let n = self.n_items(sel);
            if (slot as usize) < n {
                let item = self.item_at(sel, slot as usize);
                if !self.item_in_node(item.1, item.2) {
                    return Err("Btrfs: node hỏng (mục nằm ngoài node).");
                }
                path.entries[0].1 = slot + 1;
                return Ok(Some(item));
            }
            if !self.advance(path)? {
                return Ok(None);
            }
        }
    }

    /// Leo sang lá kế: node cấp trong nạp vào `aux_buf` (tách khỏi buffer lá
    /// của caller); mọi trường chép ra local trước lần read_node kế tiếp.
    fn advance(&mut self, path: &mut Path) -> Result<bool> {
        for level in 1..path.depth {
            let (bytenr, slot) = path.entries[level];
            self.read_node(bytenr, NodeSel::Aux)?;
            if slot as usize + 1 >= self.n_items(NodeSel::Aux) {
                continue;
            }
            let next = slot + 1;
            path.entries[level].1 = next;
            let mut child = self.child_at(NodeSel::Aux, next as usize).1;
            let mut l = level - 1;
            while l > 0 {
                self.read_node(child, NodeSel::Aux)?;
                path.entries[l] = (child, 0);
                child = self.child_at(NodeSel::Aux, 0).1;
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
    /// Leo cây dùng `aux_buf`; lá kết quả nạp vào buffer `sel` của caller.
    fn prev_item(&mut self, path: &mut Path, sel: NodeSel) -> Result<Option<(Key, usize, usize)>> {
        let (leaf, slot) = path.entries[0];
        if slot > 0 {
            path.entries[0].1 = slot - 1;
            self.read_node(leaf, sel)?;
            let n = self.n_items(sel);
            if (slot - 1) as usize >= n {
                return Ok(None);
            }
            let item = self.item_at(sel, (slot - 1) as usize);
            if !self.item_in_node(item.1, item.2) {
                return Err("Btrfs: node hỏng (mục nằm ngoài node).");
            }
            return Ok(Some(item));
        }
        for level in 1..path.depth {
            let (bytenr, slot) = path.entries[level];
            if slot == 0 {
                continue;
            }
            self.read_node(bytenr, NodeSel::Aux)?;
            let prev = slot - 1;
            path.entries[level].1 = prev;
            let mut child = self.child_at(NodeSel::Aux, prev as usize).1;
            let mut l = level - 1;
            while l > 0 {
                self.read_node(child, NodeSel::Aux)?;
                let n = self.n_items(NodeSel::Aux);
                if n == 0 {
                    return Err("Btrfs: node trong rỗng.");
                }
                path.entries[l] = (child, (n - 1) as u16);
                child = self.child_at(NodeSel::Aux, n - 1).1;
                l -= 1;
            }
            self.read_node(child, sel)?;
            let n = self.n_items(sel);
            if n == 0 {
                return Ok(None);
            }
            path.entries[0] = (child, (n - 1) as u16);
            let item = self.item_at(sel, n - 1);
            if !self.item_in_node(item.1, item.2) {
                return Err("Btrfs: node hỏng (mục nằm ngoài node).");
            }
            return Ok(Some(item));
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
        // btrfs_inode_item chuẩn 160 byte: generation 0, transid 8, size 16,
        // nbytes 24, block_group 32, nlink 40, uid 44, gid 48, mode 52,
        // rdev 56, flags 64, sequence 72, reserved 80..112, atime 112,
        // ctime 124, mtime 136, otime 148 (mỗi timespec 12B: sec u64 + nsec
        // u32). Trước đây đọc size @0 / mode @28 / thời gian @88..112 — toàn
        // sai lệch so với cấu trúc đĩa thật.
        let mut out = [0u8; 160];
        let got = self.find_item(
            tree_root,
            Key {
                objectid: objid,
                typ: KEY_INODE_ITEM,
                offset: 0,
            },
            &mut out,
        )?;
        if got.is_none() || got.unwrap() < 160 {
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
            let mut path = self.seek(
                tree_root,
                Key {
                    objectid: objid,
                    typ: KEY_INODE_REF,
                    offset: 0,
                },
            )?;
            let mut scans = 0u32;
            loop {
                scans += 1;
                if scans > 65536 {
                    break; // chuỗi mục lạ quá dài — bỏ tra cha/tên (an toàn).
                }
                let Some((k, off, len)) = self.next_item(&mut path, NodeSel::Work)? else {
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
                    // Mượn payload trong khối (kết thúc trước mọi lần đi cây
                    // khác); tên chép vào name_bytes cục bộ.
                    let payload = self.node(NodeSel::Work);
                    let raw_len = u16_at(payload, off + 8) as usize;
                    if let Some(raw) = payload.get(off + 10..off + 10 + raw_len) {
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
            u64_at(&out, 16),  // size
            u32_at(&out, 52),  // mode
            u64_at(&out, 112), // atime sec
            u64_at(&out, 136), // mtime sec
            u64_at(&out, 124), // ctime sec
            parent,            // thư mục cha (INODE_REF.offset)
            name_bytes,        // tên inode trong thư mục cha
            name_len,
        ))
    }

    fn stat_internal(&mut self, tree: u64, objid: u64) -> Result<Stat> {
        let (size, mode, atime, mtime, ctime, parent_dirid, name_bytes, name_len) =
            self.inode_info(tree, objid)?;
        let is_dir = mode & 0o170000 == 0o040000;
        let parent = if (tree, objid) == (FS_TREE, ROOT_DIR_OBJECTID) {
            Inode::ROOT
        } else if objid == ROOT_DIR_OBJECTID {
            // Gốc subvolume con: không có INODE_REF nên parent_dirid = chính
            // nó — parent = chính nó làm Vfs::path đi lên không dừng. Thư mục
            // cha thật nằm ở OFFSET của ROOT_BACKREF trong root tree; không
            // tra được thì về gốc FS_TREE (dừng êm).
            self.subvol_parent(tree)?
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
    /// Gắn một LV Btrfs (base = LBA đầu LV, sectors = số sector 512B của
    /// volume). Kiểm tra chặt chẽ superblock (CRC, cờ), dựng chunk map
    /// bootstrap, xác minh node gốc.
    pub fn mount(&mut self, disk: Disk, base: u64, sectors: u64) -> Result<()> {
        let mut disk = disk;
        // Khóa Core NGAY và đọc superblock vào seek_buf (buffer dùng chung
        // trong static VFS): mount chạy trên stack kernel 16 KiB của GUI —
        // không được đặt mảng lớn nào trên stack. Sau bước này `sb` mượn
        // seek_buf nên chỉ được đụng các field Core KHÁC seek_buf.
        let mut g = self.core.lock();
        let core: &mut Core = &mut g;
        let sb: &mut [u8] = &mut core.seek_buf[..4096];
        read_sb(&mut disk, base, sb).ok_or("Không phải phân vùng Btrfs hợp lệ.")?;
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
        // Khởi tạo TRỰC TIẾP các trường trong self.core (mutation tại chỗ,
        // bám cách ExtFs::mount): Core chứa 3 buffer node 16 KiB — dựng Core
        // cục bộ ~52 KiB rồi move qua Mutex là tràn stack kernel 16 KiB của
        // GUI ngay khi mount. `core` đã được lock ở đầu hàm; `sb` đang mượn
        // seek_buf nên mọi truy cập ở đây theo field (split-borrow).
        core.disk = Some(disk);
        core.lv_lba = base;
        core.part_sectors = sectors;
        core.fsid = fsid;
        core.nodesize = nodesize;
        core.super_generation = u64_at(&sb, 72);
        core.root_bytenr = root_bytenr;
        core.chunk_root_bytenr = chunk_root_bytenr;
        core.chunk_count = 0;
        core.chunk_scan = 0;
        core.subvol_count = 0;
        core.subvol_scan = 0;
        core.map_depth = 0;
        core.last_scan_chunks = 0;
        // Bootstrap chunk map từ sys_chunk_array: vùng bắt đầu tại offset 811
        // (0x32B — ngay sau dev_item 201..299 + label 256B + cache/uuid
        // generation + metadata_uuid + nr_global_roots + reserved[27]), dài
        // tới 2048 byte. Trước đây parse tại 2048 — nhảy vào GIỮA payload
        // mảng trên superblock thật (Synology) → "mục lạ" → không dựng được
        // chunk map bootstrap → mọi node đọc sau đó lỗi ánh xạ logic.
        let array_size = u32_at(&sb, 160) as usize;
        if array_size > 2048 || array_size.checked_add(811).map_or(true, |e| e > 4096) {
            return Err("Btrfs: sys_chunk_array_size ngoài giới hạn superblock.");
        }
        let mut at = 811usize;
        let end = 811 + array_size;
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
                    // Toán kiểm tra biên bằng hiệu (at < end đã bảo bởi điều
                    // kiện vòng lặp): chunk header 48 byte phải nằm trọn.
                    if end - at < 48 {
                        return Err("Btrfs: sys_chunk_array hỏng (thiếu header chunk).");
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
                    // Biên TRƯỚC khi đọc stripe (devid @48+s*32, physical @56
                    // nằm trong stripe[0]): thiếu biên, 8 byte "physical" đọc
                    // nhầm ngoài item tạo LBA rác → đọc sai/crash.
                    if end - at < 48 + num_stripes * 32 {
                        return Err("Btrfs: sys_chunk_array hỏng (thiếu stripe).");
                    }
                    if key.objectid == FIRST_CHUNK_TREE_OBJECTID {
                        // DUP (mọi stripe cùng devid 1) được phép; stripe trên
                        // thiết bị khác (RAID0/1/5/6/10 thật) → từ chối.
                        for s in 0..num_stripes {
                            if u64_at(&sb, at + 48 + s * 32) != 1 {
                                return Err(
                                    "Btrfs: hệ tệp trải nhiều thiết bị (RAID0/5/6/10) chưa hỗ trợ.",
                                );
                            }
                        }
                        let physical = stripe_physical(&sb, at, 0)
                            .ok_or_else(|| {
                                log_line(
                                    true,
                                    format_args!(
                                        "[BTRFS] sys_chunk_array: physical không căn 512B (logical={}).",
                                        key.offset
                                    ),
                                );
                                "Btrfs: chunk physical không căn sector 512B."
                            })?;
                        push_chunk_slot(
                            &mut core.chunks,
                            &mut core.chunk_count,
                            &mut core.chunk_scan,
                            Chunk {
                                logical: key.offset,
                                length: u64_at(&sb, at),
                                physical,
                            },
                        );
                        log_line(
                            false,
                            format_args!(
                                "[BTRFS] chunk bootstrap: logical={:#x} dài {:#x} physical={:#x}.",
                                key.offset,
                                u64_at(&sb, at),
                                physical
                            ),
                        );
                    }
                    48 + num_stripes * 32
                }
                KEY_DEV_ITEM => {
                    if end - at < 98 {
                        return Err("Btrfs: sys_chunk_array hỏng (thiếu dev_item).");
                    }
                    98
                }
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
        // Dung lượng từ superblock ĐỌC TRƯỚC khi verify: `sb` chính là
        // seek_buf — tree_root()→seek() sẽ đè nó bằng node root tree.
        let total_bytes = u64_at(&sb, 112);
        let bytes_used = u64_at(&sb, 120);
        // Xác minh: chunk tree, root tree và thư mục gốc FS_TREE đọc được.
        core.read_node(chunk_root_bytenr, NodeSel::Work)?;
        core.read_node(root_bytenr, NodeSel::Work)?;
        let fs_tree = core.tree_root(FS_TREE)?;
        core.read_node(fs_tree, NodeSel::Work)?;
        drop(g);
        self.total_bytes = total_bytes;
        self.bytes_used = bytes_used;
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
    /// Btrfs phân biệt HOA/thường — so khớp CHÍNH XÁC (mặc định của VFS dùng
    /// eq_ignore_ascii_case) — và phải quét TOÀN BỘ DIR_INDEX của thư mục:
    /// readdir dừng êm ở 64 mục nên tệp sau vị trí 64 sẽ không tìm thấy nếu
    /// đi qua readdir.
    fn lookup(&mut self, parent: Inode, name: &str) -> Result<Inode> {
        if !self.mounted {
            return Err("Btrfs chưa gắn kết.");
        }
        let (tree, dirid) = decode(parent);
        if dirid == 0 {
            return Err("Btrfs: inode không hợp lệ.");
        }
        let mut guard = self.core.lock();
        let tree_root = guard.tree_root(tree)?;
        let mut path = guard.seek(
            tree_root,
            Key {
                objectid: dirid,
                typ: KEY_DIR_INDEX,
                offset: 0,
            },
        )?;
        loop {
            let Some((key, off, len)) = guard.next_item(&mut path, NodeSel::Work)? else {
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
            let (name_buf, name_len, loc) = {
                let payload = &guard.node(NodeSel::Work)[off..off + len];
                let raw_len = u16_at(payload, 27) as usize;
                let Some(raw) = payload.get(30..30 + raw_len) else {
                    continue;
                };
                // Cắt 32 byte tại ranh giới ký tự UTF-8.
                let mut end = raw.len().min(NAME_MAX);
                while end > 0 && raw[end - 1] & 0xc0 == 0x80 {
                    end -= 1;
                }
                let mut buf = [0u8; NAME_MAX];
                buf[..end].copy_from_slice(&raw[..end]);
                (buf, end, Key::at(payload, 0))
            };
            let entry = core::str::from_utf8(&name_buf[..name_len]).unwrap_or("");
            if entry != name {
                continue;
            }
            // Subvolume: location trỏ ROOT_ITEM → cây con, inode gốc 256.
            let (child_tree, child_objid) = if loc.typ == KEY_ROOT_ITEM {
                (loc.objectid, ROOT_DIR_OBJECTID)
            } else {
                (tree, loc.objectid)
            };
            if child_objid == 0 {
                continue;
            }
            return Ok(encode(child_tree, child_objid));
        }
        Err("Không tìm thấy tệp hoặc thư mục.")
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
        let mut path = guard.seek(
            tree_root,
            Key {
                objectid: dirid,
                typ: KEY_DIR_INDEX,
                offset: 0,
            },
        )?;
        let mut listed = 0usize;
        let mut iters = 0u32;
        loop {
            iters += 1;
            if iters > 65536 {
                break; // chuỗi mục rác quá dài — dừng êm như trần 64 mục.
            }
            let Some((key, off, len)) = guard.next_item(&mut path, NodeSel::Work)? else {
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
            // name_len u16, type u8, tên ở +30. Chép tên + location ra local
            // TRONG khối: mượn buffer node kết thúc trước stat_internal (tự
            // đi cây, đè buffer dùng chung).
            let (name_buf, name_len, loc) = {
                let payload = &guard.node(NodeSel::Work)[off..off + len];
                let raw_len = u16_at(payload, 27) as usize;
                let Some(raw) = payload.get(30..30 + raw_len) else {
                    return Err("Btrfs: tên thư mục hỏng.");
                };
                // Cắt 32 byte tại ranh giới ký tự UTF-8.
                let mut end = raw.len().min(NAME_MAX);
                while end > 0 && raw[end - 1] & 0xc0 == 0x80 {
                    end -= 1;
                }
                let mut buf = [0u8; NAME_MAX];
                buf[..end].copy_from_slice(&raw[..end]);
                (buf, end, Key::at(payload, 0))
            };
            let name = core::str::from_utf8(&name_buf[..name_len]).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            listed += 1;
            if listed > MAX_LISTED {
                // Giới hạn 64 mục của VFS: dừng êm (như thư mục lớn NTFS/ext),
                // không báo lỗi vì nội dung còn lại vẫn nguyên vẹn trên đĩa.
                break;
            }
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
        let mut iters = 0u32;
        loop {
            iters += 1;
            if iters > 65536 {
                break; // chuỗi extent hỏng lặp vô hạn — trả phần đã đọc (zero).
            }
            if produced >= want {
                break;
            }
            let Some((key, off, len)) = guard.next_item(&mut path, NodeSel::Work)? else {
                break;
            };
            if key.objectid != objid || key.typ != KEY_EXTENT_DATA {
                break;
            }
            if len < 21 {
                return Err("Btrfs: EXTENT_DATA hỏng.");
            }
            // Scalar hoá payload ra local TRONG khối: mượn buffer node kết
            // thúc trước map_logical (tự đi chunk tree, đè buffer dùng chung).
            let (compression, etype) = {
                let payload = guard.node(NodeSel::Work);
                (payload[off + 16], payload[off + 20])
            };
            if compression != 0 {
                return Err("Btrfs: tệp nén (zlib/lzo/zstd) chưa hỗ trợ.");
            }
            // btrfs_file_extent_item: generation 0, ram_bytes 8, compression
            // 16, encryption 17, other_encoding 18, type 20, disk_bytenr 21,
            // disk_num_bytes 29, extent_offset 37, num_bytes 45 (regular ≥
            // 53B). Inline (type 0): dữ liệu ngay tại +21 tới hết mục.
            let (num_bytes, disk_bytenr, extent_offset, inline) = {
                let payload = guard.node(NodeSel::Work);
                match etype {
                    0 => ((len - 21) as u64, 0u64, 0u64, true),
                    1 | 2 => {
                        if len < 53 {
                            return Err("Btrfs: EXTENT_DATA hỏng.");
                        }
                        (
                            u64_at(payload, off + 45),
                            u64_at(payload, off + 21),
                            u64_at(payload, off + 37),
                            false,
                        )
                    }
                    _ => return Err("Btrfs: loại extent lạ."),
                }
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
                // Dữ liệu nằm ngay trong mục: bắt đầu tại node+off+21.
                let avail = len - 21;
                let s = (skip_in_extent as usize).min(avail);
                let t = (s + take).min(avail);
                {
                    let payload = guard.node(NodeSel::Work);
                    out[produced..produced + (t - s)]
                        .copy_from_slice(&payload[off + 21 + s..off + 21 + t]);
                }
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
                // Địa chỉ logic = disk_bytenr + extent_offset + skip_in_extent
                // (extent_offset ≠ 0 khi tệp dùng một PHẦN của vùng đĩa đã
                // cấp phát — trước đây bỏ qua nên đọc lệch dữ liệu). Toán
                // checked: tràn số trả lỗi thay vì đọc sai vị trí.
                let base = disk_bytenr
                    .checked_add(extent_offset)
                    .ok_or("Btrfs: địa chỉ extent tràn số.")?;
                let logical = base
                    .checked_add(skip_in_extent)
                    .ok_or("Btrfs: địa chỉ extent tràn số.")?;
                let mut done = 0usize;
                while done < take {
                    let lba = guard.map_logical(
                        logical
                            .checked_add(done as u64)
                            .ok_or("Btrfs: địa chỉ extent tràn số.")?,
                    )?;
                    // Biên phân vùng cho dữ liệu (giống read_node).
                    if guard.part_sectors > 0 {
                        let end = guard
                            .lv_lba
                            .checked_add(guard.part_sectors)
                            .ok_or("Btrfs: biên phân vùng tràn số.")?;
                        if lba < guard.lv_lba || lba >= end {
                            return Err("Btrfs: dữ liệu ngoài phạm vi phân vùng (extent hỏng).");
                        }
                    }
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
