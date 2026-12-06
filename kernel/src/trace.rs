//! Binary Trace System cho Easy OS
//! Ghi lại luồng thực thi (syscall, sự kiện) của chương trình để đóng gói thành .BIE
//! và chơi lại sau này mà không cần kernel gốc của chương trình.

use spin::Mutex;
use crate::serial_println;

/// Magic bytes nhận diện file trace .BIE ("BIET")
pub const BIE_TRACE_MAGIC: u32 = 0x4249_4554;

/// Phiên bản định dạng trace
pub const BIE_TRACE_VERSION: u32 = 1;

/// Số sự kiện tối đa lưu trong bộ nhớ (prototype)
pub const MAX_TRACE_EVENTS: usize = 12;

/// Kích thước một sự kiện trace (40 bytes)
pub const TRACE_EVENT_SIZE: usize = 40;

/// Kích thước header trace file (16 bytes)
pub const TRACE_HEADER_SIZE: usize = 16;

/// Loại sự kiện trace
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum TraceEventType {
    /// Syscall được gọi (lưu syscall_id + 3 tham số)
    SyscallEnter = 0,
    /// Syscall kết quả trả về (lưu giá trị trả về)
    SyscallExit = 1,
    /// Chương trình kết thúc
    ProgramExit = 2,
}

/// Một sự kiện trace dưới dạng packed (40 bytes, tương thích lưu file)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TraceEvent {
    pub event_type: u8,          // 0=SyscallEnter, 1=SyscallExit, 2=ProgramExit
    pub reserved: [u8; 7],       // căn lề 8 byte
    pub field1: u64,             // syscall_id (Enter) / ret (Exit)
    pub field2: u64,             // arg1
    pub field3: u64,             // arg2
    pub field4: u64,             // arg3
}

impl TraceEvent {
    pub fn new_syscall_enter(syscall_id: u64, arg1: u64, arg2: u64, arg3: u64) -> Self {
        Self {
            event_type: TraceEventType::SyscallEnter as u8,
            reserved: [0; 7],
            field1: syscall_id,
            field2: arg1,
            field3: arg2,
            field4: arg3,
        }
    }

    pub fn new_syscall_exit(ret: u64) -> Self {
        Self {
            event_type: TraceEventType::SyscallExit as u8,
            reserved: [0; 7],
            field1: ret,
            field2: 0,
            field3: 0,
            field4: 0,
        }
    }

    pub fn new_program_exit() -> Self {
        Self {
            event_type: TraceEventType::ProgramExit as u8,
            reserved: [0; 7],
            field1: 0,
            field2: 0,
            field3: 0,
            field4: 0,
        }
    }

    /// Serialize sự kiện thành mảng bytes (40 bytes)
    pub fn to_bytes(&self) -> [u8; TRACE_EVENT_SIZE] {
        unsafe { core::ptr::read_unaligned(self as *const Self as *const [u8; TRACE_EVENT_SIZE]) }
    }

    /// Deserialize từ mảng bytes (40 bytes)
    pub fn from_bytes(bytes: &[u8; TRACE_EVENT_SIZE]) -> Self {
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }
}

/// Header của file trace .BIE (16 bytes)
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TraceHeader {
    pub magic: u32,        // 0x42494554 ("BIET")
    pub version: u32,      // 1
    pub event_count: u32,  // số sự kiện
    pub reserved: u32,     // 0
}

impl TraceHeader {
    pub fn new(event_count: u32) -> Self {
        Self {
            magic: BIE_TRACE_MAGIC,
            version: BIE_TRACE_VERSION,
            event_count,
            reserved: 0,
        }
    }

    pub fn to_bytes(&self) -> [u8; TRACE_HEADER_SIZE] {
        unsafe { core::ptr::read_unaligned(self as *const Self as *const [u8; TRACE_HEADER_SIZE]) }
    }

    pub fn from_bytes(bytes: &[u8; TRACE_HEADER_SIZE]) -> Self {
        unsafe { core::ptr::read_unaligned(bytes.as_ptr() as *const Self) }
    }

    pub fn is_valid(&self) -> bool {
        self.magic == BIE_TRACE_MAGIC && self.version == BIE_TRACE_VERSION
    }
}

/// Trình ghi trace trong bộ nhớ
pub struct TraceRecorder {
    events: [Option<TraceEvent>; MAX_TRACE_EVENTS],
    count: usize,
    enabled: bool,
}

impl TraceRecorder {
    pub const fn new() -> Self {
        Self {
            events: [None; MAX_TRACE_EVENTS],
            count: 0,
            enabled: false,
        }
    }

    pub fn enable(&mut self) {
        self.enabled = true;
        self.count = 0;
        for e in self.events.iter_mut() {
            *e = None;
        }
        serial_println!("[TRACE] Recorder da bat ghi.");
    }

    pub fn disable(&mut self) {
        self.enabled = false;
        serial_println!("[TRACE] Recorder da tat.");
    }

    pub fn record(&mut self, event: TraceEvent) {
        if !self.enabled || self.count >= MAX_TRACE_EVENTS {
            return;
        }
        self.events[self.count] = Some(event);
        self.count += 1;
    }

    pub fn record_syscall_enter(&mut self, id: u64, a1: u64, a2: u64, a3: u64) {
        self.record(TraceEvent::new_syscall_enter(id, a1, a2, a3));
    }

    pub fn record_syscall_exit(&mut self, ret: u64) {
        self.record(TraceEvent::new_syscall_exit(ret));
    }

    pub fn record_program_exit(&mut self) {
        self.record(TraceEvent::new_program_exit());
    }

    pub fn event_count(&self) -> usize {
        self.count
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    /// Serialize trace vào buffer được cung cấp. Trả về số bytes đã ghi.
    pub fn serialize(&self, buf: &mut [u8]) -> Result<usize, &'static str> {
        let needed = TRACE_HEADER_SIZE + self.count * TRACE_EVENT_SIZE;
        if buf.len() < needed {
            return Err("Buffer qua nho de chua trace!");
        }

        let header = TraceHeader::new(self.count as u32);
        buf[..TRACE_HEADER_SIZE].copy_from_slice(&header.to_bytes());

        for i in 0..self.count {
            if let Some(ev) = self.events[i] {
                let start = TRACE_HEADER_SIZE + i * TRACE_EVENT_SIZE;
                let end = start + TRACE_EVENT_SIZE;
                buf[start..end].copy_from_slice(&ev.to_bytes());
            }
        }

        Ok(needed)
    }

    /// Deserialize trace từ bytes (đọc từ file)
    pub fn deserialize(data: &[u8]) -> Result<Self, &'static str> {
        if data.len() < TRACE_HEADER_SIZE {
            return Err("Du lieu qua nho, khong chua header trace!");
        }

        let header_bytes: &[u8; TRACE_HEADER_SIZE] =
            data[..TRACE_HEADER_SIZE].try_into().map_err(|_| "Loi cat header")?;
        let header = TraceHeader::from_bytes(header_bytes);

        if !header.is_valid() {
            return Err("Magic khong hop le, khong phai file .BIE trace!");
        }

        let event_count = header.event_count as usize;
        let expected_size = TRACE_HEADER_SIZE + event_count * TRACE_EVENT_SIZE;
        if data.len() < expected_size {
            return Err("Du lieu file be qua so su kien ghi trong header!");
        }

        let mut recorder = Self {
            events: [None; MAX_TRACE_EVENTS],
            count: 0,
            enabled: true,
        };

        for i in 0..event_count.min(MAX_TRACE_EVENTS) {
            let start = TRACE_HEADER_SIZE + i * TRACE_EVENT_SIZE;
            let end = start + TRACE_EVENT_SIZE;
            let ev_bytes: &[u8; TRACE_EVENT_SIZE] =
                data[start..end].try_into().map_err(|_| "Loi cat su kien")?;
            recorder.events[i] = Some(TraceEvent::from_bytes(ev_bytes));
            recorder.count += 1;
        }

        Ok(recorder)
    }
}

pub static TRACE_RECORDER: Mutex<TraceRecorder> = Mutex::new(TraceRecorder::new());

/// Ghi sự kiện syscall vào trace (được gọi từ syscall_dispatcher)
pub fn trace_syscall_enter(id: u64, a1: u64, a2: u64, a3: u64) {
    let mut rec = TRACE_RECORDER.lock();
    rec.record_syscall_enter(id, a1, a2, a3);
}

/// Ghi sự kiện syscall kết thúc vào trace
pub fn trace_syscall_exit(ret: u64) {
    let mut rec = TRACE_RECORDER.lock();
    rec.record_syscall_exit(ret);
}

/// Ghi sự kiện kết thúc chương trình
pub fn trace_program_exit() {
    let mut rec = TRACE_RECORDER.lock();
    rec.record_program_exit();
}

/// Luu trace qua VFS, khong phu thuoc backend.
pub fn save_trace_to_fs(fs: &mut crate::vfs::Vfs, parent_dir: crate::vfs::NodeId, file_name: &str) -> Option<crate::vfs::NodeId> {
    let rec = TRACE_RECORDER.lock();
    let mut buf = [0u8; 2048];
    let len = match rec.serialize(&mut buf) {
        Ok(l) => l,
        Err(e) => {
            serial_println!("[TRACE LOI] {}", e);
            return None;
        }
    };
    let id = fs.create_file(parent_dir, file_name, &buf[..len]);
    if id.is_some(){serial_println!("[TRACE] Da luu {} su kien vao file '{}' ({} bytes).",rec.count,file_name,len);}
    else{serial_println!("[TRACE LOI] {}",fs.last_error.unwrap_or("Khong tao duoc file trace."));}
    id
}

/// Nap trace bang file VFS co offset.
pub fn load_trace_from_fs(fs: &mut crate::vfs::Vfs, node_idx: crate::vfs::NodeId) -> Result<TraceRecorder, &'static str> {
    use crate::vfs::File;
    let size=fs.stat(node_idx)?.size;
    if size == 0 {
        return Err("File trong!");
    }
    let mut data=[0;2048];if size>data.len() as u64{return Err("Trace vuot bo dem doc 2048 byte.");}
    let mut file=fs.open(node_idx)?;let mut used=0;
    while used<size as usize{let n=file.read(&mut data[used..size as usize])?;if n==0{return Err("Trace bi cut.");}used+=n;}
    TraceRecorder::deserialize(&data[..used])
}
