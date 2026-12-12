//! Fatal path bypasses VFS, Logger and blocking locks. Bounded IDE/AHCI disk I/O.
use crate::{
    ahci::{self, DiskSource},
    block::Sector,
    crash_record::{self, Journal},
    log::LogLevel,
    partitions,
};
use core::fmt;
use spin::Mutex;

struct State {
    target: Option<(DiskSource, Journal)>,
    buffer: Sector,
}
static STATE: Mutex<State> = Mutex::new(State {
    target: None,
    buffer: [0; 512],
});

pub fn init() {
    x86_64::instructions::interrupts::without_interrupts(|| {
        let mut state = STATE.lock();
        if state.target.is_some() {
            return;
        }
        for mut disk in ahci::scan_disks().into_iter().flatten() {
            let result = partitions::visit(&mut disk, |d: &mut DiskSource, p| {
                if state.target.is_none() {
                    if let Some(journal) = Journal::probe(d, p, &mut state.buffer)? {
                        state.target = Some((*d, journal));
                        crate::serial_println!(
                            "[CRASH] journal ready disk {} partition {}",
                            d.index(),
                            p.start
                        );
                        let mut text = crash_record::message(&state.buffer);
                        if !text.is_empty() {
                            // "CP " là checkpoint chẩn đoán (Explorer mở ổ...) —
                            // dấu vết vị trí treo, không phải lỗi nghiêm trọng.
                            if text.contains("POWER") {
                                crate::log_warn!("Chẩn đoán nguồn trước đó đã khôi phục từ ổ đĩa:");
                            } else if text.contains("CP ") {
                                crate::log_info!("Điểm kiểm tra đã khôi phục từ ổ đĩa:");
                            } else {
                                crate::log_error!("Lỗi nghiêm trọng trước đó đã khôi phục từ ổ đĩa:");
                            }
                            crate::serial_println!("[CRASH] recovered: {}", text);
                            while !text.is_empty() {
                                let mut n = text.len().min(crate::log::LOG_MSG_MAX - 1);
                                while !text.is_char_boundary(n) {
                                    n -= 1;
                                }
                                if text.contains("POWER") {
                                    crate::log::log_raw(LogLevel::Warn, &text[..n]);
                                } else if text.contains("CP ") {
                                    crate::log::log_raw(LogLevel::Info, &text[..n]);
                                } else {
                                    crate::log::log_raw(LogLevel::Error, &text[..n]);
                                }
                                text = &text[n..];
                            }
                        }
                    }
                }
                Ok(())
            });
            if let Err(err) = result {
                crate::log::log_raw(LogLevel::Warn, err);
            }
            if state.target.is_some() {
                break;
            }
        }
        if state.target.is_none() {
            crate::log_warn!("Lịch sử sập máy không có sẵn: không có phân vùng FAT32 Easy OS hợp lệ");
        }
    });
}

pub fn available() -> bool {
    x86_64::instructions::interrupts::without_interrupts(|| STATE.lock().target.is_some())
}

pub fn capture(args: fmt::Arguments<'_>) {
    x86_64::instructions::interrupts::disable();
    save(args);
}

/// Persist the last power-operation diagnostic without changing interrupt state.
pub fn checkpoint(args: fmt::Arguments<'_>) {
    x86_64::instructions::interrupts::without_interrupts(|| save(args));
}

fn save(args: fmt::Arguments<'_>) {
    let Some(mut state) = STATE.try_lock() else {
        return;
    };
    let State { target, buffer } = &mut *state;
    let Some((disk, journal)) = target else {
        crate::emergency_println!("[CRASH] no persistent target");
        return;
    };
    let t = crate::rtc::now();
    match journal.save(
        disk,
        buffer,
        format_args!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02} | {}",
            t.year, t.month, t.day, t.hour, t.minute, t.second, args
        ),
    ) {
        Ok(()) => crate::emergency_println!("[CRASH] saved to disk"),
        Err(err) => crate::emergency_println!("[CRASH] save failed: {}", err),
    }
}
