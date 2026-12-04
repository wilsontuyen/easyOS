//! Trace Replayer — đọc file .BIE trace và chơi lại các sự kiện đã ghi
//! bằng cách gọi syscall của Easy OS. Không cần kernel gốc của chương trình.

use crate::serial_println;
use crate::trace::{self, TraceEvent, TraceEventType, TRACE_HEADER_SIZE, TRACE_EVENT_SIZE};

/// Kết quả sau khi replay
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayResult {
    /// Replay thành công
    Success,
    /// Replay bị dừng do lỗi
    Error(&'static str),
}

/// Trình chơi lại trace
pub struct TraceReplayer {
    /// Dữ liệu trace đã nạp (header + events)
    data: [u8; 4096],
    data_len: usize,
    /// Con trỏ sự kiện hiện tại
    current_event: usize,
    /// Tổng số sự kiện
    event_count: usize,
}

impl TraceReplayer {
    /// Tạo replayer từ dữ liệu bytes (ví dụ đọc từ file .bie)
    pub fn new_from_bytes(data: &[u8]) -> Result<Self, &'static str> {
        if data.len() < TRACE_HEADER_SIZE {
            return Err("Du lieu qua nho, khong chua header trace!");
        }

        let header_bytes: &[u8; TRACE_HEADER_SIZE] =
            data[..TRACE_HEADER_SIZE].try_into().map_err(|_| "Loi cat header")?;
        let header = crate::trace::TraceHeader::from_bytes(header_bytes);

        if !header.is_valid() {
            return Err("Magic khong hop le, khong phai file .BIE trace!");
        }

        let event_count = header.event_count as usize;
        let expected_size = TRACE_HEADER_SIZE + event_count * TRACE_EVENT_SIZE;
        if data.len() < expected_size {
            return Err("Du lieu file be qua so su kien!");
        }

        let mut buf = [0u8; 4096];
        let copy_len = expected_size.min(4096);
        buf[..copy_len].copy_from_slice(&data[..copy_len]);

        Ok(Self {
            data: buf,
            data_len: copy_len,
            current_event: 0,
            event_count,
        })
    }

    /// Tạo replayer từ TraceRecorder (bộ nhớ)
    pub fn from_recorder(rec: &trace::TraceRecorder) -> Self {
        let mut buf = [0u8; 4096];
        let len = rec.serialize(&mut buf).unwrap_or(0);

        Self {
            data: buf,
            data_len: len,
            current_event: 0,
            event_count: rec.event_count(),
        }
    }

    /// Chạy replay toàn bộ trace
    pub fn replay(&mut self) -> ReplayResult {
        serial_println!("[REPLAYER] Bat dau replay {} su kien...", self.event_count);

        while self.current_event < self.event_count {
            let start = TRACE_HEADER_SIZE + self.current_event * TRACE_EVENT_SIZE;
            let end = start + TRACE_EVENT_SIZE;
            if end > self.data_len {
                return ReplayResult::Error("Du lieu trace bi cat ngang!");
            }

            let ev_bytes: &[u8; TRACE_EVENT_SIZE] =
                self.data[start..end].try_into().unwrap();
            let ev = TraceEvent::from_bytes(ev_bytes);

            match ev.event_type {
                t if t == TraceEventType::SyscallEnter as u8 => {
                    serial_println!(
                        "[REPLAYER] Goi syscall id={} arg1=0x{:X} arg2=0x{:X} arg3=0x{:X}",
                        ev.field1, ev.field2, ev.field3, ev.field4
                    );
                    // Goi syscall cua Easy OS (khong can biet kernel goc)
                    // LUU Y: Khong goi thuc te syscall_dispatcher vi no truy cap bo nho user,
                    // co the khong duoc anh xa trong che do replay (kernel mode).
                    serial_println!("[REPLAYER]   -> (simulated, bypass user memory access)");
                }
                t if t == TraceEventType::SyscallExit as u8 => {
                    // SyscallExit da duoc xu ly ngay sau SyscallEnter trong replayer
                    serial_println!("[REPLAYER]   (SyscallExit ghi danh dau ket thuc)");
                }
                t if t == TraceEventType::ProgramExit as u8 => {
                    serial_println!("[REPLAYER] Chuong trình ket thúc theo trace.");
                    self.current_event += 1;
                    return ReplayResult::Success;
                }
                _ => {
                    return ReplayResult::Error("Loai su kien trace khong xac dinh!");
                }
            }

            self.current_event += 1;
        }

        serial_println!("[REPLAYER] Hoan tat replay tat ca su kien.");
        ReplayResult::Success
    }

    /// Chạy lại một sự kiện duy nhất (dùng cho bước debug từng bước)
    pub fn step_once(&mut self) -> ReplayResult {
        if self.current_event >= self.event_count {
            return ReplayResult::Success;
        }

        let start = TRACE_HEADER_SIZE + self.current_event * TRACE_EVENT_SIZE;
        let end = start + TRACE_EVENT_SIZE;
        let ev_bytes: &[u8; TRACE_EVENT_SIZE] =
            self.data[start..end].try_into().unwrap();
        let ev = TraceEvent::from_bytes(ev_bytes);

        if ev.event_type == TraceEventType::SyscallEnter as u8 {
            serial_println!(
                "[REPLAYER] step_once: Goi syscall id={} arg1=0x{:X} arg2=0x{:X} arg3=0x{:X} (simulated)",
                ev.field1, ev.field2, ev.field3, ev.field4
            );
        }

        self.current_event += 1;
        ReplayResult::Success
    }

    pub fn progress(&self) -> (usize, usize) {
        (self.current_event, self.event_count)
    }
}