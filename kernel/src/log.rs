use crate::rtc::{self, DateTime};
use crate::serial_println;
use spin::Mutex;

pub const LOG_CAPACITY: usize = 256;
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
    pub msg: [u8; LOG_MSG_MAX], // Noi dung diep dien (khong can alloc)
    pub msg_len: usize,         // Do dang su dung trong msg
}

impl LogEntry {
    pub fn message(&self) -> &str {
        core::str::from_utf8(&self.msg[..self.msg_len]).unwrap_or("<invalid utf8>")
    }
    pub const fn empty() -> Self {
        LogEntry {
            seq: 0,
            timestamp: DateTime::empty(),
            level: LogLevel::Info,
            msg: [0; LOG_MSG_MAX],
            msg_len: 0,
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

    /// Ghi mot su kien vao nhat ky (luu vao RAM va in ra serial ngay lap tuc)
    pub fn log(&mut self, level: LogLevel, msg: &str) {
        let seq = self.seq;
        self.seq += 1;

        let msg_bytes = msg.as_bytes();
        let mut copy_len = core::cmp::min(msg_bytes.len(), LOG_MSG_MAX - 1);
        while !msg.is_char_boundary(copy_len) {
            copy_len -= 1;
        }

        let mut entry = LogEntry::empty();
        entry.seq = seq;
        entry.timestamp = rtc::now();
        entry.level = level;
        entry.msg_len = copy_len;
        entry.msg[..copy_len].copy_from_slice(&msg_bytes[..copy_len]);

        let idx = (self.head + self.count) % LOG_CAPACITY;
        self.entries[idx] = entry;
        if self.count == LOG_CAPACITY {
            // Da day: ghi de tu dau (head tien den tiep theo)
            self.head = (self.head + 1) % LOG_CAPACITY;
        } else {
            self.count += 1;
        }

        // In ra serial ngay lap tuc de de theo doi theo thoi gian thuc
        serial_println!("[LOG {}] {}", entry.level.as_str(), msg);
    }

    /// In tat ca nhat ky hien co ra serial (dung de xem lich su loi/su kien)
    pub fn flush(&self) {
        serial_println!("================ [MACHINE LOG DUMP] ================");
        serial_println!("Tong so entry: {}", self.count);
        for i in 0..self.count {
            let idx = (self.head + i) % LOG_CAPACITY;
            let e = self.entries[idx];
            let msg = core::str::from_utf8(&e.msg[..e.msg_len]).unwrap_or("<invalid utf8>");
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

/// Ghi su kien thong thuong
pub fn log_info(msg: &str) {
    LOGGER.lock().log(LogLevel::Info, msg);
}

/// Ghi su canh bao
pub fn log_warn(msg: &str) {
    LOGGER.lock().log(LogLevel::Warn, msg);
}

/// Ghi loi
pub fn log_error(msg: &str) {
    LOGGER.lock().log(LogLevel::Error, msg);
}

/// Xuat tat ca nhat ky ra serial
pub fn log_flush() {
    LOGGER.lock().flush();
}

#[cfg(feature = "log-self-test")]
pub fn seed_viewer_test() {
    // Check a UTF-8 message that is longer than the byte limit before wrapping
    // it out of the ring. All fixtures exist only in the test image.
    log_info(concat!("éééééééééééééééééééééééééééééé", "éééééééééééééééééééééééééééééé"));
    let mut page = const { LogPage::empty() };
    read_page(None, 0, 1, true, &mut page);
    assert_eq!(page.entries[0].msg_len, 94);
    assert!(core::str::from_utf8(&page.entries[0].msg[..94]).is_ok());
    let initial = revision();
    for i in 0..300 {
        match i % 3 {
            0 => log_info("[TEST] Info event for System Log"),
            1 => log_warn("[TEST] Warning event for System Log"),
            _ => log_error("[TEST] Error event with a long message that must wrap onto another line inside the log window."),
        }
    }
    read_page(None, 0, 6, false, &mut page);
    assert_eq!(page.total, 256);
    assert_eq!(page.matching, 256);
    assert_eq!(page.entries[0].seq, initial + 44);
    assert_eq!(page.levels, [85, 85, 86]);
    read_page(None, usize::MAX, 6, true, &mut page);
    assert_eq!(page.entries[page.count - 1].seq, initial + 299);
    for (level, count) in [(LogLevel::Info, 85), (LogLevel::Warn, 85), (LogLevel::Error, 86)] {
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
        log_warn("[TEST] Live warning arrived while System Log was open");
        serial_println!("[LOG TEST] Live event appended");
    }
}
