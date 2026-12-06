//! Streaming MBR/EBR volumes and append-only creation in verified free space.
use crate::block::{BlockDevice, Sector};
use crate::install_disk::{crc32, FatLayout, SECTORS_PER_MIB};
use core::sync::atomic::{AtomicU64, Ordering};
type Result<T> = core::result::Result<T, &'static str>;
pub const CODE_LEN: usize = 24;

static DRIVE_EPOCH: AtomicU64 = AtomicU64::new(1);

pub fn drive_epoch() -> u64 {
    DRIVE_EPOCH.load(Ordering::Relaxed)
}

pub fn bump_drive_epoch() {
    DRIVE_EPOCH.fetch_add(1, Ordering::Relaxed);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Code {
    bytes: [u8; CODE_LEN],
    len: usize,
}
impl Code {
    pub fn parse(value: &str) -> Result<Self> {
        let letters = value.bytes().take_while(u8::is_ascii_alphabetic).count();
        if value.is_empty()
            || value.len() > CODE_LEN
            || letters == 0
            || letters == value.len()
            || !value.as_bytes()[letters..].iter().all(u8::is_ascii_digit)
        {
            return Err("Ma o: chu + so, vi du C1, B99, K000 (toi da 24 ky tu).");
        }
        let mut result = Self {
            bytes: [0; CODE_LEN],
            len: value.len(),
        };
        for (i, c) in value.bytes().enumerate() {
            result.bytes[i] = c.to_ascii_uppercase();
        }
        Ok(result)
    }
    pub fn automatic(ordinal: u64) -> Self {
        let mut prefix = [0u8; 16];
        let mut n = ordinal / 1000;
        let mut used = 0;
        loop {
            prefix[used] = b'A' + (n % 26) as u8;
            used += 1;
            if n < 26 {
                break;
            }
            n = n / 26 - 1;
        }
        let mut result = Self {
            bytes: [0; CODE_LEN],
            len: 0,
        };
        for &c in prefix[..used].iter().rev() {
            result.bytes[result.len] = c;
            result.len += 1;
        }
        let number = ordinal % 1000 + 1;
        for divisor in [1000, 100, 10, 1] {
            if number >= divisor {
                result.bytes[result.len] = b'0' + (number / divisor % 10) as u8;
                result.len += 1;
            }
        }
        result
    }
    pub fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap()
    }
    pub fn automatic_ordinal(&self) -> Option<u64> {
        let value = self.text();
        let letters = value.bytes().take_while(u8::is_ascii_alphabetic).count();
        let mut group = 0u64;
        for &c in &value.as_bytes()[..letters] {
            group = group.checked_mul(26)?.checked_add((c - b'A' + 1) as u64)?;
        }
        let number = value[letters..].parse::<u64>().ok()?;
        if !(1..=1000).contains(&number) {
            return None;
        }
        let ordinal = group
            .checked_sub(1)?
            .checked_mul(1000)?
            .checked_add(number - 1)?;
        (Self::automatic(ordinal) == *self).then_some(ordinal)
    }
    pub fn label(&self, output: &mut [u8; CODE_LEN + 2]) -> usize {
        output[0] = b'<';
        output[1..self.len + 1].copy_from_slice(&self.bytes[..self.len]);
        output[self.len + 1] = b'>';
        self.len + 2
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Partition {
    pub start: u32,
    pub sectors: u32,
    pub kind: u8,
}
fn get(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn put(b: &mut [u8], o: usize, n: u32) {
    b[o..o + 4].copy_from_slice(&n.to_le_bytes());
}
fn record(b: &[u8], o: usize) -> Partition {
    Partition {
        kind: b[o + 4],
        start: get(b, o + 8),
        sectors: get(b, o + 12),
    }
}
fn extended(kind: u8) -> bool {
    matches!(kind, 0x05 | 0x0f)
}
fn end(p: Partition) -> u64 {
    p.start as u64 + p.sectors as u64
}
fn table_entry(b: &mut [u8], o: usize, p: Partition) {
    b[o..o + 16].fill(0);
    b[o + 1..o + 4].copy_from_slice(&[0xfe, 0xff, 0xff]);
    b[o + 4] = p.kind;
    b[o + 5..o + 8].copy_from_slice(&[0xfe, 0xff, 0xff]);
    put(b, o + 8, p.start);
    put(b, o + 12, p.sectors);
}
fn mbr(d: &mut impl BlockDevice) -> Result<Sector> {
    let mut b = [0; 512];
    d.read(0, &mut b)?;
    if b[510..] != [0x55, 0xaa] {
        if b.iter().any(|&c| c != 0) {
            return Err("O dia khong co MBR hop le. Khong ghi de du lieu.");
        }
        b[510..].copy_from_slice(&[0x55, 0xaa]);
    }
    for i in 0..4 {
        let a = record(&b, 446 + i * 16);
        if a.kind == 0 {
            if a.start != 0 || a.sectors != 0 {
                return Err("Muc MBR khong hop le.");
            }
            continue;
        }
        if a.kind == 0xee {
            return Err("O GPT chua duoc ho tro.");
        }
        if a.start == 0 || a.sectors == 0 || end(a) > d.sectors() || end(a) > 0x1000_0000 {
            return Err("Phan vung vuot gioi han o dia.");
        }
        for j in 0..i {
            let p = record(&b, 446 + j * 16);
            if p.kind != 0 && (a.start as u64) < end(p) && (p.start as u64) < end(a) {
                return Err("Cac phan vung MBR chong len nhau.");
            }
        }
    }
    Ok(b)
}
fn walk_extended<D: BlockDevice>(
    d: &mut D,
    container: Partition,
    mut visit: impl FnMut(&mut D, Partition) -> Result<()>,
) -> Result<(u32, u64)> {
    let mut at = container.start;
    let mut previous_end = at as u64;
    loop {
        let mut b = [0; 512];
        d.read(at as u64, &mut b)?;
        if b[510..] != [0x55, 0xaa] {
            return Err("Chuoi EBR bi hong.");
        }
        let local = record(&b, 446);
        if local.kind == 0 || extended(local.kind) || local.start == 0 || local.sectors == 0 {
            return Err("Phan vung logic khong hop le.");
        }
        let start = at.checked_add(local.start).ok_or("EBR bi tran.")?;
        let p = Partition { start, ..local };
        if start as u64 <= previous_end || end(p) > end(container) {
            return Err("Phan vung logic chong len nhau.");
        }
        for offset in [478, 494] {
            if record(&b, offset).kind != 0 {
                return Err("EBR co muc khong duoc ho tro.");
            }
        }
        visit(d, p)?;
        previous_end = end(p);
        let next = record(&b, 462);
        if next.kind == 0 {
            return Ok((at, previous_end));
        }
        if !extended(next.kind) || next.sectors == 0 {
            return Err("Lien ket EBR khong hop le.");
        }
        let target = container
            .start
            .checked_add(next.start)
            .ok_or("EBR bi tran.")?;
        if (target as u64) < previous_end
            || target as u64 >= end(container)
            || target <= at
            || target as u64 + next.sectors as u64 > end(container)
        {
            return Err("Chuoi EBR lap hoac vuot phan vung.");
        }
        at = target;
    }
}
pub fn visit<D: BlockDevice>(
    d: &mut D,
    mut callback: impl FnMut(&mut D, Partition) -> Result<()>,
) -> Result<()> {
    let b = mbr(d)?;
    for i in 0..4 {
        let p = record(&b, 446 + i * 16);
        if p.kind == 0 {
            continue;
        }
        if extended(p.kind) {
            walk_extended(d, p, &mut callback)?;
        } else {
            callback(d, p)?;
        }
    }
    Ok(())
}
pub fn read_code(d: &mut impl BlockDevice, p: Partition) -> Result<Option<Code>> {
    let mut boot = [0; 512];
    d.read(p.start as u64, &mut boot)?;
    if u16::from_le_bytes([boot[14], boot[15]]) < 3 {
        return Ok(None);
    }
    let mut b = [0; 512];
    d.read(p.start as u64 + 2, &mut b)?;
    if &b[..8] != b"EASYVOL1" {
        return Ok(None);
    }
    if crc32(&b[..508]) != get(&b, 508) {
        return Err("Ma o dia bi hong (CRC).");
    }
    let len = b[8] as usize;
    if len == 0 || len > CODE_LEN {
        return Err("Ma o dia khong hop le.");
    }
    let name = core::str::from_utf8(&b[9..9 + len]).map_err(|_| "Ma o dia khong hop le.")?;
    Ok(Some(Code::parse(name)?))
}

#[derive(Clone, Copy)]
pub struct Space {
    pub ebr: u32,
    pub maximum_mib: u32,
    slot: usize,
    container: Partition,
    previous: Option<u32>,
    new_container: bool,
}
pub fn free_space(d: &mut impl BlockDevice) -> Result<Space> {
    if d.sectors() > 0x1000_0000 {
        return Err("Driver ATA hien tai chi ho tro toi da 128 GiB.");
    }
    let b = mbr(d)?;
    let mut high = 2048u64;
    let mut ext = None;
    let mut empty = None;
    for i in 0..4 {
        let p = record(&b, 446 + i * 16);
        if p.kind == 0 {
            empty = empty.or(Some(i));
            continue;
        }
        high = high.max(end(p));
        if extended(p.kind) {
            if ext.is_some() {
                return Err("Nhieu vung Extended chua duoc ho tro.");
            }
            ext = Some((i, p));
        }
    }
    let (slot, container, previous, tail, new_container) = if let Some((slot, p)) = ext {
        let (last, tail) = walk_extended(d, p, |_, _| Ok(()))?;
        // Extend the container only through the gap before the next primary partition.
        let mut limit = d.sectors();
        for j in 0..4 {
            let other = record(&b, 446 + j * 16);
            if j != slot && other.kind != 0 && other.start > p.start {
                limit = limit.min(other.start as u64);
            }
        }
        (
            slot,
            Partition {
                sectors: (limit - p.start as u64) as u32,
                ..p
            },
            Some(last),
            tail,
            false,
        )
    } else {
        let slot = empty.ok_or("MBR da dung 4 muc chinh. Can mot muc trong cho Extended.")?;
        let start = high.div_ceil(2048) * 2048;
        if start >= d.sectors() {
            return Err("Khong con dung luong trong.");
        }
        (
            slot,
            Partition {
                start: start as u32,
                sectors: (d.sectors() - start) as u32,
                kind: 0x0f,
            },
            None,
            start,
            true,
        )
    };
    let ebr = tail.div_ceil(2048) * 2048;
    let data = ebr + 2048;
    if data >= end(container) {
        return Err("Khong con dung luong trong.");
    }
    let maximum_mib = ((end(container) - data) / SECTORS_PER_MIB as u64) as u32;
    if maximum_mib < 36 {
        return Err("Khong du 36 MiB trong de tao FAT32.");
    }
    Ok(Space {
        ebr: ebr as u32,
        maximum_mib,
        slot,
        container,
        previous,
        new_container,
    })
}
pub fn create(d: &mut impl BlockDevice, mib: u32, code: Code) -> Result<Partition> {
    visit(d, |device, p| {
        if matches!(p.kind, 0x0b | 0x0c) && read_code(device, p)? == Some(code) {
            return Err("Ma o dia da ton tai.");
        }
        Ok(())
    })?;
    let space = free_space(d)?;
    if mib < 36 || mib > space.maximum_mib {
        return Err("Dung luong khong hop le hoac vuot vung trong.");
    }
    let p = Partition {
        start: space.ebr + 2048,
        sectors: mib.checked_mul(2048).ok_or("Dung luong qua lon.")?,
        kind: 0x0c,
    };
    let layout = FatLayout::new(p.start, p.sectors)?;
    let mut label = [b' '; 11];
    let len = code.text().len().min(11);
    label[..len].copy_from_slice(&code.text().as_bytes()[..len]);
    let boot = layout.boot(&label, crc32(code.text().as_bytes()) ^ p.start);
    let zero = [0; 512];
    for s in 0..32 {
        d.write(p.start as u64 + s, &zero)?;
    }
    d.write(p.start as u64, &boot)?;
    d.write(p.start as u64 + 6, &boot)?;
    let mut info = layout.info();
    put(&mut info, 488, layout.clusters - 1);
    put(&mut info, 492, 3);
    d.write(p.start as u64 + 1, &info)?;
    d.write(p.start as u64 + 7, &info)?;
    let mut metadata = [0; 512];
    metadata[..8].copy_from_slice(b"EASYVOL1");
    metadata[8] = code.text().len() as u8;
    metadata[9..9 + code.text().len()].copy_from_slice(code.text().as_bytes());
    let crc = crc32(&metadata[..508]);
    put(&mut metadata, 508, crc);
    d.write(p.start as u64 + 2, &metadata)?;
    for copy in 0..2u64 {
        let base = p.start as u64 + 32 + copy * layout.fat_sectors as u64;
        for s in 0..layout.fat_sectors as u64 {
            d.write(base + s, &zero)?;
        }
        let mut fat = [0; 512];
        put(&mut fat, 0, 0x0fff_fff8);
        put(&mut fat, 4, 0x0fff_ffff);
        put(&mut fat, 8, 0x0fff_ffff);
        d.write(base, &fat)?;
    }
    for s in 0..layout.cluster_sectors as u64 {
        d.write(layout.data_start() + s, &zero)?;
    }
    let mut ebr = [0; 512];
    table_entry(&mut ebr, 446, Partition { start: 2048, ..p });
    ebr[510..].copy_from_slice(&[0x55, 0xaa]);
    d.write(space.ebr as u64, &ebr)?;
    d.flush()?;
    let mut b = mbr(d)?;
    if let Some(last) = space.previous {
        let mut previous = [0; 512];
        d.read(last as u64, &mut previous)?;
        if record(&previous, 462).kind != 0 {
            return Err("Bang phan vung vua thay doi.");
        }
        // Publish any extended-container growth before the EBR link references it.
        if end(record(&b, 446 + space.slot * 16)) != end(space.container) {
            table_entry(&mut b, 446 + space.slot * 16, space.container);
            d.write(0, &b)?;
            d.flush()?;
        }
        table_entry(
            &mut previous,
            462,
            Partition {
                start: space.ebr - space.container.start,
                sectors: (end(space.container) - space.ebr as u64) as u32,
                kind: 0x0f,
            },
        );
        d.write(last as u64, &previous)?;
    } else if space.new_container {
        table_entry(&mut b, 446 + space.slot * 16, space.container);
        d.write(0, &b)?;
    }
    d.flush()?;
    let mut check = [0; 512];
    d.read(p.start as u64, &mut check)?;
    if check != boot || read_code(d, p)? != Some(code) {
        return Err("Doc kiem tra o moi that bai.");
    }
    let mut visible = false;
    visit(d, |_, found| {
        visible |= found.start == p.start && found.sectors == p.sectors;
        Ok(())
    })?;
    if !visible {
        return Err("Chua doc lai duoc phan vung moi trong bang EBR.");
    }
    bump_drive_epoch();
    Ok(p)
}
