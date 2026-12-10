#![allow(dead_code, unused_variables)]
#[macro_export]
macro_rules! serial_println {
    ($($args:tt)*) => {{}};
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
#[path = "../kernel/src/fat32_fs.rs"]
mod fat32_fs;
#[path = "../kernel/src/install_disk.rs"]
mod install_disk;
#[path = "../kernel/src/partitions.rs"]
mod partitions;
#[path = "../kernel/src/ramfs.rs"]
mod ramfs;
#[path = "../kernel/src/ntfs.rs"]
mod ntfs;
#[path = "../kernel/src/vfs.rs"]
mod vfs;
#[path = "../kernel/src/btrfs.rs"]
mod btrfs;
#[path = "../kernel/src/ext.rs"]
mod ext;
#[path = "../kernel/src/hfs.rs"]
mod hfs;
// The host fixture supplies an in-memory block device in place of hardware.
mod ahci { pub type DiskSource = crate::ata::Disk; }
mod ata {
    use crate::block::{BlockDevice, Sector};
    use std::{collections::BTreeMap, sync::Mutex};
    pub struct Image {
        pub sectors: u64,
        pub data: BTreeMap<u64, Sector>,
        pub writes: usize,
        pub fail: Option<usize>,
    }
    pub static IMAGES: Mutex<BTreeMap<u8, Image>> = Mutex::new(BTreeMap::new());
    #[derive(Clone, Copy, PartialEq)]
    pub struct Disk {
        pub index: u8,
        pub sectors: u64,
        pub model: [u8; 40],
        pub serial: [u8; 20],
    }
    impl Disk {
        pub fn index(&self) -> u8 { self.index }
        pub fn new(index: u8) -> Self {
            let sectors = 40 * 2048;
            IMAGES.lock().unwrap().insert(
                index,
                Image {
                    sectors,
                    data: BTreeMap::new(),
                    writes: 0,
                    fail: None,
                },
            );
            Self {
                index,
                sectors,
                model: [b' '; 40],
                serial: [b' '; 20],
            }
        }
    }
    impl BlockDevice for Disk {
        fn sectors(&self) -> u64 {
            self.sectors
        }
        fn read(&mut self, lba: u64, out: &mut Sector) -> Result<(), &'static str> {
            let images = IMAGES.lock().unwrap();
            let image = &images[&self.index];
            if lba >= image.sectors {
                return Err("outside disk");
            }
            *out = image.data.get(&lba).copied().unwrap_or([0; 512]);
            Ok(())
        }
        fn write(&mut self, lba: u64, input: &Sector) -> Result<(), &'static str> {
            let mut images = IMAGES.lock().unwrap();
            let image = images.get_mut(&self.index).unwrap();
            if lba >= image.sectors {
                return Err("outside disk");
            }
            if image.fail.is_some_and(|n| image.writes >= n) {
                return Err("injected write failure");
            }
            image.data.insert(lba, *input);
            image.writes += 1;
            Ok(())
        }
        fn flush(&mut self) -> Result<(), &'static str> {
            Ok(())
        }
    }
}
use block::BlockDevice;
use vfs::{File, FileSystem, Inode, Name, NodeId, Stat, Vfs};
fn filesystem() -> Box<Vfs> {
    let mut fs = Box::new(Vfs::empty());
    fs.initialize();
    fs
}
fn disk(index: u8) -> ata::Disk {
    let mut d = ata::Disk::new(index);
    let layout = install_disk::FatLayout::new(2048, 73728).unwrap();
    let boot = layout.boot(b"VFS TEST   ", index as u32);
    d.write(2048, &boot).unwrap();
    d.write(2054, &boot).unwrap();
    d.write(2049, &layout.info()).unwrap();
    d.write(2055, &layout.info()).unwrap();
    let mut fat = [0; 512];
    for (i, value) in [0x0fff_fff8u32, 0x0fff_ffff, 0x0fff_ffff]
        .iter()
        .enumerate()
    {
        fat[i * 4..i * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    d.write(2048 + 32, &fat).unwrap();
    d.write(2048 + 32 + layout.fat_sectors as u64, &fat)
        .unwrap();
    d
}
#[test]
fn ram_stream_offsets_holes_truncate_and_stale_handles() {
    let mut fs = filesystem();
    let file = fs.create(NodeId::ROOT, "big.bin", false).unwrap();
    let content: Vec<u8> = (0..16384).map(|i| (i % 251) as u8).collect();
    {
        let mut fd = fs.open(file).unwrap();
        for chunk in content.chunks(333) {
            assert_eq!(fd.write(chunk).unwrap(), chunk.len());
        }
        assert_eq!(fd.position(), 16384);
        fd.seek(497).unwrap();
        let mut b = [0; 900];
        assert_eq!(fd.read(&mut b).unwrap(), 900);
        assert_eq!(b, &content[497..1397]);
        fd.seek(20000).unwrap();
        fd.write(b"end").unwrap();
        fd.seek(16384).unwrap();
        let mut hole = vec![9; 3616];
        fd.read(&mut hole).unwrap();
        assert!(hole.iter().all(|&b| b == 0));
        fd.set_len(800).unwrap();
        fd.set_len(1600).unwrap();
        fd.seek(800).unwrap();
        let mut zero = [9; 800];
        fd.read(&mut zero).unwrap();
        assert_eq!(zero, [0; 800]);
    }
    assert_eq!(fs.stat(file).unwrap().size, 1600);
    assert!(fs.lookup_path(NodeId::ROOT,"big.bin/..").is_err());
    assert!(fs.create(NodeId::ROOT, "BIG.BIN", false).is_err());
    fs.delete_node(file).unwrap();
    let replacement = fs.create(NodeId::ROOT, "new.bin", false).unwrap();
    assert_ne!(file, replacement);
    assert!(fs.stat(file).is_err());
    assert!(fs.open(file).is_err());
    assert!(fs.delete_node(NodeId::ROOT).is_err());
}
#[test]
fn fat32_streaming_and_remount_preserve_data() {
    let disk = disk(10);
    let mut fs = filesystem();
    let root = fs.mount_fat32(disk, 2048, 73728, "<A1>").unwrap();
    let dir = fs.create(root, "Projects", true).unwrap();
    let file = fs.create(dir, "large data.bin", false).unwrap();
    let content: Vec<u8> = (0..12000).map(|i| (i % 193) as u8).collect();
    {
        let mut fd = fs.open(file).unwrap();
        for chunk in content.chunks(1500) {
            fd.write(chunk).unwrap();
        }
        fd.seek(490).unwrap();
        let mut b = [0; 1024];
        fd.read(&mut b).unwrap();
        assert_eq!(b, &content[490..1514]);
        fd.seek(14000).unwrap();
        fd.write(b"tail").unwrap();
        fd.sync().unwrap();
    }
    assert_eq!(fs.stat(file).unwrap().size, 14004);
    drop(fs);
    let mut fs = filesystem();
    let root = fs.mount_fat32(disk, 2048, 73728, "<A1>").unwrap();
    let file = fs
        .lookup_path(root, "<a1>/projects/large data.bin")
        .unwrap();
    {
        let mut fd = fs.open(file).unwrap();
        let mut data = vec![0; 14004];
        assert_eq!(fd.read(&mut data).unwrap(), 14004);
        assert_eq!(&data[..12000], &content);
        assert!(data[12000..14000].iter().all(|&c| c == 0));
        assert_eq!(&data[14000..], b"tail");
        assert_eq!(fd.read(&mut [0; 2]).unwrap(), 0);
        fd.set_len(5000).unwrap();
        fd.set_len(6000).unwrap();
        fd.seek(5000).unwrap();
        let mut zero = [8; 1000];
        fd.read(&mut zero).unwrap();
        assert_eq!(zero, [0; 1000]);
    }
    fs.rename_node(file, "renamed.bin").unwrap();
    let renamed = fs.lookup_path(root, "Projects/renamed.bin").unwrap();
    assert_eq!(file, renamed);
    let directory = dir_from(&mut fs, root);
    let mut count = 0;
    fs.visit_dir(directory, &mut |e| {
        assert_eq!(e.metadata.size, 6000);
        count += 1;
        Ok(())
    })
    .unwrap();
    assert_eq!(count, 1);
}
fn dir_from(fs: &mut Vfs, root: NodeId) -> NodeId {
    fs.resolve_directory(root, "Projects").unwrap()
}

#[test]
fn properties_summary_counts_nested_content_and_rejects_stale_nodes() {
    let mut fs = filesystem();
    let folder = fs.create(NodeId::ROOT,"parent",true).unwrap();
    let nested = fs.create(folder,"nested",true).unwrap();
    let file = fs.create(nested,"data.txt",false).unwrap();
    fs.write_file(file,b"hello").unwrap();
    let before = fs.stat(file).unwrap();
    assert!(before.created > 1_700_000_000);
    assert!(before.modified >= before.created);
    assert_eq!(fs.subtree_summary(folder).unwrap(),(5,1,1));
    assert_eq!(fs.subtree_summary(file).unwrap(),(5,1,0));
    fs.delete_node(folder).unwrap();
    assert!(fs.subtree_summary(folder).is_err());
}

struct DeviceFs;
impl FileSystem for DeviceFs {
    fn root(&self) -> Inode {
        Inode::ROOT
    }
    fn stat(&self, id: Inode) -> vfs::Result<Stat> {
        if id == Inode::ROOT {
            Ok(Stat {
                name: Name::new("ignored").unwrap(),
                is_dir: true,
                size: 0,
                readonly: true,
                parent: Inode::ROOT,
                created: 0,
                accessed: 0,
                modified: 0,
            })
        } else if id
            == (Inode {
                index: 99,
                generation: 7,
            })
        {
            Ok(Stat {
                name: Name::new("info").unwrap(),
                is_dir: false,
                size: 9,
                readonly: true,
                parent: Inode::ROOT,
                created: 0,
                accessed: 0,
                modified: 0,
            })
        } else {
            Err("bad device inode")
        }
    }
    fn readdir(
        &mut self,
        id: Inode,
        visit: &mut dyn FnMut(Inode, Stat) -> vfs::Result<()>,
    ) -> vfs::Result<()> {
        if id != Inode::ROOT {
            return Err("not a directory");
        }
        let id = Inode {
            index: 99,
            generation: 7,
        };
        visit(id, self.stat(id)?)
    }
    fn read_at(&mut self, id: Inode, offset: u64, out: &mut [u8]) -> vfs::Result<usize> {
        self.stat(id)?;
        let data = b"device-v1";
        if offset >= 9 {
            return Ok(0);
        }
        let n = out.len().min(9 - offset as usize);
        out[..n].copy_from_slice(&data[offset as usize..offset as usize + n]);
        Ok(n)
    }
    fn create(&mut self, _: Inode, _: &str, _: bool) -> vfs::Result<Inode> {
        Err("read only")
    }
    fn remove(&mut self, _: Inode) -> vfs::Result<()> {
        Err("read only")
    }
    fn rename(&mut self, _: Inode, _: &str) -> vfs::Result<()> {
        Err("read only")
    }
    fn write_at(&mut self, _: Inode, _: u64, _: &[u8]) -> vfs::Result<usize> {
        Err("read only")
    }
    fn truncate(&mut self, _: Inode, _: u64) -> vfs::Result<()> {
        Err("read only")
    }
    fn replace(&mut self, _: Inode, _: &[u8]) -> vfs::Result<()> {
        Err("read only")
    }
    fn sync(&mut self) -> vfs::Result<()> {
        Ok(())
    }
}
#[test]
fn third_filesystem_dispatch_and_unmount_generation() {
    let mut fs = filesystem();
    let root = fs.mount("/dev", Box::leak(Box::new(DeviceFs))).unwrap();
    let file = fs.lookup_path(NodeId::ROOT, "/dev/info").unwrap();
    assert_eq!(fs.stat(file).unwrap().name.text(), "info");
    assert!(fs.stat(file).unwrap().readonly);
    {
        let mut fd = fs.open(file).unwrap();
        let mut b = [0; 9];
        fd.read(&mut b).unwrap();
        assert_eq!(&b, b"device-v1");
        assert!(fd.write(b"x").is_err());
    }
    assert!(fs.create(root, "no", false).is_err());
    assert!(fs.lookup_path(NodeId::ROOT,"/dev/info/..").is_err());
    assert!(fs.lookup_path(NodeId::ROOT,"/éé").is_err());
    let mut path = [0; 64];
    assert_eq!(fs.path(root, &mut path).unwrap(), "/dev");
    fs.clear_mount_pins();
    fs.unmount(root).unwrap();
    assert!(fs.stat(file).is_err());
    let new = fs.mount("/dev", Box::leak(Box::new(DeviceFs))).unwrap();
    assert_ne!(root, new);
    assert!(fs.stat(root).is_err());
    assert!(fs.mount("/", Box::leak(Box::new(DeviceFs))).is_err());
    assert!(fs.mount("/dev", Box::leak(Box::new(DeviceFs))).is_err());
}
#[test]
fn failed_fat_save_preserves_old_file_and_latches_io_error() {
    let disk = disk(11);
    let mut fs = filesystem();
    let root = fs.mount_fat32(disk, 2048, 73728, "<K000>").unwrap();
    let file = fs.create(root, "keep.txt", false).unwrap();
    fs.write_file(file, b"keep me").unwrap();
    {
        let mut images = ata::IMAGES.lock().unwrap();
        let image = images.get_mut(&11).unwrap();
        image.fail = Some(image.writes + 4);
    }
    assert!(fs.write_file(file, b"replacement").is_err());
    ata::IMAGES.lock().unwrap().get_mut(&11).unwrap().fail = None;
    assert!(fs.write_file(file, b"blocked after error").is_err());
    let mut b = [0; 7];
    fs.open(file).unwrap().read(&mut b).unwrap();
    assert_eq!(&b, b"keep me");
    let ram = fs.create(NodeId::ROOT, "still works", false).unwrap();
    fs.write_file(ram, b"ok").unwrap();
    assert_eq!(fs.stat(ram).unwrap().size, 2);
}
#[test]
fn ram_out_of_space_preserves_previous_content() {
    let mut fs = filesystem();
    let a = fs.create(NodeId::ROOT, "a", false).unwrap();
    let b = fs.create(NodeId::ROOT, "b", false).unwrap();
    fs.write_file(a, &vec![1; 4096]).unwrap();
    fs.write_file(b, b"keep").unwrap();
    assert!(fs.write_file(b, &vec![2; 65536]).is_err());
    let mut out = [0; 4];
    fs.open(b).unwrap().read(&mut out).unwrap();
    assert_eq!(&out, b"keep");
    assert_eq!(fs.stat(b).unwrap().size, 4);
}

/// Trước đây mount NTFS/Btrfs/Ext/HFS dùng tên cố định NT1/NT2 (chọn ở
/// explorer) nên phân vùng chỉ-đọc thứ ba trở lên báo "Điểm gắn kết đã tồn
/// tại" dù còn slot mount trống. Giờ VFS tự dò tên trống trong họ NT1..NT99.
#[test]
fn readonly_rescue_prefixes_number_past_taken_names() {
    let taken = ["NT1", "NT2"];
    let name = Vfs::free_numbered_prefix("NT", |p| taken.contains(&p)).unwrap();
    assert_eq!(name.text(), "NT3");
    let name = Vfs::free_numbered_prefix("HF", |_| false).unwrap();
    assert_eq!(name.text(), "HF1");
    let taken99 = |p: &str| {
        (1..=99).any(|n| {
            let mut buf = [0u8; 8];
            let s = format!("NT{}", n);
            buf[..s.len()].copy_from_slice(s.as_bytes());
            p.as_bytes() == &buf[..s.len()]
        })
    };
    assert!(Vfs::free_numbered_prefix("NT", taken99).is_err());
}

/// FAT32 giữ nguyên ngữ nghĩa mã ổ: trùng mã (kể cả khác hoa/thường) với một
/// phân vùng khác vẫn phải báo lỗi — mã là định danh người dùng nhìn thấy.
#[test]
fn fat32_mount_keeps_exact_prefix_collision_error() {
    let (disk, other) = (disk(10), disk(11));
    let mut fs = filesystem();
    fs.mount_fat32(disk, 2048, 73728, "<A1>").unwrap();
    // Trùng mã (khác hoa/thường) trên phân vùng khác → vẫn lỗi như trước.
    assert!(fs.mount_fat32(other, 2048, 73728, "<a1>").is_err());
    let second = fs.mount_fat32(other, 2048, 73728, "<B2>").unwrap();
    assert_eq!(fs.mounted_root("<B2>"), Some(second));
}
