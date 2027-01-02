//! Tầng điều phối Easy OS Native ABI (Chặng 10C).
//!
//! Cung cấp:
//! - Mã lỗi ABI rõ ràng (`E_CAP_DENIED`, `E_BAD_ADDR`, `E_WX_VIOLATION`, …).
//! - Bảng 5 nhóm dịch vụ (`easy.sys`, `easy.mem`, `easy.vfs`, `easy.ui`, `easy.net`)
//!   và điểm vào duy nhất `abi_dispatch()` gọi từ thunk tổng hợp trong không gian
//!   User qua `syscall` (mã cổng `ABI_GATEWAY_ID`).
//! - Thi hành `cap_mask` Zero-Trust tại thời điểm gọi cho các dịch vụ VFS/UI/NET
//!   khi ứng dụng gọi thô qua cổng (ngoài việc loader đã từ chối quá quyền khi vá import).
//! Không ghi log ra Serial (dùng `log_info!`/`log_warn!` → System Log).

use alloc::string::String;
use core::sync::atomic::{AtomicPtr, Ordering};

use crate::dialog::{DialogButtons, DialogIcon};
use crate::{log_info, log_warn};
use crate::memory::{
    ensure_user_page_in_pml4, phys_memory_offset, validate_user_range, FRAME_ALLOCATOR,
    USER_OWNED_FRAME,
};
use crate::network;
use crate::process::ProcessExitReason;
use crate::scheduler;
use crate::scheduler::SCHEDULER;
use crate::syscall;
use crate::i18n::tr;
use crate::timer;
use crate::ui::{app::{AppContext, MessageBoxRequest}, FixedStr};
use crate::vfs::{File, NodeId};
use bie_format::{self, cap_mask, service};
use spin::Mutex;
use x86_64::instructions::tlb;
use x86_64::structures::paging::{Page, PageTable, PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

/// Mã cổng syscall dành riêng cho Native ABI (đặt trong RAX khi ứng dụng gọi `syscall`
/// từ thunk tổng hợp mà loader vá vào bảng Import).
pub const ABI_GATEWAY_ID: u64 = 0xFFFF;

/// Mã lỗi ABI (trả về trong RAX; `0 = E_OK`). Các mã nhỏ (1..=8) do đó các giá trị
/// thành công lớn hơn 8 (vaddr, handle, ticks…) không bao giờ trùng mã lỗi.
pub const E_OK: u64 = 0;
pub const E_CAP_DENIED: u64 = 1;
pub const E_BAD_ADDR: u64 = 2;
pub const E_BAD_HANDLE: u64 = 3;
pub const E_WX_VIOLATION: u64 = 4;
pub const E_UNSUPPORTED: u64 = 5;
pub const E_NOMEM: u64 = 6;
pub const E_IO: u64 = 7;

/// Cờ quyền của `easy.mem` (bit 0 = WRITE, bit 1 = EXEC). `WRITE | EXEC` luôn bị từ chối (W^X).
pub const MEM_WRITE: u64 = 1;
pub const MEM_EXEC: u64 = 2;

pub mod sys {
    //! Mã hàm số của nhóm `easy.sys` (0x0001).
    pub const EXIT: u64 = 1;
    pub const YIELD: u64 = 2;
    pub const TICKS: u64 = 3;
    pub const GETPID: u64 = 4;
    pub const ABI_VERSION: u64 = 5;
    pub const SLEEP: u64 = 6;
    pub const GET_LAST_ERROR: u64 = 7;
    pub const SET_LAST_ERROR: u64 = 8;
    pub const GET_CMD_LINE: u64 = 9;
    pub const LOG_STR: u64 = 10;
}
pub mod mem {
    //! Mã hàm số của nhóm `easy.mem` (0x0002).
    pub const ALLOC_PAGES: u64 = 1;
    pub const FREE_PAGES: u64 = 2;
    pub const PROTECT_PAGES: u64 = 3;
    pub const HEAP_ALLOC: u64 = 4;
    pub const HEAP_FREE: u64 = 5;
}
pub mod vfs {
    //! Mã hàm số của nhóm `easy.vfs` (0x0003).
    pub const OPEN: u64 = 1;
    pub const READ: u64 = 2;
    pub const WRITE: u64 = 3;
    pub const SEEK: u64 = 4;
    pub const CLOSE: u64 = 5;
    pub const LIST: u64 = 6;
    pub const GET_FILE_SIZE: u64 = 7;
    pub const DELETE_FILE: u64 = 8;
    pub const CREATE_DIR: u64 = 9;
}
pub mod ui {
    //! Mã hàm số của nhóm `easy.ui` (0x0004).
    pub const MSG_BOX: u64 = 1;
    pub const TOAST: u64 = 2;
}
pub mod net {
    //! Mã hàm số của nhóm `easy.net` (0x0005).
    pub const STATUS: u64 = 1;
    pub const DNS_IP: u64 = 2;
    pub const WSA_STARTUP: u64 = 3;
    pub const WSA_CLEANUP: u64 = 4;
    pub const SOCKET: u64 = 5;
    pub const CONNECT: u64 = 6;
    pub const SEND: u64 = 7;
    pub const RECV: u64 = 8;
    pub const CLOSESOCKET: u64 = 9;
}

/// Địa chỉ VA base của trang thunk tổng hợp (đặt trong loader, R + X, không W).
pub const ABI_THUNK_VA: u64 = 0x0000_0000_7000_0000;
/// Kích thước tối đa reserved cho mỗi stub trong trang thunk (byte).
pub const THUNK_STUB_SIZE: usize = 32;

/// Vùng VA dành cho heap động của `easy.mem` (mỗi tiến trình có `PML4[0]` riêng nên cùng VA
/// không va chạm nhau; vùng nằm trên vùng stack 0x5000_0000 và trang thunk 0x7000_0000).
const HEAP_BASE: u64 = 0x0000_0000_8000_0000;
const HEAP_END: u64 = 0x0000_0001_0000_0000;
/// Số tiến trình tối đa được theo dõi trạng thái heap.
pub const MAX_PROCESS_MEM_STATES: usize = 16;
/// Số slot cấp phát tối đa cho mỗi tiến trình.
pub const MAX_PROC_ALLOC_SLOTS: usize = 16;
/// Số tiến trình tối đa được theo dõi trạng thái `easy.sys` (theo CR3).
pub const MAX_PROCESS_SYS_STATES: usize = 16;

/// Trạng thái heap của một tiến trình, khóa theo CR3 (địa chỉ vật lý PML4[0]).
#[derive(Clone, Copy)]
struct ProcessMemState {
    /// Địa chỉ vật lý của PML4[0] của tiến trình (CR3).
    cr3: u64,
    /// Con trỏ bump heap tiếp theo (căn 4 KiB).
    next_heap_va: u64,
    /// Các vùng đã cấp phát: (vaddr, số trang). `None` = slot trống.
    allocs: [Option<(u64, u64)>; MAX_PROC_ALLOC_SLOTS],
}

/// Trạng thái `easy.sys` của một tiến trình, khóa theo CR3 (địa chỉ vật lý PML4[0]).
#[derive(Clone, Copy)]
struct ProcessSysState {
    /// Địa chỉ vật lý của PML4[0] của tiến trình (CR3).
    cr3: u64,
    /// Mã lỗi cuối cùng do `sys::SET_LAST_ERROR` đặt (mặc định 0).
    last_error: u32,
    /// Chuỗi dòng lệnh của tiến trình (gán bởi loader qua `set_process_cmd_line`).
    cmd_line: [u8; 128],
    /// Số byte hợp lệ của `cmd_line`.
    cmd_line_len: usize,
}

/// Bảng trạng thái heap của các tiến trình (không SMP nên khóa đơn giản).
static PROCESS_MEM_STATES: Mutex<[Option<ProcessMemState>; MAX_PROCESS_MEM_STATES]> =
    Mutex::new([None; MAX_PROCESS_MEM_STATES]);

/// Bảng trạng thái `easy.sys` của các tiến trình (cô lập theo CR3, kích thước cố định;
/// KHÔNG được cấp phát Kernel Heap).
static PROCESS_SYS_STATES: Mutex<[Option<ProcessSysState>; MAX_PROCESS_SYS_STATES]> =
    Mutex::new([None; MAX_PROCESS_SYS_STATES]);

/// Tìm hoặc tạo trạng thái heap của tiến trình đang gọi (theo CR3 hiện tại).
/// Trả về `None` nếu bảng đã đầy.
fn current_mem_state_locked(
    reg: &mut MutexGuard<'_, [Option<ProcessMemState>; MAX_PROCESS_MEM_STATES]>,
) -> Option<usize> {
    let cr3 = scheduler::current_cr3();
    // Tìm slot đã tồn tại.
    for (i, entry) in reg.iter().enumerate() {
        if let Some(s) = entry {
            if s.cr3 == cr3 {
                return Some(i);
            }
        }
    }
    // Tạo slot mới.
    for (i, entry) in reg.iter_mut().enumerate() {
        if entry.is_none() {
            *entry = Some(ProcessMemState {
                cr3,
                next_heap_va: HEAP_BASE,
                allocs: [None; MAX_PROC_ALLOC_SLOTS],
            });
            return Some(i);
        }
    }
    None
}

/// Xóa trạng thái heap của tiến trình theo CR3 (gọi khi PML4 bị thu hồi).
pub fn cleanup_process_mem(cr3: u64) {
    let mut reg = PROCESS_MEM_STATES.lock();
    for entry in reg.iter_mut() {
        if let Some(s) = entry {
            if s.cr3 == cr3 {
                *entry = None;
            }
        }
    }
    drop(reg);
    // Dọn mục báo lỗi Adaptive Fallback của tiến trình này (theo CR3, không cấp phát Kernel Heap).
    cleanup_process_fallback(cr3);
    // Dọn trạng thái `easy.sys` của tiến trình này (last_error, cmd_line, theo CR3).
    cleanup_process_sys(cr3);
    // Đóng mọi handle VFS của tiến trình này (cô hoạt theo CR3, không cấp phát Kernel Heap).
    cleanup_process_vfs(cr3);
    // Đóng mọi socket TCP và giải phóng slot của tiến trình này.
    network::tcp_close_process(cr3);
}

/// Xóa mục báo lỗi Adaptive Fallback thuộc tiến trình có CR3 `cr3` (không cấp phát Kernel Heap).
fn cleanup_process_fallback(cr3: u64) {
    let mut table = FALLBACK_TABLE.lock();
    for entry in table.iter_mut() {
        if let Some(e) = entry {
            if e.cr3 == cr3 {
                *entry = None;
            }
        }
    }
}

/// Xóa trạng thái `easy.sys` của tiến trình theo CR3 (gọi khi PML4 bị thu hồi;
/// không cấp phát Kernel Heap).
fn cleanup_process_sys(cr3: u64) {
    let mut reg = PROCESS_SYS_STATES.lock();
    for entry in reg.iter_mut() {
        if let Some(s) = entry {
            if s.cr3 == cr3 {
                *entry = None;
            }
        }
    }
}

/// Gán chuỗi dòng lệnh cho tiến trình có CR3 `cr3` (gọi từ loader khi khởi chạy
/// `.BIE`): cập nhật slot đã tồn tại, hoặc tạo slot mới ở ô trống đầu tiên.
/// Không cấp phát Kernel Heap: nếu bảng đầy, bỏ qua (không thay đổi gì).
pub fn set_process_cmd_line(cr3: u64, cmd: &str) {
    let mut reg = PROCESS_SYS_STATES.lock();
    let bytes = cmd.as_bytes();
    let len = bytes.len().min(128);
    // Cập nhật slot đã tồn tại theo CR3.
    if let Some(i) = reg
        .iter()
        .position(|e| e.as_ref().map_or(false, |s| s.cr3 == cr3))
    {
        let s = reg[i].as_mut().unwrap();
        s.cmd_line[..len].copy_from_slice(&bytes[..len]);
        s.cmd_line_len = len;
        return;
    }
    // Tạo slot mới ở ô trống đầu tiên.
    for entry in reg.iter_mut() {
        if entry.is_none() {
            let mut cmd_line = [0u8; 128];
            cmd_line[..len].copy_from_slice(&bytes[..len]);
            *entry = Some(ProcessSysState {
                cr3,
                last_error: 0,
                cmd_line,
                cmd_line_len: len,
            });
            return;
        }
    }
    // Bảng đầy: KHÔNG cấp phát Kernel Heap, bỏ qua.
}

/// Số mục tối đa của bảng báo lỗi Adaptive Fallback.
/// Bảng cố định kích thước nhỏ: KHÔNG được cấp phát Kernel Heap.
const MAX_FALLBACK_ENTRIES: usize = 16;

/// Một mục ghi nhận hàm ABI chưa hỗ trợ đã được báo cho một tiến trình.
#[derive(Clone, Copy)]
struct FallbackEntry {
    /// ID luồng/tiến trình gọi (ThreadId, đóng vai trò pid từ góc nhìn Scheduler).
    pid: usize,
    /// CR3 (địa chỉ PML4[0]) của tiến trình — dùng để dọn mục khi tiến trình kết thúc.
    cr3: u64,
    service_id: u16,
    fn_id: u16,
}

/// Bảng cố định theo dõi các bộ `(pid, service_id, fn_id)` đã báo lỗi Adaptive Fallback,
/// nhằm chỉ ghi log / hiện thông báo tối đa 1 lần cho mỗi hàm thiếu trong suốt vòng đời tiến trình.
static FALLBACK_TABLE: Mutex<[Option<FallbackEntry>; MAX_FALLBACK_ENTRIES]> =
    Mutex::new([None; MAX_FALLBACK_ENTRIES]);

/// Biểu mẫu ghi sự kiện fallback vào Nhật ký hệ thống (dịch qua i18n::tr ở render time;
/// chỉ ghi log, không ghi Serial).
const FALLBACK_LOG_TEMPLATE: &str =
    "[BIE-FALLBACK] PID={} gọi ABI chưa hỗ trợ (service=0x{}, fn=0x{}) — đề xuất đưa vào bie-studio Sandbox để học bổ sung";

/// Biểu mẫu toast thông báo người dùng (hiện ngay, không chặn, không chờ đầu vào).
const FALLBACK_TOAST_TEMPLATE: &str =
    "Adaptive Fallback: PID={} gọi ABI chưa hỗ trợ (0x{}.0x{}), học thêm qua bie-studio";

/// Ghi số nguyên không âm thập phân vào `buf`, trả về số byte đã ghi.
fn write_decimal(mut n: u64, buf: &mut [u8]) -> usize {
    if n == 0 {
        buf[0] = b'0';
        return 1;
    }
    let mut len = 0;
    while n > 0 {
        buf[len] = b'0' + (n % 10) as u8;
        n /= 10;
        len += 1;
    }
    buf[..len].reverse();
    len
}

/// Ghi `n` dưới dạng hex 4 chữ số (không tiền tố) vào `buf`.
fn write_hex16(n: u16, buf: &mut [u8]) -> usize {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut len = 0;
    for i in (0..4usize).rev() {
        buf[len] = HEX[((n >> (i * 4)) & 0xF) as usize];
        len += 1;
    }
    len
}

/// Thêm một tham số đã định dạng vào `args_buf` theo quy cách cạch `\0` của `Logger`.
fn push_arg(args_buf: &mut [u8; crate::log::LOG_MSG_MAX], args_len: &mut usize, text: &str) {
    let bytes = text.as_bytes();
    if *args_len > 0 {
        args_buf[*args_len] = b'\0';
        *args_len += 1;
    }
    let copy_len = bytes.len().min(args_buf.len() - *args_len);
    args_buf[*args_len..*args_len + copy_len].copy_from_slice(&bytes[..copy_len]);
    *args_len += copy_len;
}

/// Báo lỗi Adaptive Fallback: ghi log và thông báo tối đa 1 lần cho mỗi bộ
/// `(pid, service_id, fn_id)` trong suốt vòng đời tiến trình.
/// - Ghi vào Nhật ký hệ thống qua `log_template` (không ghi Serial).
/// - Hiện toast nhẹ ở chế độ Desktop GUI (không chặn, không chờ đầu vào).
fn fallback_report(pid: usize, cr3: u64, service_id: u16, fn_id: u16) {
    let mut table = FALLBACK_TABLE.lock();
    let mut already = false;
    let mut free_slot: Option<usize> = None;
    for (i, entry) in table.iter().enumerate() {
        match entry {
            Some(e)
                if e.pid == pid && e.service_id == service_id && e.fn_id == fn_id =>
            {
                already = true;
                break;
            }
            None if free_slot.is_none() => free_slot = Some(i),
            _ => {}
        }
    }
    if already {
        return;
    }
    let slot = match free_slot {
        Some(i) => i,
        // Bảng đầy: KHÔNG cấp phát Kernel Heap, bỏ qua mục mới.
        None => return,
    };
    table[slot] = Some(FallbackEntry {
        pid,
        cr3,
        service_id,
        fn_id,
    });
    drop(table);

    // Ghi sự kiện vào Nhật ký hệ thống (chỉ log, khôngSerial).
    let mut args_buf = [0u8; crate::log::LOG_MSG_MAX];
    let mut args_len = 0usize;
    let mut pid_buf = [0u8; 20];
    let pid_len = write_decimal(pid as u64, &mut pid_buf);
    push_arg(
        &mut args_buf,
        &mut args_len,
        core::str::from_utf8(&pid_buf[..pid_len]).unwrap(),
    );
    let mut svc_buf = [0u8; 4];
    let svc_len = write_hex16(service_id, &mut svc_buf);
    push_arg(
        &mut args_buf,
        &mut args_len,
        core::str::from_utf8(&svc_buf[..svc_len]).unwrap(),
    );
    let mut fn_buf = [0u8; 4];
    let fn_len = write_hex16(fn_id, &mut fn_buf);
    push_arg(
        &mut args_buf,
        &mut args_len,
        core::str::from_utf8(&fn_buf[..fn_len]).unwrap(),
    );
    crate::log::log_template(
        crate::log::LogLevel::Warn,
        tr(FALLBACK_LOG_TEMPLATE),
        &args_buf,
        args_len,
    );

    // Thông báo toast không chặn nếu đang chạy Desktop GUI.
    let ctx = GUI_CTX.load(Ordering::Acquire);
    if !ctx.is_null() {
        let mut pid_buf = [0u8; 20];
        let pid_len = write_decimal(pid as u64, &mut pid_buf);
        let pid_str = core::str::from_utf8(&pid_buf[..pid_len]).unwrap();
        let mut svc_buf = [0u8; 4];
        let svc_len = write_hex16(service_id, &mut svc_buf);
        let svc_str = core::str::from_utf8(&svc_buf[..svc_len]).unwrap();
        let mut fn_buf = [0u8; 4];
        let fn_len = write_hex16(fn_id, &mut fn_buf);
        let fn_str = core::str::from_utf8(&fn_buf[..fn_len]).unwrap();
        let mut toast_buf = crate::log::LogBuf::new();
        write_fmt_args(
            &mut toast_buf,
            tr(FALLBACK_TOAST_TEMPLATE),
            &[pid_str, svc_str, fn_str],
        );
        unsafe {
            let ctx = &mut *ctx;
            ctx.show_toast(toast_buf.text(), 10);
        }
    }
}

/// Ghi `fmt` vào `buf`, thay thế lần lượt mỗi chuỗi `"{}"` bằng nội dung của
/// `args[arg_idx]` (không dùng macro `format!`, vì nó yêu cầu chuỗi literal).
fn write_fmt_args(buf: &mut impl core::fmt::Write, mut fmt: &str, args: &[&str]) {
    let mut arg_idx = 0usize;
    while let Some(pos) = fmt.find("{}") {
        let _ = write!(buf, "{}", &fmt[..pos]);
        if arg_idx < args.len() {
            let _ = write!(buf, "{}", args[arg_idx]);
            arg_idx += 1;
        }
        fmt = &fmt[pos + 2..];
    }
    let _ = write!(buf, "{}", fmt);
}

/// Một handle VFS đang mở (index 0 trong bảng = không dùng).
/// `cr3` là địa chỉ PML4[0] (CR3) của tiến trình mở handle — dùng để cô lập
/// handle giữa các tiến trình: tiến trình khác không thể đọc/ghi/seek/đóng
/// handle của tiến trình này qua `easy.vfs`.
#[derive(Clone, Copy)]
struct VfsHandle {
    node: NodeId,
    position: u64,
    readable: bool,
    writable: bool,
    cr3: u64,
}

/// Ngữ cảnh GUI (`WindowManager::app_ctx`) đã đăng ký để `easy.ui` mở hộp thoại thông báo.
static GUI_CTX: AtomicPtr<AppContext> = AtomicPtr::new(core::ptr::null_mut());

/// Tag gắn hộp thoại thông báo từ Native ABI.
pub const TAG_BIE_ABI_MSGBOX: u32 = 0x4249_4501;

/// Bảng handle VFS toàn hệ thống (16 slot, không SMP nên khóa đơn giản).
/// `spin::Once` khởi tạo lần đầu khi cần (không yêu cầu `VfsHandle: Copy`).
static VFS_HANDLES: spin::Once<Mutex<[Option<VfsHandle>; 16]>> = spin::Once::new();

/// Lấy bảng handle VFS (khởi tạo lazy khi lần đầu dùng).
fn vfs_handles() -> &'static Mutex<[Option<VfsHandle>; 16]> {
    VFS_HANDLES.call_once(|| Mutex::new(core::array::from_fn(|_| None)))
}

/// Đăng ký ngữ cảnh GUI cho `easy.ui` (gọi từ `WindowManager::init`).
pub fn register_gui_ctx(ctx: *mut AppContext) {
    GUI_CTX.store(ctx, Ordering::Release);
}

/// Trả về (PML4, physical offset) của tiến trình đang gọi (CR3 hiện tại).
fn current_pml4() -> (PhysFrame<Size4KiB>, VirtAddr) {
    let cr3 = scheduler::current_cr3();
    (
        PhysFrame::containing_address(PhysAddr::new(cr3)),
        phys_memory_offset(),
    )
}

/// Trả về `cap_mask` của tiến trình đang gọi (0 nếu không xác định).
fn current_cap_mask() -> u32 {
    let id = match scheduler::current_id() {
        Some(id) => id,
        None => return 0,
    };
    let sched = SCHEDULER.lock();
    sched
        .thread_by_id(id)
        .map(|thread| thread.cap_mask)
        .unwrap_or(0)
}

/// Con trỏ bảng PML4 cấp 4 (vì virtual memory offset ánh xạ toàn bộ RAM vật lý).
fn pml4_table(phys_off: VirtAddr, pml4_frame: PhysFrame<Size4KiB>) -> &'static mut PageTable {
    unsafe { &mut *((phys_off + pml4_frame.start_address().as_u64()).as_mut_ptr::<PageTable>()) }
}

/// Dịch địa chỉ ảo User sang địa chỉ vật lý trong `PML4[0]` của tiến trình hiện tại.
/// Trả về `None` nếu trang chưa được ánh xạ.
fn translate_user(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    vaddr: u64,
) -> Option<u64> {
    let page = Page::containing_address(VirtAddr::new(vaddr));
    let pml4 = pml4_table(phys_off, pml4_frame);
    let p4e = &pml4[usize::from(page.p4_index())];
    if !p4e.flags().contains(PageTableFlags::PRESENT) {
        return None;
    }
    let pdpt = unsafe {
        &mut *((phys_off + p4e.addr().as_u64()).as_mut_ptr::<PageTable>())
    };
    let p3e = &pdpt[usize::from(page.p3_index())];
    if !p3e.flags().contains(PageTableFlags::PRESENT) {
        return None;
    }
    let pd = unsafe {
        &mut *((phys_off + p3e.addr().as_u64()).as_mut_ptr::<PageTable>())
    };
    let p2e = &pd[usize::from(page.p2_index())];
    if !p2e.flags().contains(PageTableFlags::PRESENT) {
        return None;
    }
    let pt = unsafe {
        &mut *((phys_off + p2e.addr().as_u64()).as_mut_ptr::<PageTable>())
    };
    let p1e = &pt[usize::from(page.p1_index())];
    if !p1e.flags().contains(PageTableFlags::PRESENT) {
        return None;
    }
    Some(p1e.addr().as_u64() + (vaddr & 0xFFFu64))
}

/// Đọc `[vaddr, vaddr + dst.len())` từ không gian User vào `dst`.
fn read_user(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    mut vaddr: u64,
    dst: &mut [u8],
) -> Result<(), &'static str> {
    if dst.is_empty() {
        return Ok(());
    }
    validate_user_range(vaddr, dst.len() as u64, false)?;
    let mut off = 0usize;
    while off < dst.len() {
        let paddr = translate_user(pml4_frame, phys_off, vaddr)
            .ok_or("Địa chỉ user không được ánh xạ trong PML4[0] của tiến trình!")?;
        let page_end = (vaddr & !0xFFFu64) + 4096;
        let chunk = (page_end - vaddr).min((dst.len() - off) as u64) as usize;
        let src =
            unsafe { core::slice::from_raw_parts((phys_off.as_u64() + paddr) as *const u8, chunk) };
        dst[off..off + chunk].copy_from_slice(src);
        off += chunk;
        vaddr += chunk as u64;
    }
    Ok(())
}

/// Ghi `src` vào `[vaddr, vaddr + src.len())` của không gian User.
fn write_user(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    mut vaddr: u64,
    src: &[u8],
) -> Result<(), &'static str> {
    if src.is_empty() {
        return Ok(());
    }
    validate_user_range(vaddr, src.len() as u64, false)?;
    let mut off = 0usize;
    while off < src.len() {
        let paddr = translate_user(pml4_frame, phys_off, vaddr)
            .ok_or("Địa chỉ user không được ánh xạ trong PML4[0] của tiến trình!")?;
        let page_end = (vaddr & !0xFFFu64) + 4096;
        let chunk = (page_end - vaddr).min((src.len() - off) as u64) as usize;
        let dst =
            unsafe { core::slice::from_raw_parts_mut((phys_off.as_u64() + paddr) as *mut u8, chunk) };
        dst.copy_from_slice(&src[off..off + chunk]);
        off += chunk;
        vaddr += chunk as u64;
    }
    Ok(())
}

/// Đọc một giá trị POD (`Copy`, chỉ chứa `u64`) từ không gian User.
fn read_pod<T: Copy>(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    vaddr: u64,
) -> Result<T, &'static str> {
    let mut tmp: T = unsafe { core::mem::zeroed() };
    let bytes = unsafe {
        core::slice::from_raw_parts_mut(&mut tmp as *mut T as *mut u8, core::mem::size_of::<T>())
    };
    read_user(pml4_frame, phys_off, vaddr, bytes)?;
    Ok(tmp)
}

/// Đi vào bảng trang và trả về (cờ entry lá, khung trang) hoặc `None` nếu chưa ánh xạ.
pub(crate) fn walk_leaf(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    vaddr: u64,
) -> Option<(PageTableFlags, PhysFrame<Size4KiB>)> {
    let page = Page::containing_address(VirtAddr::new(vaddr));
    let pml4 = pml4_table(phys_off, pml4_frame);
    let p4e = &mut pml4[usize::from(page.p4_index())];
    if !p4e.flags().contains(PageTableFlags::PRESENT) {
        return None;
    }
    let pdpt = unsafe {
        &mut *((phys_off + p4e.addr().as_u64()).as_mut_ptr::<PageTable>())
    };
    let p3e = &mut pdpt[usize::from(page.p3_index())];
    if !p3e.flags().contains(PageTableFlags::PRESENT) {
        return None;
    }
    let pd = unsafe {
        &mut *((phys_off + p3e.addr().as_u64()).as_mut_ptr::<PageTable>())
    };
    let p2e = &mut pd[usize::from(page.p2_index())];
    if !p2e.flags().contains(PageTableFlags::PRESENT) {
        return None;
    }
    let pt = unsafe {
        &mut *((phys_off + p2e.addr().as_u64()).as_mut_ptr::<PageTable>())
    };
    let p1e = &mut pt[usize::from(page.p1_index())];
    if !p1e.flags().contains(PageTableFlags::PRESENT) {
        return None;
    }
    Some((p1e.flags(), PhysFrame::containing_address(p1e.addr())))
}

/// Xóa entry lá (PTE) của `vaddr` trong `PML4[0]` (trả về `false` nếu trang chưa ánh xạ).
pub(crate) fn clear_user_pte(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    vaddr: u64,
) -> bool {
    let page = Page::containing_address(VirtAddr::new(vaddr));
    let pml4 = pml4_table(phys_off, pml4_frame);
    let p4e = &mut pml4[usize::from(page.p4_index())];
    if !p4e.flags().contains(PageTableFlags::PRESENT) {
        return false;
    }
    let pdpt = unsafe {
        &mut *((phys_off + p4e.addr().as_u64()).as_mut_ptr::<PageTable>())
    };
    let p3e = &mut pdpt[usize::from(page.p3_index())];
    if !p3e.flags().contains(PageTableFlags::PRESENT) {
        return false;
    }
    let pd = unsafe {
        &mut *((phys_off + p3e.addr().as_u64()).as_mut_ptr::<PageTable>())
    };
    let p2e = &mut pd[usize::from(page.p2_index())];
    if !p2e.flags().contains(PageTableFlags::PRESENT) {
        return false;
    }
    let pt = unsafe {
        &mut *((phys_off + p2e.addr().as_u64()).as_mut_ptr::<PageTable>())
    };
    let p1e = &mut pt[usize::from(page.p1_index())];
    if !p1e.flags().contains(PageTableFlags::PRESENT) {
        return false;
    }
    p1e.set_unused();
    true
}

/// Điểm vào duy nhất của Native ABI, gọi từ thunk tổng hợp qua `syscall` (id = `ABI_GATEWAY_ID`).
/// Quy ước gọi: RAX = ABI_GATEWAY_ID, RDI = service_id, RSI = fn_id, RDX = user_arg1
/// (hoặc con trỏ khối đối số). Trả về SyscallRet: RAX = status, RDX = out.
/// `status = 0` (E_OK) nghĩa là thành công.
pub fn abi_dispatch(service_id: u64, fn_id: u64, arg1: u64) -> (u64, u64) {
    let (pml4_frame, phys_off) = current_pml4();
    let caps = current_cap_mask();
    // service_id/fn_id trong tệp `.BIE` là u16; so sánh dưới dạng u16 để khớp hằng số
    // `bie_format::service::EASY_*` / `bie_format::cap_mask::*`.
    let service_id = service_id as u16;
    let pid = scheduler::current_id().unwrap_or(0);
    let cr3 = scheduler::current_cr3();

    let ret = match service_id {
        service::EASY_SYS => sys_dispatch(pml4_frame, phys_off, fn_id, arg1),
        service::EASY_MEM => mem_dispatch(pml4_frame, phys_off, fn_id, arg1),
        service::EASY_VFS => {
            if (caps & cap_mask::VFS) == 0 {
                log_warn!("{}", tr("Truy cập dịch vụ Native ABI bị từ chối (không đủ quyền cap_mask)!"));
                (E_CAP_DENIED, 0)
            } else {
                vfs_dispatch(pml4_frame, phys_off, fn_id, arg1)
            }
        }
        service::EASY_UI => {
            if (caps & cap_mask::UI) == 0 {
                log_warn!("{}", tr("Truy cập dịch vụ Native ABI bị từ chối (không đủ quyền cap_mask)!"));
                (E_CAP_DENIED, 0)
            } else {
                ui_dispatch(pml4_frame, phys_off, fn_id, arg1)
            }
        }
        service::EASY_NET => {
            if (caps & cap_mask::NET) == 0 {
                log_warn!("{}", tr("Truy cập dịch vụ Native ABI bị từ chối (không đủ quyền cap_mask)!"));
                (E_CAP_DENIED, 0)
            } else {
                net_dispatch(pml4_frame, phys_off, fn_id, arg1)
            }
        }
        _ => (E_UNSUPPORTED, 0),
    };
    // Adaptive Fallback: gọi ABI chưa hỗ trợ -> trả E_UNSUPPORTED sạch về Ring 3,
    // ghi Nhật ký hệ thống tối đa 1 lần cho mỗi hàm thiếu (không crash, không spam).
    if ret.0 == E_UNSUPPORTED {
        fallback_report(pid, cr3, service_id, fn_id as u16);
    }
    // Định dạng service_id / fn_id thành hex 4 ký tự (write_hex16 đã có sẵn)
    // để log hiển thị chuẩn 0x0001 / 0x000A / 0x00FF thay vì 0x1 / 0x10 / 0x255.
    let mut svc_buf = [0u8; 4];
    let mut fn_buf = [0u8; 4];
    let svc_len = write_hex16(service_id, &mut svc_buf);
    let fn_len = write_hex16(fn_id as u16, &mut fn_buf);
    let svc_str = core::str::from_utf8(&svc_buf[..svc_len]).unwrap();
    let fn_str = core::str::from_utf8(&fn_buf[..fn_len]).unwrap();
    log_info!(".BIE ABI: dịch vụ 0x{} hàm 0x{} -> status {}", svc_str, fn_str, ret.0);
    ret
}

/// Xử lý nhóm `easy.sys`.
/// `pml4_frame` / `phys_off` là không gian User của tiến trình gọi (dùng cho
/// `sys::GET_CMD_LINE` đọc/ghi buffer tại địa chỉ User).
fn sys_dispatch(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    fn_id: u64,
    arg1: u64,
) -> (u64, u64) {
    match fn_id {
        sys::EXIT => {
            crate::process::terminate_current_process(ProcessExitReason::Normal(arg1));
        }
        sys::YIELD => {
            let _ = syscall::syscall_dispatcher(syscall::SYS_YIELD, 0, 0, 0);
            return (E_OK, 0);
        }
        sys::TICKS => return (E_OK, timer::ticks()),
        sys::GETPID => return (E_OK, scheduler::current_id().unwrap_or(0) as u64),
        sys::ABI_VERSION => return (E_OK, 0x0001_0000),
        sys::SLEEP => {
            // `arg1` là thời gian ngủ tính theo milliseconds. Giới hạn tối đa 60 giây
            // để ứng dụng `.BIE` không treo cứng GUI do hết ngân sách PIT watchdog.
            let ms = arg1.min(60_000);
            if ms == 0 {
                // Yield 1 lần và trả về ngay (không chờ ticks).
                let _ = syscall::syscall_dispatcher(syscall::SYS_YIELD, 0, 0, 0);
                return (E_OK, 0);
            }
            // Lưu trạng thái ngắt hiện tại để khôi phục sau khi thức (tránh để IF=1
            // nếu caller đang chạy trong vùng nghiêm trọng với IF=0).
            let was_enabled = x86_64::instructions::interrupts::are_enabled();
            // PIT ~100 Hz (1 tick = 10 ms): round-up ms sang số tick.
            let wait_ticks = (ms + 9) / 10;
            let target = timer::ticks().saturating_add(wait_ticks);
            while timer::ticks() < target {
                // Bật ngắt tạm thời + HLT để PIT IRQ 0x20 đánh thức, làm tăng
                // timer::ticks(); không giữ bất kỳ Mutex nào khi chờ.
                x86_64::instructions::interrupts::enable_and_hlt();
            }
            // Khôi phục trạng thái ngắt trước đó để đường thoát syscall (sysretq)
            // vẫn an toàn với IF=0 nếu caller đang chạy với ngắt tắt.
            if !was_enabled {
                x86_64::instructions::interrupts::disable();
            }
            return (E_OK, 0);
        }
        sys::GET_LAST_ERROR => {
            let reg = PROCESS_SYS_STATES.lock();
            let cr3 = scheduler::current_cr3();
            let mut last_error: u64 = 0;
            for entry in reg.iter() {
                if let Some(s) = entry {
                    if s.cr3 == cr3 {
                        last_error = s.last_error as u64;
                    }
                }
            }
            drop(reg);
            return (E_OK, last_error);
        }
        sys::SET_LAST_ERROR => {
            let mut reg = PROCESS_SYS_STATES.lock();
            let cr3 = scheduler::current_cr3();
            // Cập nhật slot đã tồn tại theo CR3.
            if let Some(i) = reg
                .iter()
                .position(|e| e.as_ref().map_or(false, |s| s.cr3 == cr3))
            {
                reg[i].as_mut().unwrap().last_error = arg1 as u32;
                drop(reg);
                return (E_OK, 0);
            }
            // Tạo slot mới ở ô trống đầu tiên.
            for entry in reg.iter_mut() {
                if entry.is_none() {
                    *entry = Some(ProcessSysState {
                        cr3,
                        last_error: arg1 as u32,
                        cmd_line: [0u8; 128],
                        cmd_line_len: 0,
                    });
                    drop(reg);
                    return (E_OK, 0);
                }
            }
            drop(reg);
            return (E_NOMEM, 0);
        }
        sys::GET_CMD_LINE => {
            if arg1 == 0 {
                // Trả về độ dài chuỗi dòng lệnh của tiến trình hiện tại.
                let reg = PROCESS_SYS_STATES.lock();
                let cr3 = scheduler::current_cr3();
                let mut cmd_line_len: usize = 0;
                for entry in reg.iter() {
                    if let Some(s) = entry {
                        if s.cr3 == cr3 {
                            cmd_line_len = s.cmd_line_len;
                        }
                    }
                }
                drop(reg);
                return (E_OK, cmd_line_len as u64);
            }
            // Đọc khối đối số (buf_ptr, buf_len) từ không gian User.
            let (buf_ptr, buf_len) = match read_pod::<(u64, u64)>(pml4_frame, phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            // Sao chép chuỗi vào buffer tạm trên stack rồi nhả khóa
            // PROCESS_SYS_STATES TRƯỚC khi gọi write_user (không giữ Mutex khi
            // truy cập không gian User).
            let (cmd_snapshot, cmd_len) = {
                let reg = PROCESS_SYS_STATES.lock();
                let cr3 = scheduler::current_cr3();
                let mut found: Option<&ProcessSysState> = None;
                for entry in reg.iter() {
                    if let Some(s) = entry {
                        if s.cr3 == cr3 {
                            found = Some(s);
                        }
                    }
                }
                match found {
                    Some(s) => {
                        let len = s.cmd_line_len.min(s.cmd_line.len());
                        let mut tmp = [0u8; 128];
                        tmp[..len].copy_from_slice(&s.cmd_line[..len]);
                        (tmp, len)
                    }
                    None => ([0u8; 128], 0),
                }
            };
            let written = cmd_len.min(buf_len as usize);
            if written > 0 {
                if write_user(pml4_frame, phys_off, buf_ptr, &cmd_snapshot[..written]).is_err() {
                    return (E_BAD_ADDR, 0);
                }
            }
            return (E_OK, written as u64);
        }
        sys::LOG_STR => {
            let (msg_ptr, msg_len) = match read_pod::<(u64, u64)>(pml4_frame, phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let read_len = msg_len.min(256) as usize;
            let mut buf = [0u8; 256];
            if read_user(pml4_frame, phys_off, msg_ptr, &mut buf[..read_len]).is_err() {
                return (E_BAD_ADDR, 0);
            }
            let text = core::str::from_utf8(&buf[..read_len]).unwrap_or("");
            log_info!("[BIE-APP] {}", text);
            return (E_OK, read_len as u64);
        }
        _ => return (E_UNSUPPORTED, 0),
    }
}

/// Xử lý nhóm `easy.mem` (cấp/giải phóng/protect trang, ép W^X).
fn mem_dispatch(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    fn_id: u64,
    arg1: u64,
) -> (u64, u64) {
    match fn_id {
        mem::ALLOC_PAGES | mem::HEAP_ALLOC => {
            let count = arg1;
            let size = match count.checked_mul(4096) {
                Some(s) => s,
                None => return (E_NOMEM, 0),
            };
            if size == 0 {
                return (E_BAD_ADDR, 0);
            }
            // Tìm/lấy trạng thái heap của tiến trình hiện tại (theo CR3).
            let mut reg = PROCESS_MEM_STATES.lock();
            let idx = match current_mem_state_locked(&mut reg) {
                Some(i) => i,
                None => {
                    drop(reg);
                    return (E_NOMEM, 0);
                }
            };
            let st = reg[idx].as_mut().unwrap();
            let vaddr = st.next_heap_va;
            let aligned = vaddr.checked_add(4095).map(|v| v & !4095u64).unwrap_or(0);
            let end = aligned.checked_add(size).unwrap_or(0);
            if end == 0 || end > HEAP_END || aligned < HEAP_BASE {
                drop(reg);
                return (E_NOMEM, 0);
            }
            // Tìm slot trống trong allocs.
            let mut slot_idx = None;
            for (i, entry) in st.allocs.iter_mut().enumerate() {
                if entry.is_none() {
                    slot_idx = Some(i);
                    break;
                }
            }
            let Some(slot) = slot_idx else {
                drop(reg);
                return (E_NOMEM, 0);
            };
            let mut p = aligned;
            let mut status = E_OK;
            {
                let mut allocator = FRAME_ALLOCATOR.lock();
                while p < end {
                    let page = Page::containing_address(VirtAddr::new(p));
                    if unsafe {
                        ensure_user_page_in_pml4(
                            pml4_frame,
                            phys_off,
                            page,
                            true, // writable
                            false, // executable (W^X: không bao giờ WRITE | EXEC)
                            &mut *allocator,
                        )
                    }
                    .is_err()
                    {
                        status = E_NOMEM;
                        break;
                    }
                    p += 4096;
                }
                drop(allocator);
            }
            if status == E_OK {
                // Chỉ cập nhật next_heap_va và ghi slot khi ánh xạ thành công toàn bộ.
                st.next_heap_va = end;
                st.allocs[slot] = Some((aligned, count));
            }
            drop(reg);
            tlb::flush_all();
            (status, aligned)
        }
        mem::FREE_PAGES | mem::HEAP_FREE => {
            let (start, count) = match read_pod::<(u64, u64)>(pml4_frame, phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            if count == 0 {
                return (E_BAD_ADDR, 0);
            }
            let mut freed = 0usize;
            let mut slot_to_clear: Option<usize> = None;
            {
                let mut reg = PROCESS_MEM_STATES.lock();
                let cr3 = scheduler::current_cr3();
                let mut state_idx: Option<usize> = None;
                for (i, entry) in reg.iter().enumerate() {
                    if let Some(s) = entry {
                        if s.cr3 == cr3 {
                            state_idx = Some(i);
                            break;
                        }
                    }
                }
                let Some(si) = state_idx else {
                    // Tiến trình không có trạng thái heap -> không có gì để giải phóng.
                    return (E_BAD_HANDLE, 0);
                };
                let st = reg[si].as_mut().unwrap();
                // Tìm slot allocs khớp (start, count) thuộc về đúng cr3.
                for (i, entry) in st.allocs.iter_mut().enumerate() {
                    if let Some((v, c)) = entry {
                        if *v == start && *c == count {
                            slot_to_clear = Some(i);
                            break;
                        }
                    }
                }
                let Some(slot) = slot_to_clear else {
                    return (E_BAD_HANDLE, 0);
                };
                // Giải phóng các trang có cờ USER_OWNED_FRAME và xóa PTE.
                {
                    drop(reg);
                    let mut allocator = FRAME_ALLOCATOR.lock();
                    for i in 0..count {
                        let vaddr = start.checked_add(i * 4096).unwrap_or(0);
                        if let Some((flags, frame)) = walk_leaf(pml4_frame, phys_off, vaddr) {
                            if flags.contains(USER_OWNED_FRAME) {
                                allocator.free(frame);
                                freed += 1;
                            }
                            clear_user_pte(pml4_frame, phys_off, vaddr);
                        }
                    }
                    drop(allocator);
                }
                // Gỡ slot sau khi đã khóa lại reg.
                let mut reg = PROCESS_MEM_STATES.lock();
                if let Some(s) = reg[si].as_mut() {
                    s.allocs[slot] = None;
                }
                drop(reg);
            }
            tlb::flush_all();
            (E_OK, freed as u64)
        }
        mem::PROTECT_PAGES => {
            let (vaddr, count, flags) = match read_pod::<(u64, u64, u64)>(
                pml4_frame,
                phys_off,
                arg1,
            ) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let writable = flags & MEM_WRITE != 0;
            let executable = flags & MEM_EXEC != 0;
            if writable && executable {
                log_warn!("{}", tr("Vùng nhớ User vi phạm W^X (WRITE | EXEC)!"));
                return (E_WX_VIOLATION, 0);
            }
            let size = count.checked_mul(4096).unwrap_or(0);
            if validate_user_range(vaddr, size, false).is_err() {
                return (E_BAD_ADDR, 0);
            }
            let mut p = vaddr;
            {
                let mut allocator = FRAME_ALLOCATOR.lock();
                for _ in 0..count {
                    let page = Page::containing_address(VirtAddr::new(p));
                    if unsafe {
                        ensure_user_page_in_pml4(
                            pml4_frame,
                            phys_off,
                            page,
                            writable,
                            executable,
                            &mut *allocator,
                        )
                    }
                    .is_err()
                    {
                        return (E_NOMEM, 0);
                    }
                    p += 4096;
                }
                drop(allocator);
            }
            tlb::flush_all();
            (E_OK, 0)
        }
        _ => (E_UNSUPPORTED, 0),
    }
}

/// Xử lý nhóm `easy.vfs` (yêu cầu `cap_mask::VFS`).
fn vfs_dispatch(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    fn_id: u64,
    arg1: u64,
) -> (u64, u64) {
    let fs = crate::vfs();
    match fn_id {
        vfs::OPEN => {
            let (path_ptr, path_len, flags) = match read_pod::<(u64, u64, u64)>(
                pml4_frame,
                phys_off,
                arg1,
            ) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let len = path_len.min(256) as usize;
            let mut path_bytes = [0u8; 256];
            if read_user(pml4_frame, phys_off, path_ptr, &mut path_bytes[..len]).is_err() {
                return (E_BAD_ADDR, 0);
            }
            let path = core::str::from_utf8(&path_bytes[..len]).unwrap_or("");
            let want_read = flags & 1 != 0;
            let want_write = flags & 2 != 0;
            let _create = flags & 4 != 0;
            let node = match fs.lookup_path(NodeId::ROOT, path) {
                Ok(n) => n,
                Err(_) => return (E_IO, 0),
            };
            let mut table = vfs_handles().lock();
            let handle = match alloc_vfs_handle(&mut table, node, want_read, want_write) {
                Ok(h) => h,
                Err(_) => return (E_NOMEM, 0),
            };
            drop(table);
            (E_OK, handle)
        }
        vfs::READ | vfs::WRITE => {
            let (handle, buf_ptr, buf_len) = match read_pod::<(u64, u64, u64)>(
                pml4_frame,
                phys_off,
                arg1,
            ) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let h = match handle.checked_sub(1) {
                Some(h) if (h as usize) < 16 => h as usize,
                _ => return (E_BAD_HANDLE, 0),
            };
            let (node, position, readable, writable) = {
                let mut table = vfs_handles().lock();
                let slot = match table.get_mut(h).and_then(|s| s.as_mut()) {
                    Some(s) => s,
                    None => return (E_BAD_HANDLE, 0),
                };
                // Cô lập handle: chỉ tiến trình đã mở handle (CR3 khớp) mới được thao tác.
                if slot.cr3 != scheduler::current_cr3() {
                    return (E_BAD_HANDLE, 0);
                }
                if (fn_id == vfs::READ && !slot.readable)
                    || (fn_id == vfs::WRITE && !slot.writable)
                {
                    return (E_IO, 0);
                }
                (
                    slot.node,
                    slot.position,
                    slot.readable,
                    slot.writable,
                )
            };
            let mut file = match fs.open(node) {
                Ok(f) => f,
                Err(_) => return (E_IO, 0),
            };
            if file.seek(position).is_err() {
                return (E_IO, 0);
            }
            let mut buf = [0u8; 1024];
            let mut total = 0u64;
            let want = buf_len.min(16384);
            while total < want {
                let chunk = (want - total).min(buf.len() as u64) as usize;
                let src_ptr = buf_ptr.checked_add(total).unwrap_or(u64::MAX);
                let n = if fn_id == vfs::READ {
                    match file.read(&mut buf[..chunk]) {
                        Ok(n) => n,
                        Err(_) => break,
                    }
                } else {
                    if read_user(pml4_frame, phys_off, src_ptr, &mut buf[..chunk]).is_err() {
                        break;
                    }
                    match file.write(&buf[..chunk]) {
                        Ok(n) => n,
                        Err(_) => break,
                    }
                };
                if n == 0 {
                    break;
                }
                if fn_id == vfs::READ {
                    if write_user(pml4_frame, phys_off, src_ptr, &buf[..n]).is_err() {
                        break;
                    }
                }
                total += n as u64;
            }
            let mut table = vfs_handles().lock();
            if let Some(slot) = table.get_mut(h).and_then(|s| s.as_mut()) {
                slot.position = position + total;
            }
            drop(table);
            (E_OK, total)
        }
        vfs::SEEK => {
            let (handle, offset) = match read_pod::<(u64, u64)>(pml4_frame, phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let h = match handle.checked_sub(1) {
                Some(h) if (h as usize) < 16 => h as usize,
                _ => return (E_BAD_HANDLE, 0),
            };
            let mut table = vfs_handles().lock();
            let slot = match table.get_mut(h).and_then(|s| s.as_mut()) {
                Some(s) => s,
                None => return (E_BAD_HANDLE, 0),
            };
            // Cô lập handle giữa các tiến trình (CR3 phải khớp).
            if slot.cr3 != scheduler::current_cr3() {
                return (E_BAD_HANDLE, 0);
            }
            slot.position = offset;
            drop(table);
            (E_OK, offset)
        }
        vfs::CLOSE => {
            let handle = match read_pod::<u64>(pml4_frame, phys_off, arg1) {
                Ok(h) => h,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let h = match handle.checked_sub(1) {
                Some(h) if (h as usize) < 16 => h as usize,
                _ => return (E_BAD_HANDLE, 0),
            };
            let mut table = vfs_handles().lock();
            let Some(slot) = table.get_mut(h) else {
                drop(table);
                return (E_BAD_HANDLE, 0);
            };
            // Cô lập handle giữa các tiến trình (CR3 phải khớp).
            if slot.as_ref().map_or(false, |s| s.cr3 != scheduler::current_cr3()) {
                drop(table);
                return (E_BAD_HANDLE, 0);
            }
            if slot.take().is_some() {
                drop(table);
                (E_OK, 0)
            } else {
                drop(table);
                (E_BAD_HANDLE, 0)
            }
        }
        vfs::LIST => {
            let (path_ptr, path_len, buf_ptr, buf_len) = match read_pod::<(u64, u64, u64, u64)>(
                pml4_frame,
                phys_off,
                arg1,
            ) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let len = path_len.min(256) as usize;
            let mut path_bytes = [0u8; 256];
            if read_user(pml4_frame, phys_off, path_ptr, &mut path_bytes[..len]).is_err() {
                return (E_BAD_ADDR, 0);
            }
            let path = core::str::from_utf8(&path_bytes[..len]).unwrap_or("");
            let node = match fs.lookup_path(NodeId::ROOT, path) {
                Ok(n) => n,
                Err(_) => return (E_IO, 0),
            };
            let meta = match fs.stat(node) {
                Ok(m) => m,
                Err(_) => return (E_IO, 0),
            };
            if !meta.is_dir {
                return (E_IO, 0);
            }
            let mut out = String::new();
            let _ = fs.visit_dir(node, &mut |entry| {
                let name = entry.metadata.name.text();
                out.push_str(name);
                out.push('\n');
                Ok(())
            });
            let bytes = out.as_bytes();
            let n = bytes.len().min(buf_len as usize);
            if n > 0 {
                let _ = write_user(pml4_frame, phys_off, buf_ptr, &bytes[..n]);
            }
            (E_OK, n as u64)
        }
        vfs::GET_FILE_SIZE => {
            let (path_ptr, path_len) = match read_pod::<(u64, u64)>(pml4_frame, phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let len = path_len.min(256) as usize;
            let mut path_bytes = [0u8; 256];
            if read_user(pml4_frame, phys_off, path_ptr, &mut path_bytes[..len]).is_err() {
                return (E_BAD_ADDR, 0);
            }
            let path = core::str::from_utf8(&path_bytes[..len]).unwrap_or("");
            let node = match fs.lookup_path(NodeId::ROOT, path) {
                Ok(n) => n,
                Err(_) => return (E_IO, 0),
            };
            let meta = match fs.stat(node) {
                Ok(m) => m,
                Err(_) => return (E_IO, 0),
            };
            (E_OK, meta.size)
        }
        vfs::DELETE_FILE => {
            let (path_ptr, path_len) = match read_pod::<(u64, u64)>(pml4_frame, phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let len = path_len.min(256) as usize;
            let mut path_bytes = [0u8; 256];
            if read_user(pml4_frame, phys_off, path_ptr, &mut path_bytes[..len]).is_err() {
                return (E_BAD_ADDR, 0);
            }
            let path = core::str::from_utf8(&path_bytes[..len]).unwrap_or("");
            let node = match fs.lookup_path(NodeId::ROOT, path) {
                Ok(n) => n,
                Err(_) => return (E_IO, 0),
            };
            if fs.delete_node(node).is_ok() {
                (E_OK, 0)
            } else {
                (E_IO, 0)
            }
        }
        vfs::CREATE_DIR => {
            let (path_ptr, path_len) = match read_pod::<(u64, u64)>(pml4_frame, phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let len = path_len.min(256) as usize;
            let mut path_bytes = [0u8; 256];
            if read_user(pml4_frame, phys_off, path_ptr, &mut path_bytes[..len]).is_err() {
                return (E_BAD_ADDR, 0);
            }
            let path = core::str::from_utf8(&path_bytes[..len]).unwrap_or("");
            if fs.create(NodeId::ROOT, path, true).is_ok() {
                (E_OK, 0)
            } else {
                (E_IO, 0)
            }
        }
        _ => (E_UNSUPPORTED, 0),
    }
}

/// Xử lý nhóm `easy.ui` (yêu cầu `cap_mask::UI`; hiện chỉ hỗ trợ hộp thoại thông báo tối giản).
fn ui_dispatch(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    fn_id: u64,
    arg1: u64,
) -> (u64, u64) {
    match fn_id {
        ui::MSG_BOX => {
            let (title_ptr, title_len, msg_ptr, msg_len, icon, buttons) =
                match read_pod::<(u64, u64, u64, u64, u64, u64)>(
                    pml4_frame,
                    phys_off,
                    arg1,
                ) {
                    Ok(b) => b,
                    Err(_) => return (E_BAD_ADDR, 0),
                };
            let tlen = title_len.min(96) as usize;
            let mlen = msg_len.min(1024) as usize;
            let mut title_bytes = [0u8; 96];
            let mut msg_bytes = [0u8; 1024];
            if read_user(pml4_frame, phys_off, title_ptr, &mut title_bytes[..tlen]).is_err()
                || read_user(pml4_frame, phys_off, msg_ptr, &mut msg_bytes[..mlen]).is_err()
            {
                return (E_BAD_ADDR, 0);
            }
            let title = core::str::from_utf8(&title_bytes[..tlen]).unwrap_or("");
            let msg = core::str::from_utf8(&msg_bytes[..mlen]).unwrap_or("");
            let ctx = GUI_CTX.load(Ordering::Acquire);
            if !ctx.is_null() {
                unsafe {
                    let mut title_fs = FixedStr::<96>::new();
                    title_fs.set(title);
                    let mut msg_fs = FixedStr::<1024>::new();
                    msg_fs.set(msg);
                    (*ctx).message_box = Some(MessageBoxRequest {
                        tag: TAG_BIE_ABI_MSGBOX,
                        title: title_fs,
                        message: msg_fs,
                        icon: match icon {
                            1 => DialogIcon::Info,
                            2 => DialogIcon::Warning,
                            3 => DialogIcon::Error,
                            4 => DialogIcon::Question,
                            _ => DialogIcon::None,
                        },
                        buttons: match buttons {
                            1 => DialogButtons::OkCancel,
                            2 => DialogButtons::YesNo,
                            3 => DialogButtons::YesNoCancel,
                            _ => DialogButtons::Ok,
                        },
                        default_button: 0,
                        danger_button: None,
                    });
                }
                (E_OK, 0)
            } else {
                log_warn!("ABI EASY_UI: ngữ cảnh GUI chưa đăng ký, không hiển thị hộp thoại!");
                (E_UNSUPPORTED, 0)
            }
        }
        ui::TOAST => {
            let (msg_ptr, msg_len, duration_secs) = match read_pod::<(u64, u64, u64)>(
                pml4_frame,
                phys_off,
                arg1,
            ) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let read_len = msg_len.min(256) as usize;
            let mut buf = [0u8; 256];
            if read_user(pml4_frame, phys_off, msg_ptr, &mut buf[..read_len]).is_err() {
                return (E_BAD_ADDR, 0);
            }
            let text = core::str::from_utf8(&buf[..read_len]).unwrap_or("");
            let ctx = GUI_CTX.load(Ordering::Acquire);
            if !ctx.is_null() {
                unsafe {
                    let ctx = &mut *ctx;
                    ctx.show_toast(text, duration_secs.clamp(1, 30));
                }
                return (E_OK, 0);
            }
            return (E_UNSUPPORTED, 0);
        }
        _ => (E_UNSUPPORTED, 0),
    }
}

/// Xử lý nhóm `easy.net` (yêu cầu `cap_mask::NET`).
fn net_dispatch(
    _pml4_frame: PhysFrame<Size4KiB>,
    _phys_off: VirtAddr,
    fn_id: u64,
    arg1: u64,
) -> (u64, u64) {
    match fn_id {
        net::STATUS => match network::active_ip() {
            Some(ip) => {
                let packed = u32::from_le_bytes([ip[0], ip[1], ip[2], ip[3]]) as u64;
                (E_OK, packed)
            }
            None => (E_IO, 0),
        },
        net::DNS_IP => match network::dns_ip() {
            Some(ip) => {
                let packed = u32::from_le_bytes([ip[0], ip[1], ip[2], ip[3]]) as u64;
                (E_OK, packed)
            }
            None => (E_IO, 0),
        },
        net::WSA_STARTUP => (E_OK, 0),
        net::WSA_CLEANUP => (E_OK, 0),
        net::SOCKET => {
            let (af, _ty, _proto) = match read_pod::<(u64, u64, u64)>(_pml4_frame, _phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            // Chỉ chấp nhận IPv4 (af = 2) hoặc 0 (mặc định).
            if af != 0 && af != 2 {
                return (E_IO, 0);
            }
            match network::tcp_socket() {
                Some(idx) => (E_OK, (idx + 1) as u64), // handle = index + 1 (không bao giờ = 0 = E_OK)
                None => (E_NOMEM, 0),                   // bảng socket đầy
            }
        }
        net::CONNECT => {
            let (handle, ip_le_u32, port) = match read_pod::<(u64, u64, u64)>(_pml4_frame, _phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let idx = match handle.checked_sub(1) {
                Some(i) if (i as usize) < network::MAX_TCP_SOCKETS => i as usize,
                _ => return (E_BAD_HANDLE, 0),
            };
            let ip = (ip_le_u32 as u32).to_le_bytes();
            if network::tcp_connect(idx, ip, port as u16) {
                (E_OK, 0)
            } else {
                (E_IO, 0)
            }
        }
        net::SEND => {
            let (handle, buf_ptr, buf_len) = match read_pod::<(u64, u64, u64)>(_pml4_frame, _phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let idx = match handle.checked_sub(1) {
                Some(i) if (i as usize) < network::MAX_TCP_SOCKETS => i as usize,
                _ => return (E_BAD_HANDLE, 0),
            };
            let want = buf_len.min(16384) as usize;
            let mut total = 0u64;
            let mut buf = [0u8; 1024];
            while total < want as u64 {
                let chunk = (want as u64 - total).min(buf.len() as u64) as usize;
                let src_ptr = buf_ptr.checked_add(total).unwrap_or(u64::MAX);
                if read_user(_pml4_frame, _phys_off, src_ptr, &mut buf[..chunk]).is_err() {
                    break;
                }
                let n = network::tcp_send_data(idx, &buf[..chunk]);
                if n == 0 {
                    break;
                }
                total += n as u64;
                if n < chunk {
                    break;
                }
            }
            if total > 0 {
                (E_OK, total)
            } else {
                (E_IO, 0)
            }
        }
        net::RECV => {
            let (handle, buf_ptr, buf_len) = match read_pod::<(u64, u64, u64)>(_pml4_frame, _phys_off, arg1) {
                Ok(b) => b,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let idx = match handle.checked_sub(1) {
                Some(i) if (i as usize) < network::MAX_TCP_SOCKETS => i as usize,
                _ => return (E_BAD_HANDLE, 0),
            };
            let want = buf_len.min(16384) as usize;
            let mut buf = [0u8; 1024];
            let mut total = 0u64;
            while total < want as u64 {
                let chunk = (want as u64 - total).min(buf.len() as u64) as usize;
                let n = network::tcp_recv(idx, &mut buf[..chunk]);
                if n == 0 {
                    break;
                }
                let dst_ptr = buf_ptr.checked_add(total).unwrap_or(u64::MAX);
                if write_user(_pml4_frame, _phys_off, dst_ptr, &buf[..n]).is_err() {
                    break;
                }
                total += n as u64;
                if n < chunk {
                    break;
                }
            }
            if total > 0 {
                (E_OK, total)
            } else {
                (E_IO, 0)
            }
        }
        net::CLOSESOCKET => {
            let handle = match read_pod::<u64>(_pml4_frame, _phys_off, arg1) {
                Ok(h) => h,
                Err(_) => return (E_BAD_ADDR, 0),
            };
            let idx = match handle.checked_sub(1) {
                Some(i) if (i as usize) < network::MAX_TCP_SOCKETS => i as usize,
                _ => return (E_BAD_HANDLE, 0),
            };
            if network::tcp_close(idx) {
                (E_OK, 0)
            } else {
                (E_BAD_HANDLE, 0)
            }
        }
        _ => (E_UNSUPPORTED, 0),
    }
}

/// Cấp một slot handle VFS (gọi với bảng đã khóa).
fn alloc_vfs_handle(
    table: &mut MutexGuard<'_, [Option<VfsHandle>; 16]>,
    node: NodeId,
    readable: bool,
    writable: bool,
) -> Result<u64, &'static str> {
    for (i, slot) in table.iter_mut().enumerate() {
        if slot.is_none() {
            *slot = Some(VfsHandle {
                node,
                position: 0,
                readable,
                writable,
                cr3: scheduler::current_cr3(),
            });
            return Ok((i + 1) as u64);
        }
    }
    Err("Bảng handle VFS đã đầy")
}

/// Giải phóng mọi slot `VFS_HANDLES` thuộc tiến trình có CR3 `cr3` (gọi khi
/// PML4[0] của tiến trình bị thu hồi). Chỉ hoạt động nếu bảng đã khởi tạo
/// (dùng `VFS_HANDLES.get()` thay vì `call_once`, tránh khởi tạo bảng rỗng);
/// KHÔNG cấp phát Kernel Heap.
fn cleanup_process_vfs(cr3: u64) {
    let Some(table) = VFS_HANDLES.get() else {
        return;
    };
    let mut reg = table.lock();
    for entry in reg.iter_mut() {
        if let Some(s) = entry {
            if s.cr3 == cr3 {
                *entry = None;
            }
        }
    }
}

/// Kiểu `MutexGuard` của `spin` (tránh gõ dài).
type MutexGuard<'a, T> = spin::MutexGuard<'a, T>;
