use crate::block::BlockDevice;
use crate::rtc::{self, DateTime};
use crate::serial_println;
use core::fmt::Write;
use spin::Mutex;

/// Buffer tĩnh (không tốn stack GUI 16 KiB) để ghép header + toàn bộ log entries + footer
/// trước khi ghi xuống file FAT32 một lần duy nhất.
static EXPORT_BUFFER: Mutex<[u8; 65536]> = Mutex::new([0; 65536]);

pub const LOG_CAPACITY: usize = 512;
pub const LOG_MSG_MAX: usize = 96;
pub const LOG_PAGE_SIZE: usize = 8;

/// Mức độ nhật ký
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info = 0,
    Warn = 1,
    Error = 2,
}

impl LogLevel {
    pub fn as_str(&self) -> &'static str {
        match self {
            LogLevel::Info => "INFO",
            LogLevel::Warn => "WARN",
            LogLevel::Error => "ERROR",
        }
    }
}

/// Một bản ghi nhật ký
#[derive(Debug, Clone, Copy)]
pub struct LogEntry {
    pub seq: u64,               // Thu tu su kien (tang dan)
    pub timestamp: DateTime,    // Ngay gio ghi nhan su kien (CMOS RTC)
    pub level: LogLevel,
    pub template: &'static str, // Chuoi format khong dich (khoa tieng Viet)
    pub args_buf: [u8; LOG_MSG_MAX], // Cac tham da dang thanh text, cach nhau boi \0
    pub args_len: usize,        // So byte dang su dung trong args_buf
}

impl LogEntry {
    /// Dang chuoi da dich vao out theo ngon ngu hien chon. Thay the tung placeholder {}
    /// bang gia tri tu args_buf (cach nhau boi \0).
    pub fn render_into(&self, out: &mut impl core::fmt::Write) -> core::fmt::Result {
        // Che do raw: template trong, xuat thong tiep tu args_buf truc tiep.
        if self.template.is_empty() {
            let s = core::str::from_utf8(&self.args_buf[..self.args_len]).unwrap_or("<invalid utf8>");
            return out.write_str(s);
        }

        let translated = crate::i18n::tr(self.template);

        // Tach args_buf bang ky tu \0 thanh mang cac &str (toi da 8 tham so)
        let mut args: [&str; 8] = [""; 8];
        let mut arg_count = 0usize;
        let mut start = 0usize;
        for i in 0..self.args_len {
            if self.args_buf[i] == b'\0' {
                if arg_count < 8 {
                    args[arg_count] = core::str::from_utf8(&self.args_buf[start..i]).unwrap_or("");
                    arg_count += 1;
                }
                start = i + 1;
            }
        }
        if arg_count < 8 && start <= self.args_len {
            args[arg_count] = core::str::from_utf8(&self.args_buf[start..self.args_len]).unwrap_or("");
            arg_count += 1;
        }

        let mut arg_idx = 0usize;
        let mut chars = translated.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '{' {
                if chars.peek() == Some(&'{') {
                    chars.next();
                    out.write_char('{')?;
                } else {
                    // Bo qua den ky tu '}' dong, sau do viet tham so tiep theo
                    while let Some(c) = chars.next() {
                        if c == '}' {
                            break;
                        }
                    }
                    if arg_idx < arg_count {
                        out.write_str(args[arg_idx])?;
                        arg_idx += 1;
                    }
                }
            } else {
                out.write_char(ch)?;
            }
        }
        Ok(())
    }

    pub const fn empty() -> Self {
        LogEntry {
            seq: 0,
            timestamp: DateTime::empty(),
            level: LogLevel::Info,
            template: "",
            args_buf: [0; LOG_MSG_MAX],
            args_len: 0,
        }
    }
}

/// A small page copied while locked; the UI draws it after releasing the lock.
pub struct LogPage {
    pub entries: [LogEntry; LOG_PAGE_SIZE],
    pub count: usize,
    pub total: usize,
    pub matching: usize,
    pub start: usize,
    pub levels: [usize; 3],
    pub revision: u64,
}

impl LogPage {
    pub const fn empty() -> Self {
        Self { entries: [LogEntry::empty(); LOG_PAGE_SIZE], count: 0, total: 0,
            matching: 0, start: 0, levels: [0; 3], revision: 0 }
    }
}

/// Bo nho dem vong (ring buffer) luu tru nhat ky trong RAM
pub struct Logger {
    entries: [LogEntry; LOG_CAPACITY],
    head: usize,      // Chi so bat dau (phan tu cu nhat neu day)
    count: usize,     // So luong entry hien co
    seq: u64,         // Bo dem thu tu su kien
}

impl Logger {
    pub const fn new() -> Self {
        Logger {
            entries: [LogEntry::empty(); LOG_CAPACITY],
            head: 0,
            count: 0,
            seq: 0,
        }
    }

    /// Ghi mot su kien vao nhat ky (luu template + args, dich o render time)
    fn push_entry(&mut self, level: LogLevel, template: &'static str, args_buf: &[u8], args_len: usize) {
        let seq = self.seq;
        self.seq += 1;

        let mut entry = LogEntry::empty();
        entry.seq = seq;
        entry.timestamp = rtc::now();
        entry.level = level;
        entry.template = template;
        entry.args_len = args_len.min(LOG_MSG_MAX);
        entry.args_buf[..entry.args_len].copy_from_slice(&args_buf[..entry.args_len]);

        let idx = (self.head + self.count) % LOG_CAPACITY;
        self.entries[idx] = entry;
        if self.count == LOG_CAPACITY {
            // Da day: ghi de tu dau (head tien den tiep theo)
            self.head = (self.head + 1) % LOG_CAPACITY;
        } else {
            self.count += 1;
        }

        // In ra serial ngay lap tuc de de theo doi theo thoi gian thuc
        serial_println!("[LOG {}] {}", entry.level.as_str(), template);
    }

    /// In tat ca nhat ky hien co ra serial (dung de xem lich su loi/su kien)
    pub fn flush(&self) {
        serial_println!("================ [MACHINE LOG DUMP] ================");
        serial_println!("Tong so entry: {}", self.count);
        for i in 0..self.count {
            let idx = (self.head + i) % LOG_CAPACITY;
            let e = self.entries[idx];
            let mut msg_buf = LogBuf([0; 256], 0);
            let _ = e.render_into(&mut msg_buf);
            let msg = msg_buf.text();
            let t = e.timestamp;
            serial_println!(
                "  [{:04}-{:02}-{:02} {:02}:{:02}:{:02}] [#{}] {}: {}",
                t.year,
                t.month,
                t.day,
                t.hour,
                t.minute,
                t.second,
                e.seq,
                e.level.as_str(),
                msg
            );
        }
        serial_println!("================ [END LOG DUMP] ================");
    }

    /// Tra ve so luong entry hien dang luu
    pub fn len(&self) -> usize {
        self.count
    }

    /// Tra true neu khong co entry nao
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    pub fn page_into(&self, filter: Option<LogLevel>, offset: usize, rows: usize, tail: bool, page: &mut LogPage) {
        let rows = rows.clamp(1, LOG_PAGE_SIZE);
        page.count = 0;
        page.total = self.count;
        page.matching = 0;
        page.start = 0;
        page.levels = [0; 3];
        page.revision = self.seq;
        for i in 0..self.count {
            let entry = &self.entries[(self.head + i) % LOG_CAPACITY];
            page.levels[entry.level as usize] += 1;
            if filter.map_or(true, |level| entry.level == level) { page.matching += 1; }
        }
        let last_start = page.matching.saturating_sub(rows);
        page.start = if tail { last_start } else { offset.min(last_start) };
        let mut matched = 0;
        for i in 0..self.count {
            let entry = &self.entries[(self.head + i) % LOG_CAPACITY];
            if filter.map_or(true, |level| entry.level == level) {
                if matched >= page.start && page.count < rows {
                    page.entries[page.count] = *entry;
                    page.count += 1;
                }
                matched += 1;
            }
        }
    }
}

pub static LOGGER: Mutex<Logger> = Mutex::new(Logger::new());

pub fn read_page(filter: Option<LogLevel>, offset: usize, rows: usize, tail: bool, page: &mut LogPage) {
    // Write into caller-owned storage: returning a page through nested closures
    // made multiple stack copies on the shared 16 KiB kernel syscall stack.
    x86_64::instructions::interrupts::without_interrupts(|| {
        LOGGER.lock().page_into(filter, offset, rows, tail, page)
    });
}

pub fn revision() -> u64 {
    x86_64::instructions::interrupts::without_interrupts(|| LOGGER.lock().seq)
}

/// Ghi su kien thong thuong (luu template + args, dich o render time)
#[macro_export]
macro_rules! log_info {
    ($fmt:literal) => {{
        crate::log::log_template(crate::log::LogLevel::Info, $fmt, &[], 0);
    }};
    ($fmt:literal $(, $args:expr)+ $(,)?) => {{
        use core::fmt::Write;
        let mut args_buf = [0u8; crate::log::LOG_MSG_MAX];
        let mut args_len = 0usize;
        $({
            if args_len > 0 {
                args_buf[args_len] = b'\0';
                args_len += 1;
            }
            let mut arg_buf = crate::log::LogBuf::new();
            let _ = write!(arg_buf, "{}", $args);
            let s = arg_buf.text();
            let s_bytes = s.as_bytes();
            let copy_len = s_bytes.len().min(args_buf.len() - args_len);
            args_buf[args_len..args_len + copy_len].copy_from_slice(&s_bytes[..copy_len]);
            args_len += copy_len;
        })+
        crate::log::log_template(crate::log::LogLevel::Info, $fmt, &args_buf, args_len);
    }};
}

/// Ghi su canh bao (luu template + args, dich o render time)
#[macro_export]
macro_rules! log_warn {
    ($fmt:literal) => {{
        crate::log::log_template(crate::log::LogLevel::Warn, $fmt, &[], 0);
    }};
    ($fmt:literal $(, $args:expr)+ $(,)?) => {{
        use core::fmt::Write;
        let mut args_buf = [0u8; crate::log::LOG_MSG_MAX];
        let mut args_len = 0usize;
        $({
            if args_len > 0 {
                args_buf[args_len] = b'\0';
                args_len += 1;
            }
            let mut arg_buf = crate::log::LogBuf::new();
            let _ = write!(arg_buf, "{}", $args);
            let s = arg_buf.text();
            let s_bytes = s.as_bytes();
            let copy_len = s_bytes.len().min(args_buf.len() - args_len);
            args_buf[args_len..args_len + copy_len].copy_from_slice(&s_bytes[..copy_len]);
            args_len += copy_len;
        })+
        crate::log::log_template(crate::log::LogLevel::Warn, $fmt, &args_buf, args_len);
    }};
}

/// Ghi loi (luu template + args, dich o render time)
#[macro_export]
macro_rules! log_error {
    ($fmt:literal) => {{
        crate::log::log_template(crate::log::LogLevel::Error, $fmt, &[], 0);
    }};
    ($fmt:literal $(, $args:expr)+ $(,)?) => {{
        use core::fmt::Write;
        let mut args_buf = [0u8; crate::log::LOG_MSG_MAX];
        let mut args_len = 0usize;
        $({
            if args_len > 0 {
                args_buf[args_len] = b'\0';
                args_len += 1;
            }
            let mut arg_buf = crate::log::LogBuf::new();
            let _ = write!(arg_buf, "{}", $args);
            let s = arg_buf.text();
            let s_bytes = s.as_bytes();
            let copy_len = s_bytes.len().min(args_buf.len() - args_len);
            args_buf[args_len..args_len + copy_len].copy_from_slice(&s_bytes[..copy_len]);
            args_len += copy_len;
        })+
        crate::log::log_template(crate::log::LogLevel::Error, $fmt, &args_buf, args_len);
    }};
}

/// Luu mot chuoi vao bo dem nhat ky (dung cho goi bien - chuoi da co san, khong can dich lai).
/// Chuoi duoc sao chep vao args_buf, template de trong de biet che do raw.
pub fn log_raw(level: LogLevel, msg: &str) {
    let mut args_buf = [0u8; LOG_MSG_MAX];
    let msg_bytes = msg.as_bytes();
    let mut copy_len = msg_bytes.len().min(LOG_MSG_MAX - 1);
    while copy_len > 0 && !msg.is_char_boundary(copy_len) {
        copy_len -= 1;
    }
    args_buf[..copy_len].copy_from_slice(&msg_bytes[..copy_len]);
    LOGGER.lock().push_entry(level, "", &args_buf, copy_len);
}

/// Ghi template + args vao nhat ky (duoc macro log_* goi, dich o render time).
pub fn log_template(level: LogLevel, template: &'static str, args_buf: &[u8], args_len: usize) {
    LOGGER.lock().push_entry(level, template, args_buf, args_len);
}

/// Xuat tat ca nhat ky ra serial
pub fn log_flush() {
    LOGGER.lock().flush();
}

#[cfg(feature = "log-self-test")]
pub fn seed_viewer_test() {
    // Check a UTF-8 message that is longer than the byte limit before wrapping
    // it out of the ring. All fixtures exist only in the test image.
    log_raw(LogLevel::Info, concat!("éééééééééééééééééééééééééééééé", "éééééééééééééééééééééééééééééé"));
    let mut page = const { LogPage::empty() };
    read_page(None, 0, 1, true, &mut page);
    assert_eq!(page.entries[0].template, "");
    assert_eq!(page.entries[0].args_len, 94);
    assert!(core::str::from_utf8(&page.entries[0].args_buf[..94]).is_ok());
    let initial = revision();
    // Điền đủ số entry để làm tròn vòng ring buffer (LOG_CAPACITY = 512) và kiểm tra evict.
    for i in 0..(LOG_CAPACITY as u64 + 100) {
        match i % 3 {
            0 => log_info!("[TEST] Sự kiện Info cho Nhật ký hệ thống"),
            1 => log_warn!("[TEST] Sự kiện Cảnh báo cho Nhật ký hệ thống"),
            _ => log_error!("[TEST] Sự kiện Lỗi với tin nhắn dài phải tràn sang dòng khác bên trong khung Nhật ký."),
        }
    }
    read_page(None, 0, 6, false, &mut page);
    assert_eq!(page.total, LOG_CAPACITY);
    assert_eq!(page.matching, LOG_CAPACITY);
    // 100 entry đầu (seq initial..initial+99) đã bị evict, entry đầu còn lại giữ seq initial + 100.
    assert_eq!(page.entries[0].seq, initial + 100);
    assert_eq!(
        page.entries[page.count - 1].seq,
        initial - 1 + LOG_CAPACITY as u64 + 100
    );
    // Vòng 512 entry (i = 100..611): Info=170, Warn=171, Error=171.
    assert_eq!(page.levels, [170, 171, 171]);
    for (level, count) in [(LogLevel::Info, 170), (LogLevel::Warn, 171), (LogLevel::Error, 171)] {
        read_page(Some(level), usize::MAX, 6, false, &mut page);
        assert_eq!(page.matching, count);
        assert!(page.entries[..page.count].iter().all(|entry| entry.level == level));
    }
    serial_println!("[LOG TEST] PASS ring wrap, level filters, clamped pages, UTF-8 truncation");
}

#[cfg(feature = "log-self-test")]
pub fn test_live_update() {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static POLLS: AtomicUsize = AtomicUsize::new(0);
    if POLLS.fetch_add(1, Ordering::Relaxed) == 200 {
        log_warn!("[TEST] Cảnh báo trực tiếp đến khi Nhật ký hệ thống đang mở");
        serial_println!("[LOG TEST] Live event appended");
    }
}

/// Helper struct để format string không dùng format! macro (no_std).
pub struct LogBuf([u8; 256], usize);
impl LogBuf {
    pub fn new() -> Self { Self([0; 256], 0) }
    pub fn text(&self) -> &str { core::str::from_utf8(&self.0[..self.1]).unwrap_or("") }
}
impl core::fmt::Write for LogBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let b = s.as_bytes();
        let n = b.len().min(self.0.len() - self.1);
        self.0[self.1..self.1 + n].copy_from_slice(&b[..n]);
        self.1 += n;
        Ok(())
    }
}

/// Dat ten file nhat ky vao `buf` (xoa bo dem cu). Neu `slot` la None, ten co dang
/// `LOG_YYYYMMDD_HHMMSS.TXT` (23 byte, phai hop voi gioi han 24 byte UTF-8 cua FAT32 LFN);
/// neu la Some(n), them `_{n:02}` truoc mo rong de lua ten khi xuat hai lan trong cung mot giay.
/// Tra chuoi ten da viet.
fn log_filename(buf: &mut LogBuf, dt: DateTime, slot: Option<usize>) -> &str {
    buf.1 = 0;
    if let Some(n) = slot {
        let _ = write!(
            buf,
            "LOG_{:02}{:02}{:02}_{:02}{:02}{:02}_{:02}.TXT",
            dt.year % 100, dt.month, dt.day,
            dt.hour, dt.minute, dt.second,
            n % 100
        );
    } else {
        let _ = write!(
            buf,
            "LOG_{:04}{:02}{:02}_{:02}{:02}{:02}.TXT",
            dt.year, dt.month, dt.day,
            dt.hour, dt.minute, dt.second
        );
    }
    core::str::from_utf8(&buf.0[..buf.1]).unwrap_or("LOG.TXT")
}

/// (create_log_file cua phien ban cu da duoc thay the boi create_log_file_exact khong tu dong doi ten _001.)

/// Kết quả xuất nhật ký ra file.
pub enum ExportResult {
    Ok,
    /// File đã tồn tại. Lưu thông tin để giao diện hiển thị dialog xác nhận ghi đè.
    FileExists {
        /// Mã ổ (ví dụ "A1"), tối đa 8 byte.
        drive_code: [u8; 8],
        drive_code_len: usize,
        /// Tên file, tối đa 32 byte.
        filename: [u8; 32],
        filename_len: usize,
        /// Dung lượng file cũ (MiB).
        size_mib: u64,
    },
    Error(&'static str),
}

/// Tim file nhat ky co ten chinh xac (khong them _001..). Tra entry neu da ton tai.
fn find_existing_log_file(
    vol: &crate::fat32::Volume,
    disk: &mut impl crate::block::BlockDevice,
    parent: u32,
    filename: &str,
) -> Option<(crate::fat32::Entry, u64)> {
    let mut found: Option<(crate::fat32::Entry, u64)> = None;
    let _ = vol.list(disk, parent, |e| {
        if e.name() == filename {
            found = Some((e, e.size as u64));
        }
        Ok(())
    });
    found
}

/// Tao file nhat ky voi ten chinh xac (khong them _001.. neu ton tai).
/// Tra (Entry, ten file da dat).
fn create_log_file_exact<'a>(
    vol: &crate::fat32::Volume,
    disk: &mut impl crate::block::BlockDevice,
    parent: u32,
    dt: DateTime,
    buf: &'a mut LogBuf,
) -> Result<(crate::fat32::Entry, &'a str), &'static str> {
    let filename = log_filename(buf, dt, None);
    match vol.create(disk, parent, filename, false) {
        Ok(entry) => Ok((entry, filename)),
        Err("Tên tệp/thư mục đã tồn tại.") => Err("Tên tệp/thư mục đã tồn tại."),
        Err(e) => {
            crate::log_warn!(
                "[LOG] create_log_file_exact loi: ten={} err={}",
                filename,
                e
            );
            Err(e)
        }
    }
}

/// Ghi header, tat ca entry hien co cua nhat ky va footer vao file FAT32 `entry` da tao.
/// Tra (so entry, so byte ghi cho entry, khong tinh header/footer).
fn write_log_entries(
    vol: &crate::fat32::Volume,
    disk: &mut impl crate::block::BlockDevice,
    entry: &mut crate::fat32::Entry,
) -> Result<(usize, u64), ExportResult> {
    let logger = LOGGER.lock();
    let mut count = 0usize;
    let mut written: u64 = 0;
    for i in 0..logger.count {
        let idx = (logger.head + i) % LOG_CAPACITY;
        let e = logger.entries[idx];
        let mut msg_buf = LogBuf([0; 256], 0);
        let _ = e.render_into(&mut msg_buf);
        let msg = msg_buf.text();
        let t = e.timestamp;
        let mut line_buf = LogBuf([0; 256], 0);
        let _ = write!(line_buf,
            "[{:04}-{:02}-{:02} {:02}:{:02}:{:02}] [#{}] {}: {}\r\n",
            t.year, t.month, t.day, t.hour, t.minute, t.second,
            e.seq, e.level.as_str(), msg
        );
        let line = core::str::from_utf8(&line_buf.0[..line_buf.1]).unwrap_or("");
        vol.write_file(disk, entry, line.as_bytes())
            .map_err(|e| {
                crate::log_warn!("[LOG] write_file entry that bai: err={}", e);
                ExportResult::Error("Ghi entry thất bại")
            })?;
        count += 1;
        written += line.len() as u64;
    }
    Ok((count, written))
}

/// Xuat toan bo nhat ky ra file tren o FAT32 (dung cho debug thuc te).
/// `disk` phai la o FAT32 da mount (bat ki BlockDevice: AHCI/ATA, USB mass storage sau khi co driver).
/// Tao file `EASYOS_LOG_YYYYMMDD_HHMMSS.TXT`.
/// Neu `overwrite` = false va file da ton tai, tra FileExists de giao dien xac nhan ghi de.
/// Neu `overwrite` = true va file da ton tai, ghi de noi dung file cu.
pub fn export_log_to_file_ex<B: BlockDevice>(
    disk: &mut B,
    part_start: u64,
    part_sectors: u64,
    drive_code: &str,
    overwrite: bool,
) -> ExportResult {
    use crate::fat32::Volume;

    // Format tat ca log vao buffer tĩnh (khong tain stack GUI 16 KiB)
    let mut export_buf = EXPORT_BUFFER.lock();
    let used = format_log_entries(&mut *export_buf);

    let header = b"=== EASY OS SYSTEM LOG EXPORT ===\r\n";
    let footer = b"=== END LOG EXPORT ===\r\n";
    let total_len = header.len() + used + footer.len();
    if total_len > export_buf.len() {
        return ExportResult::Error("Buffer xuat log qua nho.");
    }

    // Dịch entries sang phải để chèn header vào đầu
    for i in (0..used).rev() {
        export_buf[header.len() + i] = export_buf[i];
    }
    // Copy header vào đầu
    for (i, &b) in header.iter().enumerate() {
        export_buf[i] = b;
    }
    // Copy footer vào cuối
    for (i, &b) in footer.iter().enumerate() {
        export_buf[header.len() + used + i] = b;
    }

    let vol = match Volume::mount(disk, part_start, part_sectors) {
        Ok(v) => v,
        Err(e) => {
            crate::log_warn!(
                "[LOG] mount FAT32 loi: lba={} sec={} err={}",
                part_start,
                part_sectors,
                e
            );
            return ExportResult::Error(e);
        }
    };

    let dt = rtc::now();
    let mut name_buf = LogBuf([0; 256], 0);
    let filename = log_filename(&mut name_buf, dt, None);
    // Copy ten file vao buffer khac (sống suốt ham) de filename_owned khong borrows stack.
    let mut name_buf_2 = LogBuf([0; 256], 0);
    let _ = write!(name_buf_2, "{}", filename);
    let filename_owned = name_buf_2.text();

    // Kiem tra file da ton tai chua
    if let Some((entry, size)) = find_existing_log_file(&vol, disk, vol.root, filename_owned) {
        if !overwrite {
            let mut code_buf = [0u8; 8];
            let code_bytes = drive_code.as_bytes();
            let n = code_bytes.len().min(8);
            code_buf[..n].copy_from_slice(&code_bytes[..n]);
            let mut name_buf2 = [0u8; 32];
            let name_bytes = filename_owned.as_bytes();
            let n2 = name_bytes.len().min(32);
            name_buf2[..n2].copy_from_slice(&name_bytes[..n2]);
            return ExportResult::FileExists {
                drive_code: code_buf,
                drive_code_len: n,
                filename: name_buf2,
                filename_len: n2,
                size_mib: size / 1024 / 1024,
            };
        }
        // Ghi de file toan bo noi dung (header + entries + footer) mot lan duy nhat.
        let mut entry = entry;
        if let Err(e) = vol.write_file(disk, &mut entry, &export_buf[..total_len]) {
            crate::log_warn!("[LOG] write_file loi: file={} len={} err={}", filename_owned, total_len, e);
            return ExportResult::Error(e);
        }
        let _ = disk.flush();
        crate::log_info!("[LOG] da ghi {} byte vao {}", total_len, filename_owned);
        serial_println!("[LOG] Ghi de {} byte vao {}", total_len, filename_owned);
        return ExportResult::Ok;
    }

    // Chua ton tai: tao file moi.
    let (mut entry, _) = match create_log_file_exact(&vol, disk, vol.root, dt, &mut name_buf) {
        Ok(r) => r,
        Err(e) => {
            crate::log_warn!("[LOG] create_log_file_exact that bai: file={} err={}", filename_owned, e);
            return ExportResult::Error(e);
        }
    };

    if let Err(e) = vol.write_file(disk, &mut entry, &export_buf[..total_len]) {
        crate::log_warn!("[LOG] write_file loi: file={} len={} err={}", filename_owned, total_len, e);
        return ExportResult::Error(e);
    }
    let _ = disk.flush();
    crate::log_info!("[LOG] da ghi {} byte vao {}", total_len, filename_owned);
    serial_println!("[LOG] Xuat {} byte vao {}", total_len, filename_owned);
    ExportResult::Ok
}

/// Format tat ca log entries hien tai vao `buf` (dinh dang giong export FAT32).
/// Tra so byte da viet (co the bi cat neu buf qua nho).
pub fn format_log_entries(buf: &mut [u8]) -> usize {
    let logger = LOGGER.lock();
    let mut used = 0usize;
    for i in 0..logger.count {
        let idx = (logger.head + i) % LOG_CAPACITY;
        let e = logger.entries[idx];
        let mut msg_buf = LogBuf([0; 256], 0);
        let _ = e.render_into(&mut msg_buf);
        let msg = msg_buf.text();
        let t = e.timestamp;
        let mut line_buf = LogBuf([0; 256], 0);
        let _ = write!(
            line_buf,
            "[{:04}-{:02}-{:02} {:02}:{:02}:{:02}] [#{}] {}: {}\r\n",
            t.year, t.month, t.day, t.hour, t.minute, t.second,
            e.seq, e.level.as_str(), msg
        );
        let line = core::str::from_utf8(&line_buf.0[..line_buf.1]).unwrap_or("");
        let lb = line.as_bytes();
        let n = lb.len().min(buf.len().saturating_sub(used));
        buf[used..used + n].copy_from_slice(&lb[..n]);
        used += n;
        if used >= buf.len() { break; }
    }
    used
}