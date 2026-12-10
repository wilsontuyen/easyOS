//! FAT32 adapter implementing the same interface as RAMFS and future filesystems.
use crate::{
    ahci::DiskSource as Disk,
    block::{BlockDevice, Sector},
    fat32::{Entry, Volume},
    vfs::{FileSystem, Inode, Name, Result, Stat},
};
const CACHE: usize = 64;
#[derive(Clone, Copy)]
struct Slot {
    entry: Option<Entry>,
    generation: u64,
    loaded: bool,
}
impl Slot {
    const EMPTY: Self = Self {
        entry: None,
        generation: 0,
        loaded: false,
    };
}
struct Guard {
    disk: Disk,
    failed: bool,
}
impl BlockDevice for Guard {
    fn sectors(&self) -> u64 {
        self.disk.sectors()
    }
    fn read(&mut self, lba: u64, b: &mut Sector) -> Result<()> {
        let r = self.disk.read(lba, b);
        self.failed |= r.is_err();
        r
    }
    fn write(&mut self, lba: u64, b: &Sector) -> Result<()> {
        let r = self.disk.write(lba, b);
        self.failed |= r.is_err();
        r
    }
    fn flush(&mut self) -> Result<()> {
        let r = self.disk.flush();
        self.failed |= r.is_err();
        r
    }
}
pub struct Fat32Fs {
    disk: Option<Disk>,
    volume: Option<Volume>,
    slots: [Slot; CACHE],
    root_loaded: bool,
    writable: bool,
}
impl Fat32Fs {
    pub const fn empty() -> Self {
        Self {
            disk: None,
            volume: None,
            slots: [Slot::EMPTY; CACHE],
            root_loaded: false,
            writable: false,
        }
    }
    pub fn mount(&mut self, mut disk: Disk, start: u64, sectors: u64) -> Result<()> {
        let volume = Volume::mount(&mut disk, start, sectors)?;
        self.disk = Some(disk);
        self.volume = Some(volume);
        self.slots.fill(Slot::EMPTY);
        self.root_loaded = false;
        self.writable = true;
        Ok(())
    }
    fn get(&self, inode: Inode) -> Result<Entry> {
        let slot = self
            .slots
            .get(inode.index)
            .ok_or("Inode FAT32 không hợp lệ.")?;
        if slot.generation != inode.generation {
            return Err("Tệp đã bị xóa hoặc thay thế.");
        }
        slot.entry.ok_or("Inode FAT32 không còn tồn tại.")
    }
    fn cluster(&self, inode: Inode) -> Result<u32> {
        if inode == Inode::ROOT {
            return self.volume.map(|v| v.root).ok_or("FAT32 chưa gắn kết.");
        }
        let entry = self.get(inode)?;
        if !entry.directory {
            return Err("Không phải thư mục FAT32.");
        }
        Ok(entry.cluster)
    }
    fn io<T>(
        &mut self,
        write: bool,
        operation: impl FnOnce(Volume, &mut Guard) -> Result<T>,
    ) -> Result<T> {
        if write && !self.writable {
            return Err("Ổ đĩa đã gặp lỗi I/O. Hãy khởi động lại trước khi ghi.");
        }
        let mut disk = Guard {
            disk: self.disk.ok_or("FAT32 chưa gắn kết.")?,
            failed: false,
        };
        let result = operation(self.volume.ok_or("FAT32 chưa gắn kết.")?, &mut disk);
        if disk.failed {
            self.writable = false;
        }
        result
    }
    fn register(&mut self, entry: Entry, loaded: bool) -> Result<Inode> {
        if let Some(index) = (1..CACHE).find(|&i| {
            self.slots[i]
                .entry
                .is_some_and(|old| old.parent == entry.parent && old.slot == entry.slot)
        }) {
            let slot = &mut self.slots[index];
            if slot.entry != Some(entry) {
                slot.generation = slot.generation.wrapping_add(1).max(1);
                slot.loaded = false;
            }
            slot.entry = Some(entry);
            return Ok(Inode {
                index,
                generation: slot.generation,
            });
        }
        let index = (1..CACHE)
            .find(|&i| self.slots[i].entry.is_none())
            .ok_or("Bộ đệm inode FAT32 đã đầy.")?;
        let generation = self.slots[index].generation.wrapping_add(1).max(1);
        self.slots[index] = Slot {
            entry: Some(entry),
            generation,
            loaded,
        };
        Ok(Inode { index, generation })
    }
    fn load(&mut self, inode: Inode) -> Result<()> {
        let cluster = self.cluster(inode)?;
        let loaded = if inode == Inode::ROOT {
            self.root_loaded
        } else {
            self.slots[inode.index].loaded
        };
        if loaded {
            return Ok(());
        }
        let mut disk = self.disk.ok_or("FAT32 chưa gắn kết.")?;
        let volume = self.volume.unwrap();
        if let Err(e) = volume.list(&mut disk, cluster, |entry| {
            self.register(entry, false)?;
            Ok(())
        }) {
            for slot in &mut self.slots {
                if slot.entry.is_some_and(|e| e.parent == cluster) {
                    slot.entry = None;
                }
            }
            return Err(e);
        }
        if inode == Inode::ROOT {
            self.root_loaded = true;
        } else {
            self.slots[inode.index].loaded = true;
        }
        Ok(())
    }
    fn parent_inode(&self, cluster: u32) -> Result<Inode> {
        if cluster == self.volume.ok_or("FAT32 chưa gắn kết.")?.root {
            return Ok(Inode::ROOT);
        }
        let index = (1..CACHE)
            .find(|&i| {
                self.slots[i]
                    .entry
                    .is_some_and(|e| e.directory && e.cluster == cluster)
            })
            .ok_or("Thư mục cha không có trong cache FAT32.")?;
        Ok(Inode {
            index,
            generation: self.slots[index].generation,
        })
    }
}
impl FileSystem for Fat32Fs {
    fn root(&self) -> Inode {
        Inode::ROOT
    }
    fn stat(&self, inode: Inode) -> Result<Stat> {
        if inode == Inode::ROOT {
            if self.volume.is_none() {
                return Err("FAT32 chưa gắn kết.");
            }
            return Ok(Stat {
                name: Name::EMPTY,
                is_dir: true,
                size: 0,
                readonly: !self.writable,
                parent: Inode::ROOT,
                created: 0,
                accessed: 0,
                modified: 0,
            });
        }
        let e = self.get(inode)?;
        Ok(Stat {
            name: Name::new(e.name())?,
            is_dir: e.directory,
            size: e.size as u64,
            readonly: e.read_only || !self.writable,
            parent: self.parent_inode(e.parent)?,
            created: e.created,
            accessed: e.accessed,
            modified: e.modified,
        })
    }
    fn readdir(
        &mut self,
        inode: Inode,
        visit: &mut dyn FnMut(Inode, Stat) -> Result<()>,
    ) -> Result<()> {
        self.load(inode)?;
        let parent = self.cluster(inode)?;
        for index in 1..CACHE {
            let s = self.slots[index];
            if s.entry.is_some_and(|e| e.parent == parent) {
                let id = Inode {
                    index,
                    generation: s.generation,
                };
                visit(id, self.stat(id)?)?;
            }
        }
        Ok(())
    }
    fn create(&mut self, parent: Inode, name: &str, directory: bool) -> Result<Inode> {
        self.load(parent)?;
        if (1..CACHE).all(|i| self.slots[i].entry.is_some()) {
            return Err("Bộ đệm inode FAT32 đã đầy.");
        }
        let cluster = self.cluster(parent)?;
        let entry = self.io(true, |v, d| v.create(d, cluster, name, directory))?;
        self.register(entry, true)
    }
    fn remove(&mut self, inode: Inode) -> Result<()> {
        if inode == Inode::ROOT {
            return Err("Không thể xóa thư mục gốc.");
        }
        let entry = self.get(inode)?;
        self.io(true, |v, d| v.remove(d, entry))?;
        self.slots[inode.index].entry = None;
        Ok(())
    }
    fn rename(&mut self, inode: Inode, name: &str) -> Result<()> {
        let entry = self.get(inode)?;
        let new = self.io(true, |v, d| v.rename(d, entry, name))?;
        self.slots[inode.index].entry = Some(new);
        Ok(())
    }
    fn read_at(&mut self, inode: Inode, offset: u64, out: &mut [u8]) -> Result<usize> {
        let entry = self.get(inode)?;
        self.io(false, |v, d| v.read_at(d, entry, offset, out))
    }
    fn write_at(&mut self, inode: Inode, offset: u64, data: &[u8]) -> Result<usize> {
        let mut entry = self.get(inode)?;
        if data.is_empty() {
            return Ok(0);
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or("Offset FAT32 bị tràn.")?;
        let size = (entry.size as u64).max(end);
        self.io(true, |v, d| {
            v.rewrite(d, &mut entry, size, offset, data, true)
        })?;
        self.slots[inode.index].entry = Some(entry);
        Ok(data.len())
    }
    fn truncate(&mut self, inode: Inode, size: u64) -> Result<()> {
        let mut entry = self.get(inode)?;
        self.io(true, |v, d| v.rewrite(d, &mut entry, size, 0, b"", true))?;
        self.slots[inode.index].entry = Some(entry);
        Ok(())
    }
    fn replace(&mut self, inode: Inode, data: &[u8]) -> Result<()> {
        let mut entry = self.get(inode)?;
        self.io(true, |v, d| {
            v.rewrite(d, &mut entry, data.len() as u64, 0, data, false)
        })?;
        self.slots[inode.index].entry = Some(entry);
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        self.io(false, |_, d| d.flush())
    }
}
