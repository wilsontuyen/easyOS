use crate::serial_println;
use spin::Mutex;

const LOG_CAPACITY: usize = 256;
const LOG_MSG_MAX: usize = 96;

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
    pub level: LogLevel,
    pub msg: [u8; LOG_MSG_MAX], // Noi dung diep dien (khong can alloc)
    pub msg_len: usize,         // Do dang su dung trong msg
}

impl LogEntry {
    pub const fn empty() -> Self {
        LogEntry {
            seq: 0,
            level: LogLevel::Info,
            msg: [0; LOG_MSG_MAX],
            msg_len: 0,
        }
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
        let copy_len = core::cmp::min(msg_bytes.len(), LOG_MSG_MAX - 1);

        let mut entry = LogEntry::empty();
        entry.seq = seq;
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
            serial_println!(
                "  [#{}] {}: {}",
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
}

pub static LOGGER: Mutex<Logger> = Mutex::new(Logger::new());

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
