//! Two alternating, CRC-protected fatal records in Easy OS FAT32 reserved sectors.
//! Never writes boot/FSInfo/drive-code/backup sectors or the FAT/data area.
use crate::block::{BlockDevice, Sector};
use crate::install_disk::{crc32, FatLayout};
use crate::partitions::Partition;
use core::fmt::{self, Write};

const MAGIC: &[u8; 8] = b"ESCRASH1";
const TEXT: usize = 24;
const END: usize = 508;

pub fn sequence(b: &Sector) -> Option<u64> {
    if &b[..8] != MAGIC
        || b[8] != 1
        || crc32(&b[..END]) != u32::from_le_bytes(b[END..].try_into().ok()?)
    {
        return None;
    }
    let len = u16::from_le_bytes([b[10], b[11]]) as usize;
    if len > END - TEXT || core::str::from_utf8(&b[TEXT..TEXT + len]).is_err() {
        return None;
    }
    Some(u64::from_le_bytes(b[16..24].try_into().ok()?))
}

pub fn message(b: &Sector) -> &str {
    if sequence(b).is_none() {
        return "";
    }
    let len = u16::from_le_bytes([b[10], b[11]]) as usize;
    core::str::from_utf8(&b[TEXT..TEXT + len]).unwrap_or("")
}

struct Text<'a> {
    bytes: &'a mut [u8],
    len: usize,
}
impl Write for Text<'_> {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let mut n = text.len().min(self.bytes.len() - self.len);
        while !text.is_char_boundary(n) {
            n -= 1;
        }
        self.bytes[self.len..self.len + n].copy_from_slice(&text.as_bytes()[..n]);
        for byte in &mut self.bytes[self.len..self.len + n] {
            if matches!(*byte, b'\n' | b'\r') {
                *byte = b' ';
            }
        }
        self.len += n;
        if n == text.len() {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}

pub fn encode(b: &mut Sector, seq: u64, args: fmt::Arguments<'_>) {
    b.fill(0);
    b[..8].copy_from_slice(MAGIC);
    b[8] = 1;
    b[16..24].copy_from_slice(&seq.to_le_bytes());
    let mut text = Text {
        bytes: &mut b[TEXT..END],
        len: 0,
    };
    let _ = text.write_fmt(args);
    let len = text.len as u16;
    b[10..12].copy_from_slice(&len.to_le_bytes());
    let crc = crc32(&b[..END]);
    b[END..].copy_from_slice(&crc.to_le_bytes());
}

pub struct Journal {
    base: u64,
    seq: u64,
    next: u64,
    partition: Partition,
    boot_crc: u32,
}
impl Journal {
    /// Exact boot template identifies our formatter, including its reserved layout.
    /// Both destination sectors must be empty or already belong to this journal.
    /// `buffer` receives the newest valid record, or zeros if there is none.
    pub fn probe(
        d: &mut impl BlockDevice,
        p: Partition,
        buffer: &mut Sector,
    ) -> Result<Option<Self>, &'static str> {
        if !matches!(p.kind, 0x0b | 0x0c) {
            return Ok(None);
        }
        let Ok(layout) = FatLayout::new(p.start as u32, p.sectors as u32) else {
            return Ok(None);
        };
        d.read(p.start as u64, buffer)?;
        let label = buffer[71..82]
            .try_into()
            .map_err(|_| "Invalid FAT32 label")?;
        let id = u32::from_le_bytes(buffer[67..71].try_into().unwrap());
        if *buffer != layout.boot(&label, id) {
            return Ok(None);
        }
        let boot_crc = crc32(buffer);
        let base = p.start as u64 + 3;
        let mut latest = None;
        let mut latest_slot = 1;
        for slot in 0..2 {
            d.read(base + slot, buffer)?;
            if buffer.iter().any(|&b| b != 0) && (&buffer[..8] != MAGIC || buffer[8] != 1) {
                return Ok(None);
            }
            if let Some(seq) = sequence(buffer) {
                if latest.is_none_or(|old| seq > old) {
                    latest = Some(seq);
                    latest_slot = slot;
                }
            }
        }
        if latest.is_some() {
            d.read(base + latest_slot, buffer)?;
        } else {
            buffer.fill(0);
        }
        Ok(Some(Self {
            base,
            seq: latest.unwrap_or(0),
            next: latest_slot ^ 1,
            partition: p,
            boot_crc,
        }))
    }

    pub fn save(
        &mut self,
        d: &mut impl BlockDevice,
        buffer: &mut Sector,
        args: fmt::Arguments<'_>,
    ) -> Result<(), &'static str> {
        // Partition creation/Setup can change disk layout after boot. Never use a
        // stale reservation if its partition or boot sector has since changed.
        let mut present = false;
        crate::partitions::visit(d, |_: &mut _, p| {
            present |= p.start == self.partition.start
                && p.sectors == self.partition.sectors
                && p.kind == self.partition.kind;
            Ok(())
        })?;
        if !present {
            return Err("Crash journal partition changed");
        }
        d.read(self.partition.start as u64, buffer)?;
        if crc32(buffer) != self.boot_crc {
            return Err("Crash journal volume changed");
        }
        d.read(self.base + self.next, buffer)?;
        if buffer.iter().any(|&b| b != 0) && (&buffer[..8] != MAGIC || buffer[8] != 1) {
            return Err("Crash journal reservation occupied");
        }
        let seq = self
            .seq
            .checked_add(1)
            .ok_or("Crash journal sequence exhausted")?;
        encode(buffer, seq, args);
        d.write(self.base + self.next, buffer)?;
        d.flush()?;
        self.seq = seq;
        self.next ^= 1;
        Ok(())
    }
}
