//! Repro ARC2/ARC3: ext4 "thật" — block 4 KiB, htree (dir_index), extent tree
//! depth ≥ 1, inode 256 byte. Dựng ảnh tổng hợp rồi chạy mã kernel thật trên
//! host (như syno_stack.rs). Điểm khác ảnh cũ trong syno_stack: block 4 KiB,
//! thư mục có INDEX_FL, cây extent nhiều hơn 4 extent (cần node trung gian).

#![allow(dead_code)]

#[macro_export]
macro_rules! serial_println {
    ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }};
}

pub mod log {
    pub fn log_info(msg: &str) {}
    pub fn log_warn(msg: &str) {}
    pub fn log_error(msg: &str) {}
}
#[path = "../kernel/src/timestamp.rs"]
mod timestamp;
#[path = "../kernel/src/block.rs"]
mod block;
#[path = "../kernel/src/fat32.rs"]
mod fat32;
#[path = "../kernel/src/install_disk.rs"]
mod install_disk;
#[path = "../kernel/src/partitions.rs"]
mod partitions;
#[path = "../kernel/src/fat32_fs.rs"]
mod fat32_fs;
#[path = "../kernel/src/ramfs.rs"]
mod ramfs;
#[path = "../kernel/src/vfs.rs"]
mod vfs;
#[path = "../kernel/src/ntfs.rs"]
mod ntfs;
#[path = "../kernel/src/btrfs.rs"]
mod btrfs;
#[path = "../kernel/src/ext.rs"]
mod ext;
#[path = "../kernel/src/hfs.rs"]
mod hfs;

use block::Sector;
use ext::ExtFs;
use std::collections::BTreeMap;
use vfs::{FileSystem as _, Inode};

pub mod ahci {
    use crate::block::{BlockDevice, Sector};
    use std::collections::BTreeMap;
    use std::sync::Mutex as StdMutex;
    static IMAGES: StdMutex<BTreeMap<u8, BTreeMap<u64, Sector>>> = StdMutex::new(BTreeMap::new());
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct DiskSource {
        pub id: u8,
    }
    impl DiskSource {
        pub fn index(&self) -> u8 {
            self.id
        }
        pub fn install_map(id: u8, map: &BTreeMap<u64, Sector>) -> Self {
            IMAGES.lock().unwrap().insert(id, map.clone());
            Self { id }
        }
    }
    impl BlockDevice for DiskSource {
        fn sectors(&self) -> u64 {
            IMAGES.lock().unwrap().get(&self.id).map_or(0, |m| m.len() as u64)
        }
        fn read(&mut self, lba: u64, b: &mut Sector) -> Result<(), &'static str> {
            *b = IMAGES
                .lock()
                .unwrap()
                .get(&self.id)
                .and_then(|m| m.get(&lba))
                .copied()
                .unwrap_or([0; 512]);
            Ok(())
        }
        fn write(&mut self, _: u64, _: &Sector) -> Result<(), &'static str> {
            Err("read-only test image")
        }
        fn flush(&mut self) -> Result<(), &'static str> {
            Ok(())
        }
    }
}

struct Disk {
    sectors: u64,
    data: BTreeMap<u64, Sector>,
}
impl Disk {
    fn new(mib: u64) -> Self {
        Self {
            sectors: mib * 2048,
            data: BTreeMap::new(),
        }
    }
    fn put(&mut self, lba: u64, bytes: &[u8]) {
        assert!(bytes.len() <= 512 && lba < self.sectors);
        let mut s = self.data.get(&lba).copied().unwrap_or([0u8; 512]);
        s[..bytes.len()].copy_from_slice(&bytes[..bytes.len().min(512)]);
        self.data.insert(lba, s);
    }
    fn put_at_byte(&mut self, byte: u64, bytes: &[u8]) {
        let mut lba = byte / 512;
        let mut off = (byte % 512) as usize;
        let mut rest = bytes;
        while !rest.is_empty() {
            let n = (512 - off).min(rest.len());
            let mut s = self.data.get(&lba).copied().unwrap_or([0u8; 512]);
            s[off..off + n].copy_from_slice(&rest[..n]);
            self.data.insert(lba, s);
            rest = &rest[n..];
            lba += 1;
            off = 0;
        }
    }
}

// ============================================================================
// Layout 4 KiB: block 0 = superblock, 1 = GDT, 2 = data bitmap, 3 = inode
// bitmap, 4..52 = inode table (600 inode × 256 B), 64+ = data.
// ============================================================================

const BS: u64 = 4096;
const ITABLE: u64 = 4; // blocks 4..52
const INODE_SIZE: u64 = 256;

const D_DIR0: u64 = 64; // dx_root của "many" (block logic 0)
const D_NODE: u64 = 65; // dx_node (block logic 1)
const D_LEAF0: u64 = 66; // lá 0 (block logic 2)
const D_LEAF1: u64 = 67; // lá 1 (block logic 3)
const D_LEAF2: u64 = 68; // lá 2 (block logic 4)
const D_DEEP_LEAF_A: u64 = 72;
const D_DEEP_LEAF_B: u64 = 73;
const D_DEEP_LEAF_C: u64 = 74;
const D_DEEP_LEAF_D: u64 = 75;
const D_DEEP_LEAF_E: u64 = 76;
const D_EXT_NODE: u64 = 80; // node extent depth 0 của "deep"

fn put_block(d: &mut Disk, part_base: u64, block: u64, bytes: &[u8]) {
    assert!(bytes.len() as u64 <= BS);
    let base = part_base + block * 8;
    for (i, chunk) in bytes.chunks(512).enumerate() {
        d.put(base + i as u64, chunk);
    }
}

fn ext_header(entries: u16, depth: u16) -> Vec<u8> {
    let mut h = vec![0u8; 12];
    h[0..2].copy_from_slice(&0xF30Au16.to_le_bytes());
    h[2..4].copy_from_slice(&entries.to_le_bytes());
    h[4..6].copy_from_slice(&340u16.to_le_bytes());
    h[6..8].copy_from_slice(&depth.to_le_bytes());
    h
}

fn leaf_extent(file_block: u32, disk_block: u64, len_blocks: u16) -> Vec<u8> {
    let mut e = vec![0u8; 12];
    e[0..4].copy_from_slice(&file_block.to_le_bytes());
    e[4..6].copy_from_slice(&len_blocks.to_le_bytes());
    e[6..8].copy_from_slice(&((disk_block >> 32) as u16).to_le_bytes());
    e[8..12].copy_from_slice(&(disk_block as u32).to_le_bytes());
    e
}

fn index_entry(file_block: u32, node_block: u64) -> Vec<u8> {
    let mut e = vec![0u8; 12];
    e[0..4].copy_from_slice(&file_block.to_le_bytes());
    e[4..8].copy_from_slice(&(node_block as u32).to_le_bytes());
    e[8..10].copy_from_slice(&((node_block >> 32) as u16).to_le_bytes());
    e
}

fn dirent(ino: u32, name: &[u8], ftype: u8, rec_len: u16) -> Vec<u8> {
    let mut e = vec![0u8; rec_len as usize];
    e[0..4].copy_from_slice(&ino.to_le_bytes());
    e[4..6].copy_from_slice(&rec_len.to_le_bytes());
    e[6] = name.len() as u8;
    e[7] = ftype;
    e[8..8 + name.len()].copy_from_slice(name);
    e
}

fn put_inode(d: &mut Disk, base: u64, ino: u32, mode: u16, size: u64, flags: u32, iblock: &[u8]) {
    let mut it = [0u8; 256];
    it[0..2].copy_from_slice(&mode.to_le_bytes());
    it[4..8].copy_from_slice(&(size as u32).to_le_bytes());
    it[8..12].copy_from_slice(&1_700_000_000u32.to_le_bytes());
    it[12..16].copy_from_slice(&1_700_000_100u32.to_le_bytes());
    it[16..20].copy_from_slice(&1_700_000_200u32.to_le_bytes());
    it[24..26].copy_from_slice(&1u16.to_le_bytes());
    it[28..32].copy_from_slice(&((size / BS) as u32).to_le_bytes());
    it[32..36].copy_from_slice(&flags.to_le_bytes());
    let n = iblock.len().min(60);
    it[40..40 + n].copy_from_slice(&iblock[..n]);
    let byte = base * 512 + ITABLE * BS + (ino as u64 - 1) * INODE_SIZE;
    d.put_at_byte(byte, &it);
}

fn build_htree_dir(d: &mut Disk, base: u64, dir_ino: u32, first_file_ino: u32, name_prefix: &str) {
    // Bố cục block LOGIC của thư mục: 0 = dx_root, 1 = dx_node, 2..4 = lá.
    // ext4 ghi block logic (0-based trong thư mục) vào dx_entry, không phải
    // block tuyệt đối của phân vùng.
    const LOG_NODE: u32 = 1;
    const LOG_LEAVES: [u32; 3] = [2, 3, 4];
    const PHYS: [u64; 5] = [D_DIR0, D_NODE, D_LEAF0, D_LEAF1, D_LEAF2];

    // 2 lá × 20 mục = 40 mục (≤ 64 → readdir liệt kê đủ qua cây htree).
    for (leaf_idx, log_leaf) in LOG_LEAVES.iter().take(2).enumerate() {
        let mut blk = Vec::with_capacity(BS as usize);
        for i in 0..20u32 {
            let ino = first_file_ino + leaf_idx as u32 * 20 + i;
            let name = format!("{}{}{:02}.txt", name_prefix, leaf_idx, i);
            blk.extend_from_slice(&dirent(ino, name.as_bytes(), 1, 40));
        }
        let used = blk.len() as u16;
        blk.extend_from_slice(&dirent(0, b"", 0, BS as u16 - used));
        let mut full = [0u8; BS as usize];
        full[..blk.len()].copy_from_slice(&blk);
        put_block(d, base, PHYS[2 + leaf_idx], &full);
    }

    // dx_node (block logic 1): fake dirent "." rec_len = BS, countlimit @8,
    // entries @12 — mỗi mục 8 byte: block logic @0, hash @4.
    let mut node = vec![0u8; BS as usize];
    node[0..4].copy_from_slice(&dir_ino.to_le_bytes());
    node[4..6].copy_from_slice(&(BS as u16).to_le_bytes());
    node[6] = 1;
    node[7] = 2;
    node[8..10].copy_from_slice(&508u16.to_le_bytes()); // limit
    node[10..12].copy_from_slice(&2u16.to_le_bytes()); // count = 2 lá
    for (i, log_leaf) in LOG_LEAVES.iter().take(2).enumerate() {
        let at = 12 + i * 8;
        node[at..at + 4].copy_from_slice(&log_leaf.to_le_bytes());
        node[at + 4..at + 8].copy_from_slice(&(0x1234_5678u32 * (i as u32 + 1)).to_le_bytes());
    }
    put_block(d, base, PHYS[LOG_NODE as usize], &node);

    // dx_root (block logic 0): ". .." + info @24 (levels=1) + countlimit @32
    // + 1 entry @36 trỏ tới dx_node (block logic 1).
    let mut root = vec![0u8; BS as usize];
    root[0..4].copy_from_slice(&dir_ino.to_le_bytes());
    root[4..6].copy_from_slice(&12u16.to_le_bytes());
    root[6] = 1;
    root[7] = 2; // "."
    root[12..16].copy_from_slice(&2u32.to_le_bytes()); // ".."
    root[16..18].copy_from_slice(&(BS as u16 - 12).to_le_bytes());
    root[18] = 2;
    root[19] = 2;
    root[28] = 0; // hash_version
    root[29] = 8; // info_length
    root[30] = 1; // indirect_levels = 1
    root[32..34].copy_from_slice(&508u16.to_le_bytes()); // limit
    root[34..36].copy_from_slice(&1u16.to_le_bytes()); // count
    root[36..40].copy_from_slice(&LOG_NODE.to_le_bytes()); // → dx_node
    root[40..44].copy_from_slice(&0u32.to_le_bytes()); // hash
    put_block(d, base, PHYS[0], &root);

    // Inode thư mục: 1 extent 5 block (logic 0..4 → D_DIR0) — depth 0.
    let mut ib = ext_header(1, 0);
    ib.extend_from_slice(&leaf_extent(0, D_DIR0, 5));
    put_inode(d, base, dir_ino, 0o40755, 5 * BS, 0x80000 | 0x1000, &ib);

    // Inode tệp cho 40 mục.
    for k in 0..40u32 {
        let ib0 = ext_header(0, 0);
        put_inode(d, base, first_file_ino + k, 0o100644, 0, 0x80000, &ib0);
    }
}

/// Thư mục "deep": 300 mục trên 5 lá, cây extent depth 1 (> 4 extent → cần
/// node trung gian) — dạng phổ biến trên ext4 thật.
fn build_deep_extent_dir(d: &mut Disk, base: u64, dir_ino: u32, file_ino: u32) {
    let mut node = Vec::new();
    node.extend_from_slice(&ext_header(5, 0));
    for (i, b) in [
        D_DEEP_LEAF_A,
        D_DEEP_LEAF_B,
        D_DEEP_LEAF_C,
        D_DEEP_LEAF_D,
        D_DEEP_LEAF_E,
    ]
    .iter()
    .enumerate()
    {
        node.extend_from_slice(&leaf_extent(i as u32, *b, 1));
    }
    let mut full = [0u8; BS as usize];
    full[..node.len()].copy_from_slice(&node);
    put_block(d, base, D_EXT_NODE, &full);

    for (leaf_idx, lb) in [
        D_DEEP_LEAF_A,
        D_DEEP_LEAF_B,
        D_DEEP_LEAF_C,
        D_DEEP_LEAF_D,
        D_DEEP_LEAF_E,
    ]
    .iter()
    .enumerate()
    {
        let mut blk = Vec::with_capacity(BS as usize);
        for i in 0..60u32 {
            let ino = file_ino + leaf_idx as u32 * 60 + i;
            let name = format!("deep{}{:02}.bin", leaf_idx, i);
            blk.extend_from_slice(&dirent(ino, name.as_bytes(), 1, 64));
        }
        let used = blk.len() as u16;
        blk.extend_from_slice(&dirent(0, b"", 0, BS as u16 - used));
        let mut full = [0u8; BS as usize];
        full[..blk.len()].copy_from_slice(&blk);
        put_block(d, base, *lb, &full);
    }
    // Inode tệp cho 300 mục.
    for k in 0..300u32 {
        let ib0 = ext_header(0, 0);
        put_inode(d, base, file_ino + k, 0o100644, 0, 0x80000, &ib0);
    }
    // Inode thư mục: header depth 1, 1 index → node. 5 extent = quá 4 mục của
    // i_block nên ext4 thật đẩy xuống node — đúng dạng này.
    let mut ib = ext_header(1, 1);
    ib.extend_from_slice(&index_entry(0, D_EXT_NODE));
    put_inode(d, base, dir_ino, 0o40755, 5 * BS, 0x80000 | 0x1000, &ib);
}

fn build_image(d: &mut Disk, base: u64) {
    // Superblock tại byte 1024 của phân vùng.
    let mut sb = [0u8; 1024];
    sb[0..4].copy_from_slice(&4096u32.to_le_bytes()); // inodes_count
    sb[4..8].copy_from_slice(&131_072u32.to_le_bytes()); // blocks_count (512 MiB)
    sb[12..16].copy_from_slice(&1000u32.to_le_bytes()); // free
    sb[20..24].copy_from_slice(&0u32.to_le_bytes()); // first_data_block
    sb[24] = 2; // log_block_size → 4096
    sb[32..36].copy_from_slice(&32768u32.to_le_bytes()); // blocks_per_group
    sb[40..44].copy_from_slice(&4096u32.to_le_bytes()); // inodes_per_group
    sb[56..58].copy_from_slice(&0xEF53u16.to_le_bytes());
    sb[76..80].copy_from_slice(&1u32.to_le_bytes()); // rev_level
    sb[84..88].copy_from_slice(&11u32.to_le_bytes()); // first_ino
    sb[88..90].copy_from_slice(&256u16.to_le_bytes()); // inode_size
    sb[96..100].copy_from_slice(&(0x2u32 | 0x40).to_le_bytes()); // FILETYPE|EXTENTS
    let label = b"ARC3";
    sb[120..120 + label.len()].copy_from_slice(label);
    d.put_at_byte(base * 512 + 1024, &sb);

    // GDT: first_data_block = 0 → GDT ở block 1.
    let mut gd = [0u8; 32];
    gd[0..4].copy_from_slice(&2u32.to_le_bytes()); // block bitmap
    gd[4..8].copy_from_slice(&3u32.to_le_bytes()); // inode bitmap
    gd[8..12].copy_from_slice(&(ITABLE as u32).to_le_bytes());
    let mut gdt = [0u8; BS as usize];
    gdt[..32].copy_from_slice(&gd);
    put_block(d, base, 1, &gdt);

    // Thư mục gốc: ". .." + many + deep + readme.txt — 1 block, INDEX_FL đặt
    // (ext4 thật cắm cờ này khi tạo thư mục kể cả khi chưa có cây htree).
    let mut root_blk = Vec::new();
    root_blk.extend_from_slice(&dirent(2, b".", 2, 12));
    root_blk.extend_from_slice(&dirent(2, b"..", 2, 12));
    root_blk.extend_from_slice(&dirent(5, b"many", 2, 20));
    root_blk.extend_from_slice(&dirent(6, b"deep", 2, 20));
    root_blk.extend_from_slice(&dirent(7, b"readme.txt", 1, 24));
    root_blk.extend_from_slice(&dirent(0, b"", 0, BS as u16 - root_blk.len() as u16));
    let mut full = [0u8; BS as usize];
    full[..root_blk.len()].copy_from_slice(&root_blk);
    let root_block = 96u64;
    put_block(d, base, root_block, &full);
    let mut ib = ext_header(1, 0);
    ib.extend_from_slice(&leaf_extent(0, root_block, 1));
    put_inode(d, base, 2, 0o40755, BS, 0x80000 | 0x1000, &ib);

    // inode 5 = "many": thư mục htree 40 mục qua dx_node.
    build_htree_dir(d, base, 5, 100, "f");
    // inode 6 = "deep": 300 mục, cây extent depth 1.
    build_deep_extent_dir(d, base, 6, 300);
    // inode 7: tệp thường rỗng.
    let ib7 = ext_header(0, 0);
    put_inode(d, base, 7, 0o100644, 0, 0x80000, &ib7);
}

fn mount(d: &Disk, base: u64) -> ExtFs {
    mount_id(d, base, 31)
}

/// Mỗi test phải dùng `id` RIÊNG: IMAGES là map tĩnh dùng chung, các test chạy
/// song song trên nhiều thread — cùng id là image của test này bị test khác
/// ghi đè giữa chừng (race flaky, từng lỡ pass nhờ trúng thời điểm).
fn mount_id(d: &Disk, base: u64, id: u8) -> ExtFs {
    let ds = ahci::DiskSource::install_map(id, &d.data);
    let mut fs = ExtFs::empty();
    fs.mount(ds, base, 0).expect("mount EXT");
    fs
}

#[test]
fn ext4_htree_and_deep_extent_readdir() {
    let mut d = Disk::new(600);
    let base = 2048u64;
    build_image(&mut d, base);
    let mut fs = mount(&d, base);

    // Gốc: INDEX_FL đặt nhưng chỉ 1 block tuyến tính → rơi về quét tuyến tính
    // như Linux (ERR_BAD_DX_DIR), liệt kê đủ 3 mục.
    let mut root_names = Vec::new();
    fs.readdir(Inode::ROOT, &mut |_id, stat| {
        root_names.push(stat.name.text().to_string());
        Ok(())
    })
    .expect("readdir root");
    root_names.sort();
    assert_eq!(
        root_names,
        vec!["deep".to_string(), "many".to_string(), "readme.txt".to_string()]
    );

    // "many": htree thật qua dx_node → 2 lá — đủ 40 mục đúng thứ tự lá.
    let many = fs.lookup(Inode::ROOT, "many").expect("lookup many");
    let mut many_names = Vec::new();
    fs.readdir(many, &mut |_id, stat| {
        many_names.push(stat.name.text().to_string());
        Ok(())
    })
    .expect("readdir many");
    assert_eq!(many_names.len(), 40, "htree phải duyệt được cả 2 lá");
    for n in &many_names {
        assert!(n.starts_with('f') && n.ends_with(".txt"), "tên sai: {}", n);
    }

    // "deep": cây extent depth 1 — node phải được đọc ĐÚNG offset (mục @12,
    // không phải @52 như trong inode) để tìm ra 5 lá; 300 mục > 64 → hiện
    // đúng 64 mục ĐẦU TIÊN rồi dừng êm (không lỗi, không danh sách trắng).
    let deep = fs.lookup(Inode::ROOT, "deep").expect("lookup deep");
    let mut deep_names = Vec::new();
    fs.readdir(deep, &mut |_id, stat| {
        deep_names.push(stat.name.text().to_string());
        Ok(())
    })
    .expect("readdir deep dừng êm ở trần 64 mục");
    assert_eq!(deep_names.len(), 64, "phải giao đúng 64 mục đầu");
    for n in &deep_names {
        assert!(n.starts_with("deep") && n.ends_with(".bin"), "tên sai: {}", n);
    }
}

/// stat() phải trả lại tên VÀ CHA từ cache readdir — ext không lưu tên/cha
/// trong inode; Explorer vẽ từng dòng bằng stat() và fs.path() đi lên qua
/// parent, thiếu hai thứ này = icon trống tên + address bar hỏng.
#[test]
fn ext_stat_returns_readdir_name_and_parent() {
    let mut d = Disk::new(600);
    let base = 2048u64;
    build_image(&mut d, base);
    let mut fs = mount_id(&d, base, 32);

    let readme = fs.lookup(Inode::ROOT, "readme.txt").expect("lookup");
    let st = fs.stat(readme).expect("stat");
    assert_eq!(st.name.text(), "readme.txt");
    // Cha = thư mục gốc (inode 2) → ánh xạ về handle ROOT của VFS.
    assert_eq!(st.parent, Inode::ROOT);

    // Con của thư mục "many" (ino 5): cha phải là ino 5, không phải chính nó.
    let many = fs.lookup(Inode::ROOT, "many").expect("lookup many");
    let child = fs.lookup(many, "f000.txt").expect("lookup child");
    let cst = fs.stat(child).expect("stat child");
    assert_eq!(cst.name.text(), "f000.txt");
    assert_eq!(cst.parent, many);

    // Inode chưa từng qua readdir: tên rỗng nhưng stat vẫn thành công.
    let st2 = fs
        .stat(Inode {
            index: 300,
            generation: 1,
        })
        .expect("stat trực tiếp");
    assert_eq!(st2.name.text(), "");
}

/// Superblock cờ INCOMPAT_64BIT + s_desc_size = 64 (mkfs.ext4 -O 64bit):
/// bảng group descriptor phải được tính theo BYTE offset và mount/readdir
/// vẫn hoạt động; trường cao blocks_count được ghép đúng.
#[test]
fn ext_64bit_flag_desc_size_mounts_and_lists() {
    let mut d = Disk::new(600);
    let base = 2048u64;
    build_image(&mut d, base);
    // Sửa superblock trong ảnh: sector base+2 chứa 512 byte đầu (offset 0..512).
    let sb_sector = base + 2;
    let mut sb = d.data.get(&sb_sector).copied().unwrap();
    let incompat = u32::from_le_bytes(sb[96..100].try_into().unwrap()) | (1 << 7);
    sb[96..100].copy_from_slice(&incompat.to_le_bytes());
    sb[254..256].copy_from_slice(&64u16.to_le_bytes()); // s_desc_size
    d.data.insert(sb_sector, sb);

    let mut fs = mount_id(&d, base, 33);
    let mut names = Vec::new();
    fs.readdir(Inode::ROOT, &mut |_id, stat| {
        names.push(stat.name.text().to_string());
        Ok(())
    })
    .expect("readdir root với 64BIT");
    names.sort();
    assert_eq!(
        names,
        vec!["deep".to_string(), "many".to_string(), "readme.txt".to_string()]
    );
    // space_usage tổng hợp trường cao (ở đây = 0): tổng = blocks_count * 4096.
    let mut ds = ahci::DiskSource::install_map(99, &d.data);
    let (total, _) = ext::space_usage(&mut ds, base).expect("space_usage");
    assert_eq!(total, 131_072 * 4096);
}

/// Tệp trên cây extent depth 3: gốc trong inode (depth 3) → N1 (depth 2) →
/// N2 (depth 1) → N3A/N3B (depth 0, lá). Đệ quy extents_node dùng CHUNG 2
/// buffer trong Core (stack syscall GUI chỉ 16 KiB — trước đây mỗi tầng tự
/// cấp [u8; 4096] trên stack → tràn stack khi mở tệp/thư mục ext4 đĩa lớn):
/// N3A/N3B nạp vào buffer sel=false ĐÈ node N1 (cũng sel=false) nên N1 phải
/// được nạp lại sau đệ quy để đọc tiếp mục 2 — test này bắt lỗi nếu quên.
#[test]
fn ext_read_file_through_depth3_extent_tree() {
    let mut d = Disk::new(600);
    let base = 2048u64;
    build_image(&mut d, base);

    let n1 = 84u64;
    let n2a = 85u64;
    let n2b = 86u64;
    let n3a = 87u64;
    let n3b = 88u64;
    let data_a = 100u64;
    let data_b = 101u64;
    let data_c = 102u64;

    // N1 (depth 2): 2 mục → N2A (block 0), N2B (block 1).
    let mut blk = ext_header(2, 2);
    blk.extend_from_slice(&index_entry(0, n2a));
    blk.extend_from_slice(&index_entry(1, n2b));
    put_block(&mut d, base, n1, &blk);

    // N2A (depth 1): 1 mục → N3A.
    let mut blk = ext_header(1, 1);
    blk.extend_from_slice(&index_entry(0, n3a));
    put_block(&mut d, base, n2a, &blk);

    // N2B (depth 1): 1 mục → N3B.
    let mut blk = ext_header(1, 1);
    blk.extend_from_slice(&index_entry(1, n3b));
    put_block(&mut d, base, n2b, &blk);

    // Lá depth 0: N3A giữ block dữ liệu 0; N3B giữ block 1 và 2.
    let mut blk = ext_header(1, 0);
    blk.extend_from_slice(&leaf_extent(0, data_a, 1));
    put_block(&mut d, base, n3a, &blk);

    let mut blk = ext_header(2, 0);
    blk.extend_from_slice(&leaf_extent(1, data_b, 1));
    blk.extend_from_slice(&leaf_extent(2, data_c, 1));
    put_block(&mut d, base, n3b, &blk);

    // Mỗi block dữ liệu một pattern riêng — đọc trộn block sẽ lộ ngay.
    for (block, fill) in [(data_a, 0xA1u8), (data_b, 0xB2u8), (data_c, 0xC3u8)] {
        let buf = [fill; BS as usize];
        put_block(&mut d, base, block, &buf);
    }

    // inode 8: header gốc depth 3, 1 index → N1.
    let mut ib = ext_header(1, 3);
    ib.extend_from_slice(&index_entry(0, n1));
    put_inode(&mut d, base, 8, 0o100644, 3 * BS, 0x80000, &ib);

    // Ghi đè block gốc với thêm mục "d2file" → inode 8.
    let mut root_blk = Vec::new();
    root_blk.extend_from_slice(&dirent(2, b".", 2, 12));
    root_blk.extend_from_slice(&dirent(2, b"..", 2, 12));
    root_blk.extend_from_slice(&dirent(5, b"many", 2, 20));
    root_blk.extend_from_slice(&dirent(6, b"deep", 2, 20));
    root_blk.extend_from_slice(&dirent(7, b"readme.txt", 1, 24));
    root_blk.extend_from_slice(&dirent(8, b"d2file", 1, 24));
    root_blk.extend_from_slice(&dirent(0, b"", 0, BS as u16 - root_blk.len() as u16));
    put_block(&mut d, base, 96, &root_blk);

    let mut fs = mount_id(&d, base, 34);
    let f = fs.lookup(Inode::ROOT, "d2file").expect("lookup d2file");
    let mut out = vec![0u8; 3 * BS as usize];
    let got = fs.read_at(f, 0, &mut out).expect("read_at qua cây depth 3");
    assert_eq!(got, 3 * BS as usize);
    assert!(out[..BS as usize].iter().all(|&b| b == 0xA1), "block 0 sai");
    assert!(
        out[BS as usize..2 * BS as usize].iter().all(|&b| b == 0xB2),
        "block 1 sai (N1 không được nạp lại sau khi N3A đè buffer?)"
    );
    assert!(out[2 * BS as usize..].iter().all(|&b| b == 0xC3), "block 2 sai");
}
