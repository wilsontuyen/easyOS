//! Trình đọc NTFS chỉ-đọc (chế độ cứu hộ) tích hợp vào VFS như một FileSystem.
//! Hỗ trợ: MFT phân mảnh, $ATTRIBUTE_LIST (một extent), file thưa (sparse),
//! resident $DATA, thư mục B-tree ($INDEX_ROOT + $INDEX_ALLOCATION).
//! Không hỗ trợ: ghi, nén LZNT1, mã hoá EFS, $DATA trải nhiều extent.
use crate::{
    ahci::DiskSource as Disk,
    block::{BlockDevice, Sector},
    log::LogLevel,
    vfs::{FileSystem, Inode, Name, Result, Stat},
};
use core::fmt::Write as _;
#[cfg(not(test))]
use spin::Mutex;

#[cfg(test)]
mod host_sync {
    use core::{
        cell::UnsafeCell,
        ops::{Deref, DerefMut},
    };
    pub struct Mutex<T>(UnsafeCell<T>);
    unsafe impl<T> Sync for Mutex<T> {}
    impl<T> Mutex<T> {
        pub const fn new(v: T) -> Self {
            Self(UnsafeCell::new(v))
        }
        pub fn lock(&self) -> Guard<'_, T> {
            Guard(self)
        }
    }
    pub struct Guard<'a, T>(&'a Mutex<T>);
    impl<T> Deref for Guard<'_, T> {
        type Target = T;
        fn deref(&self) -> &T {
            unsafe { &*(self.0).0.get() }
        }
    }
    impl<T> DerefMut for Guard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            unsafe { &mut *(self.0).0.get() }
        }
    }
}
#[cfg(test)]
use host_sync::Mutex;

#[inline]
fn log_ntfs(msg: &str) {
    #[cfg(not(test))]
    crate::log::log_raw(LogLevel::Info, msg);
    #[cfg(test)]
    let _ = msg;
}

pub const LABEL_BYTES: usize = 64;

const MAX_RECORD: usize = 4096;
const MAX_RUN_BYTES: usize = 1024;
const MAX_ATTR_LIST: usize = 1024;
const MFT_ROOT: u64 = 5;
const MAX_LISTED: usize = 64;
/// Tín hiệu nội bộ: đã thu đủ 64 mục đầu — dừng duyệt index (không phải lỗi).
const LIST_FULL: &str = "\u{1}NTFS-LIST-FULL";

const ATTR_STANDARD: u32 = 0x10;
const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_FILE_NAME: u32 = 0x30;
const ATTR_VOLUME_NAME: u32 = 0x60;
const ATTR_VOLUME_INFO: u32 = 0x70;
const ATTR_DATA: u32 = 0x80;
const ATTR_INDEX_ROOT: u32 = 0x90;
const ATTR_INDEX_ALLOC: u32 = 0xA0;

fn bpb_cluster_bytes(raw: u8) -> u64 {
    if raw == 0 {
        0
    } else if raw <= 0x80 {
        raw as u64 * 512
    } else {
        let shift = (raw as i8).unsigned_abs();
        if (9..=21).contains(&shift) {
            1u64 << shift
        } else {
            0
        }
    }
}

fn u16_at(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}
fn u32_at(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn u64_at(b: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(b[o..o + 8].try_into().unwrap())
}

/// Giây Unix từ FILETIME của NTFS (100 ns kể từ 1601); 0 khi không hợp lệ.
fn filetime_to_unix(raw: u64) -> u64 {
    const TICKS: u64 = 10_000_000;
    const EPOCH_DIFF: u64 = 11_644_473_600;
    if raw < EPOCH_DIFF * TICKS {
        return 0;
    }
    raw / TICKS - EPOCH_DIFF
}

/// Sửa lỗi fixup USA: 2 byte cuối mỗi sector 512 trong bản ghi bị thay bằng
/// chữ ký; giá trị thật nằm trong Update Sequence Array ngay sau header.
fn apply_fixup(buf: &mut [u8], len: usize) -> Result<()> {
    let magic_ok = len >= 512 && len <= buf.len() && len % 512 == 0
        && (&buf[..4] == b"FILE" || &buf[..4] == b"INDX");
    if !magic_ok {
        return Err("Bản ghi NTFS không hợp lệ.");
    }
    let usa_off = u16_at(buf, 4) as usize;
    let usa_count = u16_at(buf, 6) as usize;
    if usa_off < 0x28 || usa_count == 0 || usa_off + usa_count * 2 > 512 {
        return Err("USA của bản ghi NTFS không hợp lệ.");
    }
    let sig = u16_at(buf, usa_off);
    for i in 1..usa_count {
        let at = i * 512 - 2;
        if at + 2 > len {
            return Err("USA của bản ghi NTFS vượt bản ghi.");
        }
        let stored = u16_at(buf, usa_off + i * 2);
        if u16_at(buf, at) != sig {
            return Err("Chữ ký sector NTFS không khớp (bản ghi hỏng).");
        }
        buf[at..at + 2].copy_from_slice(&stored.to_le_bytes());
    }
    Ok(())
}

/// Một run của luồng non-resident; `lcn_byte = None` nghĩa là vùng thưa (0).
#[derive(Clone, Copy)]
struct StreamRun {
    stream_off: u64,
    bytes: u64,
    lcn_byte: Option<u64>,
}

/// Duyệt runlist NTFS (mã hoá variable-length: low nibble = len_len,
/// high nibble = lcn_len, LCN là delta có dấu). Callback trả `Ok(false)` để dừng sớm.
fn decode_runs(
    runs: &[u8],
    cluster_bytes: u64,
    mut visit: impl FnMut(StreamRun) -> Result<bool>,
) -> Result<()> {
    let mut pos = 0usize;
    let mut lcn: i64 = 0;
    let mut stream_off = 0u64;
    while pos < runs.len() {
        let header = runs[pos];
        if header == 0 {
            break;
        }
        let len_len = (header & 0x0f) as usize;
        let lcn_len = (header >> 4) as usize;
        if lcn_len > 8 || len_len == 0 || len_len > 8 || pos + 1 + len_len + lcn_len > runs.len() {
            return Err("Runlist NTFS bị hỏng.");
        }
        pos += 1;
        let mut len: u64 = 0;
        for i in 0..len_len {
            len |= (runs[pos + i] as u64) << (8 * i);
        }
        pos += len_len;
        let mut delta: i64 = 0;
        for i in 0..lcn_len {
            delta |= (runs[pos + i] as i64) << (8 * i);
        }
        pos += lcn_len;
        let lcn_byte = if lcn_len > 0 {
            let shift = 64 - 8 * lcn_len;
            if shift < 64 {
                delta = (delta << shift) >> shift;
            }
            lcn = lcn.checked_add(delta).ok_or("Runlist NTFS bị tràn LCN.")?;
            if lcn < 0 {
                return Err("Runlist NTFS có LCN âm.");
            }
            Some(lcn as u64 * cluster_bytes)
        } else {
            None
        };
        let bytes = len
            .checked_mul(cluster_bytes)
            .ok_or("Runlist NTFS bị tràn.")?;
        if !visit(StreamRun {
            stream_off,
            bytes,
            lcn_byte,
        })? {
            break;
        }
        stream_off = stream_off.checked_add(bytes).ok_or("Runlist NTFS bị tràn.")?;
    }
    Ok(())
}

/// Duyệt chuỗi attribute trong một bản ghi MFT; mỗi attribute hợp lệ được
/// báo về cùng offset của nó trong bản ghi.
fn for_each_attr(
    rec: &[u8; MAX_RECORD],
    record_bytes: usize,
    mut visit: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    let first = u16_at(rec, 0x14) as usize;
    let used = (u32_at(rec, 0x18) as usize).min(record_bytes).min(MAX_RECORD);
    let mut off = first;
    while off + 16 <= used {
        let atype = u32_at(rec, off);
        if atype == 0xFFFF_FFFF {
            break;
        }
        let alen = u32_at(rec, off + 4) as usize;
        if alen < 16 || off + alen > used {
            return Err("Attribute NTFS vượt bản ghi (bản ghi hỏng).");
        }
        visit(off)?;
        off += alen;
    }
    Ok(())
}

/// Tên UTF-16LE (byte slice) -> UTF-8 cắt vừa `out` tại biên ký tự.
fn utf16_bytes_to_utf8(name: &[u8], out: &mut [u8]) -> usize {
    let mut used = 0usize;
    let iter = name
        .chunks_exact(2)
        .map(|u| u16::from_le_bytes([u[0], u[1]]))
        .take_while(|&c| c != 0);
    for res in char::decode_utf16(iter) {
        let ch = res.unwrap_or('?');
        let mut enc = [0u8; 4];
        let bytes = ch.encode_utf8(&mut enc).as_bytes();
        if used + bytes.len() > out.len() {
            break;
        }
        out[used..used + bytes.len()].copy_from_slice(bytes);
        used += bytes.len();
    }
    used
}

/// Đọc qua runlist của một luồng non-resident (hàm tự do để dùng cả khi
/// chưa mount — xem `volume_label`).
fn stream_read(
    volume_lba: u64,
    cluster_bytes: u64,
    disk: &mut impl BlockDevice,
    runs: &[u8],
    size: u64,
    offset: u64,
    out: &mut [u8],
) -> Result<usize> {
    if offset >= size {
        return Ok(0);
    }
    let want = (out.len() as u64).min(size - offset) as usize;
    let end_target = offset + want as u64;
    let mut done = 0usize;
    let mut sector: Sector = [0; 512];
    decode_runs(runs, cluster_bytes, |run| {
        if done >= want {
            return Ok(false);
        }
        let run_start = run.stream_off;
        let run_end = run.stream_off + run.bytes;
        if run_end <= offset || run_start >= end_target {
            return Ok(true);
        }
        let from = run_start.max(offset);
        let to = run_end.min(end_target);
        match run.lcn_byte {
            None => {
                out[from as usize - offset as usize..to as usize - offset as usize].fill(0);
            }
            Some(lcn_byte) => {
                let mut pos = from;
                while pos < to {
                    let in_sector = (pos % 512) as usize;
                    let n = (512 - in_sector).min((to - pos) as usize);
                    disk.read(
                        volume_lba + (lcn_byte + (pos - run_start)) / 512,
                        &mut sector,
                    )?;
                    let dst = from as usize - offset as usize + (pos - from) as usize;
                    out[dst..dst + n].copy_from_slice(&sector[in_sector..in_sector + n]);
                    pos += n as u64;
                }
            }
        }
        done = (to - offset) as usize;
        Ok(done < want)
    })?;
    Ok(done)
}

/// Bộ đệm thông điệp log tĩnh (không alloc) cho chẩn đoán NTFS.
struct Msg {
    b: [u8; 96],
    n: usize,
}
impl Msg {
    fn new() -> Self {
        Self { b: [0; 96], n: 0 }
    }
    fn text(&self) -> &str {
        core::str::from_utf8(&self.b[..self.n]).unwrap_or("[NTFS-LBL]")
    }
}
impl core::fmt::Write for Msg {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let take = s.len().min(self.b.len() - self.n);
        self.b[self.n..self.n + take].copy_from_slice(&s.as_bytes()[..take]);
        self.n += take;
        Ok(())
    }
}

/// Backend đọc-cho-Explorer của một ổ NTFS. `disk` nằm trong Mutex vì trait
/// FileSystem cho phép `stat(&self)` mà đọc đĩa cần `&mut`.
pub struct NtfsFs {
    disk: Mutex<Option<Disk>>,
    volume_lba: u64,
    cluster_bytes: u64,
    record_bytes: u64,
    /// Runlist của $MFT (bản ghi 0), copy tại mount để đọc mọi bản ghi khác.
    mft_runs: [u8; MAX_RUN_BYTES],
    mft_runs_len: usize,
    mft_size: u64,
    mounted: bool,
}

impl NtfsFs {
    pub const fn empty() -> Self {
        Self {
            disk: Mutex::new(None),
            volume_lba: 0,
            cluster_bytes: 0,
            record_bytes: 0,
            mft_runs: [0; MAX_RUN_BYTES],
            mft_runs_len: 0,
            mft_size: 0,
            mounted: false,
        }
    }

    pub fn mount(&mut self, mut disk: Disk, start: u64, _sectors: u64) -> Result<()> {
        let mut bs: Sector = [0; 512];
        disk.read(start, &mut bs)?;
        if crate::install_disk::detect_fs_name(&bs) != Some("NTFS") {
            return Err("Không phải phân vùng NTFS hợp lệ.");
        }
        let cluster_bytes = bpb_cluster_bytes(bs[13]);
        let mft_lcn = i64::from_le_bytes(bs[48..56].try_into().unwrap());
        let cpr = bs[64] as i8;
        // Cluster từ 512B (ổ nhỏ) tới 2 MiB đều đọc được vì mọi IO theo sector.
        if mft_lcn <= 0 || cpr == 0 || !(512..=(2 << 20)).contains(&cluster_bytes) {
            return Err("Boot sector NTFS có tham số không hỗ trợ.");
        }
        let record_bytes: u64 = if cpr > 0 {
            cpr as u64 * cluster_bytes
        } else {
            1u64 << cpr.unsigned_abs().min(31)
        };
        if !(1024..=MAX_RECORD as u64).contains(&record_bytes) {
            return Err("Kích thước bản ghi MFT không hỗ trợ (ngoài 1-4 KiB).");
        }
        // Đọc bản ghi $MFT (#0) ngay tại vị trí cố định để lấy runlist của nó.
        let mut rec = [0u8; MAX_RECORD];
        let base = mft_lcn as u64 * cluster_bytes;
        let mut sector: Sector = [0; 512];
        for i in 0..record_bytes as usize / 512 {
            disk.read(start as u64 + base / 512 + i as u64, &mut sector)?;
            rec[i * 512..(i + 1) * 512].copy_from_slice(&sector);
        }
        apply_fixup(&mut rec, record_bytes as usize)?;
        let mut data_runs = [0u8; MAX_RUN_BYTES];
        let mut runs_len = 0usize;
        let mut mft_size = 0u64;
        let mut found = false;
        for_each_attr(&rec, record_bytes as usize, |off| {
            // Chỉ nhận luồng $DATA không tên (rec[off + 9] == name_len = 0),
            // tránh lấy nhầm luồng $DATA có tên của bản ghi khác.
            if u32_at(&rec, off) == ATTR_DATA
                && rec[off + 8] == 1
                && rec[off + 9] == 0
                && u64_at(&rec, off + 0x10) == 0
            {
                let roff = off + u16_at(&rec, off + 0x20) as usize;
                let rend = off + u32_at(&rec, off + 4) as usize;
                if roff >= rend || rend > rec.len() {
                    return Err("Runlist $MFT bị hỏng.");
                }
                // Copy TRỌN vùng runlist (kể cả byte 0 giữa các số LCN nhiều
                // byte); decode_runs tự dừng ở terminator 0.
                let avail = rend - roff;
                if avail > MAX_RUN_BYTES {
                    return Err("Runlist $MFT quá dài.");
                }
                data_runs[..avail].copy_from_slice(&rec[roff..rend]);
                runs_len = avail;
                mft_size = u64_at(&rec, off + 0x30);
                found = true;
            }
            Ok(())
        })?;
        if !found || runs_len == 0 {
            return Err("Không đọc được runlist $MFT.");
        }
        let fs = Self {
            disk: Mutex::new(Some(disk)),
            volume_lba: start,
            cluster_bytes,
            record_bytes,
            mft_runs: data_runs,
            mft_runs_len: runs_len,
            mft_size,
            mounted: true,
        };
        // Xác minh thư mục gốc (bản ghi #5) thật sự đọc được và là thư mục.
        {
            let mut guard = fs.disk.lock();
            let disk = guard.as_mut().ok_or("NTFS chưa gắn kết.")?;
            let mut root = [0u8; MAX_RECORD];
            fs.read_record(disk, MFT_ROOT, &mut root)?;
            if root[0x16] & 0x02 == 0 {
                return Err("Bản ghi gốc NTFS không phải thư mục.");
            }
        }
        *self = fs;
        Ok(())
    }

    fn read_record(&self, disk: &mut Disk, n: u64, out: &mut [u8; MAX_RECORD]) -> Result<()> {
        let rb = self.record_bytes;
        let off = n
            .checked_mul(rb)
            .ok_or("Số bản ghi MFT quá lớn.")?;
        if off + rb > self.mft_size {
            return Err("Bản ghi MFT nằm ngoài vùng $MFT.");
        }
        let mut runs = [0u8; MAX_RUN_BYTES];
        if self.mft_runs_len > runs.len() {
            return Err("Runlist $MFT quá dài.");
        }
        runs[..self.mft_runs_len].copy_from_slice(&self.mft_runs[..self.mft_runs_len]);
        self.read_stream(disk, &runs[..self.mft_runs_len], self.mft_size, off, &mut out[..rb as usize])?;
        apply_fixup(&mut out[..rb as usize], rb as usize)
    }

    /// Đọc `out.len()` byte từ luồng non-resident mô tả bởi runlist, bắt đầu
    /// tại byte `offset` của luồng. Vùng thưa trả về 0.
    fn read_stream(
        &self,
        disk: &mut Disk,
        runs: &[u8],
        size: u64,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize> {
        stream_read(
            self.volume_lba,
            self.cluster_bytes,
            disk,
            runs,
            size,
            offset,
            out,
        )
    }

    /// Kiểm tra tên attribute khớp yêu cầu: các attribute thường không có tên
    /// (`name_len == 0`), riêng `$INDEX_ROOT` (0x90) và `$INDEX_ALLOCATION` (0xA0)
    /// của thư mục NTFS chuẩn có tên `"$I30"` (4 ký tự UTF-16LE).
    fn attr_name_ok(buf: &[u8], off: usize, limit: usize, want: u32) -> bool {
        let nlen = buf[off + 9] as usize;
        if want == ATTR_INDEX_ROOT || want == ATTR_INDEX_ALLOC {
            if nlen == 0 {
                return true;
            }
            if nlen == 4 {
                let noff = off + u16_at(buf, off + 0x0A) as usize;
                return noff + 8 <= limit && &buf[noff..noff + 8] == b"$\0I\03\00\0";
            }
            false
        } else {
            nlen == 0
        }
    }

    fn attr_list_name_ok(content: &[u8], pos: usize, limit: usize, want: u32) -> bool {
        let nlen = content[pos + 6] as usize;
        if want == ATTR_INDEX_ROOT || want == ATTR_INDEX_ALLOC {
            if nlen == 0 {
                return true;
            }
            if nlen == 4 {
                let noff = pos + content[pos + 7] as usize;
                return noff + 8 <= limit && &content[noff..noff + 8] == b"$\0I\03\00\0";
            }
            false
        } else {
            nlen == 0
        }
    }

    /// Tìm attribute `want` trong bản ghi; ưu tiên non-resident có lowest_vcn == 0,
    /// sau đó resident.
    fn find_attr(rec: &[u8; MAX_RECORD], rb: usize, want: u32) -> Option<usize> {
        let mut found = None;
        let _ = for_each_attr(rec, rb, |off| {
            if u32_at(rec, off) == want && Self::attr_name_ok(rec, off, rb, want) {
                let rank = if rec[off + 8] == 1 {
                    if off + 0x18 <= rb && u64_at(rec, off + 0x10) == 0 {
                        0
                    } else {
                        2
                    }
                } else {
                    1
                };
                if found.is_none_or(|(_, r)| rank < r) {
                    found = Some((off, rank));
                }
            }
            Ok(())
        });
        found.map(|(off, _)| off)
    }

    /// Qua $ATTRIBUTE_LIST tìm attribute `want` nằm ở bản ghi mở rộng, đọc
    /// bản ghi đó vào `out`. Chỉ nhận một extent (start_vcn == 0); attribute
    /// trải nhiều extent thì trả lỗi an toàn thay vì đọc sai dữ liệu.
    fn find_attr_via_list(
        &self,
        disk: &mut Disk,
        base: &[u8; MAX_RECORD],
        rb: usize,
        want: u32,
        out: &mut [u8; MAX_RECORD],
    ) -> Result<Option<usize>> {
        let Some(list) = Self::find_attr(base, rb, ATTR_ATTRIBUTE_LIST) else {
            return Ok(None);
        };
        let mut content = [0u8; MAX_ATTR_LIST];
        let len = if base[list + 8] == 1 {
            let roff = list + u16_at(base, list + 0x20) as usize;
            let rend = list + u32_at(base, list + 4) as usize;
            if roff >= rend || rend > base.len() {
                return Err("Runlist $ATTRIBUTE_LIST bị hỏng.");
            }
            let size = u64_at(base, list + 0x30);
            self.read_stream(disk, &base[roff..rend], size, 0, &mut content)?
        } else {
            let coff = list + u16_at(base, list + 0x14) as usize;
            let clen = (u32_at(base, list + 0x10) as usize).min(content.len());
            if coff + clen > base.len() {
                return Err("$ATTRIBUTE_LIST resident vượt bản ghi.");
            }
            content[..clen].copy_from_slice(&base[coff..coff + clen]);
            clen
        };
        let mut extents = 0usize;
        let mut chosen: Option<usize> = None;
        let mut pos = 0usize;
        while pos + 16 <= len {
            let atype = u32_at(&content, pos);
            let elen = u16_at(&content, pos + 4) as usize;
            if atype == 0xFFFF_FFFF || elen < 16 || pos + elen > len {
                break;
            }
            if atype == want && Self::attr_list_name_ok(&content, pos, len, want) {
                extents += 1;
                let start_vcn = u64_at(&content, pos + 8);
                let mft_ref = u64_at(&content, pos + 0x10) & 0x0000_FFFF_FFFF_FFFF;
                if start_vcn == 0 && mft_ref != 0 {
                    self.read_record(disk, mft_ref, out)?;
                    if let Some(off) = Self::find_attr(out, rb, want) {
                        chosen = Some(off);
                    }
                }
            }
            pos += elen;
        }
        if extents > 1 {
            return Err("Attribute NTFS trải nhiều bản ghi mở rộng — chưa hỗ trợ.");
        }
        Ok(chosen)
    }

    fn record_number(&self, inode: Inode) -> Result<u64> {
        if inode == Inode::ROOT {
            Ok(MFT_ROOT)
        } else {
            Ok(inode.index as u64)
        }
    }

    fn data_stream(
        &self,
        disk: &mut Disk,
        inode: Inode,
        rec: &mut [u8; MAX_RECORD],
    ) -> Result<DataStream> {
        let rb = self.record_bytes as usize;
        let n = self.record_number(inode)?;
        self.read_record(disk, n, rec)?;
        if rec[0x16] & 0x02 != 0 {
            return Err("Đây là thư mục NTFS, không đọc như tệp.");
        }
        let attr = match Self::find_attr(rec, rb, ATTR_DATA) {
            Some(a) => a,
            None => {
                let mut ext = [0u8; MAX_RECORD];
                let found = self.find_attr_via_list(disk, rec, rb, ATTR_DATA, &mut ext)?;
                match found {
                    // Attribute chuyển sang bản ghi mở rộng: thay rec bằng
                    // bản ghi đó để các offset còn đúng.
                    Some(off) => {
                        rec.copy_from_slice(&ext);
                        off
                    }
                    None => return Err("Tệp không có dữ liệu $DATA."),
                }
            }
        };
        let off = attr;
        let flags = u16_at(rec, off + 0x0C);
        if flags & 0x4000 != 0 {
            return Err("Tệp NTFS mã hoá (EFS) — không đọc được.");
        }
        if flags & 0x0001 != 0 {
            return Err("Tệp NTFS nén — chưa hỗ trợ (bản sau sẽ thêm LZNT1).");
        }
        if rec[off + 8] == 1 {
            let roff = off + u16_at(rec, off + 0x20) as usize;
            let rend = off + u32_at(rec, off + 4) as usize;
            if roff >= rend || rend > rb {
                return Err("Runlist $DATA NTFS bị hỏng.");
            }
            Ok(DataStream {
                runs: roff..rend,
                resident: 0..0,
                size: u64_at(rec, off + 0x30),
            })
        } else {
            let coff = off + u16_at(rec, off + 0x14) as usize;
            let clen = u32_at(rec, off + 0x10) as usize;
            if coff + clen > rb {
                return Err("$DATA resident vượt bản ghi.");
            }
            Ok(DataStream {
                runs: 0..0,
                resident: coff..coff + clen,
                size: clen as u64,
            })
        }
    }
    fn stat_of(&self, disk: &mut Disk, inode: Inode) -> Result<Stat> {
        let rb = self.record_bytes as usize;
        let mut rec = [0u8; MAX_RECORD];
        let n = self.record_number(inode)?;
        self.read_record(disk, n, &mut rec)?;
        let is_dir = rec[0x16] & 0x02 != 0;
        let mut name_buf = [0u8; 32];
        let mut name_len = 0usize;
        let mut parent = 0u64;
        let mut created = 0u64;
        let mut modified = 0u64;
        let mut accessed = 0u64;
        let mut readonly = false;
        let mut size = 0u64;
        let _ = for_each_attr(&rec, rb, |off| {
            match u32_at(&rec, off) {
                ATTR_FILE_NAME if name_len == 0 && rec[off + 8] == 0 => {
                    let coff = off + u16_at(&rec, off + 0x14) as usize;
                    let clen = u32_at(&rec, off + 0x10) as usize;
                    if coff + clen <= rb && clen >= 0x42 && rec[coff + 0x41] != 2 {
                        let nl = rec[coff + 0x40] as usize;
                        let name_start = coff + 0x42;
                        let name_bytes = (nl * 2).min(coff + clen - name_start);
                        let used =
                            utf16_bytes_to_utf8(&rec[name_start..name_start + name_bytes], &mut name_buf);
                        if used > 0 {
                            name_len = used;
                            parent = u64_at(&rec, coff) & 0x0000_FFFF_FFFF_FFFF;
                        }
                    }
                }
                ATTR_DATA if !is_dir && rec[off + 9] == 0 => {
                    if rec[off + 8] == 1 {
                        size = u64_at(&rec, off + 0x30);
                    } else {
                        size = u32_at(&rec, off + 0x10) as u64;
                    }
                }
                ATTR_STANDARD if rec[off + 8] == 0 => {
                    let coff = off + u16_at(&rec, off + 0x14) as usize;
                    if coff + 0x24 <= rb {
                        created = filetime_to_unix(u64_at(&rec, coff));
                        modified = filetime_to_unix(u64_at(&rec, coff + 8));
                        accessed = filetime_to_unix(u64_at(&rec, coff + 0x18));
                        readonly = u32_at(&rec, coff + 0x20) & 0x1 != 0;
                    }
                }
                _ => {}
            }
            Ok(())
        });
        let parent_inode = if parent == MFT_ROOT || n == MFT_ROOT {
            Inode::ROOT
        } else if parent > 0 {
            Inode {
                index: parent as usize,
                generation: 1,
            }
        } else {
            Inode::ROOT
        };
        Ok(Stat {
            name: Name::new(core::str::from_utf8(&name_buf[..name_len]).unwrap_or("?"))?,
            is_dir,
            size,
            readonly: true,
            parent: parent_inode,
            created,
            accessed,
            modified,
        })
    }

    /// Duyệt mọi mục index (thư mục): $INDEX_ROOT + quét phẳng các block
    /// INDX của $INDEX_ALLOCATION. Mỗi mục nằm đúng một node nên quét phẳng
    /// không trùng lặp. Callback nhận (mft_ref, nội dung $FILE_NAME).
    fn for_each_dir_entry(
        &self,
        disk: &mut Disk,
        inode: Inode,
        visit: &mut dyn FnMut(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let rb = self.record_bytes as usize;
        let mut rec = [0u8; MAX_RECORD];
        let n = self.record_number(inode)?;
        self.read_record(disk, n, &mut rec)?;
        if rec[0x16] & 0x02 == 0 {
            return Err("Không phải thư mục NTFS.");
        }
        let root = Self::find_attr(&rec, rb, ATTR_INDEX_ROOT)
            .ok_or("Thư mục NTFS thiếu $INDEX_ROOT.")?;
        let roff = root + u16_at(&rec, root + 0x14) as usize;
        let rlen = u32_at(&rec, root + 0x10) as usize;
        // Header $INDEX_ROOT (0x10 byte) + INDEX_HEADER tại `ih = roff + 0x10`
        // (0x10 byte): entries_offset và index_length đều tính tương đối từ `ih`.
        if roff + 0x20 > rb || roff + rlen > rb || rlen < 0x20 {
            return Err("$INDEX_ROOT NTFS bị hỏng.");
        }
        let ih = roff + 0x10;
        let has_alloc = (rec[ih + 0x0C] & 0x01) != 0;
        let block_bytes = u32_at(&rec, roff + 0x08) as usize;
        let entries_off = ih + u32_at(&rec, ih) as usize;
        let entries_end = ih + u32_at(&rec, ih + 4) as usize;
        if entries_off < ih + 0x10 || entries_off > entries_end || entries_end > roff + rlen {
            return Err("$INDEX_ROOT NTFS bị hỏng.");
        }
        Self::for_index_entries(&rec[entries_off..entries_end], visit)?;
        if !has_alloc {
            return Ok(());
        }
        // $INDEX_ALLOCATION có thể nằm ở bản ghi mở rộng qua $ATTRIBUTE_LIST.
        let mut ext = [0u8; MAX_RECORD];
        let (src, aoff) = match Self::find_attr(&rec, rb, ATTR_INDEX_ALLOC) {
            Some(a) => (&rec as &[u8], a),
            None => match self.find_attr_via_list(disk, &rec, rb, ATTR_INDEX_ALLOC, &mut ext)? {
                Some(off) => (&ext as &[u8], off),
                None => return Ok(()), // Chỉ có $INDEX_ROOT: thư mục nhỏ.
            },
        };
        if src[aoff + 8] != 1 {
            return Ok(());
        }
        let ro = aoff + u16_at(src, aoff + 0x20) as usize;
        let re = aoff + u32_at(src, aoff + 4) as usize;
        if ro >= re || re > src.len() {
            return Err("Runlist $INDEX_ALLOCATION bị hỏng.");
        }
        let flags = u16_at(src, aoff + 0x0C);
        if flags & 0x4000 != 0 {
            return Err("Thư mục NTFS mã hoá — không đọc được.");
        }
        if flags & 0x0001 != 0 {
            return Err("Thư mục NTFS nén — chưa hỗ trợ.");
        }
        if !(512..=MAX_RECORD).contains(&block_bytes) {
            return Err("Kích thước block index NTFS không hỗ trợ.");
        }
        let mut runs = [0u8; MAX_RUN_BYTES];
        let runs_len = (re - ro).min(runs.len());
        runs[..runs_len].copy_from_slice(&src[ro..ro + runs_len]);
        let mut block = [0u8; MAX_RECORD];
        let mut vcn = 0u64;
        let bb = block_bytes as u64;
        let alloc_size = u64_at(src, aoff + 0x30);
        while vcn * bb < alloc_size {
            let n = self.read_stream(
                disk,
                &runs[..runs_len],
                u64_at(src, aoff + 0x30),
                vcn * block_bytes as u64,
                &mut block[..block_bytes],
            )?;
            if n == 0 {
                break;
            }
            if &block[..4] != b"INDX" {
                vcn += 1;
                continue;
            }
            apply_fixup(&mut block[..block_bytes], block_bytes)?;
            // Header INDX: 0x00..0x18 là record header, 0x18..0x28 là INDEX_HEADER
            // (entries_offset tại 0x18 và index_length tại 0x1C đều tương đối từ 0x18).
            let ih = 0x18usize;
            if block_bytes < ih + 0x10 {
                return Err("Block INDX NTFS bị hỏng.");
            }
            let e_off = ih + u32_at(&block, ih) as usize;
            let e_end = ih + u32_at(&block, ih + 4) as usize;
            if e_off < ih + 0x10 || e_off > e_end || e_end > block_bytes {
                return Err("Block INDX NTFS bị hỏng.");
            }
            Self::for_index_entries(&block[e_off..e_end], visit)?;
            vcn += 1;
        }
        Ok(())
    }

    /// Duyệt các INDEX_ENTRY trong một node `$I30`; key tại `pos + 0x10` (dài
    /// `key_len` tại `pos + 0x0A`) chính là thân `$FILE_NAME` trực tiếp.
    fn for_index_entries(
        entries: &[u8],
        visit: &mut dyn FnMut(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut pos = 0usize;
        while pos + 0x10 <= entries.len() {
            let elen = u16_at(entries, pos + 8) as usize;
            if elen < 0x10 || pos + elen > entries.len() {
                break;
            }
            let key_len = u16_at(entries, pos + 0x0A) as usize;
            let flags = u16_at(entries, pos + 0x0C);
            if flags & 0x0002 != 0 {
                break;
            }
            if key_len >= 0x42 && 0x10 + key_len <= elen {
                let mft_ref = u64_at(entries, pos) & 0x0000_FFFF_FFFF_FFFF;
                let content = &entries[pos + 0x10..pos + 0x10 + key_len];
                let name_chars = content[0x40] as usize;
                let namespace = content[0x41];
                // Bỏ qua alias DOS 8.3 (namespace == 2) và các bản ghi hệ thống MFT 0..15 ($MFT, $Volume...).
                if namespace != 2 && mft_ref >= 16 && 0x42 + name_chars * 2 <= content.len() {
                    visit(mft_ref, content)?;
                }
            }
            pos += elen;
        }
        Ok(())
    }
}

/// Kết quả tìm $DATA của một tệp.
struct DataStream {
    /// Dải byte runlist trong `rec` nếu non-resident.
    runs: core::ops::Range<usize>,
    /// Dải byte nội dung trong `rec` nếu resident.
    resident: core::ops::Range<usize>,
    size: u64,
}

impl FileSystem for NtfsFs {
    fn root(&self) -> Inode {
        Inode::ROOT
    }
    fn stat(&self, inode: Inode) -> Result<Stat> {
        if !self.mounted {
            return Err("NTFS chưa gắn kết.");
        }
        if inode == Inode::ROOT {
            return Ok(Stat {
                name: Name::EMPTY,
                is_dir: true,
                size: 0,
                readonly: true,
                parent: Inode::ROOT,
                created: 0,
                accessed: 0,
                modified: 0,
            });
        }
        let mut guard = self.disk.lock();
        let disk = guard.as_mut().ok_or("NTFS chưa gắn kết.")?;
        self.stat_of(disk, inode)
    }
    fn readdir(
        &mut self,
        inode: Inode,
        visit: &mut dyn FnMut(Inode, Stat) -> Result<()>,
    ) -> Result<()> {
        if !self.mounted {
            return Err("NTFS chưa gắn kết.");
        }
        let mut guard = self.disk.lock();
        let disk = guard.as_mut().ok_or("NTFS chưa gắn kết.")?;
        // Dựng Stat ngay từ $FILE_NAME trong index (đủ: tên, kích thước,
        // thời gian, cờ thư mục) — không phải đọc lại từng bản ghi MFT.
        let stat_parent = if inode == Inode::ROOT { Inode::ROOT } else { inode };
        let mut listed = 0usize;
        // Thư mục lớn hơn 64 mục (System32, Program Files...): hiện 64 mục
        // ĐẦU TIÊN rồi DỪNG NGAY việc duyệt $INDEX_ROOT/$INDEX_ALLOCATION
        // (tín hiệu LIST_FULL) thay vì trả lỗi — lỗi làm danh sách trắng và
        // duyệt nốt hàng trăm block INDX là hàng nghìn lần đọc sector PIO.
        let listed_result = self.for_each_dir_entry(disk, inode, &mut |mft_ref, content| {
            let name_chars = content[0x40] as usize;
            let name_end = (0x42 + name_chars * 2).min(content.len());
            let mut buf = [0u8; 32];
            let len = utf16_bytes_to_utf8(&content[0x42..name_end], &mut buf);
            if len == 0 {
                return Ok(());
            }
            if listed >= MAX_LISTED {
                return Err(LIST_FULL);
            }
            listed += 1;
            let is_dir = (u32_at(content, 0x38) & 0x1000_0010) != 0;
            let size = if is_dir { 0 } else { u64_at(content, 0x30) };
            // Tên mục lỗi (ví dụ vượt 32 byte) không được huỷ toàn bộ danh
            // sách thư mục: bỏ qua mục đó, duyệt tiếp mục khác.
            let name = match Name::new(core::str::from_utf8(&buf[..len]).unwrap_or("?")) {
                Ok(n) => n,
                Err(_) => return Ok(()),
            };
            visit(
                Inode {
                    index: mft_ref as usize,
                    generation: 1,
                },
                Stat {
                    name,
                    is_dir,
                    size,
                    readonly: true,
                    parent: stat_parent,
                    created: filetime_to_unix(u64_at(content, 0x08)),
                    accessed: filetime_to_unix(u64_at(content, 0x20)),
                    modified: filetime_to_unix(u64_at(content, 0x10)),
                },
            )
        });
        match listed_result {
            Err(e) if e == LIST_FULL => Ok(()),
            other => other,
        }
    }
    fn create(&mut self, _parent: Inode, _name: &str, _directory: bool) -> Result<Inode> {
        Err("NTFS chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn remove(&mut self, _inode: Inode) -> Result<()> {
        Err("NTFS chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn rename(&mut self, _inode: Inode, _name: &str) -> Result<()> {
        Err("NTFS chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn read_at(&mut self, inode: Inode, offset: u64, out: &mut [u8]) -> Result<usize> {
        if !self.mounted {
            return Err("NTFS chưa gắn kết.");
        }
        if out.is_empty() {
            return Ok(0);
        }
        let mut guard = self.disk.lock();
        let disk = guard.as_mut().ok_or("NTFS chưa gắn kết.")?;
        let mut rec = [0u8; MAX_RECORD];
        let data = self.data_stream(disk, inode, &mut rec)?;
        if !data.resident.is_empty() {
            let start = data.resident.start;
            let avail = (data.resident.end - start) as u64;
            let want = (out.len() as u64).min(avail.saturating_sub(offset)) as usize;
            out[..want].copy_from_slice(&rec[start + offset as usize..start + offset as usize + want]);
            return Ok(want);
        }
        let mut runs = [0u8; MAX_RUN_BYTES];
        let rlen = data.runs.end - data.runs.start;
        if rlen > runs.len() {
            return Err("Runlist $DATA NTFS quá dài.");
        }
        runs[..rlen].copy_from_slice(&rec[data.runs.start..data.runs.end]);
        self.read_stream(disk, &runs[..rlen], data.size, offset, out)
    }
    fn write_at(&mut self, _inode: Inode, _offset: u64, _data: &[u8]) -> Result<usize> {
        Err("NTFS chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn truncate(&mut self, _inode: Inode, _size: u64) -> Result<()> {
        Err("NTFS chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn replace(&mut self, _inode: Inode, _data: &[u8]) -> Result<()> {
        Err("NTFS chỉ hỗ trợ đọc (chế độ cứu hộ).")
    }
    fn sync(&mut self) -> Result<()> {
        Ok(())
    }
}

/// Đọc Volume Label của phân vùng NTFS (bản ghi `$Volume` #3, attribute
/// `$VOLUME_NAME` `0x60` — lưu ý `0x70` là `$VOLUME_INFORMATION`) mà không cần
/// mount đầy đủ. Ghi chuỗi UTF-8 (hỗ trợ cả tiếng Việt và nhãn > 11 ký tự như
/// `"System Reserved"`) vào `out`, trả về `Some(len)` (`Some(0)` nếu phân vùng
/// NTFS hợp lệ nhưng không đặt nhãn); trả về `None` nếu cấu trúc MFT hỏng.
pub fn volume_label(d: &mut impl BlockDevice, start: u64, out: &mut [u8]) -> Option<usize> {
    let mut bs: Sector = [0; 512];
    d.read(start, &mut bs).ok()?;
    if crate::install_disk::detect_fs_name(&bs) != Some("NTFS") {
        return None;
    }
    let cluster_bytes = bpb_cluster_bytes(bs[13]);
    let mft_lcn_signed = i64::from_le_bytes(bs[48..56].try_into().ok()?);
    let cpr = bs[64] as i8;
    let log = |reason: &str| {
        // Ghi vào RAM log ring buffer (xem được trong app System Log trên
        // máy thật, không cần cổng serial) — log_info đồng thời in serial.
        let mut m = Msg::new();
        let _ = core::write!(
            m,
            "[NTFS-LBL] {} (start={} clus={} mftlc={} cpr={})",
            reason,
            start,
            cluster_bytes,
            mft_lcn_signed,
            cpr
        );
        log_ntfs(m.text());
    };
    if mft_lcn_signed <= 0 || cpr == 0 || !(512..=(2 << 20)).contains(&cluster_bytes) {
        log("boot sector tham số không hỗ trợ");
        return None;
    }
    let mft_lcn = mft_lcn_signed as u64;
    let record_bytes: u64 = if cpr > 0 {
        (cpr as u64).checked_mul(cluster_bytes)?
    } else {
        1u64 << cpr.unsigned_abs().min(31)
    };
    if !(1024..=MAX_RECORD as u64).contains(&record_bytes) {
        log("kích thước bản ghi MFT ngoài 1-4 KiB");
        return None;
    }
    let rb = record_bytes as usize;
    // Bản ghi #0 ($MFT) nằm tại vị trí cố định.
    let mut rec = [0u8; MAX_RECORD];
    let base_lba = (start as u64).checked_add(mft_lcn.checked_mul(cluster_bytes)? / 512)?;
    let mut sector: Sector = [0; 512];
    for i in 0..rb / 512 {
        if d.read(base_lba + i as u64, &mut sector).is_err() {
            log("đọc $MFT #0 thất bại");
            return None;
        }
        rec[i * 512..(i + 1) * 512].copy_from_slice(&sector);
    }
    if let Err(e) = apply_fixup(&mut rec[..rb], rb) {
        log(e);
        return None;
    }
    // $DATA của $MFT cho biết bản đồ cluster của bảng MFT.
    let Some(data) = NtfsFs::find_attr(&rec, rb, ATTR_DATA) else {
        log("$MFT #0 không có $DATA");
        return None;
    };
    if rec[data + 8] != 1 || u64_at(&rec, data + 0x10) != 0 {
        log("$DATA của $MFT không phải non-resident vcn0");
        return None;
    }
    let mft_size = u64_at(&rec, data + 0x30);
    let roff = data + u16_at(&rec, data + 0x20) as usize;
    let rend = data + u32_at(&rec, data + 4) as usize;
    if roff >= rend || rend > rb {
        log("runlist $MFT vượt bản ghi");
        return None;
    }
    let mft_runs = &rec[roff..rend];
    // Bản ghi #3 ($Volume) đọc trực tiếp qua runlist của $MFT — không bị cắt ngắn.
    let off = 3 * record_bytes;
    if off + record_bytes > mft_size {
        log("bản ghi $Volume ngoài vùng $MFT");
        return None;
    }
    let mut vol = [0u8; MAX_RECORD];
    if stream_read(
        start as u64,
        cluster_bytes,
        d,
        mft_runs,
        mft_size,
        off,
        &mut vol[..rb],
    )
    .is_err()
    {
        log("đọc $Volume qua runlist thất bại");
        return None;
    }
    if let Err(e) = apply_fixup(&mut vol[..rb], rb) {
        log(e);
        return None;
    }
    // Tìm $VOLUME_NAME (0x60) trực tiếp, hoặc qua $ATTRIBUTE_LIST (0x20) nếu
    // bản ghi $Volume có bản ghi mở rộng.
    let mut attr_opt = NtfsFs::find_attr(&vol, rb, ATTR_VOLUME_NAME);
    if attr_opt.is_none() {
        if let Some(list) = NtfsFs::find_attr(&vol, rb, ATTR_ATTRIBUTE_LIST) {
            let mut content = [0u8; MAX_ATTR_LIST];
            let list_len = if vol[list + 8] == 1 {
                let lroff = list + u16_at(&vol, list + 0x20) as usize;
                let lrend = list + u32_at(&vol, list + 4) as usize;
                if lroff < lrend && lrend <= rb {
                    let lsize = u64_at(&vol, list + 0x30);
                    stream_read(
                        start as u64,
                        cluster_bytes,
                        d,
                        &vol[lroff..lrend],
                        lsize,
                        0,
                        &mut content,
                    )
                    .unwrap_or(0)
                } else {
                    0
                }
            } else {
                let lcoff = list + u16_at(&vol, list + 0x14) as usize;
                let lclen = (u32_at(&vol, list + 0x10) as usize).min(content.len());
                if lcoff + lclen <= rb {
                    content[..lclen].copy_from_slice(&vol[lcoff..lcoff + lclen]);
                    lclen
                } else {
                    0
                }
            };
            let mut pos = 0usize;
            while pos + 24 <= list_len {
                let atype = u32_at(&content, pos);
                let elen = u16_at(&content, pos + 4) as usize;
                if atype == 0xFFFF_FFFF || elen < 24 || pos + elen > list_len {
                    break;
                }
                if atype == ATTR_VOLUME_NAME && content[pos + 6] == 0 && u64_at(&content, pos + 8) == 0 {
                    let mft_ref = u64_at(&content, pos + 0x10) & 0x0000_FFFF_FFFF_FFFF;
                    let ext_off = mft_ref.saturating_mul(record_bytes);
                    if mft_ref != 0 && mft_ref != 3 && ext_off + record_bytes <= mft_size {
                        let mut ext = [0u8; MAX_RECORD];
                        if stream_read(
                            start as u64,
                            cluster_bytes,
                            d,
                            mft_runs,
                            mft_size,
                            ext_off,
                            &mut ext[..rb],
                        )
                        .is_ok()
                            && apply_fixup(&mut ext[..rb], rb).is_ok()
                        {
                            if let Some(found) = NtfsFs::find_attr(&ext, rb, ATTR_VOLUME_NAME) {
                                vol[..rb].copy_from_slice(&ext[..rb]);
                                attr_opt = Some(found);
                                break;
                            }
                        }
                    }
                }
                pos += elen;
            }
        }
    }

    let Some(attr) = attr_opt else {
        if NtfsFs::find_attr(&vol, rb, ATTR_VOLUME_INFO).is_some() {
            let mut m = Msg::new();
            let _ = core::write!(m, "[NTFS-LBL] start={} nhãn=(trống, không có 0x60)", start);
            log_ntfs(m.text());
            return Some(0);
        }
        log("$Volume không có $VOLUME_NAME (0x60)");
        return None;
    };
    if vol[attr + 8] != 0 {
        log("$VOLUME_NAME không resident");
        return None;
    }
    let coff = attr + u16_at(&vol, attr + 0x14) as usize;
    let clen = u32_at(&vol, attr + 0x10) as usize;
    if coff + clen > rb {
        log("$VOLUME_NAME vượt bản ghi");
        return None;
    }
    if clen == 0 {
        let mut m = Msg::new();
        let _ = core::write!(m, "[NTFS-LBL] start={} nhãn=(trống)", start);
        log_ntfs(m.text());
        return Some(0);
    }
    let raw_len = utf16_bytes_to_utf8(&vol[coff..coff + clen], out);
    let trimmed = core::str::from_utf8(&out[..raw_len])
        .unwrap_or("")
        .trim_end_matches([' ', '\0'])
        .len();
    let mut m = Msg::new();
    let _ = core::write!(
        m,
        "[NTFS-LBL] start={} nhãn={}",
        start,
        core::str::from_utf8(&out[..trimmed]).unwrap_or("?")
    );
    log_ntfs(m.text());
    Some(trimmed)
}

// ============================================================================
// NTFS GHI CƠ BẢN — xuất file .txt vào phân vùng NTFS.
// Chỉ hỗ trợ ghi file nhỏ (resident $DATA, tối đa ~900 bytes) vào thư mục gốc.
// ============================================================================

/// Thông tin NTFS cần thiết để ghi.
struct NtfsWriteCtx {
    volume_lba: u64,
    cluster_bytes: u64,
    mft_lcn: u64,
    mft_runs: [u8; MAX_RUN_BYTES],
    mft_runs_len: usize,
    mft_size: u64,
    record_bytes: u64,
}

fn put16(b: &mut [u8], o: usize, v: u16) {
    b[o..o + 2].copy_from_slice(&v.to_le_bytes());
}
fn put32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}
fn put64(b: &mut [u8], o: usize, v: u64) {
    b[o..o + 8].copy_from_slice(&v.to_le_bytes());
}

/// Đọc $BITMAP (MFT record #7) để tìm cluster trống.
fn read_bitmap(ctx: &NtfsWriteCtx, disk: &mut Disk, out: &mut [u8]) -> Result<usize> {
    let rb = ctx.record_bytes as usize;
    let mut rec = [0u8; MAX_RECORD];
    let off = 7u64 * ctx.record_bytes;
    if off + ctx.record_bytes > ctx.mft_size {
        return Err("$Bitmap ngoài vùng MFT");
    }
    let mut runs = [0u8; MAX_RUN_BYTES];
    runs[..ctx.mft_runs_len].copy_from_slice(&ctx.mft_runs[..ctx.mft_runs_len]);
    let n = stream_read(
        ctx.volume_lba,
        ctx.cluster_bytes,
        disk,
        &runs[..ctx.mft_runs_len],
        ctx.mft_size,
        off,
        &mut rec[..rb],
    )?;
    if n < rb {
        return Err("Đọc $Bitmap bản ghi không đầy.");
    }
    apply_fixup(&mut rec[..rb], rb)?;
    let Some(data_off) = NtfsFs::find_attr(&rec, rb, ATTR_DATA) else {
        return Err("$Bitmap không có $DATA");
    };
    if rec[data_off + 8] == 0 {
        let val_len = u32_at(&rec, data_off + 0x10) as usize;
        let val_off = data_off + u16_at(&rec, data_off + 0x14) as usize;
        let n = val_len.min(out.len());
        out[..n].copy_from_slice(&rec[val_off..val_off + n]);
        return Ok(n);
    }
    let roff = data_off + u16_at(&rec, data_off + 0x20) as usize;
    let rend = data_off + u32_at(&rec, data_off + 4) as usize;
    let size = u64_at(&rec, data_off + 0x30);
    stream_read(
        ctx.volume_lba,
        ctx.cluster_bytes,
        disk,
        &rec[roff..rend],
        size,
        0,
        out,
    )
}

/// Tìm cluster trống đầu tiên trong bitmap.
fn find_free_cluster(bitmap: &[u8], bitmap_len: usize, total_clusters: u64) -> Option<u64> {
    for i in 0..bitmap_len {
        let b = bitmap[i];
        if b == 0xFF { continue; }
        for bit in 0..8u8 {
            if b & (1 << bit) == 0 {
                let cluster = (i as u64) * 8 + bit as u64;
                if cluster < total_clusters {
                    return Some(cluster);
                }
            }
        }
    }
    None
}

/// Tìm MFT record trống bắt đầu từ record 16.
fn find_free_mft_record(ctx: &NtfsWriteCtx, disk: &mut Disk) -> Option<u64> {
    let rb = ctx.record_bytes as usize;
    let mut rec = [0u8; MAX_RECORD];
    let mut runs = [0u8; MAX_RUN_BYTES];
    runs[..ctx.mft_runs_len].copy_from_slice(&ctx.mft_runs[..ctx.mft_runs_len]);
    for n in 16u64.. {
        let off = n * ctx.record_bytes;
        if off + ctx.record_bytes > ctx.mft_size { break; }
        let nr = stream_read(
            ctx.volume_lba,
            ctx.cluster_bytes,
            disk,
            &runs[..ctx.mft_runs_len],
            ctx.mft_size,
            off,
            &mut rec[..rb],
        ).ok()?;
        if nr < rb { break; }
        apply_fixup(&mut rec[..rb], rb).ok()?;
        if &rec[0..4] != b"FILE" { continue; }
        let flags = u16_at(&rec, 0x16);
        if flags & 0x1 == 0 { return Some(n); }
    }
    None
}

/// Ghi MFT record mới với các attributes cơ bản.
fn write_mft_record(
    ctx: &NtfsWriteCtx,
    disk: &mut Disk,
    mft_ref: u64,
    filename: &str,
    data: &[u8],
) -> Result<()> {
    let rb = ctx.record_bytes as usize;
    let mut rec = [0u8; MAX_RECORD];
    for b in rec.iter_mut() { *b = 0; }

    rec[0..4].copy_from_slice(b"FILE");
    put16(&mut rec, 0x04, 0x3C);
    put16(&mut rec, 0x06, 1);
    put16(&mut rec, 0x10, 1);
    put16(&mut rec, 0x12, 1);
    put16(&mut rec, 0x14, 0x38);
    put16(&mut rec, 0x16, 0x01);

    let name_chars = filename.chars().count();
    let file_name_len = 0x42 + name_chars * 2;
    let data_attr_len = 0x18 + data.len();
    let si_len = 0x38;

    let si_off = 0x38;
    let fn_off = si_off + si_len;
    let data_off = fn_off + file_name_len;
    let total_used = data_off + data_attr_len;
    if total_used > rb { return Err("MFT record quá nhỏ."); }

    put32(&mut rec, 0x18, total_used as u32);
    put32(&mut rec, 0x1C, rb as u32);

    // $STANDARD_INFORMATION
    put32(&mut rec, si_off, ATTR_STANDARD);
    put32(&mut rec, si_off + 4, si_len as u32);
    rec[si_off + 8] = 0;
    rec[si_off + 9] = 0;
    put16(&mut rec, si_off + 0x0A, 0);
    put16(&mut rec, si_off + 0x0C, 0);
    put16(&mut rec, si_off + 0x0E, 1);
    put32(&mut rec, si_off + 0x10, 0x48);
    put16(&mut rec, si_off + 0x14, (si_off + 0x20) as u16);
    rec[si_off + 0x16] = 0;
    rec[si_off + 0x17] = 0;

    // $FILE_NAME
    put32(&mut rec, fn_off, ATTR_FILE_NAME);
    put32(&mut rec, fn_off + 4, file_name_len as u32);
    rec[fn_off + 8] = 0;
    rec[fn_off + 9] = 0;
    put16(&mut rec, fn_off + 0x0A, 0);
    put16(&mut rec, fn_off + 0x0C, 0);
    put16(&mut rec, fn_off + 0x0E, 2);
    let val_off = fn_off + 0x42;
    put64(&mut rec, val_off, 5);
    put64(&mut rec, val_off + 0x28, data.len() as u64);
    put64(&mut rec, val_off + 0x30, data.len() as u64);
    put32(&mut rec, val_off + 0x38, 0x20);
    put32(&mut rec, val_off + 0x3C, 0);
    rec[val_off + 0x40] = name_chars as u8;
    rec[val_off + 0x41] = 1;
    let mut name_pos = val_off + 0x42;
    for ch in filename.chars() {
        let code = ch as u16;
        rec[name_pos] = code as u8;
        rec[name_pos + 1] = (code >> 8) as u8;
        name_pos += 2;
    }

    // $DATA (resident)
    put32(&mut rec, data_off, ATTR_DATA);
    put32(&mut rec, data_off + 4, data_attr_len as u32);
    rec[data_off + 8] = 0;
    rec[data_off + 9] = 0;
    put16(&mut rec, data_off + 0x0A, 0);
    put16(&mut rec, data_off + 0x0C, 0);
    put16(&mut rec, data_off + 0x0E, 1);
    put32(&mut rec, data_off + 0x10, data.len() as u32);
    put16(&mut rec, data_off + 0x14, (data_off + 0x18) as u16);
    rec[data_off + 0x16] = 0;
    rec[data_off + 0x17] = 0;
    rec[data_off + 0x18..data_off + 0x18 + data.len()].copy_from_slice(data);

    // Ghi record vào đĩa
    let off = mft_ref * ctx.record_bytes;
    let mut sector_buf: Sector = [0; 512];
    for i in 0..(rb / 512) {
        let sector_lba = (off / 512) + i as u64;
        disk.read(sector_lba, &mut sector_buf)?;
        let rec_start = i * 512;
        sector_buf[..512].copy_from_slice(&rec[rec_start..rec_start + 512]);
        apply_fixup(&mut sector_buf[..512], 512)?;
        disk.write(sector_lba, &sector_buf)?;
    }
    disk.flush()?;
    Ok(())
}

/// Xuất dữ liệu log ra file .txt trên phân vùng NTFS.
/// Ghi file `EASYOS_LOG_YYYYMMDD_HHMMSS.TXT` vào thư mục gốc.
pub fn ntfs_export_log(disk: &mut Disk, start: u64, filename: &str, data: &[u8]) -> core::result::Result<(), &'static str> {
    // Đọc boot sector
    let mut bs: Sector = [0; 512];
    disk.read(start, &mut bs)?;
    if crate::install_disk::detect_fs_name(&bs) != Some("NTFS") {
        return Err("Không phải phân vùng NTFS.");
    }
    let cluster_bytes = bpb_cluster_bytes(bs[13]);
    let mft_lcn_signed = i64::from_le_bytes(bs[48..56].try_into().map_err(|_| "MFT LCN lỗi")?);
    let cpr = bs[64] as i8;
    if mft_lcn_signed <= 0 || cpr == 0 || !(512..=(2 << 20)).contains(&cluster_bytes) {
        return Err("Boot sector NTFS không hỗ trợ.");
    }
    let mft_lcn = mft_lcn_signed as u64;
    let record_bytes: u64 = if cpr > 0 { cpr as u64 * cluster_bytes } else { 1u64 << cpr.unsigned_abs().min(31) };
    if !(1024..=MAX_RECORD as u64).contains(&record_bytes) {
        return Err("Kích thước bản ghi MFT không hỗ trợ.");
    }
    let rb = record_bytes as usize;

    // Đọc $MFT #0 để lấy runlist
    let mut rec = [0u8; MAX_RECORD];
    let base_lba = start + mft_lcn * cluster_bytes / 512;
    let mut sector: Sector = [0; 512];
    for i in 0..rb / 512 {
        disk.read(base_lba + i as u64, &mut sector)?;
        rec[i * 512..(i + 1) * 512].copy_from_slice(&sector);
    }
    apply_fixup(&mut rec[..rb], rb)?;
    // Tìm $DATA attribute của $MFT #0
    let Some(data_off) = NtfsFs::find_attr(&rec, rb, ATTR_DATA) else {
        return Err("$MFT #0 không có $DATA");
    };
    if rec[data_off + 8] != 1 || u64_at(&rec, data_off + 0x10) != 0 {
        return Err("$DATA của $MFT không phải non-resident.");
    }
    let mft_size_val = u64_at(&rec, data_off + 0x30);
    let roff = data_off + u16_at(&rec, data_off + 0x20) as usize;
    let rend = data_off + u32_at(&rec, data_off + 4) as usize;
    let mft_runs = &rec[roff..rend];

    let ctx = NtfsWriteCtx {
        volume_lba: start,
        cluster_bytes,
        mft_lcn,
        mft_runs: {
            let mut r = [0u8; MAX_RUN_BYTES];
            r[..mft_runs.len()].copy_from_slice(mft_runs);
            r
        },
        mft_runs_len: mft_runs.len(),
        mft_size: mft_size_val,
        record_bytes,
    };

    // Đọc $BITMAP để tìm cluster trống
    let total_clusters = (ctx.mft_size / ctx.cluster_bytes).max(1);
    let bitmap_len = (total_clusters / 8).min(65536) as usize;
    let mut bitmap = [0u8; 65536];
    let bitmap_n = read_bitmap(&ctx, disk, &mut bitmap)?;
    let Some(free_cluster) = find_free_cluster(&bitmap[..bitmap_n], bitmap_n, total_clusters) else {
        return Err("Không tìm thấy cluster trống.");
    };

    // Tìm MFT record trống
    let Some(mft_ref) = find_free_mft_record(&ctx, disk) else {
        return Err("Không tìm thấy MFT record trống.");
    };

    // Ghi data vào cluster đã chọn
    let cluster_start_lba = start + free_cluster * cluster_bytes / 512;
    let sectors_per_cluster = (cluster_bytes / 512) as u64;
    for i in 0..sectors_per_cluster {
        let mut sector_buf = [0u8; 512];
        let data_offset = (i * 512) as usize;
        if data_offset < data.len() {
            let end = (data_offset + 512).min(data.len());
            sector_buf[..end - data_offset].copy_from_slice(&data[data_offset..end]);
        }
        disk.write(cluster_start_lba + i, &sector_buf)?;
    }
    disk.flush()?;

    // Ghi MFT record
    write_mft_record(&ctx, disk, mft_ref, filename, data)?;

    Ok(())
}
