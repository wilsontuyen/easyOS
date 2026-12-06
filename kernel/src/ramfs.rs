//! RAM-only backend. No block driver or FAT metadata is stored here.
use crate::timestamp::now;
use crate::vfs::{FileSystem, Inode, Name, Result, Stat};
const NODES: usize = 64;
const PAGES: usize = 128;
const PAGE_SIZE: usize = 512;
#[derive(Clone, Copy)]
struct Node {
    used: bool,
    generation: u64,
    name: Name,
    parent: Inode,
    directory: bool,
    size: u64,
    created: u64,
    accessed: u64,
    modified: u64,
    first: Option<usize>,
}
impl Node {
    const EMPTY: Self = Self {
        used: false,
        generation: 0,
        name: Name::EMPTY,
        parent: Inode::ROOT,
        directory: false,
        size: 0,
        created: 0,
        accessed: 0,
        modified: 0,
        first: None,
    };
}
#[derive(Clone, Copy)]
struct Page {
    used: bool,
    next: Option<usize>,
    data: [u8; PAGE_SIZE],
}
impl Page {
    const EMPTY: Self = Self {
        used: false,
        next: None,
        data: [0; PAGE_SIZE],
    };
}
pub struct RamFs {
    nodes: [Node; NODES],
    pages: [Page; PAGES],
}
impl RamFs {
    pub const fn empty() -> Self {
        Self {
            nodes: [Node::EMPTY; NODES],
            pages: [Page::EMPTY; PAGES],
        }
    }
    pub fn initialize(&mut self) {
        let now = now();
        self.nodes[0] = Node {
            used: true,
            generation: 1,
            name: Name::new("Root").unwrap(),
            parent: Inode::ROOT,
            directory: true,
            size: 0,
            created: now,
            accessed: now,
            modified: now,
            first: None,
        };
    }
    pub fn used_nodes(&self) -> usize {
        self.nodes.iter().filter(|n| n.used).count()
    }
    fn node(&self, inode: Inode) -> Result<&Node> {
        let n = self
            .nodes
            .get(inode.index)
            .ok_or("Inode RAMFS khong hop le.")?;
        if !n.used || n.generation != inode.generation {
            return Err("Tap tin da bi xoa hoac thay the.");
        }
        Ok(n)
    }
    fn valid_name(name: &str) -> Result<Name> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.chars().any(|c| c.is_control() || "/\\<>".contains(c))
        {
            return Err("Ten RAMFS khong hop le.");
        }
        Name::new(name)
    }
    fn free_chain(&mut self, mut at: Option<usize>) {
        while let Some(page) = at {
            at = self.pages[page].next;
            self.pages[page].used = false;
            self.pages[page].next = None;
        }
    }
    fn resize(&mut self, inode: Inode, size: u64) -> Result<()> {
        let node = *self.node(inode)?;
        if node.directory {
            return Err("Khong the ghi thu muc.");
        }
        if size > PAGES as u64 * PAGE_SIZE as u64 {
            return Err("RAMFS da het dung luong.");
        }
        let needed = (size as usize).div_ceil(PAGE_SIZE);
        let mut existing = 0;
        let mut at = node.first;
        while let Some(index) = at {
            existing += 1;
            at = self.pages[index].next;
        }
        let free = self.pages.iter().filter(|p| !p.used).count();
        if needed > existing + free {
            return Err("RAMFS da het dung luong.");
        }
        let mut last: Option<usize> = None;
        at = node.first;
        for _ in 0..needed {
            let index = if let Some(index) = at {
                at = self.pages[index].next;
                index
            } else {
                let index = self.pages.iter().position(|p| !p.used).unwrap();
                self.pages[index] = Page {
                    used: true,
                    ..Page::EMPTY
                };
                if let Some(previous) = last {
                    self.pages[previous].next = Some(index);
                } else {
                    self.nodes[inode.index].first = Some(index);
                }
                index
            };
            last = Some(index);
        }
        if let Some(last) = last {
            self.pages[last].next = None;
        } else {
            self.nodes[inode.index].first = None;
        }
        self.free_chain(at);
        self.nodes[inode.index].size = size;
        self.nodes[inode.index].modified = now();
        if size > node.size {
            let mut offset = node.size;
            let zero = [0; PAGE_SIZE];
            while offset < size {
                let n = ((size - offset) as usize).min(PAGE_SIZE);
                self.copy_in(inode, offset, &zero[..n]);
                offset += n as u64;
            }
        }
        Ok(())
    }
    fn copy_in(&mut self, inode: Inode, offset: u64, data: &[u8]) {
        let mut at = self.nodes[inode.index].first;
        let mut skip = offset as usize / PAGE_SIZE;
        while skip > 0 {
            at = self.pages[at.unwrap()].next;
            skip -= 1;
        }
        let mut position = offset as usize % PAGE_SIZE;
        let mut copied = 0;
        while copied < data.len() {
            let index = at.unwrap();
            let n = (PAGE_SIZE - position).min(data.len() - copied);
            self.pages[index].data[position..position + n]
                .copy_from_slice(&data[copied..copied + n]);
            copied += n;
            position = 0;
            at = self.pages[index].next;
        }
    }
}
impl FileSystem for RamFs {
    fn root(&self) -> Inode {
        Inode::ROOT
    }
    fn stat(&self, inode: Inode) -> Result<Stat> {
        let n = self.node(inode)?;
        Ok(Stat {
            name: n.name,
            is_dir: n.directory,
            size: n.size,
            readonly: false,
            parent: n.parent,
            created: n.created,
            accessed: n.accessed,
            modified: n.modified,
        })
    }
    fn readdir(
        &mut self,
        parent: Inode,
        visit: &mut dyn FnMut(Inode, Stat) -> Result<()>,
    ) -> Result<()> {
        if !self.node(parent)?.directory {
            return Err("RAMFS: khong phai thu muc.");
        }
        for index in 1..NODES {
            let n = self.nodes[index];
            if n.used && n.parent == parent {
                let inode = Inode {
                    index,
                    generation: n.generation,
                };
                visit(inode, self.stat(inode)?)?;
            }
        }
        Ok(())
    }
    fn create(&mut self, parent: Inode, name: &str, directory: bool) -> Result<Inode> {
        if !self.node(parent)?.directory {
            return Err("Thu muc cha khong hop le.");
        }
        let name = Self::valid_name(name)?;
        if self.nodes.iter().any(|n| {
            n.used && n.parent == parent && n.name.text().eq_ignore_ascii_case(name.text())
        }) {
            return Err("Ten tap tin/thu muc da ton tai.");
        }
        let index = (1..NODES)
            .find(|&i| !self.nodes[i].used)
            .ok_or("RAMFS da het inode.")?;
        let generation = self.nodes[index].generation.wrapping_add(1).max(1);
        let now = now();
        self.nodes[index] = Node {
            used: true,
            generation,
            name,
            parent,
            directory,
            size: 0,
            created: now,
            accessed: now,
            modified: now,
            first: None,
        };
        Ok(Inode { index, generation })
    }
    fn remove(&mut self, inode: Inode) -> Result<()> {
        let n = *self.node(inode)?;
        if inode == self.root() {
            return Err("Khong the xoa thu muc goc.");
        }
        if n.directory {
            for index in 1..NODES {
                let child = self.nodes[index];
                if child.used && child.parent == inode {
                    self.remove(Inode {
                        index,
                        generation: child.generation,
                    })?;
                }
            }
        }
        self.free_chain(n.first);
        self.nodes[inode.index].used = false;
        Ok(())
    }
    fn rename(&mut self, inode: Inode, name: &str) -> Result<()> {
        let n = *self.node(inode)?;
        if inode == self.root() {
            return Err("Khong the doi ten thu muc goc.");
        }
        let name = Self::valid_name(name)?;
        if self.nodes.iter().enumerate().any(|(i, other)| {
            i != inode.index
                && other.used
                && other.parent == n.parent
                && other.name.text().eq_ignore_ascii_case(name.text())
        }) {
            return Err("Ten tap tin/thu muc da ton tai.");
        }
        self.nodes[inode.index].name = name;
        Ok(())
    }
    fn read_at(&mut self, inode: Inode, offset: u64, out: &mut [u8]) -> Result<usize> {
        let n = *self.node(inode)?;
        if n.directory {
            return Err("Khong the doc thu muc nhu tap tin.");
        }
        if offset >= n.size || out.is_empty() {
            return Ok(0);
        }
        let count = out.len().min((n.size - offset) as usize);
        let mut at = n.first;
        let mut skip = offset as usize / PAGE_SIZE;
        while skip > 0 {
            at = self.pages[at.unwrap()].next;
            skip -= 1;
        }
        let mut copied = 0;
        let mut position = offset as usize % PAGE_SIZE;
        while copied < count {
            let page = &self.pages[at.unwrap()];
            let len = (PAGE_SIZE - position).min(count - copied);
            out[copied..copied + len].copy_from_slice(&page.data[position..position + len]);
            copied += len;
            position = 0;
            at = page.next;
        }
        self.nodes[inode.index].accessed = now();
        Ok(count)
    }
    fn write_at(&mut self, inode: Inode, offset: u64, data: &[u8]) -> Result<usize> {
        let size = self.node(inode)?.size;
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or("Offset RAMFS bi tran.")?;
        if data.is_empty() {
            return Ok(0);
        }
        self.resize(inode, size.max(end))?;
        self.copy_in(inode, offset, data);
        Ok(data.len())
    }
    fn truncate(&mut self, inode: Inode, size: u64) -> Result<()> {
        self.resize(inode, size)
    }
    fn replace(&mut self, inode: Inode, data: &[u8]) -> Result<()> {
        self.resize(inode, data.len() as u64)?;
        self.copy_in(inode, 0, data);
        Ok(())
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}
