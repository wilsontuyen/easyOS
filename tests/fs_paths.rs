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
mod ahci { pub type DiskSource = crate::ata::Disk; }
mod ata {
    use crate::block::{BlockDevice, Sector};
    #[derive(Clone, Copy, PartialEq)]
    pub struct Disk {
        pub index: u8,
        pub sectors: u64,
        pub model: [u8; 40],
        pub serial: [u8; 20],
    }
    impl Disk { pub fn index(&self) -> u8 { self.index } }
    impl BlockDevice for Disk {
        fn sectors(&self) -> u64 {
            self.sectors
        }
        fn read(&mut self, _: u64, _: &mut Sector) -> Result<(), &'static str> {
            Err("unexpected disk read")
        }
        fn write(&mut self, _: u64, _: &Sector) -> Result<(), &'static str> {
            Err("unexpected disk write")
        }
        fn flush(&mut self) -> Result<(), &'static str> {
            Err("unexpected disk flush")
        }
    }
}
fn filesystem(code: &str) -> (Box<vfs::Vfs>, vfs::NodeId) {
    let mut fs = Box::new(vfs::Vfs::empty());
    fs.initialize();
    let backend = Box::leak(Box::new(ramfs::RamFs::empty()));
    backend.initialize();
    let root = fs.mount(code, backend).unwrap();
    (fs, root)
}
#[test]
fn canonical_nested_path_and_resolution() {
    let (mut fs, root) = filesystem("<A1>");
    let projects = fs.create(root, "Projects", true).unwrap();
    let rust = fs.create(projects, "RustOS", true).unwrap();
    let mut out = [0; vfs::PATH_CAPACITY];
    assert_eq!(fs.path(rust, &mut out).unwrap(), "<A1>/Projects/RustOS");
    assert_eq!(
        fs.resolve_directory(root, "projects/rustos/.").unwrap(),
        rust
    );
    assert_eq!(fs.resolve_directory(rust, "../..").unwrap(), root);
    assert_eq!(fs.resolve_directory(root, "../../").unwrap(), root);
    let file = fs.create(rust, "file.txt", false).unwrap();
    assert!(fs
        .resolve_directory(root, "Projects/RustOS/file.txt")
        .is_err());
    assert!(fs.path(file, &mut out).is_err());
    assert!(fs.resolve_directory(root, "Projects/missing").is_err());
}
#[test]
fn long_paths_never_silently_truncate() {
    let (mut fs, root) = filesystem("<A1>");
    let mut current = root;
    for n in 0..25 {
        current = fs
            .create(current, &format!("directory_number_{n:02}"), true)
            .unwrap();
    }
    let mut full = [0; vfs::PATH_CAPACITY];
    let canonical = fs.path(current, &mut full).unwrap();
    assert!(canonical.len() > 256);
    assert!(canonical.ends_with("directory_number_24"));
    let mut small = [0; 256];
    assert!(fs.path(current, &mut small).is_err());
    fs.delete_node(current).unwrap();
    assert!(fs.path(current, &mut full).is_err());
}
#[test]
fn custom_zero_padding_spaces_and_root_alias_are_preserved() {
    let (mut fs, root) = filesystem("<K000>");
    let folder = fs.create(root, "My Projects", true).unwrap();
    let mut out = [0; vfs::PATH_CAPACITY];
    assert_eq!(fs.path(folder, &mut out).unwrap(), "<K000>/My Projects");
    assert_eq!(
        fs.lookup_path(vfs::NodeId::ROOT, "<k000>/my projects")
            .unwrap(),
        folder
    );
    let ram = fs.create(vfs::NodeId::ROOT, "Documents", true).unwrap();
    assert_eq!(fs.lookup_path(root, "/Documents").unwrap(), ram);
    assert_eq!(fs.lookup_path(root, "/root/documents").unwrap(), ram);
    assert_eq!(fs.path(ram, &mut out).unwrap(), "/Root/Documents");
}
