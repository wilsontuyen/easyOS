//! Trạng thái runtime và cài đặt các hàm Win32 API (`KERNEL32.dll`, `USER32.dll`, `MSVCRT.dll`)
//! được điều phối qua `int 0x80` từ trang Synthetic User-Space DLL Thunk.

use core::fmt::Write;
use spin::Mutex;
use x86_64::structures::paging::{Page, PageTable, PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

use crate::dialog::{DialogButtons, DialogIcon};
use crate::memory::{
    ensure_user_page_in_pml4, phys_memory_offset, USER_OWNED_FRAME, FRAME_ALLOCATOR,
};
use crate::pe_loader::{ascii_eq_ignore_case, ImportSymbol, IsolatedPml4AddressSpace, PeAddressSpace};
use crate::process::{terminate_current_process, ProcessExitReason};
use crate::ui::fixed_str::FixedStr;

use super::thunk32::*;

const STD_INPUT_HANDLE_U32: u32 = (-10i32) as u32;
const STD_OUTPUT_HANDLE_U32: u32 = (-11i32) as u32;
const STD_ERROR_HANDLE_U32: u32 = (-12i32) as u32;
const INVALID_HANDLE_VALUE_U32: u32 = 0xFFFF_FFFF;

const HANDLE_STDIN: u32 = 0x0000_1001;
const HANDLE_STDOUT: u32 = 0x0000_1002;
const HANDLE_STDERR: u32 = 0x0000_1003;

const ERROR_INVALID_HANDLE: u32 = 6;
const ERROR_NOT_ENOUGH_MEMORY: u32 = 8;
const ERROR_INVALID_PARAMETER: u32 = 87;
const ERROR_MOD_NOT_FOUND: u32 = 126;
const ERROR_PROC_NOT_FOUND: u32 = 127;

const PAGE_READONLY: u32 = 0x02;
const PAGE_READWRITE: u32 = 0x04;
const PAGE_WRITECOPY: u32 = 0x08;
const PAGE_EXECUTE: u32 = 0x10;
const PAGE_EXECUTE_READ: u32 = 0x20;
const PAGE_EXECUTE_READWRITE: u32 = 0x40;

const MEM_RELEASE: u32 = 0x8000;
const MEM_DECOMMIT: u32 = 0x4000;
const HEAP_ZERO_MEMORY: u32 = 0x0000_0008;

const FILE_TYPE_CHAR: u32 = 0x0002;

/// Bản ghi một vùng `VirtualAlloc` đã cấp phát (để `VirtualFree(MEM_RELEASE)` giải phóng đủ trang).
#[derive(Clone, Copy)]
pub struct VallocRegion {
    pub base: u32,   // Địa chỉ ảo đầu trang
    pub pages: u32,  // Số trang đã cấp
    pub used: bool,  // Vùng đang được sử dụng
}

impl VallocRegion {
    pub const fn empty() -> Self {
        Self { base: 0, pages: 0, used: false }
    }
}

/// Bản ghi một block Heap (để `HeapFree` đánh dấu trống và tái sử dụng ở lần `HeapAlloc` sau).
#[derive(Clone, Copy)]
pub struct HeapBlock {
    pub ptr: u32,   // Địa chỉ block
    pub size: u32,  // Kích thước block (đã căn lề)
    pub used: bool, // Block đang được sử dụng hay trống
}

impl HeapBlock {
    pub const fn empty() -> Self {
        Self { ptr: 0, size: 0, used: false }
    }
}

/// Thông tin hộp thoại GUI được ứng dụng Win32 yêu cầu qua `MessageBoxA` / `MessageBoxW`.
#[derive(Clone, Copy)]
pub struct Win32MessageBoxRecord {
    pub title: FixedStr<96>,
    pub message: FixedStr<768>,
    pub icon: DialogIcon,
    pub buttons: DialogButtons,
}

impl Win32MessageBoxRecord {
    pub const fn empty() -> Self {
        Self {
            title: FixedStr::new(),
            message: FixedStr::new(),
            icon: DialogIcon::Info,
            buttons: DialogButtons::Ok,
        }
    }
}

/// Bản ghi tên `DLL!Function` cho một slot API chưa được cài đặt (`224..256`).
#[derive(Clone, Copy)]
pub struct MissingApiSlot {
    pub used: bool,
    pub label: FixedStr<80>,
}

impl MissingApiSlot {
    pub const fn empty() -> Self {
        Self {
            used: false,
            label: FixedStr::new(),
        }
    }
}

/// Ngữ cảnh runtime của tiến trình Win32 đang thực thi.
pub struct Win32RuntimeState {
    pub active: bool,
    pub pml4_phys: u64,
    pub image_base: u32,
    pub pid: u32,
    pub tid: u32,
    pub last_error: u32,
    pub heap_cursor: u32,
    pub valloc_cursor: u32,
    /// Bảng theo dõi các vùng `VirtualAlloc` đã cấp (tối đa 64 vùng).
    pub valloc_regions: [VallocRegion; 64],
    pub valloc_region_count: usize,
    /// Bảng theo dõi các block Heap (để tái sử dụng sau `HeapFree`).
    pub heap_blocks: [HeapBlock; 64],
    pub heap_block_count: usize,
    /// Bitmap 64 bit đánh dấu slot TLS đã cấp; `tls_values` lưu giá trị tương ứng.
    pub tls_bitmap: u64,
    pub tls_values: [u32; WIN32_TLS_SLOTS],
    pub console_buf: [u8; 768],
    pub console_len: usize,
    pub messagebox: Option<Win32MessageBoxRecord>,
    pub missing_slots: [MissingApiSlot; MAX_UNIMPLEMENTED_SLOTS],
    pub missing_count: usize,
    pub triggered_missing: Option<FixedStr<80>>,
}

impl Win32RuntimeState {
    pub const fn empty() -> Self {
        Self {
            active: false,
            pml4_phys: 0,
            image_base: 0,
            pid: 1,
            tid: 1,
            last_error: 0,
            heap_cursor: WIN32_HEAP_ARENA_START,
            valloc_cursor: WIN32_VALLOC_ARENA_START,
            valloc_regions: [VallocRegion::empty(); 64],
            valloc_region_count: 0,
            heap_blocks: [HeapBlock::empty(); 64],
            heap_block_count: 0,
            tls_bitmap: 0,
            tls_values: [0; WIN32_TLS_SLOTS],
            console_buf: [0; 768],
            console_len: 0,
            messagebox: None,
            missing_slots: [MissingApiSlot::empty(); MAX_UNIMPLEMENTED_SLOTS],
            missing_count: 0,
            triggered_missing: None,
        }
    }

    pub fn reset_for_process(&mut self, pml4_phys: u64, pid: u32, tid: u32) {
        self.active = true;
        self.pml4_phys = pml4_phys;
        self.image_base = 0;
        self.pid = pid;
        self.tid = tid;
        self.last_error = 0;
        self.heap_cursor = WIN32_HEAP_ARENA_START;
        self.valloc_cursor = WIN32_VALLOC_ARENA_START;
        self.valloc_regions = [VallocRegion::empty(); 64];
        self.valloc_region_count = 0;
        self.heap_blocks = [HeapBlock::empty(); 64];
        self.heap_block_count = 0;
        self.tls_bitmap = 0;
        self.tls_values = [0; WIN32_TLS_SLOTS];
        self.console_buf.fill(0);
        self.console_len = 0;
        self.messagebox = None;
        self.missing_slots = [MissingApiSlot::empty(); MAX_UNIMPLEMENTED_SLOTS];
        self.missing_count = 0;
        self.triggered_missing = None;
    }

    /// Đăng ký (hoặc tái sử dụng) một slot bẫy cho hàm `dll!sym_desc` chưa được cài đặt.
    pub fn register_unimplemented_import(&mut self, dll: &str, sym_desc: &str) -> Option<u16> {
        let mut formatted = FixedStr::<80>::new();
        let _ = write!(formatted, "{}!{}", dll, sym_desc);
        for i in 0..self.missing_count {
            if self.missing_slots[i].used && self.missing_slots[i].label.text() == formatted.text()
            {
                return Some(API_UNIMPLEMENTED_BASE + i as u16);
            }
        }
        if self.missing_count >= MAX_UNIMPLEMENTED_SLOTS {
            return None;
        }
        let idx = self.missing_count;
        self.missing_slots[idx] = MissingApiSlot {
            used: true,
            label: formatted,
        };
        self.missing_count += 1;
        Some(API_UNIMPLEMENTED_BASE + idx as u16)
    }

    fn append_console_bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            if b == b'\r' {
                continue;
            }
            if self.console_len < self.console_buf.len() {
                // Giữ UTF-8 hoặc ASCII in được
                if b == b'\n' || b == b'\t' || b >= 0x20 {
                    self.console_buf[self.console_len] = b;
                    self.console_len += 1;
                }
            }
        }
    }

    pub fn console_text(&self) -> &str {
        // Cắt an toàn theo ranh giới UTF-8 nếu có ký tự đa byte ở cuối
        let mut end = self.console_len;
        while end > 0 {
            if let Ok(s) = core::str::from_utf8(&self.console_buf[..end]) {
                return s.trim_end();
            }
            end -= 1;
        }
        ""
    }
}

pub static WIN32_STATE: Mutex<Win32RuntimeState> = Mutex::new(Win32RuntimeState::empty());

fn make_space(pml4_phys: u64) -> IsolatedPml4AddressSpace {
    let pml4_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(pml4_phys));
    IsolatedPml4AddressSpace::new(pml4_frame, phys_memory_offset())
}

/// Kiểm tra trang `page_base_virt` trong `PML4[0]` của tiến trình có cờ `USER_ACCESSIBLE` và `WRITABLE` không.
fn is_user_page_writable(pml4_phys: u64, page_base_virt: u64) -> bool {
    let Ok(vaddr) = VirtAddr::try_new(page_base_virt) else {
        return false;
    };
    if u16::from(vaddr.p4_index()) != 0 {
        return false;
    }
    let phys_off = phys_memory_offset();
    unsafe {
        let pml4 = &*((phys_off + pml4_phys).as_ptr::<PageTable>());
        let p4e = &pml4[0];
        if !p4e.flags().contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE) {
            return false;
        }
        let pdpt = &*((phys_off + p4e.addr().as_u64()).as_ptr::<PageTable>());
        let p3e = &pdpt[usize::from(vaddr.p3_index())];
        if !p3e.flags().contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE) {
            return false;
        }
        let pd = &*((phys_off + p3e.addr().as_u64()).as_ptr::<PageTable>());
        let p2e = &pd[usize::from(vaddr.p2_index())];
        if !p2e.flags().contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE) {
            return false;
        }
        let pt = &*((phys_off + p2e.addr().as_u64()).as_ptr::<PageTable>());
        let p1e = &pt[usize::from(vaddr.p1_index())];
        p1e.flags()
            .contains(PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::WRITABLE)
    }
}

fn read_user_u32(space: &IsolatedPml4AddressSpace, ptr: u32) -> Result<u32, &'static str> {
    if ptr < 0x10000 {
        return Err("bad user ptr");
    }
    let mut b = [0u8; 4];
    space.read_bytes(ptr as u64, &mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn write_user_u32(
    space: &mut IsolatedPml4AddressSpace,
    pml4_phys: u64,
    ptr: u32,
    val: u32,
) -> Result<(), &'static str> {
    if ptr < 0x10000 {
        return Err("bad user write ptr");
    }
    let p0 = (ptr as u64) & !0xFFFu64;
    let p1 = ((ptr as u64) + 3) & !0xFFFu64;
    if !is_user_page_writable(pml4_phys, p0) || !is_user_page_writable(pml4_phys, p1) {
        return Err("user target page is read-only");
    }
    space.write_bytes(ptr as u64, &val.to_le_bytes())
}

/// Ghi `val` vào buffer User khi hai trang bao quát đều co phe ghi (WRITABLE).
fn write_user_bytes(
    space: &mut IsolatedPml4AddressSpace,
    pml4_phys: u64,
    ptr: u32,
    val: &[u8],
) -> Result<(), &'static str> {
    if val.is_empty() {
        return Ok(());
    }
    if ptr < 0x10000 {
        return Err("bad user write ptr");
    }
    let p0 = (ptr as u64) & !0xFFFu64;
    let p1 = ((ptr as u64) + val.len() as u64 - 1) & !0xFFFu64;
    if !is_user_page_writable(pml4_phys, p0) || !is_user_page_writable(pml4_phys, p1) {
        return Err("user target page is read-only");
    }
    space.write_bytes(ptr as u64, val)
}

/// Đọc chuỗi ANSI / UTF-8 kết thúc bằng `\0` từ không gian User vào `out`.
fn read_user_ansi_str<const N: usize>(
    space: &IsolatedPml4AddressSpace,
    ptr: u32,
    out: &mut FixedStr<N>,
) -> bool {
    out.clear();
    if ptr == 0 {
        return true;
    }
    if ptr < 0x10000 {
        return false;
    }
    let mut raw = [0u8; 768];
    let limit = raw.len().min(N);
    let mut len = 0usize;
    while len < limit {
        let mut ch = [0u8; 1];
        if space.read_bytes(ptr as u64 + len as u64, &mut ch).is_err() {
            return false;
        }
        if ch[0] == 0 {
            break;
        }
        raw[len] = ch[0];
        len += 1;
    }
    if let Ok(utf8) = core::str::from_utf8(&raw[..len]) {
        out.set(utf8);
    } else {
        // Fallback Latin-1 / CP1252 cơ bản sang UTF-8 an toàn
        for &b in &raw[..len] {
            let _ = out.write_char(b as char);
        }
    }
    true
}

/// Đọc chuỗi UTF-16LE kết thúc bằng `0x0000` từ không gian User vào `out` (UTF-8).
fn read_user_wide_str<const N: usize>(
    space: &IsolatedPml4AddressSpace,
    ptr: u32,
    out: &mut FixedStr<N>,
) -> bool {
    out.clear();
    if ptr == 0 {
        return true;
    }
    if ptr < 0x10000 {
        return false;
    }
    let mut units = [0u16; 384];
    let mut count = 0usize;
    while count < units.len() {
        let mut b = [0u8; 2];
        if space
            .read_bytes(ptr as u64 + (count * 2) as u64, &mut b)
            .is_err()
        {
            return false;
        }
        let u = u16::from_le_bytes(b);
        if u == 0 {
            break;
        }
        units[count] = u;
        count += 1;
    }
    for decoded in core::char::decode_utf16(units[..count].iter().copied()) {
        let ch = decoded.unwrap_or('\u{FFFD}');
        if out.write_char(ch).is_err() {
            break;
        }
    }
    true
}

fn sync_last_error_to_teb(state: &mut Win32RuntimeState, err: u32) {
    state.last_error = err;
    let mut space = make_space(state.pml4_phys);
    let _ = space.write_bytes(WIN32_TEB_PAGE_VIRT + 0x34, &err.to_le_bytes());
}

fn read_last_error_from_teb(state: &mut Win32RuntimeState) -> u32 {
    let space = make_space(state.pml4_phys);
    let mut b = [0u8; 4];
    if space.read_bytes(WIN32_TEB_PAGE_VIRT + 0x34, &mut b).is_ok() {
        let v = u32::from_le_bytes(b);
        state.last_error = v;
        v
    } else {
        state.last_error
    }
}

/// Ghi giá trị TLS vào bảng trạng thái đồng bộ vào trang TEB tại
/// `WIN32_TEB_PAGE_VIRT + WIN32_TLS_OFFSET + index * 4` (`fs:[0x0E10 + idx*4]`).
fn write_tls_value(state: &mut Win32RuntimeState, index: usize, value: u32) {
    state.tls_values[index] = value;
    let mut space = make_space(state.pml4_phys);
    let _ = space.write_bytes(
        WIN32_TEB_PAGE_VIRT + WIN32_TLS_OFFSET as u64 + (index as u64) * 4,
        &value.to_le_bytes(),
    );
}

/// Tìm index block Heap theo con trỏ `ptr` (không đánh dấu, không thay đổi bảng).
fn find_heap_block(state: &Win32RuntimeState, ptr: u32) -> Option<usize> {
    (0..state.heap_block_count).find(|&i| {
        state.heap_blocks[i].used && state.heap_blocks[i].ptr == ptr
    })
}

/// Cấp phát một block Heap mới ở vùng arena (linear), map trang và ghi vào bảng.
fn alloc_heap_block_linear(
    state: &mut Win32RuntimeState,
    pml4_phys: u64,
    alloc_len: u32,
    zero: bool,
    space: &mut IsolatedPml4AddressSpace,
) -> u32 {
    let ptr = state.heap_cursor;
    let Some(end) = ptr.checked_add(alloc_len) else {
        return 0;
    };
    if end > WIN32_HEAP_ARENA_END {
        return 0;
    }
    let first_page = ptr & !0xFFF;
    let last_page = (end - 1) & !0xFFF;
    let pml4_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(pml4_phys));
    let phys_off = phys_memory_offset();
    let mut allocator = FRAME_ALLOCATOR.lock();
    let mut p = first_page;
    while p <= last_page {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(p as u64));
        if unsafe {
            ensure_user_page_in_pml4(
                pml4_frame,
                phys_off,
                page,
                true,
                false,
                &mut *allocator,
            )
        }
        .is_err()
        {
            drop(allocator);
            return 0;
        }
        p += 4096;
    }
    drop(allocator);
    if zero {
        let zeros = [0u8; 64];
        let mut off = 0u32;
        while off < alloc_len {
            let take = ((alloc_len - off) as usize).min(zeros.len());
            let _ = space.write_bytes((ptr + off) as u64, &zeros[..take]);
            off += take as u32;
        }
    }
    // Ghi vào bảng block (tái sử dụng slot trống hoặc thêm mới).
    if let Some(i) = (0..state.heap_block_count).find(|&i| !state.heap_blocks[i].used) {
        state.heap_blocks[i] = HeapBlock {
            ptr,
            size: alloc_len,
            used: true,
        };
    } else if state.heap_block_count < 64 {
        state.heap_blocks[state.heap_block_count] = HeapBlock {
            ptr,
            size: alloc_len,
            used: true,
        };
        state.heap_block_count += 1;
    }
    state.heap_cursor = end;
    ptr
}

fn decode_messagebox_style(u_type: u32) -> (DialogIcon, DialogButtons, u32) {
    // Win32 MessageBox button masks (bits 0..3) & return IDs: IDOK=1, IDYES=6
    let (buttons, ret_id) = match u_type & 0x0F {
        0x01 => (DialogButtons::OkCancel, 1),    // MB_OKCANCEL -> IDOK
        0x03 => (DialogButtons::YesNoCancel, 6), // MB_YESNOCANCEL -> IDYES
        0x04 => (DialogButtons::YesNo, 6),       // MB_YESNO -> IDYES
        _ => (DialogButtons::Ok, 1),             // MB_OK -> IDOK
    };
    // Win32 MessageBox icon masks (bits 4..7)
    let icon = match u_type & 0xF0 {
        0x10 => DialogIcon::Error,    // MB_ICONHAND / MB_ICONERROR
        0x20 => DialogIcon::Question, // MB_ICONQUESTION
        0x30 => DialogIcon::Warning,  // MB_ICONEXCLAMATION / MB_ICONWARNING
        0x40 => DialogIcon::Info,     // MB_ICONASTERISK / MB_ICONINFORMATION
        _ => DialogIcon::Info,
    };
    (icon, buttons, ret_id)
}

fn unmap_and_free_user_range(pml4_phys: u64, base_addr: u32, size_bytes: u32) -> usize {
    let start = (base_addr as u64) & !0xFFFu64;
    let pages = (((size_bytes.max(4096) as u64) + 4095) / 4096).min(1024);
    let phys_off = phys_memory_offset();
    let mut freed = 0usize;
    let mut allocator = FRAME_ALLOCATOR.lock();

    for p in 0..pages {
        let addr = start + p * 4096;
        let Ok(vaddr) = VirtAddr::try_new(addr) else {
            break;
        };
        if u16::from(vaddr.p4_index()) != 0 {
            break;
        }
        unsafe {
            let pml4 = &mut *((phys_off + pml4_phys).as_mut_ptr::<PageTable>());
            let p4e = &pml4[0];
            if !p4e.flags().contains(PageTableFlags::PRESENT) {
                break;
            }
            let pdpt = &mut *((phys_off + p4e.addr().as_u64()).as_mut_ptr::<PageTable>());
            let p3e = &pdpt[usize::from(vaddr.p3_index())];
            if !p3e.flags().contains(PageTableFlags::PRESENT) {
                continue;
            }
            let pd = &mut *((phys_off + p3e.addr().as_u64()).as_mut_ptr::<PageTable>());
            let p2e = &pd[usize::from(vaddr.p2_index())];
            if !p2e.flags().contains(PageTableFlags::PRESENT) {
                continue;
            }
            let pt = &mut *((phys_off + p2e.addr().as_u64()).as_mut_ptr::<PageTable>());
            let p1e = &mut pt[usize::from(vaddr.p1_index())];
            if p1e.flags().contains(PageTableFlags::PRESENT | USER_OWNED_FRAME) {
                let frame = PhysFrame::containing_address(p1e.addr());
                p1e.set_unused();
                allocator.free(frame);
                x86_64::instructions::tlb::flush(vaddr);
                freed += 1;
            }
        }
    }
    freed
}

/// Điều phối lời gọi Win32 API từ Ring 3 32-bit (`int 0x80`, `EAX = 0x5732_0000 | api_id`, `EDX = args_ptr`).
pub fn dispatch_int80(api_id: u16, args_ptr: u32, _caller_eip: u32, _caller_esp: u32) -> u32 {
    // 1. Các hàm kết thúc tiến trình (noreturn — giải phóng khoá WIN32_STATE trước khi terminate!)
    if api_id == API_KERNEL32_EXIT_PROCESS || api_id == API_MSVCRT_EXIT {
        let exit_code = {
            let state = WIN32_STATE.lock();
            if state.active && state.pml4_phys != 0 {
                let space = make_space(state.pml4_phys);
                read_user_u32(&space, args_ptr).unwrap_or(0)
            } else {
                0
            }
        };
        terminate_current_process(ProcessExitReason::Win32Exit(exit_code));
    }

    // 2. Bẫy chẩn đoán API chưa cài đặt (slot 224..256)
    if api_id >= API_UNIMPLEMENTED_BASE {
        let idx = (api_id - API_UNIMPLEMENTED_BASE) as usize;
        {
            let mut state = WIN32_STATE.lock();
            if idx < state.missing_count && state.missing_slots[idx].used {
                let label = state.missing_slots[idx].label;
                state.triggered_missing = Some(label);
            } else {
                let mut unknown = FixedStr::<80>::new();
                unknown.set("UnknownDLL!UnknownFunction");
                state.triggered_missing = Some(unknown);
            }
        }
        crate::log_warn!("Win32: ứng dụng gọi API chưa được hỗ trợ");
        terminate_current_process(ProcessExitReason::Win32MissingApi);
    }

    // 3. Các hàm API trả kết quả 32-bit trong EAX
    let mut state = WIN32_STATE.lock();
    if !state.active || state.pml4_phys == 0 {
        return 0;
    }
    let pml4_phys = state.pml4_phys;
    let mut space = make_space(pml4_phys);

    let arg = |index: u32| -> Result<u32, &'static str> {
        read_user_u32(&space, args_ptr.wrapping_add(index * 4))
    };

    match api_id {
        API_KERNEL32_GET_STD_HANDLE => {
            let Ok(kind) = arg(0) else {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return INVALID_HANDLE_VALUE_U32;
            };
            match kind {
                STD_INPUT_HANDLE_U32 => HANDLE_STDIN,
                STD_OUTPUT_HANDLE_U32 => HANDLE_STDOUT,
                STD_ERROR_HANDLE_U32 => HANDLE_STDERR,
                _ => {
                    sync_last_error_to_teb(&mut state, ERROR_INVALID_HANDLE);
                    INVALID_HANDLE_VALUE_U32
                }
            }
        }

        API_KERNEL32_WRITE_FILE | API_KERNEL32_WRITE_CONSOLE_A => {
            let (Ok(handle), Ok(buf_ptr), Ok(len), Ok(written_ptr)) =
                (arg(0), arg(1), arg(2), arg(3))
            else {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            };
            if handle != HANDLE_STDOUT && handle != HANDLE_STDERR {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_HANDLE);
                return 0;
            }
            let capped = (len as usize).min(4096);
            let mut chunk = [0u8; 128];
            let mut done = 0usize;
            while done < capped {
                let take = (capped - done).min(chunk.len());
                if space
                    .read_bytes(buf_ptr as u64 + done as u64, &mut chunk[..take])
                    .is_err()
                {
                    sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                    return 0;
                }
                state.append_console_bytes(&chunk[..take]);
                done += take;
            }
            if written_ptr != 0 {
                if write_user_u32(&mut space, pml4_phys, written_ptr, len).is_err() {
                    sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                    return 0;
                }
            }
            1
        }

        API_KERNEL32_WRITE_CONSOLE_W => {
            let (Ok(handle), Ok(buf_ptr), Ok(chars_len), Ok(written_ptr)) =
                (arg(0), arg(1), arg(2), arg(3))
            else {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            };
            if handle != HANDLE_STDOUT && handle != HANDLE_STDERR {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_HANDLE);
                return 0;
            }
            let capped = (chars_len as usize).min(384);
            for i in 0..capped {
                let mut b = [0u8; 2];
                if space
                    .read_bytes(buf_ptr as u64 + (i * 2) as u64, &mut b)
                    .is_err()
                {
                    sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                    return 0;
                }
                if let Some(ch) = char::from_u32(u16::from_le_bytes(b) as u32) {
                    let mut u8b = [0u8; 4];
                    state.append_console_bytes(ch.encode_utf8(&mut u8b).as_bytes());
                }
            }
            if written_ptr != 0 {
                let _ = write_user_u32(&mut space, pml4_phys, written_ptr, chars_len);
            }
            1
        }

        API_KERNEL32_GET_LAST_ERROR => read_last_error_from_teb(&mut state),

        API_KERNEL32_SET_LAST_ERROR => {
            if let Ok(err) = arg(0) {
                sync_last_error_to_teb(&mut state, err);
            }
            0
        }

        API_KERNEL32_GET_COMMAND_LINE_A => WIN32_CMDLINE_A_VIRT,
        API_KERNEL32_GET_COMMAND_LINE_W => WIN32_CMDLINE_W_VIRT,

        API_KERNEL32_GET_MODULE_HANDLE_A | API_KERNEL32_GET_MODULE_HANDLE_W => {
            let Ok(name_ptr) = arg(0) else {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            };
            if name_ptr == 0 {
                return state.image_base;
            }
            let mut mod_name = FixedStr::<96>::new();
            let ok = if api_id == API_KERNEL32_GET_MODULE_HANDLE_W {
                read_user_wide_str(&space, name_ptr, &mut mod_name)
            } else {
                read_user_ansi_str(&space, name_ptr, &mut mod_name)
            };
            if !ok {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            }
            let s = mod_name.text();
            if ascii_eq_ignore_case(s, "kernel32.dll")
                || ascii_eq_ignore_case(s, "kernel32")
                || ascii_eq_ignore_case(s, "kernelbase.dll")
            {
                HMOD_KERNEL32
            } else if ascii_eq_ignore_case(s, "user32.dll") || ascii_eq_ignore_case(s, "user32") {
                HMOD_USER32
            } else if ascii_eq_ignore_case(s, "msvcrt.dll") || ascii_eq_ignore_case(s, "msvcrt") {
                HMOD_MSVCRT
            } else {
                sync_last_error_to_teb(&mut state, ERROR_MOD_NOT_FOUND);
                0
            }
        }

        API_KERNEL32_VIRTUAL_ALLOC => {
            let (Ok(req_addr), Ok(size), Ok(_alloc_type), Ok(protect)) =
                (arg(0), arg(1), arg(2), arg(3))
            else {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            };
            if size == 0 || size > 64 * 1024 * 1024 {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            }
            let aligned_size = ((size + 4095) & !4095).max(4096);
            let pages = aligned_size / 4096;
            let base = if req_addr != 0
                && (req_addr & 0xFFF) == 0
                && req_addr >= WIN32_VALLOC_ARENA_START
                && req_addr.saturating_add(aligned_size) <= WIN32_VALLOC_ARENA_END
            {
                req_addr
            } else {
                let b = state.valloc_cursor;
                let Some(next) = b.checked_add(aligned_size) else {
                    sync_last_error_to_teb(&mut state, ERROR_NOT_ENOUGH_MEMORY);
                    return 0;
                };
                if next > WIN32_VALLOC_ARENA_END {
                    sync_last_error_to_teb(&mut state, ERROR_NOT_ENOUGH_MEMORY);
                    return 0;
                }
                state.valloc_cursor = next;
                b
            };

            // Tìm (hoặc tạo) một vùng VirtualAlloc theo dõi để VirtualFree giải phóng đủ trang.
            let region_idx = state
                .valloc_regions
                .iter_mut()
                .position(|r| !r.used)
                .unwrap_or(state.valloc_region_count);
            if region_idx == state.valloc_region_count {
                if state.valloc_region_count >= 64 {
                    sync_last_error_to_teb(&mut state, ERROR_NOT_ENOUGH_MEMORY);
                    return 0;
                }
                state.valloc_region_count += 1;
            }

            let writable = (protect
                & (PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE))
                != 0
                || protect == 0;
            let executable =
                (protect & (PAGE_EXECUTE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE)) != 0;

            let pml4_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(pml4_phys));
            let phys_off = phys_memory_offset();
            let mut allocator = FRAME_ALLOCATOR.lock();
            let mut mapped = 0u32;
            for p in 0..pages {
                let page =
                    Page::<Size4KiB>::containing_address(VirtAddr::new((base + p * 4096) as u64));
                if unsafe {
                    ensure_user_page_in_pml4(
                        pml4_frame,
                        phys_off,
                        page,
                        writable && protect != PAGE_READONLY,
                        executable,
                        &mut *allocator,
                    )
                }
                .is_err()
                {
                    // Hoàn tác: unmap & giải phóng các trang đã map trong lời gọi này.
                    drop(allocator);
                    if mapped > 0 {
                        unmap_and_free_user_range(pml4_phys, base, mapped * 4096);
                    }
                    sync_last_error_to_teb(&mut state, ERROR_NOT_ENOUGH_MEMORY);
                    return 0;
                }
                mapped += 1;
            }
            drop(allocator);

            state.valloc_regions[region_idx] = VallocRegion {
                base,
                pages,
                used: true,
            };
            base
        }

        API_KERNEL32_VIRTUAL_FREE => {
            let (Ok(addr), Ok(size), Ok(free_type)) = (arg(0), arg(1), arg(2)) else {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            };
            if addr < WIN32_VALLOC_ARENA_START
                || addr >= WIN32_VALLOC_ARENA_END
                || (free_type != MEM_RELEASE && free_type != MEM_DECOMMIT)
            {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            }
            if free_type == MEM_RELEASE && size != 0 {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            }
            if free_type == MEM_RELEASE {
                // Tra đúng bản ghi theo `addr`, unmap & giải phóng ĐỦ toàn bộ số trang đã cấp.
                if let Some(idx) = state
                    .valloc_regions
                    .iter_mut()
                    .position(|r| r.used && r.base == addr)
                {
                    let region = state.valloc_regions[idx];
                    unmap_and_free_user_range(pml4_phys, region.base, region.pages * 4096);
                    state.valloc_regions[idx] = VallocRegion::empty();
                }
            }
            1
        }

        API_KERNEL32_GET_PROCESS_HEAP => WIN32_PROCESS_HEAP_HANDLE,

        API_KERNEL32_HEAP_ALLOC => {
            let (Ok(_heap), Ok(flags), Ok(bytes)) = (arg(0), arg(1), arg(2)) else {
                return 0;
            };
            let alloc_len = ((bytes.max(1) + 15) & !15).min(16 * 1024 * 1024);
            let zero = (flags & HEAP_ZERO_MEMORY) != 0;
            // Tái sử dụng block trống đã giải phóng trước đó (first-fit).
            if let Some(i) = (0..state.heap_block_count).find(|&i| {
                !state.heap_blocks[i].used && state.heap_blocks[i].size >= alloc_len
            }) {
                state.heap_blocks[i].used = true;
                if zero {
                    let ptr = state.heap_blocks[i].ptr;
                    let zeros = [0u8; 64];
                    let mut off = 0u32;
                    while off < alloc_len {
                        let take = ((alloc_len - off) as usize).min(zeros.len());
                        let _ = space.write_bytes((ptr + off) as u64, &zeros[..take]);
                        off += take as u32;
                    }
                }
                return state.heap_blocks[i].ptr;
            }
            alloc_heap_block_linear(&mut *state, pml4_phys, alloc_len, zero, &mut space)
        }

        API_KERNEL32_HEAP_FREE => {
            let (Ok(_heap), Ok(_flags), Ok(ptr)) = (arg(0), arg(1), arg(2)) else {
                return 0;
            };
            if let Some(i) = find_heap_block(&*state, ptr) {
                state.heap_blocks[i].used = false;
            }
            1
        }

        API_KERNEL32_HEAP_REALLOC => {
            let (Ok(_heap), Ok(_flags), Ok(ptr), Ok(new_size)) =
                (arg(0), arg(1), arg(2), arg(3))
            else {
                return 0;
            };
            let new_size = new_size.max(1);
            let zero = (_flags & HEAP_ZERO_MEMORY) != 0;
            let Some(idx) = find_heap_block(&*state, ptr) else {
                return 0;
            };
            let old_size = state.heap_blocks[idx].size;
            if new_size <= old_size {
                state.heap_blocks[idx].size = new_size;
                return ptr;
            }
            // Cấp block mới, sao chép dữ liệu cũ, giải phóng block cũ.
            let new_ptr =
                alloc_heap_block_linear(&mut *state, pml4_phys, new_size, zero, &mut space);
            if new_ptr == 0 {
                return 0;
            }
            let copy_len = old_size.min(new_size);
            let mut off = 0u32;
            while off < copy_len {
                let mut chunk = [0u8; 64];
                if space
                    .read_bytes((ptr + off) as u64, &mut chunk[..(copy_len - off).min(64) as usize])
                    .is_err()
                {
                    return 0;
                }
                let take = ((copy_len - off) as usize).min(64);
                let _ = space.write_bytes((new_ptr + off) as u64, &chunk[..take]);
                off += take as u32;
            }
            state.heap_blocks[idx].used = false;
            new_ptr
        }

        API_KERNEL32_HEAP_SIZE => {
            let (Ok(_heap), Ok(_flags), Ok(ptr)) = (arg(0), arg(1), arg(2)) else {
                return 0;
            };
            find_heap_block(&*state, ptr)
                .map(|i| state.heap_blocks[i].size)
                .unwrap_or(0)
        }

        API_KERNEL32_GET_CURRENT_PROCESS_ID => state.pid,
        API_KERNEL32_GET_CURRENT_THREAD_ID => state.tid,
        API_KERNEL32_GET_CURRENT_PROCESS => 0xFFFF_FFFF,
        API_KERNEL32_GET_VERSION => 0x1DB1_0106, // Windows 7 SP1 (6.1 build 7601)
        API_KERNEL32_GET_TICK_COUNT => (crate::timer::ticks() * 10) as u32,
        API_KERNEL32_SLEEP => 0,
        API_KERNEL32_IS_DEBUGGER_PRESENT => 0,

        API_KERNEL32_OUTPUT_DEBUG_STRING_A => {
            if let Ok(str_ptr) = arg(0) {
                let mut dbg = FixedStr::<256>::new();
                let _ = read_user_ansi_str(&space, str_ptr, &mut dbg);
            }
            0
        }

        API_KERNEL32_CLOSE_HANDLE | API_KERNEL32_FLUSH_FILE_BUFFERS => 1,
        API_KERNEL32_GET_FILE_TYPE => FILE_TYPE_CHAR,

        // --- Nạp động DLL / GetProcAddress ---
        API_KERNEL32_LOAD_LIBRARY_A | API_KERNEL32_LOAD_LIBRARY_W => {
            let Ok(dll_ptr) = arg(0) else {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            };
            if dll_ptr == 0 {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            };
            let mut dll_name = FixedStr::<96>::new();
            let ok = if api_id == API_KERNEL32_LOAD_LIBRARY_W {
                read_user_wide_str(&space, dll_ptr, &mut dll_name)
            } else {
                read_user_ansi_str(&space, dll_ptr, &mut dll_name)
            };
            if !ok {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            };
            let s = dll_name.text();
            if ascii_eq_ignore_case(s, "kernel32.dll") || ascii_eq_ignore_case(s, "kernel32")
            {
                HMOD_KERNEL32
            } else if ascii_eq_ignore_case(s, "user32.dll") || ascii_eq_ignore_case(s, "user32") {
                HMOD_USER32
            } else if ascii_eq_ignore_case(s, "msvcrt.dll") || ascii_eq_ignore_case(s, "msvcrt")
                || ascii_eq_ignore_case(s, "ucrtbase.dll")
            {
                HMOD_MSVCRT
            } else if ascii_eq_ignore_case(s, "ntdll.dll") {
                HMOD_NTDLL
            } else {
                sync_last_error_to_teb(&mut state, ERROR_MOD_NOT_FOUND);
                0
            }
        }

        API_KERNEL32_FREE_LIBRARY => {
            let _ = arg(0);
            1
        }

        API_KERNEL32_GET_PROC_ADDRESS => {
            let (Ok(h_module), Ok(proc_ptr)) = (arg(0), arg(1)) else {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            };
            // Nếu proc_ptr < 0x10000 thì coi như ordinal (Windows dùng HIGHWORD=0) -> không hỗ trợ.
            if proc_ptr < 0x10000 {
                sync_last_error_to_teb(&mut state, ERROR_PROC_NOT_FOUND);
                return 0;
            }
            let mut proc_name = FixedStr::<96>::new();
            if !read_user_ansi_str(&space, proc_ptr, &mut proc_name) || proc_name.is_empty() {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            }
            let s = proc_name.text();
            // Map pseudo-HMODULE sang tên DLL rồi tra thống nhất qua lookup_supported_win32_api,
            // hỗ trợ toàn bộ hàm đã cài đặt (GetTickCount, VirtualAlloc, ExitProcess...).
            let dll_name = match h_module {
                HMOD_KERNEL32 => "kernel32.dll",
                HMOD_USER32 => "user32.dll",
                HMOD_MSVCRT => "msvcrt.dll",
                HMOD_NTDLL => "ntdll.dll",
                _ => {
                    sync_last_error_to_teb(&mut state, ERROR_MOD_NOT_FOUND);
                    return 0;
                }
            };
            match lookup_supported_win32_api(
                dll_name,
                ImportSymbol::Name { hint: 0, name: s },
            ) {
                Some(api_id) => thunk_slot_virt(api_id),
                None => {
                    sync_last_error_to_teb(&mut state, ERROR_PROC_NOT_FOUND);
                    0
                }
            }
        }

        // --- Thread Local Storage (TLS) ---
        API_KERNEL32_TLS_ALLOC => {
            for i in 0..WIN32_TLS_SLOTS {
                if state.tls_bitmap & (1u64 << i as u64) == 0 {
                    state.tls_bitmap |= 1u64 << i as u64;
                    state.tls_values[i] = 0;
                    write_tls_value(&mut *state, i, 0);
                    return i as u32;
                }
            }
            sync_last_error_to_teb(&mut state, ERROR_NOT_ENOUGH_MEMORY);
            TLS_OUT_OF_INDEXES
        }

        API_KERNEL32_TLS_FREE => {
            let (Ok(idx),) = (arg(0),) else {
                return 0;
            };
            let idx = idx as usize;
            if idx < WIN32_TLS_SLOTS && state.tls_bitmap & (1u64 << idx as u64) != 0 {
                state.tls_bitmap &= !(1u64 << idx as u64);
                state.tls_values[idx] = 0;
                write_tls_value(&mut *state, idx, 0);
            }
            1
        }

        API_KERNEL32_TLS_GET_VALUE => {
            let (Ok(idx),) = (arg(0),) else {
                return 0;
            };
            let idx = idx as usize;
            if idx < WIN32_TLS_SLOTS && state.tls_bitmap & (1u64 << idx as u64) != 0 {
                state.tls_values[idx]
            } else {
                0
            }
        }

        API_KERNEL32_TLS_SET_VALUE => {
            let (Ok(idx), Ok(value)) = (arg(0), arg(1)) else {
                return 0;
            };
            let idx = idx as usize;
            if idx < WIN32_TLS_SLOTS && state.tls_bitmap & (1u64 << idx as u64) != 0 {
                write_tls_value(&mut *state, idx, value);
                1
            } else {
                0
            }
        }

        // --- CRT startup tối thiểu (single-threaded an toàn) ---
        API_KERNEL32_GET_STARTUP_INFO_A | API_KERNEL32_GET_STARTUP_INFO_W => {
            let (Ok(lp_startup_info),) = (arg(0),) else {
                return 0;
            };
            if lp_startup_info == 0 {
                return 0;
            }
            // STARTUPINFOA cb = 0x44 (68), STARTUPINFOW cb = 0x68 (104). Ghi cb đầu struct.
            let cb = if api_id == API_KERNEL32_GET_STARTUP_INFO_W { 0x68 } else { 0x44 };
            if write_user_u32(&mut space, pml4_phys, lp_startup_info, cb).is_err() {
                return 0;
            }
            0
        }

        API_KERNEL32_GET_SYSTEM_TIME_AS_FILE_TIME => {
            let (Ok(lp_file_time),) = (arg(0),) else {
                return 0;
            };
            if lp_file_time == 0 {
                return 0;
            }
            // FILETIME: 2 u32 (dwLowDateTime, dwHighDateTime). Trả thời gian giả định bộ팅.
            let ticks = crate::timer::ticks();
            let low = (ticks * 10) as u32;
            let mut buf = [0u8; 8];
            buf[0..4].copy_from_slice(&low.to_le_bytes());
            buf[4..8].copy_from_slice(&0u32.to_le_bytes());
            if write_user_bytes(&mut space, pml4_phys, lp_file_time, &buf).is_err() {
                return 0;
            }
            0
        }

        API_KERNEL32_QUERY_PERFORMANCE_COUNTER => {
            let (Ok(lp_perf_count),) = (arg(0),) else {
                return 0;
            };
            if lp_perf_count == 0 {
                return 0;
            }
            // 1000 Hz (ticks * 10, khop voi QueryPerformanceFrequency = 1000).
            let value = (crate::timer::ticks() * 10) as u64;
            let mut buf = [0u8; 8];
            buf[0..8].copy_from_slice(&value.to_le_bytes());
            if write_user_bytes(&mut space, pml4_phys, lp_perf_count, &buf).is_err() {
                return 0;
            }
            1
        }

        API_KERNEL32_QUERY_PERFORMANCE_FREQUENCY => {
            let (Ok(lp_frequency),) = (arg(0),) else {
                return 0;
            };
            if lp_frequency == 0 {
                return 0;
            }
            // 1000 Hz, khop voi QueryPerformanceCounter (ticks * 10 o 100 Hz PIT).
            let value: u64 = 1000;
            let mut buf = [0u8; 8];
            buf[0..8].copy_from_slice(&value.to_le_bytes());
            if write_user_bytes(&mut space, pml4_phys, lp_frequency, &buf).is_err() {
                return 0;
            }
            1
        }

        API_KERNEL32_INITIALIZE_CRITICAL_SECTION | API_KERNEL32_ENTER_CRITICAL_SECTION
        | API_KERNEL32_LEAVE_CRITICAL_SECTION | API_KERNEL32_DELETE_CRITICAL_SECTION => {
            // No-op an toàn cho tiến trình 1 luồng.
            0
        }

        API_KERNEL32_ENCODE_POINTER | API_KERNEL32_DECODE_POINTER => {
            let (Ok(ptr),) = (arg(0),) else {
                return 0;
            };
            // Mã hóa giả định: định danh (không hoán thảo) trong môi trường đơn luồng.
            ptr
        }

        API_USER32_MESSAGE_BOX_A | API_USER32_MESSAGE_BOX_W => {
            let (Ok(_hwnd), Ok(text_ptr), Ok(caption_ptr), Ok(u_type)) =
                (arg(0), arg(1), arg(2), arg(3))
            else {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            };
            let mut rec = Win32MessageBoxRecord::empty();
            let ok_text = if api_id == API_USER32_MESSAGE_BOX_W {
                read_user_wide_str(&space, text_ptr, &mut rec.message)
            } else {
                read_user_ansi_str(&space, text_ptr, &mut rec.message)
            };
            let ok_cap = if caption_ptr == 0 {
                rec.title.set("Win32");
                true
            } else if api_id == API_USER32_MESSAGE_BOX_W {
                read_user_wide_str(&space, caption_ptr, &mut rec.title)
            } else {
                read_user_ansi_str(&space, caption_ptr, &mut rec.title)
            };
            if !ok_text || !ok_cap {
                sync_last_error_to_teb(&mut state, ERROR_INVALID_PARAMETER);
                return 0;
            }
            if rec.title.is_empty() {
                rec.title.set("Win32");
            }
            let (icon, buttons, ret_id) = decode_messagebox_style(u_type);
            rec.icon = icon;
            rec.buttons = buttons;
            state.messagebox = Some(rec);
            ret_id
        }

        API_MSVCRT_PUTS => {
            let Ok(str_ptr) = arg(0) else {
                return 0xFFFF_FFFF;
            };
            let mut line = FixedStr::<512>::new();
            if !read_user_ansi_str(&space, str_ptr, &mut line) {
                return 0xFFFF_FFFF;
            }
            state.append_console_bytes(line.text().as_bytes());
            state.append_console_bytes(b"\n");
            0
        }

        _ => 0,
    }
}
