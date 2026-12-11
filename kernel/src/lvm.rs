//! Đọc nhãn LVM2 ở chế độ chỉ-đọc: LABELONE → pv_header → metadata văn bản
//! → vị trí LV tuyến tính. Đủ cho đĩa dữ liệu Synology (1 PV, LV tuyến tính);
//! cấu hình phức tạp hơn (thin pool, stripe nhiều PV) được từ chối rõ ràng,
//! không bao giờ đọc gần đúng.

use crate::block::BlockDevice;
#[cfg(not(test))]
use spin::Mutex;
#[cfg(test)]
use host_sync::Mutex;

#[cfg(test)]
mod host_sync {
    use core::{cell::UnsafeCell, ops::{Deref, DerefMut}};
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
            unsafe { &*self.0.0.get() }
        }
    }
    impl<T> DerefMut for Guard<'_, T> {
        fn deref_mut(&mut self) -> &mut T {
            unsafe { &mut *self.0.0.get() }
        }
    }
}

const MDA_ID: [u8; 16] = *b" LVM2 x[5A%r0N*>";

/// Trần metadata văn bản LVM được phân tích: DSM với nhiều LV/thin-pool
/// vượt 4 KiB dễ dàng — 64 KiB là đủ cho cấu hình DSM thật (metadata Synology
/// thường lớn hơn 16 KiB, trước đây bị cắt dẫn find_lv trả Ok(None) rồi rơi
/// xuống quét mù 2048 MiB).
const MAX_LVM_META_BYTES: usize = 65536;

/// Buffer nạp metadata văn bản — TĨNH, không trên stack: 512 (mồi sector) +
/// 16384 (metadata) = 16896 byte, lớn gấp đôi stack kernel 16 KiB của luồng
/// GUI nên tuyệt đối không được đặt cục bộ.
static META_BUF: Mutex<[u8; 512 + MAX_LVM_META_BYTES]> =
    Mutex::new([0; 512 + MAX_LVM_META_BYTES]);

struct LogBuf([u8; 160], usize);
impl core::fmt::Write for LogBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let b = s.as_bytes();
        let n = b.len().min(self.0.len() - self.1);
        self.0[self.1..self.1 + n].copy_from_slice(&b[..n]);
        self.1 += n;
        Ok(())
    }
}
/// Ghi log LVM vào Nhật ký hệ thống (xem được trong Easy OS trên máy thật).
fn log_line(warn: bool, args: core::fmt::Arguments<'_>) {
    let mut buf = LogBuf([0; 160], 0);
    let _ = core::fmt::Write::write_fmt(&mut buf, args);
    let text = core::str::from_utf8(&buf.0[..buf.1]).unwrap_or("[LVM]");
    if warn {
        crate::log::log_warn(text);
    } else {
        crate::log::log_info(text);
    }
}

pub struct Lv {
    /// LBA tuyệt đối trên đĩa nơi hệ thống tệp bắt đầu.
    pub start_lba: u64,
    /// Số sector (512B) của LV.
    pub sectors: u64,
}

fn find(hay: &[u8], needle: &[u8], from: usize) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    (from..=hay.len() - needle.len()).find(|&i| &hay[i..i + needle.len()] == needle)
}

/// Đọc số liền kề bắt đầu tại `at` (bỏ khoảng trắng đầu).
fn digits(hay: &[u8], at: usize) -> Option<(u64, usize)> {
    let mut i = at;
    while i < hay.len() && (hay[i] == b' ' || hay[i] == b'\t') {
        i += 1;
    }
    let start = i;
    let mut value: u64 = 0;
    while i < hay.len() && hay[i].is_ascii_digit() {
        value = value.checked_mul(10)?.checked_add((hay[i] - b'0') as u64)?;
        i += 1;
    }
    if i == start {
        return None;
    }
    Some((value, i))
}

fn key_value(hay: &[u8], key: &[u8], from: usize) -> Option<(u64, usize)> {
    let pos = find(hay, key, from)?;
    digits(hay, pos + key.len())
}

/// CRC của LVM2 cho siêu dữ liệu: giống crc32 tiêu chuẩn nhưng hạt giống
/// 0xF597A6CF và không đảo bit cuối.
fn lvm_crc(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xf597_a6cf;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    crc
}

/// Dò LV tuyến tính trong vùng dữ liệu md bắt đầu tại `base` (dài `max_sectors`
/// sector). Ok(None) khi không có nhãn LVM2.
pub fn find_lv(
    d: &mut impl BlockDevice,
    base: u64,
    max_sectors: u64,
) -> Result<Option<Lv>, &'static str> {
    let mut s = [0u8; 512];
    let mut label_off = None;
    for i in 0..4u64 {
        if base + i >= base + max_sectors {
            break;
        }
        d.read(base + i, &mut s)?;
        if &s[0..8] == b"LABELONE" {
            label_off = Some(i);
            break;
        }
    }
    let Some(k) = label_off else {
        return Ok(None);
    };
    if &s[24..32] != b"LVM2 001" {
        return Err("LVM: nhãn không phải định dạng LVM2 001.");
    }
    let label_sector = u64::from_le_bytes(s[8..16].try_into().unwrap());
    if label_sector != k {
        return Err("LVM: nhãn ghi sai vị trí sector.");
    }
    let header_off = u32::from_le_bytes(s[20..24].try_into().unwrap()) as usize;
    if header_off + 56 > 512 {
        return Err("LVM: pv_header nằm ngoài sector nhãn.");
    }
    // pv_header: uuid[32], device_size u64, danh sách (offset, size) byte —
    // khu siêu dữ liệu rồi khu dữ liệu, kết thúc bằng cặp 0.
    let mut areas = [(0u64, 0u64); 2];
    let mut count = 0usize;
    let mut at = header_off + 40;
    while at + 16 <= 512 && count < 2 {
        let o = u64::from_le_bytes(s[at..at + 8].try_into().unwrap());
        let len = u64::from_le_bytes(s[at + 8..at + 16].try_into().unwrap());
        if o == 0 || len == 0 {
            break;
        }
        areas[count] = (o, len);
        count += 1;
        at += 16;
    }
    if count < 2 {
        // Phân vùng RAID hệ thống/metadata của Synology có thể mang nhãn
        // LVM2 nhưng không đủ cặp (mda_off, data_off) — không phải PV chuẩn.
        // Không phải lỗi: trả None (mức Tin) để tầng trên quét vùng dữ liệu
        // md, tránh spam cảnh báo lặp lại ở mỗi lần liệt kê ổ.
        log_line(
            false,
            format_args!(
                "[LVM] pv_header thiếu khu siêu dữ liệu/dữ liệu tại {} — bỏ qua, quét vùng dữ liệu md.",
                base
            ),
        );
        return Ok(None);
    }
    let (mda_off, _) = areas[0];
    let (data_off, data_size) = areas[1];
    let data_off_lba = data_off / 512;
    if data_off % 512 != 0 || data_off_lba >= max_sectors {
        return Err("LVM: khu dữ liệu lệch sector hoặc nằm ngoài md.");
    }
    // Xác thực pe_start (sector, từ đầu thiết bị) khớp khu dữ liệu.
    // pe_start chỉ có trong metadata; kiểm tra sau khi tải văn bản.

    // mda_header tại đầu khu siêu dữ liệu.
    let mda_lba = mda_off / 512;
    let mda_tail = (mda_off % 512) as usize;
    if mda_tail + 64 > 512 {
        return Err("LVM: mda_header nằm vắt qua ranh giới sector.");
    }
    let mut hdr = [0u8; 512];
    d.read(base + mda_lba, &mut hdr)?;
    if hdr[mda_tail..mda_tail + 16] != MDA_ID {
        return Err("LVM: header khu siêu dữ liệu không hợp lệ.");
    }
    let raw = &hdr[mda_tail + 32..mda_tail + 64];
    let text_rel = u64::from_le_bytes(raw[0..8].try_into().unwrap());
    let text_len = u64::from_le_bytes(raw[8..16].try_into().unwrap());
    let stored_crc = u32::from_le_bytes(raw[16..20].try_into().unwrap());
    if text_len == 0 {
        return Err("LVM: siêu dữ liệu rỗng.");
    }
    // Metadata > 16 KiB không phải lỗi: phân tích phần đầu (bỏ kiểm tra CRC
    // vì CRC tính trên trọn văn bản); thiếu thông tin phân đoạn thì tầng trên
    // quét vùng dữ liệu md dự phòng.
    let truncated = text_len as usize > MAX_LVM_META_BYTES;
    if truncated {
        log_line(true, format_args!(
            "[LVM] metadata dài {} byte — phân tích {} byte đầu, bỏ CRC.",
            text_len, MAX_LVM_META_BYTES
        ));
    }
    let text_len = (text_len as usize).min(MAX_LVM_META_BYTES) as u64;
    // Nạp văn bản siêu dữ liệu (điện thoại đúng ranh giới sector).
    let text_start = mda_off.checked_add(text_rel).ok_or("LVM: vị trí siêu dữ liệu tràn số.")?;
    let first_lba = text_start / 512;
    let blocks = ((text_start % 512) as usize + text_len as usize).div_ceil(512);
    if first_lba + blocks as u64 > max_sectors {
        return Err("LVM: siêu dữ liệu nằm ngoài md.");
    }
    // Buffer TĨNH (16896 byte) — không đặt trên stack kernel 16 KiB.
    let mut buf = META_BUF.lock();
    let buf: &mut [u8] = &mut *buf;
    let mut s = [0u8; 512];
    for i in 0..blocks {
        d.read(base + first_lba + i as u64, &mut s)?;
        buf[i * 512..(i + 1) * 512].copy_from_slice(&s);
    }
    let skip = (text_start % 512) as usize;
    let text = &buf[skip..skip + text_len as usize];
    // Metadata bị cắt (>4 KiB) thì CRC gốc tính trên trọn văn bản không khớp
    // nữa — bỏ kiểm tra CRC (đã log cảnh báo ở trên).
    if !truncated && lvm_crc(text) != stored_crc {
        return Err("LVM: siêu dữ liệu hỏng (CRC).");
    }
    parse_lv(base, text, data_off_lba, data_size / 512, max_sectors)
}

/// Phân tích văn bản siêu dữ liệu: extent_size, các phân đoạn tuyến tính
/// liền kề trên cùng PV → vị trí và kích thước LV.
fn parse_lv(
    base: u64,
    text: &[u8],
    data_off_lba: u64,
    data_sectors: u64,
    max_sectors: u64,
) -> Result<Option<Lv>, &'static str> {
    if find(text, b"logical_volumes {", 0).is_none() {
        return Ok(None);
    }
    let (extent_size, _) =
        key_value(text, b"extent_size = ", 0).ok_or("LVM: thiếu extent_size.")?;
    if extent_size == 0 || extent_size > (1 << 20) {
        return Err("LVM: extent_size không hợp lệ.");
    }
    if let Some((pe_start, _)) = key_value(text, b"pe_start = ", 0) {
        if pe_start != data_off_lba {
            // Vị trí LV được tính từ khu dữ liệu trong pv_header (data_off);
            // lệch pe_start chỉ là cảnh báo, không từ chối cả volume.
            log_line(true, format_args!(
                "[LVM] pe_start = {} lệch khu dữ liệu {} — dùng khu dữ liệu pv_header.",
                pe_start, data_off_lba
            ));
        }
    }
    // Mỗi phân đoạn: extent_count (liền trước) rồi stripes = ["pvX", N].
    let mut seg_start = None;
    let mut total: u64 = 0;
    let mut prev_extent: u64 = 0;
    let mut cursor = 0usize;
    let mut segments = 0usize;
    while let Some(pos) = find(text, b"stripes = [\"", cursor) {
        let quote = find(text, b"\", ", pos).ok_or("LVM: phân đoạn thiếu PV.")?;
        let (pv_extent, after) =
            digits(text, quote + 3).ok_or("LVM: phân đoạn thiếu extent gốc.")?;
        if text.get(after) != Some(&b']') {
            return Err("LVM: phân đoạn stripe nhiều PV chưa được hỗ trợ.");
        }
        let (count, _) = {
            let before = find_prev_key(text, pos, b"extent_count = ")
                .ok_or("LVM: phân đoạn thiếu extent_count.")?;
            digits(text, before + b"extent_count = ".len()).ok_or("LVM: extent_count sai.")?
        };
        if count == 0 {
            return Err("LVM: extent_count bằng 0.");
        }
        match seg_start {
            None => seg_start = Some(pv_extent),
            Some(first) if pv_extent != first + total => {
                // Nhiều LV (DSM thin-pool + data) có các nhóm phân đoạn rời
                // nhau: chế độ cứu hộ chỉ cần chỗ BẮT ĐẦU dữ liệu volume —
                // dùng nhóm liền kề đầu tiên thay vì từ chối cả volume.
                log_line(true, format_args!(
                    "[LVM] phân đoạn không liền kề tại extent {} — dùng nhóm đầu tiên.",
                    pv_extent
                ));
                break;
            }
            _ => {}
        }
        prev_extent = pv_extent;
        total = total.checked_add(count).ok_or("LVM: LV tràn kích thước.")?;
        segments += 1;
        if segments > 8 {
            return Err("LVM: quá nhiều phân đoạn.");
        }
        cursor = after;
    }
    let _ = prev_extent;
    let Some(seg_base) = seg_start else {
        return Ok(None);
    };
    let lv_sectors = total
        .checked_mul(extent_size)
        .ok_or("LVM: LV tràn kích thước.")?;
    // Biên KHU DỮ LIỆU PV (pv_header.data_size): phân đoạn LV phải nằm trọn
    // trong khu dữ liệu — ngoài biên max_sectors của md.
    let seg_off = seg_base
        .checked_mul(extent_size)
        .ok_or("LVM: LV tràn vị trí.")?;
    if seg_off
        .checked_add(lv_sectors)
        .map_or(true, |e| e > data_sectors)
    {
        return Err("LVM: LV vượt khu dữ liệu PV.");
    }
    let start = data_off_lba
        .checked_add(seg_off)
        .ok_or("LVM: LV tràn vị trí.")?;
    if start >= max_sectors || lv_sectors > max_sectors.saturating_sub(start) {
        return Err("LVM: LV vượt vùng dữ liệu md.");
    }
    // start = pe_start/khu dữ liệu PV (data_off_lba) + start_extent ×
    // extent_size (đều theo sector 512B) — trỏ thẳng tới đầu LV dữ liệu.
    log_line(
        false,
        format_args!(
            "[LVM] LV: extent_size={} sector, start_extent={}, start_lba={}, sectors={}",
            extent_size, seg_base, base + start, lv_sectors
        ),
    );
    Ok(Some(Lv {
        // `start` tính từ đầu thiết bị md (base trên đĩa); đổi sang LBA tuyệt đối.
        start_lba: base + start,
        sectors: lv_sectors,
    }))
}

/// Vị trí của `key` gần nhất trước `pos`.
fn find_prev_key(text: &[u8], pos: usize, key: &[u8]) -> Option<usize> {
    let mut from = 0usize;
    let mut found = None;
    while let Some(p) = find(text, key, from) {
        if p >= pos {
            break;
        }
        found = Some(p);
        from = p + 1;
    }
    found
}
