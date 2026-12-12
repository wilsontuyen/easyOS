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
    log::LogLevel,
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
/// Kích thước header của mọi B-tree node/leaf (`struct btrfs_header`).
/// Trong leaf, `btrfs_item.offset` tính TỪ SAU HEADER (tức offset thật = 101 + item.offset).
const HEADER_SIZE: usize = 101;
const MAX_NODES: usize = 16384;
const MAX_CHUNKS: usize = 128;
const MAX_SUBVOLS: usize = 32;
const MAX_LISTED: usize = 64;
const NAME_MAX: usize = 32;

const FS_TREE: u64 = 5;
const ROOT_DIR_OBJECTID: u64 = 256;
const FIRST_CHUNK_TREE_OBJECTID: u64 = 256;
const KEY_INODE_ITEM: u8 = 1;
const KEY_INODE_REF: u8 = 12;
const KEY_INODE_EXTREF: u8 = 13;
const KEY_DIR_INDEX: u8 = 96;
const KEY_EXTENT_DATA: u8 = 108;
const KEY_ROOT_ITEM: u8 = 132;
const KEY_ROOT_BACKREF: u8 = 144;
const KEY_DEV_ITEM: u8 = 216;
const KEY_CHUNK_ITEM: u8 = 228;
const INCOMPAT_COMPRESS_LZO: u64 = 1 << 3;
const INCOMPAT_COMPRESS_ZSTD: u64 = 1 << 4;
const INCOMPAT_RAID56: u64 = 1 << 7;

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
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Cắt chuỗi UTF-8 tối đa `max` byte tại đúng ranh giới ký tự hợp lệ (không
/// cắt đứt byte đầu/giữa của ký tự tiếng Việt / Unicode đa byte).
fn clamp_utf8(raw: &[u8], max: usize) -> &str {
    let mut end = raw.len().min(max);
    while end > 0 {
        if let Ok(s) = core::str::from_utf8(&raw[..end]) {
            return s;
        }
        end -= 1;
    }
    ""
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
    let text = core::str::from_utf8(&buf.0[..buf.1]).unwrap_or("[BTRFS]");
    if warn {
        crate::log::log_raw(LogLevel::Error, text);
    } else {
        crate::log::log_raw(LogLevel::Info, text);
    }
}

fn stripe_physical(buf: &[u8], off: usize, s: usize) -> Option<u64> {
    let base = off.checked_add(48)?.checked_add(s.checked_mul(32)?)?;
    if base.checked_add(16)? > buf.len() {
        return None;
    }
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
#[derive(Clone, Copy)]
struct NameEntry {
    tree: u64,
    objid: u64,
    parent: Inode,
    name: [u8; NAME_MAX],
    len: u8,
}

struct Core {
    disk: Option<Disk>,
    lv_lba: u64,
    part_sectors: u64,
    fsid: [u8; 16],
    devid: u64,
    nodesize: u32,
    super_generation: u64,
    root_bytenr: u64,
    chunk_root_bytenr: u64,
    chunks: [Chunk; MAX_CHUNKS],
    chunk_count: usize,
    /// Số chunk bootstrap từ sys_chunk_array được ghim cố định ở đầu mảng,
    /// không bao giờ bị ghi đè khi cache quay vòng (tránh mất ánh xạ chunk_root).
    bootstrap_chunks: usize,
    chunk_scan: usize,
    subvols: [Subvol; MAX_SUBVOLS],
    subvol_count: usize,
    subvol_scan: usize,
    /// Cache (cha, tên) lấy từ readdir cho các mục gần nhất (đặc biệt làm
    /// dự phòng cho subvolume/inode khi stat() được gọi trực tiếp).
    name_cache: [NameEntry; MAX_LISTED],
    name_cache_count: usize,
    name_cache_scan: usize,
    map_depth: u32,
    last_scan_chunks: u32,
    short_chunk_logs: u8,
    node_buf: [u8; MAX_NODES],
    seek_buf: [u8; MAX_NODES],
    aux_buf: [u8; MAX_NODES],
    dfs_buf: [u8; MAX_NODES],
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NodeSel {
    Work,
    Seek,
    Aux,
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
                devid: 1,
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
                bootstrap_chunks: 0,
                chunk_scan: 0,
                subvols: [Subvol { id: 0, bytenr: 0 }; MAX_SUBVOLS],
                subvol_count: 0,
                subvol_scan: 0,
                name_cache: [NameEntry {
                    tree: 0,
                    objid: 0,
                    parent: Inode::ROOT,
                    name: [0; NAME_MAX],
                    len: 0,
                }; MAX_LISTED],
                name_cache_count: 0,
                name_cache_scan: 0,
                map_depth: 0,
                last_scan_chunks: 0,
                short_chunk_logs: 0,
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

fn read_sb(d: &mut impl BlockDevice, base: u64, sb: &mut [u8]) -> Option<()> {
    if sb.len() < 4096 {
        return None;
    }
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

fn push_chunk_slot(
    chunks: &mut [Chunk; MAX_CHUNKS],
    count: &mut usize,
    pinned: usize,
    scan: &mut usize,
    chunk: Chunk,
) {
    if *count < MAX_CHUNKS {
        chunks[*count] = chunk;
        *count += 1;
    } else {
        let base = pinned.min(MAX_CHUNKS.saturating_sub(1));
        let span = MAX_CHUNKS - base;
        let i = base + (*scan % span);
        chunks[i] = chunk;
        *scan = scan.wrapping_add(1);
    }
}

impl Core {
    fn push_chunk(&mut self, chunk: Chunk) {
        push_chunk_slot(
            &mut self.chunks,
            &mut self.chunk_count,
            self.bootstrap_chunks,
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

    fn remember_name(
        &mut self,
        tree: u64,
        objid: u64,
        parent: Inode,
        name: &[u8; NAME_MAX],
        len: usize,
    ) {
        let len_u8 = len.min(NAME_MAX) as u8;
        for e in &mut self.name_cache[..self.name_cache_count] {
            if e.tree == tree && e.objid == objid {
                e.parent = parent;
                e.name = *name;
                e.len = len_u8;
                return;
            }
        }
        let slot = if self.name_cache_count < MAX_LISTED {
            let i = self.name_cache_count;
            self.name_cache_count += 1;
            i
        } else {
            let i = self.name_cache_scan % MAX_LISTED;
            self.name_cache_scan = self.name_cache_scan.wrapping_add(1);
            i
        };
        self.name_cache[slot] = NameEntry {
            tree,
            objid,
            parent,
            name: *name,
            len: len_u8,
        };
    }

    fn cached_name(&self, tree: u64, objid: u64) -> Option<(Inode, [u8; NAME_MAX], usize)> {
        for e in &self.name_cache[..self.name_cache_count] {
            if e.tree == tree && e.objid == objid && e.len > 0 {
                return Some((e.parent, e.name, e.len as usize));
            }
        }
        None
    }

    fn node(&self, sel: NodeSel) -> &[u8] {
        match sel {
            NodeSel::Work => &self.node_buf,
            NodeSel::Seek => &self.seek_buf,
            NodeSel::Aux => &self.aux_buf,
            NodeSel::Dfs => &self.dfs_buf,
        }
    }
    fn n_items(&self, sel: NodeSel) -> usize {
        u32_at(self.node(sel), 96) as usize
    }
    fn child_at(&self, sel: NodeSel, i: usize) -> (Key, u64) {
        internal_child(self.node(sel), i)
    }
    fn item_at(&self, sel: NodeSel, i: usize) -> (Key, usize, usize) {
        leaf_item(self.node(sel), i)
    }

    fn calc_lba(&self, chunk: Chunk, logical: u64) -> Result<u64> {
        let delta = logical
            .checked_sub(chunk.logical)
            .ok_or("Btrfs: logical nhỏ hơn chunk start.")?;
        let phys_sec = chunk.physical / 512;
        let delta_sec = delta / 512;
        self.lv_lba
            .checked_add(phys_sec)
            .and_then(|v| v.checked_add(delta_sec))
            .ok_or("Btrfs: LBA tràn số khi ánh xạ logical.")
    }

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
            if logical >= c.logical && logical < c.logical.saturating_add(c.length) {
                return self.calc_lba(*c, logical);
            }
        }
        match self.scan_chunk_tree(logical)? {
            Some(chunk) => {
                self.push_chunk(chunk);
                return self.calc_lba(chunk, logical);
            }
            None => {
                log_line(
                    true,
                    format_args!(
                        "[BTRFS v6] quét nhanh không thấy chunk phủ logical={:#x} — quét DFS toàn cây.",
                        logical
                    ),
                );
            }
        }
        match self.scan_chunk_tree_dfs(logical)? {
            Some(chunk) => {
                self.push_chunk(chunk);
                self.calc_lba(chunk, logical)
            }
            None => {
                let first = self.chunks.first().map(|c| (c.logical, c.length, c.physical));
                let last = self
                    .chunks
                    .get(self.chunk_count.saturating_sub(1))
                    .map(|c| (c.logical, c.length, c.physical));
                let mut prev_cached: Option<(u64, u64, u64)> = None;
                for c in &self.chunks[..self.chunk_count] {
                    if c.logical <= logical {
                        prev_cached = Some((c.logical, c.length, c.physical));
                    } else {
                        break;
                    }
                }
                log_line(
                    true,
                    format_args!(
                        "[BTRFS v6] MISS logical={:#x} lv_lba={:#x} chunk_root={:#x} cache={} last_scan={} prev={:?} first={:?} last={:?}",
                        logical,
                        self.lv_lba,
                        self.chunk_root_bytenr,
                        self.chunk_count,
                        self.last_scan_chunks,
                        prev_cached,
                        first,
                        last
                    ),
                );
                Err("Btrfs: không ánh xạ được địa chỉ logic (xem [BTRFS] trong Nhật ký).")
            }
        }
    }

    fn scan_chunk_tree(&mut self, logical: u64) -> Result<Option<Chunk>> {
        let mut path = self.seek(
            self.chunk_root_bytenr,
            Key {
                objectid: FIRST_CHUNK_TREE_OBJECTID,
                typ: KEY_CHUNK_ITEM,
                offset: logical,
            },
        )?;
        self.prev_item(&mut path, NodeSel::Work)?;
        let mut scans = 0u32;
        let mut seen_chunks = 0u32;
        let mut first_chunk: Option<(u64, u64)> = None;
        let mut last_chunk: Option<(u64, u64)> = None;
        let mut prev_chunk: Option<(u64, u64)> = None;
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
            if len < 48 || !self.item_in_node(off, len) {
                if self.short_chunk_logs < 2 {
                    self.short_chunk_logs += 1;
                    log_line(
                        true,
                        format_args!(
                            "[BTRFS v6] bỏ qua mục chunk ngắn len={} key_offset={:#x}.",
                            len, key.offset
                        ),
                    );
                }
                continue;
            }
            let num_stripes = u16_at(self.node(NodeSel::Work), off + 44) as usize;
            let needed = 48usize.saturating_add(num_stripes.saturating_mul(32));
            if num_stripes == 0 || num_stripes > 16 || len < needed {
                if self.short_chunk_logs < 2 {
                    self.short_chunk_logs += 1;
                    log_line(
                        true,
                        format_args!(
                            "[BTRFS v6] bỏ qua mục chunk lệch stripes={} len={} cần={} off={:#x}.",
                            num_stripes, len, needed, key.offset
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
            if key.offset <= logical {
                prev_chunk = Some((key.offset, length));
            }
            if logical >= key.offset && logical < key.offset.saturating_add(length) {
                for s in 0..num_stripes {
                    if u64_at(self.node(NodeSel::Work), off + 48 + s * 32) != self.devid {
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
            if key.offset > logical {
                break;
            }
        }
        self.last_scan_chunks = seen_chunks;
        if found.is_none() && seen_chunks > 0 {
            log_line(
                true,
                format_args!(
                    "[BTRFS v6] scan nhanh logical={:#x}: {} chunk đầu=({:#x}+{:#x}) cuối=({:#x}+{:#x}) prev={:?}.",
                    logical,
                    seen_chunks,
                    first_chunk.map_or(0, |c| c.0),
                    first_chunk.map_or(0, |c| c.1),
                    last_chunk.map_or(0, |c| c.0),
                    last_chunk.map_or(0, |c| c.1),
                    prev_chunk
                ),
            );
        }
        Ok(found)
    }

    fn scan_chunk_tree_dfs(&mut self, logical: u64) -> Result<Option<Chunk>> {
        self.read_node(self.chunk_root_bytenr, NodeSel::Aux)?;
        let root_level = self.node(NodeSel::Aux)[100];
        let n_root = self.n_items(NodeSel::Aux);
        let mut found: Option<Chunk> = None;
        let mut min_chunk_offset: Option<u64> = None;
        let mut max_chunk_end: Option<u64> = None;
        let mut valid_chunk_count = 0u32;
        let mut total_items_seen = 0u32;
        let mut last_sample: Option<(u64, u8, u64, usize)> = None;

        if root_level == 0 {
            self.leaf_scan_with_stats(
                NodeSel::Aux,
                logical,
                &mut found,
                &mut min_chunk_offset,
                &mut max_chunk_end,
                &mut valid_chunk_count,
                &mut total_items_seen,
                &mut last_sample,
            )?;
        } else {
            if root_level > 3 {
                return Err("Btrfs: chunk tree sâu quá 4 cấp chưa hỗ trợ.");
            }
            for i in 0..n_root {
                let (_, child) = self.child_at(NodeSel::Aux, i);
                self.read_node(child, NodeSel::Work)?;
                let lvl1 = self.node(NodeSel::Work)[100];
                if lvl1 == 0 {
                    self.leaf_scan_with_stats(
                        NodeSel::Work,
                        logical,
                        &mut found,
                        &mut min_chunk_offset,
                        &mut max_chunk_end,
                        &mut valid_chunk_count,
                        &mut total_items_seen,
                        &mut last_sample,
                    )?;
                } else {
                    let n_child = self.n_items(NodeSel::Work);
                    for j in 0..n_child {
                        let (_, grand) = self.child_at(NodeSel::Work, j);
                        self.read_node(grand, NodeSel::Dfs)?;
                        if self.node(NodeSel::Dfs)[100] == 0 {
                            self.leaf_scan_with_stats(
                                NodeSel::Dfs,
                                logical,
                                &mut found,
                                &mut min_chunk_offset,
                                &mut max_chunk_end,
                                &mut valid_chunk_count,
                                &mut total_items_seen,
                                &mut last_sample,
                            )?;
                        }
                        if found.is_some() {
                            break;
                        }
                    }
                }
                if found.is_some() {
                    break;
                }
            }
        }
        if found.is_none() {
            log_line(
                true,
                format_args!(
                    "[BTRFS v6] DFS miss logical={:#x} lvl={} n_root={} items={} chunks={} range=[{:#x}..{:#x}] sample={:?}.",
                    logical,
                    root_level,
                    n_root,
                    total_items_seen,
                    valid_chunk_count,
                    min_chunk_offset.unwrap_or(0),
                    max_chunk_end.unwrap_or(0),
                    last_sample
                ),
            );
        }
        Ok(found)
    }

    #[allow(clippy::too_many_arguments)]
    fn leaf_scan_with_stats(
        &mut self,
        sel: NodeSel,
        logical: u64,
        found: &mut Option<Chunk>,
        min_offset: &mut Option<u64>,
        max_end: &mut Option<u64>,
        count: &mut u32,
        total_items: &mut u32,
        sample: &mut Option<(u64, u8, u64, usize)>,
    ) -> Result<()> {
        let n = self.n_items(sel);
        for i in 0..n {
            let (key, off, len) = self.item_at(sel, i);
            *total_items += 1;
            *sample = Some((key.objectid, key.typ, key.offset, len));
            if key.typ != KEY_CHUNK_ITEM || key.objectid != FIRST_CHUNK_TREE_OBJECTID {
                continue;
            }
            if len < 48 || !self.item_in_node(off, len) {
                continue;
            }
            let num_stripes = u16_at(self.node(sel), off + 44) as usize;
            let needed = 48usize.saturating_add(num_stripes.saturating_mul(32));
            if num_stripes == 0 || num_stripes > 16 || len < needed {
                continue;
            }
            let length = u64_at(self.node(sel), off);
            *count += 1;
            if min_offset.map_or(true, |m| key.offset < m) {
                *min_offset = Some(key.offset);
            }
            let end = key.offset.saturating_add(length);
            if max_end.map_or(true, |m| end > m) {
                *max_end = Some(end);
            }
            if logical < key.offset || logical >= end {
                continue;
            }
            for s in 0..num_stripes {
                if u64_at(self.node(sel), off + 48 + s * 32) != self.devid {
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

    fn read_node(&mut self, logical: u64, sel: NodeSel) -> Result<()> {
        let lba = self.map_logical(logical)?;
        let nodesize = self.nodesize as usize;
        if nodesize == 0 || nodesize % 512 != 0 {
            return Err("Btrfs: nodesize không căn theo sector 512B.");
        }
        let count = (nodesize / 512) as u64;
        if self.part_sectors > 0 {
            let end = self
                .lv_lba
                .checked_add(self.part_sectors)
                .ok_or("Btrfs: biên phân vùng tràn số.")?;
            let lba_end = lba.checked_add(count).ok_or("Btrfs: LBA node tràn số.")?;
            if lba < self.lv_lba || lba_end > end {
                return Err("Btrfs: node ngoài phạm vi phân vùng (chunk map lệch).");
            }
        }
        let disk = self.disk.as_mut().ok_or("Btrfs chưa gắn kết.")?;
        let lba_end = lba.checked_add(count).ok_or("Btrfs: LBA node tràn số.")?;
        if lba_end > disk.sectors() {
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
            disk.read(lba + i, &mut s)?;
            let at = i as usize * 512;
            target[at..at + 512].copy_from_slice(&s);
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
        let max_items = if target[100] == 0 {
            (nodesize - HEADER_SIZE) / 25
        } else {
            (nodesize - HEADER_SIZE) / 33
        };
        if u32_at(target, 96) as usize > max_items {
            return Err("Btrfs: node hỏng (nritems quá lớn).");
        }
        Ok(())
    }

    fn item_in_node(&self, off: usize, len: usize) -> bool {
        let ns = self.nodesize as usize;
        off >= HEADER_SIZE && len <= ns && off <= ns - len
    }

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
        let mut best: Option<(u64, u64)> = None;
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

    /// Thư mục cha VÀ tên của gốc subvolume `tree`: tra `KEY_ROOT_BACKREF`
    /// (`(tree, 144, parent_tree)`) trong root tree.
    /// `struct btrfs_root_ref`: dirid @0..8, sequence @8..16, name_len @16..18,
    /// chuỗi tên UTF-8 ngay từ @18.
    fn subvol_backref(&mut self, tree: u64) -> Result<(Inode, [u8; NAME_MAX], usize)> {
        let mut name_bytes = [0u8; NAME_MAX];
        let mut name_len = 0usize;
        let mut parent = Inode::ROOT;
        let mut path = self.seek(
            self.root_bytenr,
            Key {
                objectid: tree,
                typ: KEY_ROOT_BACKREF,
                offset: 0,
            },
        )?;
        if let Some((k, off, len)) = self.next_item(&mut path, NodeSel::Work)? {
            if k.objectid == tree && k.typ == KEY_ROOT_BACKREF && len >= 18 {
                let parent_tree = k.offset;
                let item = &self.node(NodeSel::Work)[off..off + len];
                let parent_dirid = u64_at(item, 0);
                let raw_len = u16_at(item, 16) as usize;
                if let Some(raw) = item.get(18..18 + raw_len) {
                    let name = clamp_utf8(raw, NAME_MAX);
                    name_bytes[..name.len()].copy_from_slice(name.as_bytes());
                    name_len = name.len();
                }
                if parent_dirid >= ROOT_DIR_OBJECTID {
                    parent = if (parent_tree, parent_dirid) == (FS_TREE, ROOT_DIR_OBJECTID) {
                        Inode::ROOT
                    } else {
                        encode(parent_tree, parent_dirid)
                    };
                }
            }
        }
        Ok((parent, name_bytes, name_len))
    }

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
            if (k.objectid, k.typ, k.offset) >= (target.objectid, target.typ, target.offset) {
                slot = i;
                break;
            }
        }
        path.entries[0] = (bytenr, slot as u16);
        Ok(path)
    }

    fn next_item(&mut self, path: &mut Path, sel: NodeSel) -> Result<Option<(Key, usize, usize)>> {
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

    fn inode_info(
        &mut self,
        tree: u64,
        objid: u64,
    ) -> Result<(u64, u32, u64, u64, u64, u64, [u8; NAME_MAX], usize)> {
        let tree_root = self.tree_root(tree)?;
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
                if scans > 256 {
                    break;
                }
                let Some((k, off, len)) = self.next_item(&mut path, NodeSel::Work)? else {
                    break;
                };
                if k.objectid != objid || k.typ > KEY_INODE_EXTREF {
                    break;
                }
                if k.typ == KEY_INODE_REF {
                    parent = k.offset;
                    if len > 10 {
                        let item = &self.node(NodeSel::Work)[off..off + len];
                        let raw_len = u16_at(item, 8) as usize;
                        if let Some(raw) = item.get(10..10 + raw_len) {
                            let name = clamp_utf8(raw, NAME_MAX);
                            name_bytes[..name.len()].copy_from_slice(name.as_bytes());
                            name_len = name.len();
                        }
                    }
                    break;
                }
                if k.typ == KEY_INODE_EXTREF {
                    if len > 18 {
                        let item = &self.node(NodeSel::Work)[off..off + len];
                        parent = u64_at(item, 0);
                        let raw_len = u16_at(item, 16) as usize;
                        if let Some(raw) = item.get(18..18 + raw_len) {
                            let name = clamp_utf8(raw, NAME_MAX);
                            name_bytes[..name.len()].copy_from_slice(name.as_bytes());
                            name_len = name.len();
                        }
                    }
                    break;
                }
            }
        }
        Ok((
            u64_at(&out, 16),
            u32_at(&out, 52),
            u64_at(&out, 112),
            u64_at(&out, 136),
            u64_at(&out, 124),
            parent,
            name_bytes,
            name_len,
        ))
    }

    fn stat_internal(&mut self, tree: u64, objid: u64) -> Result<Stat> {
        let (size, mode, atime, mtime, ctime, parent_dirid, mut name_bytes, mut name_len) =
            self.inode_info(tree, objid)?;
        let is_dir = mode & 0o170000 == 0o040000;
        let parent = if (tree, objid) == (FS_TREE, ROOT_DIR_OBJECTID) {
            Inode::ROOT
        } else if objid == ROOT_DIR_OBJECTID {
            // Subvolume (vd. @syno, các Shared Folder Btrfs trên Synology):
            // gốc subvolume có objid == 256 không mang INODE_REF; cha và tên
            // nằm trong ROOT_BACKREF của root tree (dự phòng bằng name_cache
            // do readdir ghi nhận).
            let (p, nb, nl) = self.subvol_backref(tree)?;
            if nl > 0 {
                name_bytes = nb;
                name_len = nl;
                p
            } else if let Some((cp, cb, cl)) = self.cached_name(tree, objid) {
                name_bytes = cb;
                name_len = cl;
                cp
            } else {
                p
            }
        } else {
            let p = encode(tree, parent_dirid);
            if name_len == 0 {
                if let Some((cp, cb, cl)) = self.cached_name(tree, objid) {
                    name_bytes = cb;
                    name_len = cl;
                    cp
                } else {
                    p
                }
            } else {
                p
            }
        };
        let name = if name_len > 0 {
            Name::new(core::str::from_utf8(&name_bytes[..name_len]).unwrap_or(""))
                .unwrap_or(Name::EMPTY)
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
    let at = HEADER_SIZE + i * 33;
    (Key::at(buf, at), u64_at(buf, at + 17))
}

/// Đọc mục lá thứ `i`: trong chuẩn Btrfs on-disk (`struct btrfs_item`), trường
/// `offset` tính tương đối từ SAU `btrfs_header` (101 byte), không phải từ đầu
/// node (0). Cộng `HEADER_SIZE` (101) để ra vị trí byte thật trong buffer node.
fn leaf_item(buf: &[u8], i: usize) -> (Key, usize, usize) {
    let at = HEADER_SIZE + i * 25;
    let rel_off = u32_at(buf, at + 17) as usize;
    let len = u32_at(buf, at + 21) as usize;
    (Key::at(buf, at), HEADER_SIZE.saturating_add(rel_off), len)
}

#[derive(Clone, Copy)]
struct Path {
    entries: [(u64, u16); 8],
    depth: usize,
}

fn encode(tree: u64, objid: u64) -> Inode {
    let tree = tree.min((1u64 << 20) - 1);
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
    pub fn mount(&mut self, disk: Disk, base: u64, sectors: u64) -> Result<()> {
        let mut disk = disk;
        let mut g = self.core.lock();
        let core: &mut Core = &mut g;
        let sb: &mut [u8] = &mut core.seek_buf[..4096];
        read_sb(&mut disk, base, sb).ok_or("Không phải phân vùng Btrfs hợp lệ.")?;
        if u16_at(&sb, 196) != 0 {
            return Err("Btrfs: kiểu checksum chưa hỗ trợ (chỉ CRC32C).");
        }
        if crc32c(&sb[32..4096]) != u32_at(&sb, 0) {
            return Err("Btrfs: superblock hỏng (CRC).");
        }
        let nodesize = u32_at(&sb, 148);
        let num_devices = u64_at(&sb, 136);
        let incompat = u64_at(&sb, 188);
        if num_devices == 0 {
            return Err("Btrfs: superblock không hợp lệ (num_devices = 0).");
        }
        if nodesize == 0 || nodesize > MAX_NODES as u32 || !nodesize.is_power_of_two() {
            return Err("Btrfs: nodesize ngoài 1-16 KiB chưa hỗ trợ.");
        }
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
        if root_bytenr % nodesize as u64 != 0 || chunk_root_bytenr % nodesize as u64 != 0 {
            return Err("Btrfs: gốc cây không căn nodesize (superblock hỏng?).");
        }
        let mut fsid = [0u8; 16];
        fsid.copy_from_slice(&sb[32..48]);
        let devid = {
            let id = u64_at(&sb, 201);
            if id == 0 { 1 } else { id }
        };
        core.disk = Some(disk);
        core.lv_lba = base;
        core.part_sectors = sectors;
        core.fsid = fsid;
        core.devid = devid;
        core.nodesize = nodesize;
        core.super_generation = u64_at(&sb, 72);
        core.root_bytenr = root_bytenr;
        core.chunk_root_bytenr = chunk_root_bytenr;
        core.chunk_count = 0;
        core.bootstrap_chunks = 0;
        core.chunk_scan = 0;
        core.subvol_count = 0;
        core.subvol_scan = 0;
        core.name_cache_count = 0;
        core.name_cache_scan = 0;
        core.map_depth = 0;
        core.last_scan_chunks = 0;
        core.short_chunk_logs = 0;

        let array_size = u32_at(&sb, 160) as usize;
        if array_size > 2048 || array_size.checked_add(811).map_or(true, |e| e > 4096) {
            return Err("Btrfs: sys_chunk_array_size ngoài giới hạn superblock.");
        }
        let mut at = 811usize;
        let end = 811 + array_size;
        while at + 17 <= end {
            let key = Key::at(&sb, at);
            at += 17;
            if key.objectid == 0 && key.typ == 0 && key.offset == 0 {
                break;
            }
            let item_len = match key.typ {
                KEY_CHUNK_ITEM => {
                    if end - at < 48 {
                        return Err("Btrfs: sys_chunk_array hỏng (thiếu header chunk).");
                    }
                    let num_stripes = u16_at(&sb, at + 44) as usize;
                    if num_stripes == 0 || num_stripes > 16 {
                        return Err("Btrfs: sys_chunk_array hỏng.");
                    }
                    let stripe_bytes = num_stripes.saturating_mul(32);
                    if end - at < 48usize.saturating_add(stripe_bytes) {
                        return Err("Btrfs: sys_chunk_array hỏng (thiếu stripe).");
                    }
                    if key.objectid == FIRST_CHUNK_TREE_OBJECTID {
                        for s in 0..num_stripes {
                            if u64_at(&sb, at + 48 + s * 32) != core.devid {
                                return Err(
                                    "Btrfs: hệ tệp trải nhiều thiết bị (RAID0/5/6/10) chưa hỗ trợ.",
                                );
                            }
                        }
                        let physical = stripe_physical(&sb, at, 0)
                            .ok_or("Btrfs: chunk physical không căn sector 512B.")?;
                        let length = u64_at(&sb, at);
                        let vol_end_lba = base.saturating_add(sectors);
                        let physical_lba = base.saturating_add(physical / 512);
                        if sectors > 0 && physical_lba >= vol_end_lba {
                            return Err("Btrfs: chunk physical nằm ngoài volume (sys_chunk_array hỏng?).");
                        }
                        push_chunk_slot(
                            &mut core.chunks,
                            &mut core.chunk_count,
                            0,
                            &mut core.chunk_scan,
                            Chunk {
                                logical: key.offset,
                                length,
                                physical,
                            },
                        );
                        log_line(
                            false,
                            format_args!(
                                "[BTRFS v6] chunk bootstrap: logical={:#x} dài {:#x} physical={:#x}.",
                                key.offset,
                                length,
                                physical
                            ),
                        );
                    }
                    48 + stripe_bytes
                }
                KEY_DEV_ITEM => {
                    if end - at < 98 {
                        return Err("Btrfs: sys_chunk_array hỏng (thiếu dev_item).");
                    }
                    98
                }
                _ => {
                    log_line(
                        true,
                        format_args!(
                            "[BTRFS v6] sys_chunk_array mục lạ: at={} end={} key=({}, type={}, offset={}).",
                            at - 17,
                            end,
                            key.objectid,
                            key.typ,
                            key.offset
                        ),
                    );
                    return Err("Btrfs: sys_chunk_array có mục lạ.");
                }
            };
            at += item_len;
        }
        core.bootstrap_chunks = core.chunk_count;
        let total_bytes = u64_at(&sb, 112);
        let bytes_used = u64_at(&sb, 120);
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
            if key.objectid != dirid || key.typ != KEY_DIR_INDEX || len < 30 {
                continue;
            }
            let (name_buf, name_len, loc) = {
                let payload = &guard.node(NodeSel::Work)[off..off + len];
                let raw_len = u16_at(payload, 27) as usize;
                let Some(raw) = payload.get(30..30 + raw_len) else {
                    continue;
                };
                let entry_str = clamp_utf8(raw, NAME_MAX);
                let mut buf = [0u8; NAME_MAX];
                buf[..entry_str.len()].copy_from_slice(entry_str.as_bytes());
                (buf, entry_str.len(), Key::at(payload, 0))
            };
            let entry = core::str::from_utf8(&name_buf[..name_len]).unwrap_or("");
            if entry != name {
                continue;
            }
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
                break;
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
            if key.objectid != dirid || key.typ != KEY_DIR_INDEX || len < 30 {
                continue;
            }
            let (name_buf, name_len, loc) = {
                let payload = &guard.node(NodeSel::Work)[off..off + len];
                let raw_len = u16_at(payload, 27) as usize;
                let Some(raw) = payload.get(30..30 + raw_len) else {
                    return Err("Btrfs: tên thư mục hỏng.");
                };
                let entry_str = clamp_utf8(raw, NAME_MAX);
                let mut buf = [0u8; NAME_MAX];
                buf[..entry_str.len()].copy_from_slice(entry_str.as_bytes());
                (buf, entry_str.len(), Key::at(payload, 0))
            };
            let name = core::str::from_utf8(&name_buf[..name_len]).unwrap_or("");
            if name.is_empty() {
                continue;
            }
            listed += 1;
            if listed > MAX_LISTED {
                break;
            }
            let (child_tree, child_objid) = if loc.typ == KEY_ROOT_ITEM {
                (loc.objectid, ROOT_DIR_OBJECTID)
            } else {
                (tree, loc.objectid)
            };
            if child_objid == 0 {
                continue;
            }
            guard.remember_name(child_tree, child_objid, stat_parent, &name_buf, name_len);
            let mut stat = guard.stat_internal(child_tree, child_objid)?;
            stat.name = match Name::new(name) {
                Ok(n) => n,
                Err(_) => continue,
            };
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
                break;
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
            let (compression, etype) = {
                let payload = guard.node(NodeSel::Work);
                (payload[off + 16], payload[off + 20])
            };
            if compression != 0 {
                return Err("Btrfs: tệp nén (zlib/lzo/zstd) chưa hỗ trợ.");
            }
            let (num_bytes, disk_bytenr, extent_offset, inline) = {
                let payload = guard.node(NodeSel::Work);
                match etype {
                    0 => ((len - 21) as u64, 0u64, 0u64, true),
                    1 => {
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
                    2 => {
                        // Prealloc chưa ghi dữ liệu: luôn đọc thành 0.
                        if len < 53 {
                            return Err("Btrfs: EXTENT_DATA hỏng.");
                        }
                        (u64_at(payload, off + 45), 0u64, 0u64, false)
                    }
                    _ => return Err("Btrfs: loại extent lạ."),
                }
            };
            let file_off = key.offset;
            let ext_end = file_off.saturating_add(num_bytes);
            if ext_end <= pos {
                continue;
            }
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
                for b in out[produced..produced + take].iter_mut() {
                    *b = 0;
                }
                produced += take;
                pos += take as u64;
            } else {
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

pub fn space_usage(d: &mut impl BlockDevice, base: u64) -> Option<(u64, u64)> {
    let mut sb = [0u8; 4096];
    read_sb(d, base, &mut sb)?;
    if crc32c(&sb[32..4096]) != u32_at(&sb, 0) {
        return None;
    }
    Some((u64_at(&sb, 112), u64_at(&sb, 120)))
}
