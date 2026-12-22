//! Bounded FAT32 file access. All LBAs are checked against the selected partition.
use crate::block::{BlockDevice, Sector};

pub const NAME_LEN: usize = 24;
const EOC: u32 = 0x0fff_fff8;
const CHAIN_LIMIT: u32 = 4096;
type Result<T> = core::result::Result<T, &'static str>;

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn put16(b: &mut [u8], o: usize, n: u16) {
    b[o..o + 2].copy_from_slice(&n.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, n: u32) {
    b[o..o + 4].copy_from_slice(&n.to_le_bytes());
}
fn checksum(name: &[u8]) -> u8 {
    name.iter()
        .fold(0u8, |s, &b| s.rotate_right(1).wrapping_add(b))
}

/// Discover data volumes independently of the installer's minimum disk size.
pub fn find_partition(disk: &mut impl BlockDevice) -> Result<(u64, u64)> {
    let mut mbr = [0; 512];
    disk.read(0, &mut mbr)?;
    if mbr[510..] != [0x55, 0xaa] {
        return Err("Ổ đĩa chưa có bảng phân vùng MBR.");
    }
    for slot in 0..4 {
        let offset = 446 + slot * 16;
        let kind = mbr[offset + 4];
        let start = u32_at(&mbr, offset + 8);
        let sectors = u32_at(&mbr, offset + 12);
        if matches!(kind, 0x0b | 0x0c)
            && Volume::mount(disk, u64::from(start), u64::from(sectors)).is_ok()
        {
            return Ok((u64::from(start), u64::from(sectors)));
        }
        if matches!(kind, 0x05 | 0x0f) {
            let end = start as u64 + sectors as u64;
            if start == 0 || end > disk.sectors() {
                continue;
            }
            let mut ebr_lba = start;
            for _ in 0..32 {
                let mut ebr = [0; 512];
                disk.read(ebr_lba as u64, &mut ebr)?;
                if ebr[510..] != [0x55, 0xaa] {
                    break;
                }
                let Some(first) = ebr_lba.checked_add(u32_at(&ebr, 454)) else {
                    break;
                };
                let length = u32_at(&ebr, 458);
                if matches!(ebr[450], 0x0b | 0x0c)
                    && first > ebr_lba
                    && first as u64 + length as u64 <= end
                    && Volume::mount(disk, u64::from(first), u64::from(length)).is_ok()
                {
                    return Ok((u64::from(first), u64::from(length)));
                }
                if !matches!(ebr[466], 0x05 | 0x0f) {
                    break;
                }
                let Some(next) = start.checked_add(u32_at(&ebr, 470)) else {
                    break;
                };
                if next <= ebr_lba || next as u64 >= end {
                    break;
                }
                ebr_lba = next;
            }
        }
    }
    Err("Không có FAT32 hợp lệ. Mở Thuộc tính [R] để xem phân vùng.")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: [u8; NAME_LEN],
    pub len: usize,
    pub directory: bool,
    pub cluster: u32,
    pub size: u32,
    pub parent: u32,
    pub slot: u32,
    pub lfn_slots: u8,
    pub created: u64,
    pub accessed: u64,
    pub modified: u64,
    pub read_only: bool,
    short: [u8; 11],
}
fn fat_entry_timestamps(raw: &[u8; 32]) -> (u64, u64, u64) {
    (
        crate::timestamp::from_fat(u16_at(raw, 16), u16_at(raw, 14)),
        crate::timestamp::from_fat(u16_at(raw, 18), 0),
        crate::timestamp::from_fat(u16_at(raw, 24), u16_at(raw, 22)),
    )
}

impl Entry {
    pub fn name(&self) -> &str {
        core::str::from_utf8(&self.name[..self.len]).unwrap_or("?")
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Volume {
    pub start: u32,
    sectors: u32,
    reserved: u32,
    fat_sectors: u32,
    fats: u32,
    spc: u32,
    clusters: u32,
    pub root: u32,
    id: u32,
    /// Sector cua bang FSInfo (gia tri o trong phan vulg), hoac 0 neu khong co/hong.
    fsinfo: u32,
    /// Ghep de cap phat cluster: chi so cluster bat dau quet lan sau, duoc doc tu FSInfo.nxt_free.
    alloc_hint: u32,
}

impl Volume {
    pub fn mount(disk: &mut impl BlockDevice, start: u64, length: u64) -> Result<Self> {
        if start == 0
            || length == 0
            || start + length > disk.sectors()
            || start + length > u64::from(u32::MAX)
        {
            return Err("Phân vùng vượt giới hạn ổ đĩa.");
        }
        // BPB của FAT32 chỉ địa chỉ được 32 bit sector; mount đã chặn mọi giá
        // trị vượt mốc nên ép về u32 để lưu trong Volume là an toàn.
        let (start32, length32) = (start as u32, length as u32);
        let mut b = [0; 512];
        disk.read(start, &mut b)?;
        let sectors = u32_at(&b, 32);
        let reserved = u16_at(&b, 14) as u32;
        let fats = b[16] as u32;
        let fat_sectors = u32_at(&b, 36);
        let spc = b[13] as u32;
        let overhead = reserved as u64 + fats as u64 * fat_sectors as u64;
        if b[510..] != [0x55, 0xaa]
            || u16_at(&b, 11) != 512
            || !spc.is_power_of_two()
            || spc > 128
            || reserved == 0
            || !(1..=2).contains(&fats)
            || fat_sectors == 0
            || sectors > length32
            || sectors as u64 <= overhead
            || u16_at(&b, 17) != 0
            || u16_at(&b, 22) != 0
            || u16_at(&b, 40) & 0x80 != 0
            || u16_at(&b, 42) != 0
        {
            return Err("BPB FAT32 không được hỗ trợ hoặc bị hỏng.");
        }
        let clusters = ((sectors as u64 - overhead) / spc as u64) as u32;
        let root = u32_at(&b, 44);
        if !(65_525..0x0fff_fff5).contains(&clusters)
            || (clusters as u64 + 2) * 4 > fat_sectors as u64 * 512
            || root < 2
            || root >= clusters + 2
        {
            return Err("Cấu trúc FAT32 không hợp lệ.");
        }
        // Doc FSInfo (truong +48 trong BPB chi so sector) de lay nxt_free (+492)
        // thanh ghep de cap phat cluster; khong lam phien lam chuc nang neu hong.
        let mut fsinfo = 0u32;
        let mut alloc_hint = 2u32;
        let info = u16_at(&b, 48) as u32;
        if info > 0 && info < reserved {
            let mut info_buf = [0; 512];
            if disk.read(start as u64 + info as u64, &mut info_buf).is_ok()
                && u32_at(&info_buf, 0) == 0x4161_5252
                && u32_at(&info_buf, 484) == 0x6141_7272
            {
                let nxt = u32_at(&info_buf, 492);
                if (2..clusters + 2).contains(&nxt) {
                    alloc_hint = nxt;
                }
                fsinfo = info;
            }
        }
        let volume = Self {
            start: start32,
            sectors,
            reserved,
            fat_sectors,
            fats,
            spc,
            clusters,
            root,
            id: u32_at(&b, 67),
            fsinfo,
            alloc_hint,
        };
        if volume.fat(disk, root)? < 2 {
            return Err("Gốc FAT32 không hợp lệ.");
        }
        Ok(volume)
    }

    /// Read-only capacity query returning `(total_bytes, used_bytes, free_bytes, cluster_bytes)`.
    pub fn space_usage(&self, disk: &mut impl BlockDevice) -> Result<(u64, u64, u64, u32)> {
        let cluster_bytes = self.spc * 512;
        let total_bytes = self.clusters as u64 * cluster_bytes as u64;
        if self.fat_sectors > 2048 {
            let mut b = [0; 512];
            self.read(disk, 0, &mut b)?;
            let info = u16_at(&b, 48) as u32;
            if info > 0 && info < self.reserved {
                self.read(disk, info, &mut b)?;
                if u32_at(&b, 0) == 0x4161_5252 && u32_at(&b, 484) == 0x6141_7272 {
                    let free = u32_at(&b, 488);
                    if free <= self.clusters {
                        let used = self.clusters - free;
                        return Ok((
                            total_bytes,
                            used as u64 * cluster_bytes as u64,
                            free as u64 * cluster_bytes as u64,
                            cluster_bytes,
                        ));
                    }
                }
            }
        }
        let mut b = [0; 512];
        let mut cached_sector = u32::MAX;
        let mut free_clusters = 0u32;
        for c in 2..self.clusters + 2 {
            let sector = self.reserved + c / 128;
            if cached_sector != sector {
                self.read(disk, sector, &mut b)?;
                cached_sector = sector;
            }
            if u32_at(&b, (c % 128 * 4) as usize) & 0x0fff_ffff == 0 {
                free_clusters += 1;
            }
        }
        let used_clusters = self.clusters.saturating_sub(free_clusters);
        Ok((
            total_bytes,
            used_clusters as u64 * cluster_bytes as u64,
            free_clusters as u64 * cluster_bytes as u64,
            cluster_bytes,
        ))
    }

    /// Read-only inspection of the FAT32 root directory's Volume Label entry (`attr & 0x08`)
    /// creation/modification timestamp, or `0` if none is present.
    pub fn volume_created(&self, disk: &mut impl BlockDevice) -> u64 {
        for index in 0..64u32 {
            let Ok(Some(raw)) = self.raw_entry(disk, self.root, index) else {
                break;
            };
            if raw[0] == 0 {
                break;
            }
            if raw[0] == 0xe5 || raw[11] == 0x0f {
                continue;
            }
            if raw[11] & 0x08 != 0 {
                let (cr, _, mo) = fat_entry_timestamps(&raw);
                return if cr != 0 { cr } else { mo };
            }
        }
        0
    }

    fn read(&self, disk: &mut impl BlockDevice, relative: u32, b: &mut Sector) -> Result<()> {
        if relative >= self.sectors {
            return Err("Sector nằm ngoài phân vùng.");
        }
        disk.read(self.start as u64 + relative as u64, b)
    }
    fn write(&self, disk: &mut impl BlockDevice, relative: u32, b: &Sector) -> Result<()> {
        if relative >= self.sectors {
            return Err("Sector nằm ngoài phân vùng.");
        }
        disk.write(self.start as u64 + relative as u64, b)
    }
    fn valid_cluster(&self, cluster: u32) -> Result<()> {
        if (2..self.clusters + 2).contains(&cluster) {
            Ok(())
        } else {
            Err("Cluster FAT32 bị hỏng.")
        }
    }
    fn cluster_sector(&self, cluster: u32) -> Result<u32> {
        self.valid_cluster(cluster)?;
        Ok(self.reserved + self.fats * self.fat_sectors + (cluster - 2) * self.spc)
    }
    fn fat(&self, disk: &mut impl BlockDevice, cluster: u32) -> Result<u32> {
        self.valid_cluster(cluster)?;
        let mut b = [0; 512];
        self.read(disk, self.reserved + cluster / 128, &mut b)?;
        let value = u32_at(&b, (cluster % 128 * 4) as usize) & 0x0fff_ffff;
        for copy in 1..self.fats {
            self.read(
                disk,
                self.reserved + copy * self.fat_sectors + cluster / 128,
                &mut b,
            )?;
            if u32_at(&b, (cluster % 128 * 4) as usize) & 0x0fff_ffff != value {
                return Err("Hai bảng FAT không khớp. Ngừng ghi để bảo vệ dữ liệu.");
            }
        }
        Ok(value)
    }
    /// Ghi gia tri vao FAT0 (va FAT1 neu co 2 bang). Doc truc tiep sector FAT,
    /// bo buoc doc `self.fat()` truoc do: hai bang duoc ghi cung mot gia tri nen
    /// luon cung khop, va writable() da xac nhan bo vung truoc khi cap phat.
    fn set_fat(&self, disk: &mut impl BlockDevice, cluster: u32, value: u32) -> Result<()> {
        self.valid_cluster(cluster)?;
        let mut b = [0; 512];
        for copy in 0..self.fats {
            let sector = self.reserved + copy * self.fat_sectors + cluster / 128;
            self.read(disk, sector, &mut b)?;
            let offset = (cluster % 128 * 4) as usize;
            let high = u32_at(&b, offset) & 0xf000_0000;
            put32(&mut b, offset, high | (value & 0x0fff_ffff));
            self.write(disk, sector, &b)?;
        }
        Ok(())
    }

    /// Ghi lai nxt_free cua FSInfo sau khi cap phat, giu free_count (+488) la
    /// 0xffff_ffff (chua bao gia tri thuc) nhu writable() da lam; cap nhat cung
    /// bang sao chuan neu co.
    fn save_fsinfo_hint(&self, disk: &mut impl BlockDevice, hint: u32) -> Result<()> {
        if self.fsinfo == 0 {
            return Ok(());
        }
        let mut b = [0; 512];
        self.read(disk, 0, &mut b)?;
        let backup = u16_at(&b, 50) as u32;
        let mut info = [0; 512];
        self.read(disk, self.fsinfo, &mut info)?;
        if u32_at(&info, 0) == 0x4161_5252 && u32_at(&info, 484) == 0x6141_7272 {
            put32(&mut info, 488, 0xffff_ffff);
            put32(&mut info, 492, hint);
            self.write(disk, self.fsinfo, &info)?;
            if backup > 0 && backup.checked_add(self.fsinfo).is_some_and(|n| n < self.sectors) {
                self.write(disk, backup + self.fsinfo, &info)?;
            }
        }
        Ok(())
    }
    fn writable(&self, disk: &mut impl BlockDevice) -> Result<()> {
        let mut b = [0; 512];
        self.read(disk, 0, &mut b)?;
        if u32_at(&b, 67) != self.id
            || u32_at(&b, 32) != self.sectors
            || u32_at(&b, 36) != self.fat_sectors
            || b[13] as u32 != self.spc
        {
            return Err("Phân vùng đã thay đổi. Hãy khởi động lại.");
        }
        // Invalidate the advisory free count before allocation, including its backup.
        let info = u16_at(&b, 48) as u32;
        let backup = u16_at(&b, 50) as u32;
        if info > 0 && info < self.reserved {
            self.read(disk, info, &mut b)?;
            if u32_at(&b, 0) == 0x4161_5252 && u32_at(&b, 484) == 0x6141_7272 {
                put32(&mut b, 488, 0xffff_ffff);
                put32(&mut b, 492, 0xffff_ffff);
                self.write(disk, info, &b)?;
                if backup > 0 && backup.checked_add(info).is_some_and(|n| n < self.reserved) {
                    self.write(disk, backup + info, &b)?;
                }
            }
        }
        Ok(())
    }
    fn allocate(&self, disk: &mut impl BlockDevice) -> Result<u32> {
        let mut b = [0; 512];
        let mut cached_sector = u32::MAX;
        for c in 2..self.clusters + 2 {
            let sector = self.reserved + c / 128;
            if cached_sector != sector {
                self.read(disk, sector, &mut b)?;
                cached_sector = sector;
            }
            if u32_at(&b, (c % 128 * 4) as usize) & 0x0fff_ffff == 0 {
                self.fat(disk, c)?;
                self.set_fat(disk, c, 0x0fff_ffff)?;
                let zero = [0; 512];
                let start = self.cluster_sector(c)?;
                for s in 0..self.spc {
                    self.write(disk, start + s, &zero)?;
                }
                return Ok(c);
            }
        }
        Err("Phân vùng FAT32 đã hết chỗ.")
    }

    /// Cap phat cluster bat dau quet tu `*hint` (toi da self.clusters buoc),
    /// cap nhat `*hint = c + 1` (quay vong ve 2 khi cham cuoi) de lan cap phat
    /// sau khong qua chua dau bang FAT lai. Chi ghi zero toan bo cluster neu
    /// `zero_data` = true (dung khi du lieu se duoc ghi de ngay sau do).
    fn allocate_from(
        &self,
        disk: &mut impl BlockDevice,
        hint: &mut u32,
        zero_data: bool,
    ) -> Result<u32> {
        let mut c = *hint;
        if c < 2 || c > self.clusters + 1 {
            c = 2;
        }
        let mut b = [0; 512];
        let mut cached_sector = u32::MAX;
        for _ in 0..self.clusters {
            let sector = self.reserved + c / 128;
            if cached_sector != sector {
                self.read(disk, sector, &mut b)?;
                cached_sector = sector;
            }
            if u32_at(&b, (c % 128 * 4) as usize) & 0x0fff_ffff == 0 {
                self.set_fat(disk, c, 0x0fff_ffff)?;
                if zero_data {
                    let zero = [0; 512];
                    let start = self.cluster_sector(c)?;
                    for s in 0..self.spc {
                        self.write(disk, start + s, &zero)?;
                    }
                }
                *hint = c + 1;
                if *hint > self.clusters + 1 {
                    *hint = 2;
                }
                return Ok(c);
            }
            c += 1;
            if c > self.clusters + 1 {
                c = 2;
            }
        }
        Err("Phân vùng FAT32 đã hết chỗ.")
    }
    fn free_chain(&self, disk: &mut impl BlockDevice, first: u32) -> Result<()> {
        if first == 0 {
            return Ok(());
        }
        let mut c = first;
        for _ in 0..self.clusters.min(CHAIN_LIMIT) {
            let next = self.fat(disk, c)?;
            if next < 2 {
                return Err("Chuỗi cluster FAT32 bị hỏng.");
            }
            self.set_fat(disk, c, 0)?;
            if next >= EOC {
                return Ok(());
            }
            c = next;
        }
        Err("Chuỗi FAT32 quá dài hoặc lặp.")
    }
    fn slot(
        &self,
        disk: &mut impl BlockDevice,
        directory: u32,
        index: u32,
        extend: bool,
    ) -> Result<Option<(u32, usize)>> {
        let per_cluster = self.spc * 16;
        let hops = index / per_cluster;
        if hops >= self.clusters.min(CHAIN_LIMIT) {
            return Err("Thư mục FAT32 quá lớn.");
        }
        let mut c = directory;
        for _ in 0..hops {
            let mut next = self.fat(disk, c)?;
            if next >= EOC {
                if !extend {
                    return Ok(None);
                }
                next = self.allocate(disk)?;
                self.set_fat(disk, c, next)?;
            }
            c = next;
            self.valid_cluster(c)?;
        }
        Ok(Some((
            self.cluster_sector(c)? + index % per_cluster / 16,
            (index % 16 * 32) as usize,
        )))
    }
    fn raw_entry(
        &self,
        disk: &mut impl BlockDevice,
        directory: u32,
        index: u32,
    ) -> Result<Option<[u8; 32]>> {
        let Some((sector, offset)) = self.slot(disk, directory, index, false)? else {
            return Ok(None);
        };
        let mut b = [0; 512];
        self.read(disk, sector, &mut b)?;
        Ok(Some(b[offset..offset + 32].try_into().unwrap()))
    }
    fn write_entry(
        &self,
        disk: &mut impl BlockDevice,
        directory: u32,
        index: u32,
        entry: &[u8; 32],
    ) -> Result<()> {
        let (sector, offset) = self
            .slot(disk, directory, index, true)?
            .ok_or("Thư mục FAT32 đầy.")?;
        let mut b = [0; 512];
        self.read(disk, sector, &mut b)?;
        b[offset..offset + 32].copy_from_slice(entry);
        self.write(disk, sector, &b)
    }

    /// Duyet thu muc theo chuoi cluster, doc tung sector 512 byte mot lan cho
    /// ca 16 muc tai day (thay vie goi raw_entry doc lai 16 lan/mot sector).
    pub fn list(
        &self,
        disk: &mut impl BlockDevice,
        directory: u32,
        mut visit: impl FnMut(Entry) -> Result<()>,
    ) -> Result<()> {
        let mut lfn = [0xffffu16; 260];
        let mut remaining = 0u8;
        let mut count = 0u8;
        let mut sum = 0;
        let mut index: u32 = 0;
        let mut c = directory;
        let mut visited = 0u32;
        loop {
            if visited >= self.clusters {
                return Err("Thu muc FAT32 bi hong.");
            }
            visited += 1;
            let start = self.cluster_sector(c)?;
            for s in 0..self.spc {
                if index >= 4096 {
                    return Err("Thu muc FAT32 vuot gioi han 4096 muc.");
                }
                let mut b = [0; 512];
                self.read(disk, start + s, &mut b)?;
                for ei in 0..16u32 {
                    if index >= 4096 {
                        return Err("Thu muc FAT32 vuot gioi han 4096 muc.");
                    }
                    let raw: [u8; 32] = b[ei as usize * 32..ei as usize * 32 + 32].try_into().unwrap();
                    if raw[0] == 0 {
                        return Ok(());
                    }
                    let entry_index = index;
                    index += 1;
            if raw[0] == 0xe5 {
                remaining = 0;
                count = 0;
                continue;
            }
            if raw[11] == 0x0f {
                let seq = raw[0] & 0x1f;
                if raw[0] & 0x40 != 0 {
                    lfn.fill(0xffff);
                    remaining = seq;
                    count = seq;
                    sum = raw[13];
                }
                if seq == 0
                    || seq > 20
                    || seq != remaining
                    || raw[13] != sum
                    || raw[12] != 0
                    || u16_at(&raw, 26) != 0
                {
                    remaining = 0;
                    count = 0;
                    continue;
                }
                for (i, offset) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                    .iter()
                    .enumerate()
                {
                    lfn[(seq as usize - 1) * 13 + i] = u16_at(&raw, *offset);
                }
                remaining -= 1;
                continue;
            }
            let mut entry = Entry {
                name: [0; NAME_LEN],
                len: 0,
                directory: raw[11] & 0x10 != 0,
                cluster: ((u16_at(&raw, 20) as u32) << 16) | u16_at(&raw, 26) as u32,
                size: u32_at(&raw, 28),
                parent: directory,
                slot: entry_index,
                lfn_slots: 0,
                created: 0,
                accessed: 0,
                modified: 0,
                short: raw[..11].try_into().unwrap(),
                read_only: raw[11] & 1 != 0,
            };
            let (cr, ac, mo) = fat_entry_timestamps(&raw);
            entry.created = cr;
            entry.accessed = ac;
            entry.modified = mo;
            if remaining == 0 && count != 0 && checksum(&entry.short) == sum {
                entry.lfn_slots = count;
                let mut fits = true;
                for c in core::char::decode_utf16(
                    lfn.iter().copied().take_while(|&c| c != 0 && c != 0xffff),
                ) {
                    let c = c.unwrap_or('?');
                    let mut utf8 = [0; 4];
                    let bytes = c.encode_utf8(&mut utf8).as_bytes();
                    if entry.len + bytes.len() > NAME_LEN {
                        fits = false;
                        break;
                    }
                    entry.name[entry.len..entry.len + bytes.len()].copy_from_slice(bytes);
                    entry.len += bytes.len();
                }
                if !fits {
                    entry.len = 0;
                }
            }
            remaining = 0;
            count = 0;
            if entry.len == 0 {
                for (part, range) in [(0, 0..8), (1, 8..11)] {
                    let bytes = &raw[range];
                    let len = bytes.iter().rposition(|&c| c != b' ').map_or(0, |i| i + 1);
                    if part == 1 && len != 0 {
                        entry.name[entry.len] = b'.';
                        entry.len += 1;
                    }
                    for &c in &bytes[..len] {
                        let lower = raw[12] & if part == 0 { 8 } else { 16 } != 0;
                        entry.name[entry.len] = if !c.is_ascii() {
                            b'?'
                        } else if lower {
                            c.to_ascii_lowercase()
                        } else {
                            c
                        };
                        entry.len += 1;
                    }
                }
            }
            if raw[11] & 8 != 0 || raw[0] == b'.' {
                continue;
            }
            if entry.directory || entry.size > 0 {
                self.valid_cluster(entry.cluster)?;
            }
            visit(entry)?;
            index += 1;
        }
        }
        let next = self.fat(disk, c)?;
        if next >= EOC {
            return Ok(());
        }
        c = next;
        self.valid_cluster(c)?;
    }
}

    pub fn read_file(
        &self,
        disk: &mut impl BlockDevice,
        entry: Entry,
        output: &mut [u8],
    ) -> Result<usize> {
        if entry.size as usize > output.len() {
            return Err("Bộ đệm đọc không đủ cho toàn bộ tệp.");
        }
        self.read_at(disk, entry, 0, output)
    }

    pub fn read_at(
        &self,
        disk: &mut impl BlockDevice,
        entry: Entry,
        offset: u64,
        output: &mut [u8],
    ) -> Result<usize> {
        if entry.directory {
            return Err("Không thể đọc thư mục như tệp.");
        }
        if offset >= entry.size as u64 || output.is_empty() {
            return Ok(0);
        }
        let bytes_per_cluster = self.spc as u64 * 512;
        let hops = offset / bytes_per_cluster;
        if hops >= CHAIN_LIMIT as u64 {
            return Err("Chuỗi tệp vượt giới hạn backend FAT32.");
        }
        let mut cluster = entry.cluster;
        for _ in 0..hops {
            cluster = self.fat(disk, cluster)?;
            self.valid_cluster(cluster)?;
        }
        let count = output.len().min((entry.size as u64 - offset) as usize);
        let mut copied = 0;
        let mut inside = (offset % bytes_per_cluster) as usize;
        let mut b = [0; 512];
        for _ in hops..CHAIN_LIMIT as u64 {
            let start = self.cluster_sector(cluster)?;
            while inside < bytes_per_cluster as usize && copied < count {
                self.read(disk, start + (inside / 512) as u32, &mut b)?;
                let position = inside % 512;
                let n = (512 - position).min(count - copied);
                output[copied..copied + n].copy_from_slice(&b[position..position + n]);
                copied += n;
                inside += n;
            }
            if copied == count {
                return Ok(count);
            }
            cluster = self.fat(disk, cluster)?;
            self.valid_cluster(cluster)?;
            inside = 0;
        }
        Err("Chuỗi tệp FAT32 quá dài.")
    }

    /// Construct replacement data before publishing the directory entry.
    pub fn rewrite(
        &self,
        disk: &mut impl BlockDevice,
        entry: &mut Entry,
        size: u64,
        patch_offset: u64,
        patch: &[u8],
        preserve: bool,
    ) -> Result<()> {
        if entry.read_only {
            return Err("Tệp FAT32 chỉ cho phép đọc.");
        }
        if entry.directory
            || size > u32::MAX as u64
            || size > self.spc as u64 * 512 * self.clusters.min(CHAIN_LIMIT) as u64
        {
            return Err("Kích thước vượt giới hạn backend FAT32.");
        }
        let patch_end = patch_offset
            .checked_add(patch.len() as u64)
            .ok_or("Offset FAT32 bị tràn.")?;
        if patch_end > size {
            return Err("Vùng ghi vượt kích thước tệp.");
        }
        let mut raw = self.check_entry(disk, *entry)?;
        self.writable(disk)?;
        let mut first = 0;
        let mut last = 0;
        let mut position = 0u64;
        let mut hint = self.alloc_hint;
        while position < size {
            let cluster = self.allocate_from(disk, &mut hint, false)?;
            if first == 0 {
                first = cluster;
            }
            if last != 0 {
                self.set_fat(disk, last, cluster)?;
            }
            last = cluster;
            let start = self.cluster_sector(cluster)?;
            for sector in 0..self.spc {
                if position >= size {
                    break;
                }
                let mut b = [0; 512];
                let n = (size - position).min(512) as usize;
                if preserve && position < entry.size as u64 {
                    self.read_at(disk, *entry, position, &mut b[..n])?;
                }
                let from = position.max(patch_offset);
                let to = (position + n as u64).min(patch_end);
                if from < to {
                    b[(from - position) as usize..(to - position) as usize].copy_from_slice(
                        &patch[(from - patch_offset) as usize..(to - patch_offset) as usize],
                    );
                }
                self.write(disk, start + sector, &b)?;
                position += n as u64;
            }
        }
        // Luu nxt_free vao FSInfo sau khi cap phat xong (ghep de mount lan sau).
        let _ = self.save_fsinfo_hint(disk, hint);
        put16(&mut raw, 20, (first >> 16) as u16);
        put16(&mut raw, 26, first as u16);
        put32(&mut raw, 28, size as u32);
        let (date, time) = crate::timestamp::to_fat(crate::timestamp::now());
        put16(&mut raw, 22, time);
        put16(&mut raw, 24, date);
        self.write_entry(disk, entry.parent, entry.slot, &raw)?;
        let old = entry.cluster;
        entry.cluster = first;
        entry.size = size as u32;
        entry.modified = crate::timestamp::from_fat(date, time);
        // Chi flush truoc khi xoa chuoi cluster cu neu xoa thuc su (old != 0);
        // tao file moi (old == 0) bo qua lan flush thua.
        if old != 0 {
            disk.flush()?;
        }
        self.free_chain(disk, old)?;
        disk.flush()
    }

    fn check_entry(&self, disk: &mut impl BlockDevice, entry: Entry) -> Result<[u8; 32]> {
        let raw = self
            .raw_entry(disk, entry.parent, entry.slot)?
            .ok_or("Mục FAT32 không còn tồn tại.")?;
        if raw[..11] != entry.short
            || raw[11] & 0x10 != if entry.directory { 0x10 } else { 0 }
            || u32_at(&raw, 28) != entry.size
            || ((u16_at(&raw, 20) as u32) << 16 | u16_at(&raw, 26) as u32) != entry.cluster
        {
            return Err("Tệp trên đĩa đã thay đổi. Hãy mở lại.");
        }
        Ok(raw)
    }
    pub fn write_file(
        &self,
        disk: &mut impl BlockDevice,
        entry: &mut Entry,
        data: &[u8],
    ) -> Result<()> {
        self.rewrite(disk, entry, data.len() as u64, 0, data, false)
    }

    pub fn valid_name(name: &str) -> Result<()> {
        if name.is_empty()
            || name.len() > NAME_LEN
            || name == "."
            || name == ".."
            || name.ends_with([' ', '.'])
            || name
                .chars()
                .any(|c| c.is_control() || "\"*/:<>?\\|".contains(c))
        {
            return Err("Tên không hợp lệ (tối đa 24 byte UTF-8).");
        }
        Ok(())
    }
    /// Dinh hoa ten ngan 8.3 cho `name` voi so hieu `number` (1..=99): ky tu
    /// alnum cua ten, `~`, so, con trong la khoang trang, mo rong o vi tri 8..11.
    fn make_alias(base: &str, ext: &str, number: u8) -> [u8; 11] {
        let mut alias = [b' '; 11];
        let digits = if number < 10 { 1 } else { 2 };
        let mut n = 0;
        for c in base.bytes().filter(|c| c.is_ascii_alphanumeric()) {
            if n >= 7 - digits {
                break;
            }
            alias[n] = c.to_ascii_uppercase();
            n += 1;
        }
        if n == 0 {
            alias[0] = b'_';
            n = 1;
        }
        alias[n] = b'~';
        n += 1;
        if digits == 2 {
            alias[n] = b'0' + number / 10;
            n += 1;
        }
        alias[n] = b'0' + number % 10;
        for (i, c) in ext
            .bytes()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(3)
            .enumerate()
        {
            alias[8 + i] = c.to_ascii_uppercase();
        }
        alias
    }
    pub fn create(
        &self,
        disk: &mut impl BlockDevice,
        parent: u32,
        name: &str,
        directory: bool,
    ) -> Result<Entry> {
        Self::valid_name(name)?;

        let (base, ext) = name.rsplit_once('.').unwrap_or((name, ""));
        // Duyet thu muc 1 lan list(): phat hien ten trung va luu cac ten ngan
        // ~1..~99 da su dung vao bitmask u128 (bo vong lap goi list() nhieu lan).
        let mut aliases = [[0u8; 11]; 99];
        let mut n = 0;
        while n < 99 {
            aliases[n] = Self::make_alias(base, ext, (n + 1) as u8);
            n += 1;
        }
        let mut used_mask: u128 = 0;

        let mut utf16 = [0u16; NAME_LEN];
        let mut utf16_len = 0;
        for unit in name.encode_utf16() {
            utf16[utf16_len] = unit;
            utf16_len += 1;
        }
        let lfn_slots = utf16_len.div_ceil(13) as u8;
        let needed = lfn_slots as u32 + 1;

        let mut duplicate = false;
        self.list(disk, parent, |e| {
            if e.name().eq_ignore_ascii_case(name) {
                duplicate = true;
            }
            for (n, cand) in aliases.iter().enumerate() {
                if e.short == *cand {
                    used_mask |= 1u128 << n;
                }
            }
            Ok(())
        })?;
        if duplicate {
            return Err("Tên tệp/thư mục đã tồn tại.");
        }
        let short = (0..99)
            .find(|&n| used_mask & (1u128 << n) == 0)
            .map(|n| aliases[n])
            .ok_or("Không tạo được tên ngắn FAT32.")?;
        self.writable(disk)?;

        // Quet cac slot trong bo trong lien tiep theo tung sector 512 byte
        // (thay vie goi raw_entry tung index mot).
        let mut first: u32 = 0;
        let mut run: u32 = 0;
        let mut ended = false;
        let mut index: u32 = 0;
        let mut c = parent;
        let mut visited = 0u32;
        'scan: loop {
            if visited >= self.clusters {
                return Err("Thu muc FAT32 bi hong.");
            }
            visited += 1;
            let start = self.cluster_sector(c)?;
            for s in 0..self.spc {
                if index >= 4096 {
                    break 'scan;
                }
                let mut b = [0; 512];
                self.read(disk, start + s, &mut b)?;
                for ei in 0..16u32 {
                    if index >= 4096 {
                        break 'scan;
                    }
                    let byte0 = b[ei as usize * 32];
                    let free = ended || byte0 == 0xe5 || byte0 == 0;
                    if free {
                        if run == 0 {
                            first = index;
                        }
                        run += 1;
                        if run == needed {
                            break 'scan;
                        }
                    } else {
                        run = 0;
                    }
                    if byte0 == 0 {
                        ended = true;
                    }
                    index += 1;
                }
            }
            let next = self.fat(disk, c)?;
            if next >= EOC {
                break;
            }
            c = next;
            self.valid_cluster(c)?;
        }
        // Het chuoi cluster: tat ca slot con lai toi gioi han 4096 deu trong bo trong.
        while index < 4096 && run < needed {
            if run == 0 {
                first = index;
            }
            run += 1;
            index += 1;
            ended = true;
        }
        if run != needed {
            return Err("Thư mục FAT32 đầy.");
        }
        let cluster = if directory { self.allocate(disk)? } else { 0 };
        if directory {
            let mut b = [0; 512];
            b[..11].fill(b' ');
            b[0] = b'.';
            b[11] = 0x10;
            put16(&mut b, 20, (cluster >> 16) as u16);
            put16(&mut b, 26, cluster as u16);
            b[32..43].fill(b' ');
            b[32..34].copy_from_slice(b"..");
            b[43] = 0x10;
            let p = if parent == self.root { 0 } else { parent };
            put16(&mut b, 52, (p >> 16) as u16);
            put16(&mut b, 58, p as u16);
            self.write(disk, self.cluster_sector(cluster)?, &b)?;
        }
        if ended {
            self.write_entry(disk, parent, first + needed, &[0; 32])?;
        }
        for i in 0..lfn_slots {
            let seq = lfn_slots - i;
            let mut raw = [0xff; 32];
            raw[0] = seq | if i == 0 { 0x40 } else { 0 };
            raw[11] = 0x0f;
            raw[12] = 0;
            raw[13] = checksum(&short);
            put16(&mut raw, 26, 0);
            for (j, offset) in [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30]
                .iter()
                .enumerate()
            {
                let pos = (seq as usize - 1) * 13 + j;
                let c = if pos < utf16_len {
                    utf16[pos]
                } else if pos == utf16_len {
                    0
                } else {
                    0xffff
                };
                put16(&mut raw, *offset, c);
            }
            self.write_entry(disk, parent, first + i as u32, &raw)?;
        }
        disk.flush()?;
        let mut raw = [0; 32];
        raw[..11].copy_from_slice(&short);
        raw[11] = if directory { 0x10 } else { 0x20 };
        let (date, time) = crate::timestamp::to_fat(crate::timestamp::now());
        put16(&mut raw, 14, time);
        put16(&mut raw, 16, date);
        put16(&mut raw, 18, date);
        put16(&mut raw, 22, time);
        put16(&mut raw, 24, date);
        put16(&mut raw, 20, (cluster >> 16) as u16);
        put16(&mut raw, 26, cluster as u16);
        self.write_entry(disk, parent, first + lfn_slots as u32, &raw)?;
        disk.flush()?;
        let mut result = Entry {
            name: [0; NAME_LEN],
            len: name.len(),
            directory,
            cluster,
            size: 0,
            parent,
            slot: first + lfn_slots as u32,
            lfn_slots,
            created: crate::timestamp::from_fat(date, time),
            accessed: crate::timestamp::from_fat(date, 0),
            modified: crate::timestamp::from_fat(date, time),
            short,
            read_only: false,
        };
        result.name[..name.len()].copy_from_slice(name.as_bytes());
        Ok(result)
    }
    pub fn remove(&self, disk: &mut impl BlockDevice, entry: Entry) -> Result<()> {
        if entry.read_only {
            return Err("Tệp FAT32 chỉ cho phép đọc.");
        }
        self.check_entry(disk, entry)?;
        if entry.directory {
            let mut not_empty = false;
            self.list(disk, entry.cluster, |_| {
                not_empty = true;
                Ok(())
            })?;
            if not_empty {
                return Err("Thư mục chưa rỗng. Hãy xóa nội dung trước.");
            }
        }
        self.writable(disk)?;
        self.unlink(disk, entry)?;
        self.free_chain(disk, entry.cluster)?;
        disk.flush()
    }
    fn unlink(&self, disk: &mut impl BlockDevice, entry: Entry) -> Result<()> {
        // Unlink first: an interrupted delete may leak space, never expose freed data.
        for slot in (entry.slot - entry.lfn_slots as u32..=entry.slot).rev() {
            let mut raw = self
                .raw_entry(disk, entry.parent, slot)?
                .ok_or("Mục FAT32 không tồn tại.")?;
            raw[0] = 0xe5;
            self.write_entry(disk, entry.parent, slot, &raw)?;
        }
        disk.flush()?;
        Ok(())
    }
    pub fn rename(&self, disk: &mut impl BlockDevice, entry: Entry, name: &str) -> Result<Entry> {
        if entry.read_only {
            return Err("Tệp FAT32 chỉ cho phép đọc.");
        }
        self.check_entry(disk, entry)?;
        if entry.name() == name {
            return Ok(entry);
        }
        let original = self.check_entry(disk, entry)?;
        let mut replacement = self.create(disk, entry.parent, name, entry.directory)?;
        let temporary = replacement.cluster;
        let mut raw = self.check_entry(disk, replacement)?;
        put16(&mut raw, 20, (entry.cluster >> 16) as u16);
        put16(&mut raw, 26, entry.cluster as u16);
        put32(&mut raw, 28, entry.size);
        raw[13..20].copy_from_slice(&original[13..20]);
        raw[22..26].copy_from_slice(&original[22..26]);
        self.write_entry(disk, replacement.parent, replacement.slot, &raw)?;
        disk.flush()?;
        self.unlink(disk, entry)?;
        self.free_chain(disk, temporary)?;
        disk.flush()?;
        replacement.cluster = entry.cluster;
        replacement.size = entry.size;
        replacement.created = entry.created;
        replacement.accessed = entry.accessed;
        replacement.modified = entry.modified;
        Ok(replacement)
    }
}
