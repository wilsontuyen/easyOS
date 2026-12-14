//! Filesystem-neutral namespace, generation-checked node handles and file I/O.
use crate::{ahci::DiskSource as Disk, fat32_fs::Fat32Fs, ntfs::NtfsFs, ramfs::RamFs};
pub type Result<T> = core::result::Result<T, &'static str>;
pub const NAME_CAPACITY: usize = 32;
pub const MAX_DIRECTORY_ENTRIES: usize = 64;
pub const PATH_CAPACITY: usize = MAX_DIRECTORY_ENTRIES * (NAME_CAPACITY + 1);
const MOUNTS: usize = 9;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Name {
    bytes: [u8; NAME_CAPACITY],
    len: usize,
}
impl Name {
    pub const EMPTY: Self = Self {
        bytes: [0; NAME_CAPACITY],
        len: 0,
    };
    pub fn new(value: &str) -> Result<Self> {
        if value.len() > NAME_CAPACITY {
            return Err("Tên vượt giới hạn 32 byte.");
        }
        let mut name = Self::EMPTY;
        name.bytes[..value.len()].copy_from_slice(value.as_bytes());
        name.len = value.len();
        Ok(name)
    }
    pub fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("?")
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inode {
    pub index: usize,
    pub generation: u64,
}
impl Inode {
    pub const ROOT: Self = Self {
        index: 0,
        generation: 1,
    };
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NodeId {
    mount: usize,
    mount_generation: u64,
    inode: Inode,
}
impl NodeId {
    pub const ROOT: Self = Self {
        mount: 0,
        mount_generation: 1,
        inode: Inode::ROOT,
    };
}
impl core::fmt::Display for NodeId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(
            f,
            "{}:{}:{}",
            self.mount, self.inode.index, self.inode.generation
        )
    }
}
#[derive(Clone, Copy, Debug)]
pub struct Stat {
    pub name: Name,
    pub is_dir: bool,
    pub size: u64,
    pub readonly: bool,
    pub parent: Inode,
    pub created: u64,
    pub accessed: u64,
    pub modified: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct Metadata {
    pub name: Name,
    pub is_dir: bool,
    pub size: u64,
    pub readonly: bool,
    pub created: u64,
    pub accessed: u64,
    pub modified: u64,
}
#[derive(Clone, Copy, Debug)]
pub struct DirEntry {
    pub id: NodeId,
    pub metadata: Metadata,
}

/// Backend-local inodes never escape VFS without their mount and generation.
pub trait FileSystem {
    fn root(&self) -> Inode;
    fn stat(&self, inode: Inode) -> Result<Stat>;
    fn readdir(
        &mut self,
        directory: Inode,
        visit: &mut dyn FnMut(Inode, Stat) -> Result<()>,
    ) -> Result<()>;
    fn create(&mut self, parent: Inode, name: &str, directory: bool) -> Result<Inode>;
    fn remove(&mut self, inode: Inode) -> Result<()>;
    fn rename(&mut self, inode: Inode, name: &str) -> Result<()>;
    fn read_at(&mut self, inode: Inode, offset: u64, output: &mut [u8]) -> Result<usize>;
    fn write_at(&mut self, inode: Inode, offset: u64, data: &[u8]) -> Result<usize>;
    fn truncate(&mut self, inode: Inode, size: u64) -> Result<()>;
    fn replace(&mut self, inode: Inode, data: &[u8]) -> Result<()>;
    fn sync(&mut self) -> Result<()>;
    fn lookup(&mut self, parent: Inode, name: &str) -> Result<Inode> {
        let mut found = None;
        self.readdir(parent, &mut |id, meta| {
            if meta.name.text().eq_ignore_ascii_case(name) {
                found = Some(id);
            }
            Ok(())
        })?;
        found.ok_or("Không tìm thấy tệp hoặc thư mục.")
    }
}
pub trait File {
    fn read(&mut self, output: &mut [u8]) -> Result<usize>;
    fn write(&mut self, data: &[u8]) -> Result<usize>;
    fn seek(&mut self, offset: u64) -> Result<()>;
    fn position(&self) -> u64;
    fn set_len(&mut self, size: u64) -> Result<()>;
    fn replace(&mut self, data: &[u8]) -> Result<()>;
    fn sync(&mut self) -> Result<()>;
}
/// A borrowed backend and cursor; no descriptor slot or lock is acquired.
/// Ending its scope releases the mutable borrow. No custom `Drop`/close is needed;
/// callers use `sync` explicitly when they need fallible write completion.
pub struct OpenFile<'a> {
    backend: &'a mut dyn FileSystem,
    inode: Inode,
    position: u64,
}
impl File for OpenFile<'_> {
    fn read(&mut self, out: &mut [u8]) -> Result<usize> {
        let n = self.backend.read_at(self.inode, self.position, out)?;
        self.position += n as u64;
        Ok(n)
    }
    fn write(&mut self, data: &[u8]) -> Result<usize> {
        let n = self.backend.write_at(self.inode, self.position, data)?;
        self.position += n as u64;
        Ok(n)
    }
    fn seek(&mut self, offset: u64) -> Result<()> {
        self.position = offset;
        Ok(())
    }
    fn position(&self) -> u64 {
        self.position
    }
    fn set_len(&mut self, size: u64) -> Result<()> {
        self.backend.truncate(self.inode, size)
    }
    fn replace(&mut self, data: &[u8]) -> Result<()> {
        self.backend.replace(self.inode, data)?;
        self.position = data.len() as u64;
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        self.backend.sync()
    }
}
#[derive(Clone, Copy)]
struct Mount {
    active: bool,
    generation: u64,
    prefix: Name,
    pinned: bool,
    key: Option<(Disk, u64)>,
    ntfs: bool,
    btrfs: bool,
    ext: bool,
    hfs: bool,
}
impl Mount {
    const EMPTY: Self = Self {
        active: false,
        generation: 0,
        prefix: Name::EMPTY,
        pinned: false,
        key: None,
        ntfs: false,
        btrfs: false,
        ext: false,
        hfs: false,
    };
}

pub struct Vfs {
    ram: RamFs,
    fat: [Fat32Fs; MOUNTS - 1],
    ntfs: [NtfsFs; MOUNTS - 1],
    btrfs: [crate::btrfs::BtrfsFs; MOUNTS - 1],
    ext: [crate::ext::ExtFs; MOUNTS - 1],
    hfs: [crate::hfs::HfsFs; MOUNTS - 1],
    external: [Option<&'static mut dyn FileSystem>; MOUNTS - 1],
    mounts: [Mount; MOUNTS],
    tree_gen: u64,
    pub last_error: Option<&'static str>,
}
impl Vfs {
    pub const fn empty() -> Self {
        Self {
            ram: RamFs::empty(),
            fat: [const { Fat32Fs::empty() }; MOUNTS - 1],
            btrfs: [const { crate::btrfs::BtrfsFs::empty() }; MOUNTS - 1],
            ext: [const { crate::ext::ExtFs::empty() }; MOUNTS - 1],
            hfs: [const { crate::hfs::HfsFs::empty() }; MOUNTS - 1],
            ntfs: [const { NtfsFs::empty() }; MOUNTS - 1],
            external: [const { None }; MOUNTS - 1],
            mounts: [Mount::EMPTY; MOUNTS],
            tree_gen: 1,
            last_error: None,
        }
    }
    pub fn tree_generation(&self) -> u64 {
        self.tree_gen
    }
    pub fn mounted_by_key(&self, disk: impl Into<Disk>, start: u64) -> Option<NodeId> {
        let disk = disk.into();
        let slot = self
            .mounts
            .iter()
            .position(|m| m.active && m.key == Some((disk, start)))?;
        Some(self.id(slot, self.backend(slot).ok()?.root()))
    }
    pub fn mount_key(&self, node: NodeId) -> Option<(Disk, u64)> {
        let slot = self.validate(node).ok()?;
        self.mounts[slot].key
    }
    pub fn initialize(&mut self) {
        self.ram.initialize();
        self.mounts[0] = Mount {
            active: true,
            generation: 1,
            prefix: Name::new("/Root").unwrap(),
            pinned: true,
            key: None,
            ntfs: false,
            btrfs: false,
            ext: false,
            hfs: false,
        };
    }
    pub fn root(&self) -> NodeId {
        NodeId::ROOT
    }
    pub fn mount_roots(&self, output: &mut [NodeId]) -> usize {
        let mut count = 0;
        for (index, mount) in self.mounts.iter().enumerate() {
            if mount.active && count < output.len() {
                if let Ok(backend) = self.backend(index) {
                    output[count] = self.id(index, backend.root()); count += 1;
                }
            }
        }
        count
    }
    pub fn mounted_root(&self, prefix: &str) -> Option<NodeId> {
        let slot = self
            .mounts
            .iter()
            .position(|m| m.active && m.prefix.text().eq_ignore_ascii_case(prefix))?;
        Some(self.id(slot, self.backend(slot).ok()?.root()))
    }
    /// Tên gắn kết trống trong họ `base` (NT1, NT2, ... NT99) cho các ổ
    /// chỉ-đọc: mount NTFS/Btrfs/Ext/HFS không bao giờ được gỡ trong phiên,
    /// nên tên cố định (NT1/NT2) khiến phân vùng thứ ba trở lên báo
    /// "Điểm gắn kết đã tồn tại" dù còn slot trống. Trả về lỗi khi 99 tên
    /// đầu đều bị chiếm.
    pub(crate) fn free_numbered_prefix(
        base: &str,
        taken: impl Fn(&str) -> bool,
    ) -> Result<Name> {
        for n in 1..=99u32 {
            let mut buf = [0u8; 16];
            buf[..base.len()].copy_from_slice(base.as_bytes());
            let digits = {
                let mut len = base.len();
                let mut value = n;
                let start = len;
                while value > 0 {
                    buf[len] = b'0' + (value % 10) as u8;
                    len += 1;
                    value /= 10;
                }
                buf[start..len].reverse();
                len
            };
            let text = core::str::from_utf8(&buf[..digits]).unwrap_or(base);
            if !taken(text) {
                return Name::new(text);
            }
        }
        Err("Điểm gắn kết đã tồn tại.")
    }
    /// Kiểm tra `prefix` có phải điểm gắn kết đang hoạt động không.
    fn prefix_taken(&self, prefix: &str) -> bool {
        self.mounts
            .iter()
            .any(|m| m.active && m.prefix.text().eq_ignore_ascii_case(prefix))
    }
    fn validate(&self, node: NodeId) -> Result<usize> {
        let mount = self
            .mounts
            .get(node.mount)
            .ok_or("Handle VFS không hợp lệ.")?;
        if !mount.active || mount.generation != node.mount_generation {
            return Err("Ổ đĩa đã được ngắt gắn kết hoặc thay thế.");
        }
        Ok(node.mount)
    }
    fn backend(&self, mount: usize) -> Result<&dyn FileSystem> {
        if !self.mounts[mount].active {
            return Err("Ổ đĩa chưa gắn kết.");
        }
        if mount == 0 {
            Ok(&self.ram)
        } else if self.mounts[mount].ntfs {
            Ok(&self.ntfs[mount - 1])
        } else if self.mounts[mount].btrfs {
            Ok(&self.btrfs[mount - 1])
        } else if self.mounts[mount].ext {
            Ok(&self.ext[mount - 1])
        } else if self.mounts[mount].hfs {
            Ok(&self.hfs[mount - 1])
        } else if let Some(fs) = self.external[mount - 1].as_ref() {
            Ok(&**fs)
        } else {
            Ok(&self.fat[mount - 1])
        }
    }
    fn backend_mut(&mut self, mount: usize) -> Result<&mut dyn FileSystem> {
        if !self.mounts[mount].active {
            return Err("Ổ đĩa chưa gắn kết.");
        }
        if mount == 0 {
            Ok(&mut self.ram)
        } else if self.mounts[mount].ntfs {
            Ok(&mut self.ntfs[mount - 1])
        } else if self.mounts[mount].btrfs {
            Ok(&mut self.btrfs[mount - 1])
        } else if self.mounts[mount].ext {
            Ok(&mut self.ext[mount - 1])
        } else if self.mounts[mount].hfs {
            Ok(&mut self.hfs[mount - 1])
        } else if let Some(ref mut fs) = self.external[mount - 1] {
            Ok(&mut **fs)
        } else {
            Ok(&mut self.fat[mount - 1])
        }
    }
    fn id(&self, mount: usize, inode: Inode) -> NodeId {
        NodeId {
            mount,
            mount_generation: self.mounts[mount].generation,
            inode,
        }
    }
    pub fn stat(&self, node: NodeId) -> Result<Metadata> {
        let mount = self.validate(node)?;
        let stat = self.backend(mount)?.stat(node.inode)?;
        let name = if node.inode == self.backend(mount)?.root() {
            Name::new(self.mounts[mount].prefix.text().trim_start_matches('/'))?
        } else {
            stat.name
        };
        Ok(Metadata {
            name,
            is_dir: stat.is_dir,
            size: stat.size,
            readonly: stat.readonly,
            created: stat.created,
            accessed: stat.accessed,
            modified: stat.modified,
        })
    }
    pub fn parent(&self, node: NodeId) -> Result<NodeId> {
        let m = self.validate(node)?;
        Ok(self.id(m, self.backend(m)?.stat(node.inode)?.parent))
    }
    pub fn is_root(&self, node: NodeId) -> bool {
        self.validate(node).is_ok()
            && self
                .backend(node.mount)
                .is_ok_and(|fs| fs.root() == node.inode)
    }
    pub fn readdir(&mut self, node: NodeId, output: &mut [NodeId]) -> Result<usize> {
        let mut count = 0;
        self.visit_dir(node, &mut |entry| {
            if count >= output.len() {
                return Err("Thư mục vượt dung lượng danh sách hiện tại.");
            }
            output[count] = entry.id;
            count += 1;
            Ok(())
        })?;
        Ok(count)
    }
    pub fn visit_dir(
        &mut self,
        node: NodeId,
        visit: &mut dyn FnMut(DirEntry) -> Result<()>,
    ) -> Result<()> {
        let mount = self.validate(node)?;
        let generation = self.mounts[mount].generation;
        self.backend_mut(mount)?
            .readdir(node.inode, &mut |inode, stat| {
                visit(DirEntry {
                    id: NodeId {
                        mount,
                        mount_generation: generation,
                        inode,
                    },
                    metadata: Metadata {
                        name: stat.name,
                        is_dir: stat.is_dir,
                        size: stat.size,
                        readonly: stat.readonly,
                        created: stat.created,
                        accessed: stat.accessed,
                        modified: stat.modified,
                    },
                })
            })
    }
    pub fn load_directory(&mut self, node: NodeId) -> Result<()> {
        let m = self.validate(node)?;
        self.backend_mut(m)?.readdir(node.inode, &mut |_, _| Ok(()))
    }

    /// Bounded traversal for Properties; errors never turn into a misleading zero size.
    pub fn subtree_summary(&mut self, node: NodeId) -> Result<(u64, usize, usize)> {
        let meta = self.stat(node)?;
        if !meta.is_dir { return Ok((meta.size, 1, 0)); }
        let mut queue = [NodeId::ROOT; MAX_DIRECTORY_ENTRIES];
        let mut children = [NodeId::ROOT; MAX_DIRECTORY_ENTRIES];
        queue[0] = node;
        let (mut at, mut end, mut bytes, mut files, mut folders) = (0, 1, 0u64, 0, 0);
        while at < end {
            let count = self.readdir(queue[at], &mut children)?;
            at += 1;
            for &child in &children[..count] {
                let m = self.stat(child)?;
                if m.is_dir {
                    if queue[..end].contains(&child) { return Err("Thư mục có vòng lặp."); }
                    if end == queue.len() { return Err("Quá nhiều thư mục để thống kê."); }
                    queue[end] = child;
                    end += 1;
                    folders += 1;
                } else {
                    bytes = bytes.checked_add(m.size).ok_or("Dung lượng bị tràn.")?;
                    files += 1;
                }
            }
        }
        Ok((bytes, files, folders))
    }
    pub fn open(&mut self, node: NodeId) -> Result<OpenFile<'_>> {
        let m = self.validate(node)?;
        if self.backend(m)?.stat(node.inode)?.is_dir {
            return Err("Không thể mở thư mục như tệp.");
        }
        Ok(OpenFile {
            backend: self.backend_mut(m)?,
            inode: node.inode,
            position: 0,
        })
    }
    pub fn create(&mut self, parent: NodeId, name: &str, directory: bool) -> Result<NodeId> {
        let m = self.validate(parent)?;
        let inode = self.backend_mut(m)?.create(parent.inode, name, directory)?;
        self.tree_gen = self.tree_gen.wrapping_add(1);
        crate::serial_println!(
            "[FS] created {} name={} parent={} persistent={}",
            if directory { "folder" } else { "file" },
            name,
            parent,
            m != 0
        );
        Ok(self.id(m, inode))
    }
    pub fn create_folder(&mut self, parent: NodeId, name: &str) -> Option<NodeId> {
        let result = self.create(parent, name, true);
        self.last_error = result.as_ref().err().copied();
        result.ok()
    }
    pub fn create_file(&mut self, parent: NodeId, name: &str, content: &[u8]) -> Option<NodeId> {
        let result = (|| {
            let node = self.create(parent, name, false)?;
            if !content.is_empty() {
                self.write_file(node, content)?;
            }
            Ok(node)
        })();
        self.last_error = result.as_ref().err().copied();
        result.ok()
    }
    pub fn write_file(&mut self, node: NodeId, data: &[u8]) -> Result<()> {
        let mut file = self.open(node)?;
        file.replace(data)?;
        file.sync()?;
        // Kích thước file là một phần của danh sách thư mục — bump generation
        // để các bộ đệm liệt kê (tree sidebar, listing của Explorer) đọc lại.
        self.tree_gen = self.tree_gen.wrapping_add(1);
        let meta = self.stat(node)?;
        crate::serial_println!(
            "[FS] saved name={} bytes={} persistent={}",
            meta.name.text(),
            data.len(),
            node.mount != 0
        );
        Ok(())
    }
    pub fn rename_node(&mut self, node: NodeId, name: &str) -> Result<()> {
        let m = self.validate(node)?;
        self.backend_mut(m)?.rename(node.inode, name)?;
        self.tree_gen = self.tree_gen.wrapping_add(1);
        crate::serial_println!("[FS] renamed name={} persistent={}", name, m != 0);
        Ok(())
    }
    pub fn delete_node(&mut self, node: NodeId) -> Result<()> {
        let m = self.validate(node)?;
        self.backend_mut(m)?.remove(node.inode)?;
        self.tree_gen = self.tree_gen.wrapping_add(1);
        Ok(())
    }
    pub fn clear_mount_pins(&mut self) {
        for m in &mut self.mounts[1..] {
            m.pinned = false;
        }
    }
    pub fn pin_node(&mut self, node: NodeId) {
        if self.validate(node).is_ok() {
            self.mounts[node.mount].pinned = true;
        }
    }
    fn available_mount(&mut self) -> Result<usize> {
        let slot = (1..MOUNTS)
            .find(|&i| !self.mounts[i].active)
            .or_else(|| (1..MOUNTS).find(|&i| !self.mounts[i].pinned))
            .ok_or("Hãy đóng bớt cửa sổ trước khi gắn kết ổ mới.")?;
        if self.mounts[slot].active {
            self.backend_mut(slot)?.sync()?;
        }
        self.mounts[slot].active = false;
        self.external[slot - 1] = None;
        self.tree_gen = self.tree_gen.wrapping_add(1);
        Ok(slot)
    }
    fn publish_mount(
        &mut self,
        slot: usize,
        prefix: &str,
        key: Option<(Disk, u64)>,
        ntfs: bool,
        btrfs: bool,
        ext: bool,
        hfs: bool,
    ) -> Result<NodeId> {
        let generation = self.mounts[slot].generation.wrapping_add(1).max(1);
        self.mounts[slot] = Mount {
            active: true,
            generation,
            prefix: Name::new(prefix)?,
            pinned: true,
            key,
            ntfs,
            btrfs,
            ext,
            hfs,
        };
        self.tree_gen = self.tree_gen.wrapping_add(1);
        Ok(self.id(slot, self.backend(slot)?.root()))
    }
    pub fn mount(&mut self, prefix: &str, backend: &'static mut dyn FileSystem) -> Result<NodeId> {
        if prefix == "/" {
            return Err("RAMFS đã gắn kết tại /.");
        }
        if prefix.is_empty() || !backend.stat(backend.root())?.is_dir {
            return Err("Điểm gắn kết hoặc thư mục gốc của hệ thống tệp không hợp lệ.");
        }
        Name::new(prefix)?;
        if self
            .mounts
            .iter()
            .any(|m| m.active && m.prefix.text().eq_ignore_ascii_case(prefix))
        {
            return Err("Điểm gắn kết đã tồn tại.");
        }
        let slot = self.available_mount()?;
        self.external[slot - 1] = Some(backend);
        self.publish_mount(slot, prefix, None, false, false, false, false)
    }
    pub fn mount_fat32(
        &mut self,
        disk: impl Into<Disk>,
        start: u64,
        sectors: u64,
        prefix: &str,
    ) -> Result<NodeId> {
        let disk = disk.into();
        if let Some(slot) = self
            .mounts
            .iter()
            .position(|m| m.active && m.key == Some((disk, start)))
        {
            self.mounts[slot].pinned = true;
            return Ok(self.id(slot, self.backend(slot)?.root()));
        }
        Name::new(prefix)?;
        if self
            .mounts
            .iter()
            .any(|m| m.active && m.prefix.text().eq_ignore_ascii_case(prefix))
        {
            return Err("Điểm gắn kết đã tồn tại.");
        }
        let slot = self.available_mount()?;
        self.fat[slot - 1].mount(disk, start, sectors)?;
        let root = self.publish_mount(slot, prefix, Some((disk, start)), false, false, false, false)?;
        if let Err(err) = self.load_directory(root) {
            self.mounts[slot].active = false;
            return Err(err);
        }
        crate::serial_println!(
            "[FAT32] mounted disk={} start={} root={}",
            disk.index(),
            start,
            root
        );
        Ok(root)
    }
    /// Gắn một phân vùng NTFS ở chế độ chỉ-đọc (đĩa cứu hộ). Không tải sẵn
    /// thư mục gốc: thư mục lớn (>64 mục) chỉ báo lỗi khi người dùng mở.
    pub fn mount_ntfs(
        &mut self,
        disk: impl Into<Disk>,
        start: u64,
        sectors: u64,
        prefix: &str,
    ) -> Result<NodeId> {
        let disk = disk.into();
        if let Some(slot) = self
            .mounts
            .iter()
            .position(|m| m.active && m.key == Some((disk, start)))
        {
            self.mounts[slot].pinned = true;
            return Ok(self.id(slot, self.backend(slot)?.root()));
        }
        let prefix = Self::free_numbered_prefix(prefix, |p| self.prefix_taken(p))?;
        let slot = self.available_mount()?;
        self.ntfs[slot - 1].mount(disk, start, sectors)?;
        let root = self.publish_mount(
            slot,
            prefix.text(),
            Some((disk, start)),
            true,
            false,
            false,
            false,
        )?;
        crate::serial_println!(
            "[NTFS] mounted disk={} start={} root={}",
            disk.index(),
            start,
            root
        );
        Ok(root)
    }
    /// Gắn một LV Btrfs ở chế độ chỉ-đọc (đĩa cứu hộ Synology).
    pub fn mount_btrfs(
        &mut self,
        disk: impl Into<Disk>,
        start: u64,
        sectors: u64,
        prefix: &str,
    ) -> Result<NodeId> {
        let disk = disk.into();
        if let Some(slot) = self
            .mounts
            .iter()
            .position(|m| m.active && m.key == Some((disk, start)))
        {
            self.mounts[slot].pinned = true;
            return Ok(self.id(slot, self.backend(slot)?.root()));
        }
        let prefix = Self::free_numbered_prefix(prefix, |p| self.prefix_taken(p))?;
        let slot = self.available_mount()?;
        self.btrfs[slot - 1].mount(disk, start, sectors)?;
        let root = self.publish_mount(
            slot,
            prefix.text(),
            Some((disk, start)),
            false,
            true,
            false,
            false,
        )?;
        crate::serial_println!(
            "[BTRFS] mounted disk={} start={} root={}",
            disk.index(),
            start,
            root
        );
        Ok(root)
    }
    /// Gắn một phân vùng ext2/3/4 ở chế độ chỉ-đọc (đĩa cứu hộ Linux).
    pub fn mount_ext(
        &mut self,
        disk: impl Into<Disk>,
        start: u64,
        sectors: u64,
        prefix: &str,
    ) -> Result<NodeId> {
        let disk = disk.into();
        if let Some(slot) = self
            .mounts
            .iter()
            .position(|m| m.active && m.key == Some((disk, start)))
        {
            self.mounts[slot].pinned = true;
            return Ok(self.id(slot, self.backend(slot)?.root()));
        }
        let prefix = Self::free_numbered_prefix(prefix, |p| self.prefix_taken(p))?;
        let slot = self.available_mount()?;
        self.ext[slot - 1].mount(disk, start, sectors)?;
        let root = self.publish_mount(
            slot,
            prefix.text(),
            Some((disk, start)),
            false,
            false,
            true,
            false,
        )?;
        crate::serial_println!(
            "[EXT] mounted disk={} start={} root={}",
            disk.index(),
            start,
            root
        );
        Ok(root)
    }
    /// Gắn một phân vùng HFS+/HFSX ở chế độ chỉ-đọc (đĩa cứu hộ Mac).
    pub fn mount_hfs(
        &mut self,
        disk: impl Into<Disk>,
        start: u64,
        sectors: u64,
        prefix: &str,
    ) -> Result<NodeId> {
        let disk = disk.into();
        if let Some(slot) = self
            .mounts
            .iter()
            .position(|m| m.active && m.key == Some((disk, start)))
        {
            self.mounts[slot].pinned = true;
            return Ok(self.id(slot, self.backend(slot)?.root()));
        }
        let prefix = Self::free_numbered_prefix(prefix, |p| self.prefix_taken(p))?;
        let slot = self.available_mount()?;
        self.hfs[slot - 1].mount(disk, start, sectors)?;
        let root = self.publish_mount(
            slot,
            prefix.text(),
            Some((disk, start)),
            false,
            false,
            false,
            true,
        )?;
        crate::serial_println!(
            "[HFS+] mounted disk={} start={} root={}",
            disk.index(),
            start,
            root
        );
        Ok(root)
    }
    pub fn unmount(&mut self, root: NodeId) -> Result<()> {
        let m = self.validate(root)?;
        if m == 0 || self.mounts[m].pinned {
            return Err("Điểm gắn kết đang được sử dụng.");
        }
        self.backend_mut(m)?.sync()?;
        self.mounts[m].active = false;
        self.external[m - 1] = None;
        self.tree_gen = self.tree_gen.wrapping_add(1);
        Ok(())
    }
    pub fn resolve_directory(&mut self, mut directory: NodeId, path: &str) -> Result<NodeId> {
        for part in path.split('/').filter(|p| !p.is_empty()) {
            if !self.stat(directory)?.is_dir {
                return Err("Thành phần đường dẫn không phải thư mục.");
            }
            if part == "." {
                continue;
            }
            if part == ".." {
                directory = self.parent(directory)?;
                continue;
            }
            let m = self.validate(directory)?;
            let inode = self.backend_mut(m)?.lookup(directory.inode, part)?;
            directory = self.id(m, inode);
            if !self.stat(directory)?.is_dir {
                return Err("Đường dẫn trỏ đến tệp, không phải thư mục.");
            }
        }
        self.load_directory(directory)?;
        Ok(directory)
    }
    pub fn lookup_path(&mut self, current: NodeId, path: &str) -> Result<NodeId> {
        let absolute = path.starts_with('/') || path.starts_with('<');
        let mut root = current;
        let mut tail = path;
        if absolute {
            let mut best = None;
            for (index, mount) in self.mounts.iter().enumerate().filter(|(_, m)| m.active) {
                let prefix = mount.prefix.text();
                if path
                    .get(..prefix.len())
                    .is_some_and(|value| value.eq_ignore_ascii_case(prefix))
                    && (path.len() == prefix.len() || path.as_bytes()[prefix.len()] == b'/')
                    && best.is_none_or(|(_, length)| prefix.len() > length)
                {
                    best = Some((index, prefix.len()));
                }
            }
            if let Some((mount, length)) = best {
                root = self.id(mount, self.backend(mount)?.root());
                tail = &path[length..];
            } else if path.starts_with('/') {
                root = NodeId::ROOT;
                tail = &path[1..];
            } else {
                return Err("Điểm gắn kết trong đường dẫn không tồn tại.");
            }
        }
        self.pin_node(root);
        for component in tail.split('/').filter(|s| !s.is_empty()) {
            if !self.stat(root)?.is_dir {
                return Err("Thành phần đường dẫn không phải thư mục.");
            }
            if component == "." {
                continue;
            }
            if component == ".." {
                root = self.parent(root)?;
                continue;
            }
            let mount = self.validate(root)?;
            let inode = self.backend_mut(mount)?.lookup(root.inode, component)?;
            root = self.id(mount, inode);
        }
        self.stat(root)?;
        Ok(root)
    }
    pub fn path<'a>(&self, mut node: NodeId, output: &'a mut [u8]) -> Result<&'a str> {
        let mut parts = [Name::EMPTY; MAX_DIRECTORY_ENTRIES];
        let mut count = 0;
        loop {
            if count == parts.len() {
                return Err("Đường dẫn quá sâu hoặc bị lặp.");
            }
            let metadata = self.stat(node)?;
            if !metadata.is_dir {
                return Err("Đường dẫn không phải thư mục.");
            }
            if self.is_root(node) {
                parts[count] = self.mounts[node.mount].prefix;
                count += 1;
                break;
            }
            parts[count] = metadata.name;
            count += 1;
            node = self.parent(node)?;
        }
        let mut used = 0;
        for part in parts[..count].iter().rev() {
            let text = part.text();
            let separator = usize::from(used > 0);
            if used + separator + text.len() > output.len() {
                return Err("Đường dẫn vượt dung lượng bộ đệm.");
            }
            if separator > 0 {
                output[used] = b'/';
                used += 1;
            }
            output[used..used + text.len()].copy_from_slice(text.as_bytes());
            used += text.len();
        }
        core::str::from_utf8(&output[..used]).map_err(|_| "Đường dẫn UTF-8 không hợp lệ.")
    }
    pub fn cached_objects(&self) -> usize {
        self.ram.used_nodes()
    }

    /// Liệt kê các `NodeId` thư mục gốc của mọi điểm gắn kết đang hoạt động
    /// (RAMFS ở slot 0 và các phân vùng FAT32/NTFS/EXT/BTRFS/HFS đã mount).
    pub fn active_mount_roots(&self, out: &mut [NodeId]) -> usize {
        let mut count = 0;
        for (slot, mount) in self.mounts.iter().enumerate() {
            if !mount.active {
                continue;
            }
            if let Ok(backend) = self.backend(slot) {
                if count < out.len() {
                    out[count] = self.id(slot, backend.root());
                    count += 1;
                }
            }
        }
        count
    }
}
