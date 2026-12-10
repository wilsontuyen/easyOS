//! Host-side kiểm tra trình đọc NTFS: dựng ảnh NTFS tổng hợp đúng spec rồi
//! chạy volume_label / mount / readdir / read_at của kernel/src/ntfs.rs.
#![allow(dead_code)]

// Kernel in qua UART; trên host chỉ bỏ qua.
#[macro_export]
macro_rules! serial_println {
    ($($arg:tt)*) => {{ let _ = format_args!($($arg)*); }};
}

// Stub spin::Mutex (ntfs.rs dùng `use spin::Mutex`; crate spin không có ở
// host test) — `extern crate self as spin` cho phép use spin::Mutex trỏ về
// Mutex ở gốc file test này.
extern crate self as spin;
use core::cell::UnsafeCell;
use core::ops::{Deref, DerefMut};
pub struct Mutex<T>(UnsafeCell<T>);
impl<T> Mutex<T> {
    pub const fn new(v: T) -> Self {
        Self(UnsafeCell::new(v))
    }
    pub fn lock(&self) -> MutexGuard<'_, T> {
        MutexGuard(self)
    }
}
pub struct MutexGuard<'a, T>(&'a Mutex<T>);
impl<T> Deref for MutexGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        unsafe { &*(self.0).0.get() }
    }
}
impl<T> DerefMut for MutexGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        unsafe { &mut *(self.0).0.get() }
    }
}

// Stub DiskSource: ntfs/vfs chỉ cần BlockDevice + index(); dữ liệu nằm trong
// biến toàn cục keyed theo id (DiskSource phải Copy vì nằm trong Mount).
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
        pub fn install(id: u8, image: &[u8]) -> Self {
            let mut map = BTreeMap::new();
            for (i, chunk) in image.chunks(512).enumerate() {
                let mut s = [0u8; 512];
                s[..chunk.len()].copy_from_slice(chunk);
                map.insert(i as u64, s);
            }
            IMAGES.lock().unwrap().insert(id, map);
            Self { id }
        }
    }
    impl BlockDevice for DiskSource {
        fn sectors(&self) -> u64 {
            IMAGES
                .lock()
                .unwrap()
                .get(&self.id)
                .map_or(0, |m| m.len() as u64)
        }
        fn read(&mut self, lba: u64, b: &mut Sector) -> Result<(), &'static str> {
            *b = IMAGES
                .lock()
                .unwrap()
                .get(&self.id)
                .and_then(|m| m.get(&lba))
                .copied()
                .ok_or("read outside disk")?;
            Ok(())
        }
        fn write(&mut self, _lba: u64, _b: &Sector) -> Result<(), &'static str> {
            Err("read-only test disk")
        }
        fn flush(&mut self) -> Result<(), &'static str> {
            Ok(())
        }
    }
}

// Stub crate::log: in thẳng ra console test (nhìn thấy được [NTFS-LBL]).
pub mod log {
    pub fn log_info(msg: &str) {
        println!("[host-log] {}", msg);
    }
    pub fn log_warn(msg: &str) {
        println!("[host-log] {}", msg);
    }
    pub fn log_error(msg: &str) {
        println!("[host-log] {}", msg);
    }
}

#[path = "../kernel/src/timestamp.rs"]
mod timestamp;
#[path = "../kernel/src/block.rs"]
mod block;
#[path = "../kernel/src/install_disk.rs"]
mod install_disk;
#[path = "../kernel/src/partitions.rs"]
mod partitions;
#[path = "../kernel/src/fat32.rs"]
mod fat32;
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

use ahci::DiskSource;
use block::Sector;
use ntfs::NtfsFs;
use vfs::FileSystem;

const CLUSTER: u64 = 4096;
const SPB: u8 = 8; // sector mỗi cluster
const RB: u64 = 1024; // byte mỗi bản ghi MFT
const MFT_LCN: u64 = 2048;
const PART_LBA: u64 = 2048;
const TOTAL_SECTORS: u64 = 65536;
const MFT_CLUSTERS: u64 = 64;

fn put(b: &mut [u8], off: usize, bytes: &[u8]) {
    b[off..off + bytes.len()].copy_from_slice(bytes);
}
fn u16le(v: u16) -> [u8; 2] {
    v.to_le_bytes()
}
fn u32le(v: u32) -> [u8; 4] {
    v.to_le_bytes()
}
fn u64le(v: u64) -> [u8; 8] {
    v.to_le_bytes()
}

/// Resident attribute: header 0x18 byte (hoặc có tên UTF-16LE) + nội dung.
fn resident_attr_named(attr_type: u32, name: &str, instance: u16, content: &[u8]) -> Vec<u8> {
    let name_u16 = utf16(name);
    let coff = (0x18 + name_u16.len()).div_ceil(8) * 8;
    let alen = (coff + content.len()).div_ceil(8) * 8;
    let mut a = vec![0u8; alen];
    put(&mut a, 0, &u32le(attr_type));
    put(&mut a, 4, &u32le(alen as u32));
    a[8] = 0; // resident
    a[9] = (name_u16.len() / 2) as u8;
    put(&mut a, 10, &u16le(0x18));
    put(&mut a, 12, &u16le(0)); // flags
    put(&mut a, 14, &u16le(instance));
    put(&mut a, 16, &u32le(content.len() as u32));
    put(&mut a, 20, &u16le(coff as u16));
    a[0x18..0x18 + name_u16.len()].copy_from_slice(&name_u16);
    a[coff..coff + content.len()].copy_from_slice(content);
    a
}

fn resident_attr(attr_type: u32, instance: u16, content: &[u8]) -> Vec<u8> {
    resident_attr_named(attr_type, "", instance, content)
}

/// Non-resident attribute với runlist đơn giản (một run liền, chuẩn NTFS:
/// low nibble = len_len, high nibble = lcn_len, LCN là số có dấu bù 2).
fn nonres_attr(
    attr_type: u32,
    instance: u16,
    run_lcn: u64,
    run_clusters: u64,
    real_size: u64,
) -> Vec<u8> {
    let len_len = ((64 - run_clusters.leading_zeros()).max(1)).div_ceil(8) as usize;
    // LCN là số có dấu: cần thêm 1 byte 0x00 nếu bit cao nhất của byte cuối = 1.
    let mut lcn_len = ((64 - run_lcn.leading_zeros()).max(1)).div_ceil(8) as usize;
    if ((run_lcn >> ((lcn_len - 1) * 8)) & 0x80) != 0 {
        lcn_len += 1;
    }
    let header_len = 0x40usize;
    let runs_len = 1 + len_len + lcn_len + 1; // header + len + lcn + terminator
    let alen = (header_len + runs_len).div_ceil(8) * 8;
    let mut a = vec![0u8; alen];
    put(&mut a, 0, &u32le(attr_type));
    put(&mut a, 4, &u32le(alen as u32));
    a[8] = 1; // non-resident
    a[9] = 0;
    put(&mut a, 10, &u16le(0x40));
    put(&mut a, 12, &u16le(0)); // flags: không nén
    put(&mut a, 14, &u16le(instance));
    put(&mut a, 0x10, &u64le(0)); // lowest_vcn
    put(
        &mut a,
        0x18,
        &u64le(if run_clusters > 0 { run_clusters - 1 } else { 0 }),
    ); // highest_vcn
    put(&mut a, 0x20, &u16le(0x40)); // runlist offset
    put(&mut a, 0x28, &u64le(run_clusters * CLUSTER)); // alloc
    put(&mut a, 0x30, &u64le(real_size)); // real size
    put(&mut a, 0x38, &u64le(real_size)); // initialized
    let h = ((lcn_len as u8) << 4) | (len_len as u8);
    a[0x40] = h;
    for i in 0..len_len {
        a[0x41 + i] = (run_clusters >> (8 * i)) as u8;
    }
    for i in 0..lcn_len {
        a[0x41 + len_len + i] = (run_lcn >> (8 * i)) as u8;
    }
    a[0x41 + len_len + lcn_len] = 0; // terminator
    a
}

fn utf16(s: &str) -> Vec<u8> {
    s.encode_utf16().flat_map(|c| c.to_le_bytes()).collect()
}

/// Ghi một bản ghi MFT hoàn chỉnh (magic FILE, USA fixup, danh sách attrs).
fn write_record(img: &mut [u8], byte_off: usize, flags: u16, attrs: &[Vec<u8>]) {
    let rb = RB as usize;
    let mut rec = vec![0u8; rb];
    let mut body: Vec<u8> = Vec::new();
    for (i, a) in attrs.iter().enumerate() {
        let mut attr = a.clone();
        put(&mut attr, 14, &u16le(i as u16 + 1)); // instance
        body.extend_from_slice(&attr);
    }
    body.extend_from_slice(&[0xFF; 8]); // end marker
    let used = (0x38 + body.len()).div_ceil(8) * 8;
    assert!(used <= rb - 16, "record overflow: {}", used);
    put(&mut rec, 0, b"FILE");
    put(&mut rec, 4, &u16le(0x30)); // usa_off
    put(&mut rec, 6, &u16le((rb / 512 + 1) as u16)); // usa_count
    put(&mut rec, 0x14, &u16le(0x38)); // first attr
    put(&mut rec, 0x16, &u16le(flags));
    put(&mut rec, 0x18, &u32le(used as u32));
    put(&mut rec, 0x1C, &u32le(rb as u32));
    rec[0x38..0x38 + body.len()].copy_from_slice(&body);
    // USA fixup: sig tại 0x30, sau đó mỗi giá trị cuối sector.
    let sig: u16 = 0x0001;
    put(&mut rec, 0x30, &u16le(sig));
    for i in 1..=rb / 512 {
        let at = i * 512 - 2;
        let stored: [u8; 2] = rec[at..at + 2].try_into().unwrap();
        put(&mut rec, 0x30 + i * 2, &stored);
        put(&mut rec, at, &u16le(sig));
    }
    img[byte_off..byte_off + rb].copy_from_slice(&rec);
}

/// Thân $FILE_NAME thuần (không có header resident 0x18).
fn file_name_body(parent: u64, name: &str, is_dir: bool, real_size: u64) -> Vec<u8> {
    let name_u16 = utf16(name);
    let mut content = vec![0u8; 0x42 + name_u16.len()];
    put(&mut content, 0, &u64le(parent | (1u64 << 48)));
    put(&mut content, 0x28, &u64le(real_size)); // alloc size
    put(&mut content, 0x30, &u64le(real_size)); // real size
    put(&mut content, 0x38, &u32le(if is_dir { 0x1000_0000 } else { 0x20 })); // flags chuẩn NTFS
    content[0x40] = (name_u16.len() / 2) as u8;
    content[0x41] = 1; // namespace WIN32
    content[0x42..].copy_from_slice(&name_u16);
    content
}

/// $FILE_NAME resident (dùng trong bản ghi MFT).
fn file_name_attr(parent: u64, name: &str, is_dir: bool, real_size: u64) -> Vec<u8> {
    resident_attr(0x30, 0, &file_name_body(parent, name, is_dir, real_size))
}

/// $INDEX_ROOT chuẩn NTFS (attribute tên "$I30", INDEX_HEADER tại +0x10 với
/// entries_offset = 0x10 và index_length = 0x10 + tổng byte entries).
fn index_root(entries: &[Vec<u8>]) -> Vec<u8> {
    let mut body = vec![0u8; 0x20];
    put(&mut body, 0, &u32le(0x30)); // loại index: $FILE_NAME
    put(&mut body, 4, &u32le(1)); // collation: FILENAME
    put(&mut body, 8, &u32le(4096)); // block size
    body[0x0C] = 1; // cluster mỗi block
    let mut entries_bytes: Vec<u8> = Vec::new();
    for e in entries {
        entries_bytes.extend_from_slice(e);
    }
    // Entry kết thúc: flags 0x0002, key_len = 0.
    let mut end = vec![0u8; 16];
    put(&mut end, 8, &u16le(0x10));
    put(&mut end, 0x0C, &u16le(0x0002));
    entries_bytes.extend_from_slice(&end);
    let index_len = (0x10 + entries_bytes.len()) as u32;
    put(&mut body, 0x10, &u32le(0x10)); // entries_offset (tương đối từ 0x10!)
    put(&mut body, 0x14, &u32le(index_len)); // index_length (gồm cả 0x10 header)
    put(&mut body, 0x18, &u32le(index_len)); // allocated_size
    put(&mut body, 0x1C, &u32le(0)); // small index
    body.extend_from_slice(&entries_bytes);
    resident_attr_named(0x90, "$I30", 0, &body)
}

/// INDEX_ENTRY chuẩn `$I30`: tại +0x10 là thân `$FILE_NAME` trực tiếp (KHÔNG có header 0x18).
fn index_entry(mft_ref: u64, parent: u64, name: &str, size: u64) -> Vec<u8> {
    let key = file_name_body(parent, name, false, size);
    let elen = (0x10 + key.len()).div_ceil(8) * 8;
    let mut e = vec![0u8; elen];
    put(&mut e, 0, &u64le(mft_ref | (1u64 << 48)));
    put(&mut e, 8, &u16le(elen as u16));
    put(&mut e, 0x0A, &u16le(key.len() as u16));
    put(&mut e, 0x0C, &u16le(0));
    e[0x10..0x10 + key.len()].copy_from_slice(&key);
    e
}

fn build_ntfs_image(label: &str, file_name: &str, file_content: &[u8]) -> Vec<u8> {
    let mut img = vec![0u8; TOTAL_SECTORS as usize * 512];
    let voff = (PART_LBA * 512) as usize;
    // --- Boot sector ---
    let mut bs = [0u8; 512];
    bs[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
    bs[3..11].copy_from_slice(b"NTFS    ");
    put(&mut bs, 11, &u16le(512));
    bs[13] = SPB;
    bs[21] = 0xF8;
    put(&mut bs, 40, &u64le(TOTAL_SECTORS - PART_LBA));
    put(&mut bs, 48, &u64le(MFT_LCN));
    put(&mut bs, 56, &u64le(MFT_LCN));
    bs[64] = 0xF6; // clusters-per-record = -10 → 2^10 = 1024 byte
    bs[68] = 0xF6;
    put(&mut bs, 72, &u64le(0x1234_5678_9ABC_DEF0));
    put(&mut bs, 510, &[0x55, 0xAA]);
    img[voff..voff + 512].copy_from_slice(&bs);

    let mft_byte = voff + (MFT_LCN * CLUSTER) as usize;
    let mft_size = MFT_CLUSTERS * CLUSTER;

    // --- Bản ghi #0: $MFT ---
    write_record(
        &mut img,
        mft_byte,
        0,
        &[nonres_attr(0x80, 0, MFT_LCN, MFT_CLUSTERS, mft_size)],
    );

    // --- Bản ghi #3: $Volume (đúng spec NTFS: 0x60 = $VOLUME_NAME, 0x70 = $VOLUME_INFORMATION) ---
    let mut vol_info = vec![0u8; 12];
    vol_info[8] = 3; // major
    vol_info[9] = 1; // minor
    let label_u16 = utf16(label);
    write_record(
        &mut img,
        mft_byte + (3 * RB) as usize,
        0x0001,
        &[
            resident_attr(0x10, 0, &[0u8; 72]),
            resident_attr(0x60, 0, &label_u16),
            resident_attr(0x70, 0, &vol_info),
            resident_attr(0x80, 0, &[]), // $DATA rỗng của $Volume
        ],
    );

    // --- Bản ghi #32: tệp thường người dùng (MFT >= 16), $DATA resident ---
    let data_attr = resident_attr(0x80, 0, file_content);
    write_record(
        &mut img,
        mft_byte + (32 * RB) as usize,
        0x0001,
        &[
            resident_attr(0x10, 0, &[0u8; 72]),
            file_name_attr(5, file_name, false, file_content.len() as u64),
            data_attr,
        ],
    );

    // --- Bản ghi #5: thư mục gốc với 1 entry ---
    let entries = vec![index_entry(32, 5, file_name, file_content.len() as u64)];
    write_record(
        &mut img,
        mft_byte + (5 * RB) as usize,
        0x0003, // IN_USE | DIRECTORY
        &[
            resident_attr(0x10, 0, &[0u8; 72]),
            file_name_attr(5, ".", true, 0),
            index_root(&entries),
        ],
    );
    img
}

fn read_label(d: &mut DiskSource, start: u64) -> Option<String> {
    let mut buf = [0u8; ntfs::LABEL_BYTES];
    let n = ntfs::volume_label(d, start, &mut buf)?;
    Some(core::str::from_utf8(&buf[..n]).unwrap().to_string())
}

#[test]
fn ntfs_volume_label_reads_utf16_ascii_long_and_vietnamese() {
    let img = build_ntfs_image("WINDOWS-7", "HELLO.TXT", b"hello");
    let mut d = DiskSource::install(0, &img);
    assert_eq!(read_label(&mut d, PART_LBA as u64).as_deref(), Some("WINDOWS-7"));

    // Nhãn dài > 11 ký tự (ví dụ phân vùng "System Reserved" 15 ký tự trên Windows)
    let img_long = build_ntfs_image("System Reserved", "HELLO.TXT", b"hello");
    let mut d_long = DiskSource::install(10, &img_long);
    assert_eq!(
        read_label(&mut d_long, PART_LBA as u64).as_deref(),
        Some("System Reserved")
    );

    // Nhãn tiếng Việt Unicode UTF-16LE -> UTF-8
    let img_vi = build_ntfs_image("Dữ liệu Hệ thống", "HELLO.TXT", b"hello");
    let mut d_vi = DiskSource::install(11, &img_vi);
    assert_eq!(
        read_label(&mut d_vi, PART_LBA as u64).as_deref(),
        Some("Dữ liệu Hệ thống")
    );
}

#[test]
fn ntfs_mount_root_readdir_and_read_file() {
    let img = build_ntfs_image("DATA-VOL", "HELLO.TXT", b"hello ntfs");
    let d = DiskSource::install(1, &img);
    let mut fs = NtfsFs::empty();
    fs.mount(d, PART_LBA as u64, (TOTAL_SECTORS - PART_LBA) as u64)
        .expect("mount NTFS");
    let root = fs.root();
    let stat = fs.stat(root).expect("stat root");
    assert!(stat.is_dir);
    let mut names: Vec<(String, bool, u64)> = Vec::new();
    fs.readdir(root, &mut |_inode, s| {
        names.push((s.name.text().to_string(), s.is_dir, s.size));
        Ok(())
    })
    .expect("readdir root");
    assert_eq!(
        names,
        vec![("HELLO.TXT".to_string(), false, 10)]
    );
    // Đọc tệp qua trait FileSystem.
    let mut buf = [0u8; 32];
    let n = fs.read_at(vfs::Inode { index: 32, generation: 1 }, 0, &mut buf).expect("read_at");
    assert_eq!(&buf[..n], b"hello ntfs");

    // Kiểm chứng chéo bằng trình đọc NTFS độc lập của 7-Zip (C:\Windows\system32\7z.exe):
    // nếu runlist, $MFT, $Volume (0x60/0x70), $INDEX_ROOT ("$I30") hay INDEX_ENTRY
    // sai chuẩn dù chỉ 1 bit, 7z sẽ từ chối mở hoặc không thấy nhãn/tệp!
    let seven_zip = std::path::Path::new(r"C:\Windows\system32\7z.exe");
    if seven_zip.exists() {
        let tmp = std::env::temp_dir().join("easyos_ntfs_7z_verify.ntfs");
        let part_slice = &img[(PART_LBA * 512) as usize..];
        std::fs::write(&tmp, part_slice).expect("write temp ntfs");
        let out = std::process::Command::new(seven_zip)
            .args(["l", "-slt", tmp.to_str().unwrap()])
            .output()
            .expect("run 7z");
        let _ = std::fs::remove_file(&tmp);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success(),
            "7z rejected NTFS volume:\n{}\n{}",
            stdout,
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(stdout.contains("Type = NTFS"), "7z did not detect NTFS:\n{}", stdout);
        assert!(
            stdout.contains("Label = DATA-VOL"),
            "7z did not see volume label DATA-VOL:\n{}",
            stdout
        );
        assert!(
            stdout.contains("Path = HELLO.TXT"),
            "7z did not list HELLO.TXT:\n{}",
            stdout
        );
    }
}

#[test]
fn ntfs_asymmetric_runlist_header_0x31_like_real_windows_ssd() {
    // Trên ổ SSD/HDD Windows thật, $MFT thường nằm ở LCN = 0x010000..0x0C0000
    // (lcn_len = 3 byte) trong khi độ dài run đầu là 64 cluster (len_len = 1 byte)
    // => byte header runlist là 0x31 (lcn_len != len_len).
    let cluster = 4096u64;
    let mft_lcn = 0x01_0203u64; // 3 byte LCN (66051 * 4 KiB = ~258 MiB)
    let total_sectors = (mft_lcn + 128) * 8 + PART_LBA;
    let mut img = vec![0u8; total_sectors as usize * 512];
    let voff = (PART_LBA * 512) as usize;
    let mut bs = [0u8; 512];
    bs[0..3].copy_from_slice(&[0xEB, 0x52, 0x90]);
    bs[3..11].copy_from_slice(b"NTFS    ");
    put(&mut bs, 11, &u16le(512));
    bs[13] = 8;
    bs[21] = 0xF8;
    put(&mut bs, 40, &u64le(total_sectors - PART_LBA));
    put(&mut bs, 48, &u64le(mft_lcn));
    put(&mut bs, 56, &u64le(mft_lcn));
    bs[64] = 0xF6;
    bs[68] = 0xF6;
    put(&mut bs, 510, &[0x55, 0xAA]);
    img[voff..voff + 512].copy_from_slice(&bs);

    let mft_byte = voff + (mft_lcn * cluster) as usize;
    let mft_data = nonres_attr(0x80, 0, mft_lcn, 64, 64 * cluster);
    assert_eq!(mft_data[0x40], 0x31, "header runlist phải là 0x31 (lcn_len=3, len_len=1)");
    write_record(&mut img, mft_byte, 0x0001, &[mft_data]);

    let mut vol_info = vec![0u8; 12];
    vol_info[8] = 3;
    vol_info[9] = 1;
    write_record(
        &mut img,
        mft_byte + (3 * RB) as usize,
        0x0001,
        &[
            resident_attr(0x10, 0, &[0u8; 72]),
            resident_attr(0x60, 0, &utf16("WD Green Win11")),
            resident_attr(0x70, 0, &vol_info),
        ],
    );

    let seven_zip = std::path::Path::new(r"C:\Windows\system32\7z.exe");
    if seven_zip.exists() {
        let tmp = std::env::temp_dir().join("easyos_ntfs_0x31_verify.ntfs");
        std::fs::write(&tmp, &img[voff..]).expect("write temp 0x31 ntfs");
        let out = std::process::Command::new(seven_zip)
            .args(["l", "-slt", tmp.to_str().unwrap()])
            .output()
            .expect("run 7z");
        let _ = std::fs::remove_file(&tmp);
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("Label = WD Green Win11"), "7z output:\n{}", stdout);
    }

    let mut d = DiskSource::install(20, &img);
    assert_eq!(
        read_label(&mut d, PART_LBA as u64).as_deref(),
        Some("WD Green Win11")
    );
}

#[test]
fn ntfs_empty_label_is_blank_not_ntfs_string() {
    let mut img = build_ntfs_image("", "HELLO.TXT", b"x");
    img.resize(131072 * 512, 0); // >= 64 MiB cho PartitionPlan::read_from_disk
    // Ghi thêm MBR ở sector 0 để kiểm tra cả PartitionPlan::read_from_disk
    put(&mut img, 446 + 4, &[0x07]);
    put(&mut img, 446 + 8, &u32le(PART_LBA as u32));
    put(&mut img, 446 + 12, &u32le((TOTAL_SECTORS - PART_LBA) as u32));
    put(&mut img, 510, &[0x55, 0xAA]);

    let mut d = DiskSource::install(2, &img);
    assert_eq!(read_label(&mut d, PART_LBA as u64).as_deref(), Some(""));
    let plan = install_disk::PartitionPlan::read_from_disk(&mut d, None).expect("plan");
    assert_eq!(plan.count, 1);
    assert_eq!(plan.partitions[0].fs_name, "NTFS");
    assert_eq!(plan.partitions[0].label_text(), "");
}

#[test]
fn ntfs_512b_cluster_volume_label() {
    // Ổ nhỏ (System Reserved/Recovery) có thể dùng cluster 512B.
    let cluster = 512u64;
    let spc = 1u8;
    let mft_lcn = 8192u64;
    let total = 204800u64; // 100 MiB
    let mut img = vec![0u8; total as usize * 512];
    let voff = (PART_LBA * 512) as usize;
    let mut bs = [0u8; 512];
    bs[3..11].copy_from_slice(b"NTFS    ");
    put(&mut bs, 11, &u16le(512));
    bs[13] = spc;
    bs[21] = 0xF8;
    put(&mut bs, 40, &u64le(total - PART_LBA));
    put(&mut bs, 48, &u64le(mft_lcn));
    put(&mut bs, 56, &u64le(mft_lcn));
    bs[64] = 0x02; // 2 cluster * 512 = 1024 byte/bản ghi
    bs[68] = 0x01;
    put(&mut bs, 510, &[0x55, 0xAA]);
    img[voff..voff + 512].copy_from_slice(&bs);
    let mft_byte = voff + (mft_lcn * cluster) as usize;
    let mft_size = 64 * cluster;
    write_record(
        &mut img,
        mft_byte,
        0x0001,
        &[nonres_attr(0x80, 0, mft_lcn, 64, mft_size)],
    );
    write_record(
        &mut img,
        mft_byte + (3 * RB) as usize,
        0x0001,
        &[resident_attr(0x60, 0, &utf16("RESERVED"))],
    );
    let mut d = DiskSource::install(3, &img);
    assert_eq!(read_label(&mut d, PART_LBA as u64).as_deref(), Some("RESERVED"));
}
