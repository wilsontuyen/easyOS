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
            return Err("Mã ổ: chữ + số, ví dụ C1, B99, K000 (tối đa 24 ký tự).");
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
    /// LBA đầu của phân vùng — u64 để phủ hết đĩa GPT lớn (NAS 8 TB có các
    /// phân vùng bắt đầu sau mốc 2 TiB mà u32 không diễn tả được). MBR/EBR
    /// vốn chỉ lưu 32 bit nên giá trị của chúng luôn nằm gọn trong u64.
    pub start: u64,
    pub sectors: u64,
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
        start: u64::from(get(b, o + 8)),
        sectors: u64::from(get(b, o + 12)),
    }
}
fn extended(kind: u8) -> bool {
    matches!(kind, 0x05 | 0x0f)
}
fn end(p: Partition) -> u64 {
    p.start + p.sectors
}
fn table_entry(b: &mut [u8], o: usize, p: Partition) {
    b[o..o + 16].fill(0);
    b[o + 1..o + 4].copy_from_slice(&[0xfe, 0xff, 0xff]);
    b[o + 4] = p.kind;
    b[o + 5..o + 8].copy_from_slice(&[0xfe, 0xff, 0xff]);
    // Mục MBR/EBR chỉ lưu được 32 bit; đường ghi này đã bị chặn ở đĩa > 2 TiB
    // (free_space/recover_tail trả lỗi/số 0 trước khi tới đây).
    put(b, o + 8, p.start as u32);
    put(b, o + 12, p.sectors as u32);
}
fn mbr(d: &mut impl BlockDevice) -> Result<Sector> {
    let mut b = [0; 512];
    d.read(0, &mut b)?;
    if b[510..] != [0x55, 0xaa] {
        if b.iter().any(|&c| c != 0) {
            return Err("Ổ đĩa không có MBR hợp lệ. Không ghi đè dữ liệu.");
        }
        b[510..].copy_from_slice(&[0x55, 0xaa]);
    }
    for i in 0..4 {
        let a = record(&b, 446 + i * 16);
        if a.kind == 0 {
            if a.start != 0 || a.sectors != 0 {
                return Err("Mục MBR không hợp lệ.");
            }
            continue;
        }
        if a.kind == 0xee {
            return Err("Ổ GPT chưa được hỗ trợ.");
        }
        if a.start == 0 || a.sectors == 0 || end(a) > d.sectors() || end(a) > u64::from(u32::MAX) {
            return Err("Phân vùng vượt giới hạn ổ đĩa.");
        }
        for j in 0..i {
            let p = record(&b, 446 + j * 16);
            if p.kind != 0 && a.start < end(p) && p.start < end(a) {
                return Err("Các phân vùng MBR chồng lên nhau.");
            }
        }
    }
    Ok(b)
}
fn walk_extended<D: BlockDevice>(
    d: &mut D,
    container: Partition,
    mut visit: impl FnMut(&mut D, Partition) -> Result<()>,
) -> Result<(u64, u64)> {
    let mut at = container.start;
    let mut previous_end = at;
    loop {
        let mut b = [0; 512];
        d.read(at, &mut b)?;
        if b[510..] != [0x55, 0xaa] {
            return Err("Chuỗi EBR bị hỏng.");
        }
        let local = record(&b, 446);
        if local.kind == 0 || extended(local.kind) || local.start == 0 || local.sectors == 0 {
            return Err("Phân vùng logic không hợp lệ.");
        }
        let start = at.checked_add(local.start).ok_or("EBR bị tràn.")?;
        let p = Partition { start, ..local };
        if start <= previous_end || end(p) > end(container) {
            return Err("Phân vùng logic chồng lên nhau.");
        }
        for offset in [478, 494] {
            if record(&b, offset).kind != 0 {
                return Err("EBR có mục không được hỗ trợ.");
            }
        }
        visit(d, p)?;
        previous_end = end(p);
        let next = record(&b, 462);
        if next.kind == 0 {
            return Ok((at, previous_end));
        }
        if !extended(next.kind) || next.sectors == 0 {
            return Err("Liên kết EBR không hợp lệ.");
        }
        let target = container
            .start
            .checked_add(next.start)
            .ok_or("EBR bị tràn.")?;
        if target < previous_end
            || target >= end(container)
            || target <= at
            || target + next.sectors > end(container)
        {
            return Err("Chuỗi EBR lặp hoặc vượt phân vùng.");
        }
        at = target;
    }
}
pub fn visit<D: BlockDevice>(
    d: &mut D,
    mut callback: impl FnMut(&mut D, Partition) -> Result<()>,
) -> Result<()> {
    let mut s = [0; 512];
    d.read(0, &mut s)?;
    for i in 0..4 {
        if s[446 + i * 16 + 4] == 0xee {
            return visit_gpt(d, callback);
        }
    }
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

/// Đĩa hiện tại dùng bảng GPT (mục bảo vệ 0xEE trong MBR).
pub fn is_gpt(d: &mut impl BlockDevice) -> bool {
    let mut s = [0; 512];
    d.read(0, &mut s).is_ok() && (0..4).any(|i| s[446 + i * 16 + 4] == 0xee)
}

fn guid_kind(g: &[u8]) -> u8 {
    // Mục chưa dùng (GUID toàn 0): đĩa GPT thật (Windows/Linux/macOS) khai
    // báo 128 mục dù chỉ dùng vài mục đầu — phải bỏ qua, nếu không visit_gpt
    // dừng với lỗi "mục phân vùng không hợp lệ" ngay ở mục rỗng đầu tiên và
    // mất toàn bộ các phân vùng sau nó.
    if g == &[0; 16] {
        return 0;
    }
    // Mục hệ thống của Windows, không có dữ liệu người dùng và Windows không
    // gắn chữ: MSR (được tạo sau EFI) và khôi phục WinRE. ẩn đi — tương đương
    // phân vùng recovery type 0x27 bị ẩn trên đĩa MBR của Windows 10 — để
    // danh sách GPT khớp với danh sách MBR.
    if g == &[
        0x16, 0xe3, 0xc9, 0xe3, 0x5c, 0x0b, 0xb8, 0x4d, 0x81, 0x7d, 0xf9, 0x2d, 0xf0, 0x02, 0x15,
        0xae,
    ] || g == &[
        0xa4, 0xbb, 0x94, 0xde, 0xaa, 0x06, 0xa4, 0x43, 0xbe, 0x80, 0xab, 0x6b, 0x4c, 0x9a, 0x5b,
        0x0d,
    ] {
        return 0;
    }
    // Bảng GPT: Linux RAID (thành viên md của Synology/NAS), Linux swap,
    // EFI System; còn lại (basic data, Linux fs, không rõ) về 0x07 để
    // tầng trên tự dò chữ ký (NTFS/md/Btrfs) trên dữ liệu thật.
    if g == &[
        0x0f, 0x88, 0x9d, 0xa1, 0xfc, 0x05, 0x3b, 0x4d, 0xb0, 0x09, 0x31, 0xf7, 0xf7, 0xa9, 0xfd,
        0xbb,
    ] {
        0xfd
    } else if g == &[
        0xaf, 0x3d, 0xc6, 0x0f, 0x83, 0x84, 0x72, 0x47, 0x8e, 0x79, 0x3d, 0x69, 0xd8, 0x47, 0x7d,
        0xe4,
    ] {
        // Linux filesystem data (ext2/3/4...).
        0x83
    } else if g == &[
        0x6d, 0xfd, 0x57, 0x06, 0xab, 0xa4, 0xc4, 0x43, 0x84, 0xe5, 0x09, 0x33, 0xc8, 0x4b, 0x4f,
        0x4f,
    ] {
        0x82
    } else if g == &[
        0x00, 0x53, 0x46, 0x48, 0x00, 0x00, 0xaa, 0x11, 0xaa, 0x11, 0x00, 0x30, 0x65, 0x43, 0xec,
        0xac,
    ] {
        // Apple HFS+.
        0xaf
    } else if g == &[
        0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9,
        0x3b,
    ] {
        0xef
    } else {
        0x07
    }
}

/// Đọc bảng GPT (mục đệm 0xEE): header LBA1 có CRC, bảng mục có CRC riêng,
/// chỉ đọc. LBA/sector giữ nguyên 64 bit — Partition là u64 nên các phân vùng
/// vượt mốc 2 TiB (NAS 8 TB) vẫn mang giá trị thật cho tầng FS/hiển thị.
fn visit_gpt<D: BlockDevice>(
    d: &mut D,
    mut callback: impl FnMut(&mut D, Partition) -> Result<()>,
) -> Result<()> {
    let mut h = [0; 512];
    d.read(1, &mut h)?;
    if &h[0..8] != b"EFI PART" {
        return Err("Mục GPT bảo vệ nhưng thiếu header EFI PART.");
    }
    let header_size = get(&h, 12) as usize;
    if !(92..=512).contains(&header_size) {
        return Err("GPT: kích thước header không hợp lệ.");
    }
    let mut clean = h;
    clean[16..20].fill(0);
    if crc32(&clean[..header_size]) != get(&h, 16) {
        return Err("GPT bị hỏng (CRC header).");
    }
    let entries_lba = u64::from_le_bytes(h[72..80].try_into().unwrap());
    let num_entries = get(&h, 80);
    let entry_size = get(&h, 84);
    let entries_crc = get(&h, 88);
    if num_entries == 0 || num_entries > 128 || entry_size < 128 || entry_size > 512 {
        return Err("GPT: bảng mục không hợp lệ.");
    }
    let table_len = num_entries as usize * entry_size as usize;
    if table_len > 16384 {
        return Err("GPT: bảng mục quá lớn.");
    }
    let mut table = [0u8; 16384];
    let mut s = [0u8; 512];
    for i in 0..table_len.div_ceil(512) {
        d.read(entries_lba + i as u64, &mut s)?;
        let at = i * 512;
        let n = (table_len - at).min(512);
        table[at..at + n].copy_from_slice(&s[..n]);
    }
    if crc32(&table[..table_len]) != entries_crc {
        return Err("GPT bị hỏng (CRC bảng mục).");
    }
    for i in 0..num_entries as usize {
        let e = &table[i * entry_size as usize..][..128];
        let kind = guid_kind(&e[..16]);
        if kind == 0 {
            continue;
        }
        let first = u64::from_le_bytes(e[32..40].try_into().unwrap());
        let last = u64::from_le_bytes(e[40..48].try_into().unwrap());
        if first == 0 || last < first {
            return Err("GPT: mục phân vùng không hợp lệ.");
        }
        let sectors = last - first + 1;
        if last >= d.sectors() {
            return Err("GPT: phân vùng vượt quá đĩa.");
        }
        for j in 0..i {
            let o = &table[j * entry_size as usize..][..128];
            let ofirst = u64::from_le_bytes(o[32..40].try_into().unwrap());
            let olast = u64::from_le_bytes(o[40..48].try_into().unwrap());
            if ofirst != 0 && olast >= ofirst && first <= olast && ofirst <= last {
                return Err("GPT: các phân vùng chồng lên nhau.");
            }
        }
        let p = Partition {
            start: first,
            sectors,
            kind,
        };
        callback(d, p)?;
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
        return Err("Mã ổ đĩa bị hỏng (CRC).");
    }
    let len = b[8] as usize;
    if len == 0 || len > CODE_LEN {
        return Err("Mã ổ đĩa không hợp lệ.");
    }
    let name = core::str::from_utf8(&b[9..9 + len]).map_err(|_| "Mã ổ đĩa không hợp lệ.")?;
    Ok(Some(Code::parse(name)?))
}

pub fn read_created(d: &mut impl BlockDevice, p: Partition) -> u64 {
    let mut boot = [0; 512];
    if d.read(p.start as u64, &mut boot).is_err() {
        return 0;
    }
    if u16::from_le_bytes([boot[14], boot[15]]) >= 3 {
        let mut b = [0; 512];
        if d.read(p.start as u64 + 2, &mut b).is_ok()
            && &b[..8] == b"EASYVOL1"
            && crc32(&b[..508]) == get(&b, 508)
        {
            if let Ok(bytes) = b[40..48].try_into() {
                let ts = u64::from_le_bytes(bytes);
                if ts != 0 {
                    return ts;
                }
            }
        }
    }
    if let Ok(vol) = crate::fat32::Volume::mount(d, p.start, p.sectors) {
        return vol.volume_created(d);
    }
    0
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
    // Chi so va so sector o bang MBR la 32 bit, vung duoc dia chi toi da 2^32 sector (~2 TiB).
    if d.sectors() > u64::from(u32::MAX) {
        return Err("Ổ đĩa quá lớn cho bảng phân vùng MBR (tối đa 2 TiB).");
    }
    if is_gpt(d) {
        // Ghi bảng MBR/EBR lên đĩa GPT sẽ phá bảng phân vùng của NAS/UEFI.
        return Err("Ổ GPT: chưa hỗ trợ tạo phân vùng Easy OS.");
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
                return Err("Nhiều vùng Extended chưa được hỗ trợ.");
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
                limit = limit.min(other.start);
            }
        }
        (
            slot,
            Partition {
                sectors: limit - p.start,
                ..p
            },
            Some(last as u32),
            tail,
            false,
        )
    } else {
        let slot = empty.ok_or("MBR đã dùng 4 mục chính. Cần một mục trống cho phân vùng mở rộng.")?;
        let start = high.div_ceil(2048) * 2048;
        if start >= d.sectors() {
            return Err("Không còn dung lượng trống.");
        }
        (
            slot,
            Partition {
                start,
                sectors: d.sectors() - start,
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
        return Err("Không còn dung lượng trống.");
    }
    let maximum_mib = ((end(container) - data) / SECTORS_PER_MIB as u64) as u32;
    if maximum_mib < 36 {
        return Err("Không đủ 36 MiB trống để tạo FAT32.");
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
            return Err("Mã ổ đĩa đã tồn tại.");
        }
        Ok(())
    })?;
    let space = free_space(d)?;
    if mib < 36 || mib > space.maximum_mib {
        return Err("Dung lượng không hợp lệ hoặc vượt vùng trống.");
    }
    let p = Partition {
        start: u64::from(space.ebr + 2048),
        sectors: u64::from(mib.checked_mul(2048).ok_or("Dung lượng quá lớn.")?),
        kind: 0x0c,
    };
    let layout = FatLayout::new(p.start as u32, p.sectors as u32)?;
    let mut label = [b' '; 11];
    let len = code.text().len().min(11);
    label[..len].copy_from_slice(&code.text().as_bytes()[..len]);
    let boot = layout.boot(&label, crc32(code.text().as_bytes()) ^ p.start as u32);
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
    let created = crate::timestamp::now();
    metadata[40..48].copy_from_slice(&created.to_le_bytes());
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
            return Err("Bảng phân vùng vừa thay đổi.");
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
                start: u64::from(space.ebr - space.container.start as u32),
                sectors: end(space.container) - u64::from(space.ebr),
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
        return Err("Đọc kiểm tra ổ mới thất bại.");
    }
    let mut visible = false;
    visit(d, |_, found| {
        visible |= found.start == p.start && found.sectors == p.sectors;
        Ok(())
    })?;
    if !visible {
        return Err("Chưa đọc lại được phân vùng mới trong bảng EBR.");
    }
    bump_drive_epoch();
    Ok(p)
}

/// Safely reconnects an intact, CRC-verified `EASYVOL1` EBR chain immediately following
/// the last linked logical volume (e.g. when a tail EBR link was left zeroed).
pub fn recover_tail(d: &mut impl BlockDevice) -> Result<usize> {
    if d.sectors() > u64::from(u32::MAX) {
        return Ok(0);
    }
    let mut b = mbr(d)?;
    let mut ext = None;
    for i in 0..4 {
        let p = record(&b, 446 + i * 16);
        if extended(p.kind) {
            if ext.is_some() {
                return Ok(0);
            }
            ext = Some((i, p));
        }
    }
    let Some((slot, ext_p)) = ext else {
        return Ok(0);
    };
    let mut active_codes = [None; 64];
    let mut active_len = 0usize;
    let mut has_err = false;
    let _ = visit(d, |dev, p| {
        if matches!(p.kind, 0x0b | 0x0c) {
            if let Ok(Some(c)) = read_code(dev, p) {
                if active_len < active_codes.len() {
                    active_codes[active_len] = Some(c);
                    active_len += 1;
                }
            }
        } else {
            has_err = false;
        }
        Ok(())
    });
    let _ = has_err;

    let (last_ebr, tail) = walk_extended(d, ext_p, |_, _| Ok(()))?;
    let mut limit = d.sectors();
    for j in 0..4 {
        let other = record(&b, 446 + j * 16);
        if j != slot && other.kind != 0 && other.start > ext_p.start {
            limit = limit.min(other.start);
        }
    }
    let first_cand = tail.div_ceil(2048) * 2048;
    if first_cand + 2048 >= limit || first_cand > u32::MAX as u64 {
        return Ok(0);
    }

    let mut cur_ebr = first_cand;
    let mut prev_end = first_cand;
    let mut recovered = 0usize;
    let mut first_part_sectors = 0u64;

    for _ in 0..64 {
        let mut sec = [0u8; 512];
        if d.read(cur_ebr as u64, &mut sec).is_err() || sec[510..512] != [0x55, 0xaa] {
            break;
        }
        if record(&sec, 478).kind != 0 || record(&sec, 494).kind != 0 {
            break;
        }
        let local = record(&sec, 446);
        if !matches!(local.kind, 0x0b | 0x0c) || local.start != 2048 || local.sectors < 66_600 {
            break;
        }
        let Some(part_start) = cur_ebr.checked_add(local.start) else {
            break;
        };
        let part = Partition {
            start: part_start,
            sectors: local.sectors,
            kind: local.kind,
        };
        let part_end = end(part);
        if (part_start as u64) <= prev_end || part_end > limit {
            break;
        }
        // Require both a valid FAT32 BPB and a CRC32-verified Easy OS volume code (`EASYVOL1`).
        let mut bpb = [0u8; 512];
        if d.read(part_start as u64, &mut bpb).is_err()
            || bpb[510..512] != [0x55, 0xaa]
            || &bpb[82..90] != b"FAT32   "
        {
            break;
        }
        let Ok(Some(code)) = read_code(d, part) else {
            break;
        };
        if active_codes[..active_len].contains(&Some(code)) {
            break;
        }
        if active_len < active_codes.len() {
            active_codes[active_len] = Some(code);
            active_len += 1;
        }
        if recovered == 0 {
            first_part_sectors = local.sectors;
        }
        recovered += 1;
        prev_end = part_end;

        let next = record(&sec, 462);
        if next.kind == 0 {
            break;
        }
        if !extended(next.kind) || next.sectors == 0 {
            // Stop at cur_ebr cleanly by zeroing a broken forward link only if we decide to link;
            // safer: refuse partial chain if next link is malformed.
            return Ok(0);
        }
        let Some(target) = ext_p.start.checked_add(next.start) else {
            return Ok(0);
        };
        if (target as u64) < prev_end
            || target <= cur_ebr
            || (target as u64) + (next.sectors as u64) > limit
        {
            return Ok(0);
        }
        cur_ebr = target;
    }

    if recovered == 0 {
        return Ok(0);
    }

    let mut prev_sec = [0u8; 512];
    d.read(last_ebr as u64, &mut prev_sec)?;
    if record(&prev_sec, 462).kind != 0 {
        return Ok(0);
    }

    let new_ext_end = prev_end.max(end(ext_p));
    let new_container = Partition {
        start: ext_p.start,
        sectors: new_ext_end - ext_p.start,
        kind: ext_p.kind,
    };
    if end(record(&b, 446 + slot * 16)) != end(new_container) {
        table_entry(&mut b, 446 + slot * 16, new_container);
        d.write(0, &b)?;
        d.flush()?;
    }
    table_entry(
        &mut prev_sec,
        462,
        Partition {
            start: first_cand - ext_p.start,
            sectors: 2048 + first_part_sectors,
            kind: 0x05,
        },
    );
    d.write(last_ebr as u64, &prev_sec)?;
    d.flush()?;
    bump_drive_epoch();
    Ok(recovered)
}
