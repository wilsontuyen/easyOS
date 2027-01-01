//! Bố cục trang `TEB/PEB` (`0x7FFD_0000`, thanh ghi `FS = 0x43`) và trang
//! **Synthetic User-Space DLL Thunk** (`0x7FFE_0000`, quyền `R + X`) cho tiến trình Win32 (`PE32`).

use crate::gdt::WIN32_TEB_BASE;
use crate::pe_loader::{ascii_eq_ignore_case, ImportSymbol};

/// Tiền tố nhận diện lời gọi Win32 API qua cổng `int 0x80` (`EAX = 0x5732_0000 | api_id`).
pub const WIN32_INT80_MAGIC: u32 = 0x5732_0000;

/// Địa chỉ ảo trang `TEB + PEB + CommandLine` (4 KiB, `RW + NX`) trong `PML4[0]`.
pub const WIN32_TEB_PAGE_VIRT: u64 = WIN32_TEB_BASE as u64;
/// Offset của `PEB` bên trong trang `WIN32_TEB_PAGE_VIRT` (`0x7FFD_0800`).
pub const WIN32_PEB_OFFSET: usize = 0x0800;
pub const WIN32_PEB_VIRT: u32 = WIN32_TEB_BASE + WIN32_PEB_OFFSET as u32;
/// Offset chuỗi CommandLine ANSI (`GetCommandLineA`) bên trong trang `TEB/PEB` (`0x7FFD_0A00`).
pub const WIN32_CMDLINE_A_OFFSET: usize = 0x0A00;
pub const WIN32_CMDLINE_A_VIRT: u32 = WIN32_TEB_BASE + WIN32_CMDLINE_A_OFFSET as u32;
/// Offset chuỗi CommandLine UTF-16LE (`GetCommandLineW`) bên trong trang `TEB/PEB` (`0x7FFD_0B00`).
pub const WIN32_CMDLINE_W_OFFSET: usize = 0x0B00;
pub const WIN32_CMDLINE_W_VIRT: u32 = WIN32_TEB_BASE + WIN32_CMDLINE_W_OFFSET as u32;

/// Địa chỉ ảo trang **Synthetic DLL Thunk** (4 KiB, `R + X`, tối đa 256 stub × 16 byte).
pub const WIN32_THUNK_PAGE_VIRT: u64 = 0x0000_0000_7FFE_0000;
pub const THUNK_SLOT_SIZE: usize = 16;

/// Vùng ngăn xếp User 32-bit mặc định (`64 KiB`, `0x0080_0000 .. 0x0081_0000`, `RW + NX`).
pub const WIN32_USER_STACK_BASE: u64 = 0x0000_0000_0080_0000;
pub const WIN32_USER_STACK_SIZE: usize = 64 * 1024;

/// Vùng Heap mặc định của tiến trình (`GetProcessHeap` / `HeapAlloc`): `0x1800_0000 .. 0x2000_0000`.
pub const WIN32_PROCESS_HEAP_HANDLE: u32 = 0x1800_0000;
pub const WIN32_HEAP_ARENA_START: u32 = 0x1800_1000;
pub const WIN32_HEAP_ARENA_END: u32 = 0x2000_0000;

/// Vùng cấp phát trang ảo động (`VirtualAlloc` / `VirtualFree`): `0x2000_0000 .. 0x6000_0000`.
pub const WIN32_VALLOC_ARENA_START: u32 = 0x2000_0000;
pub const WIN32_VALLOC_ARENA_END: u32 = 0x6000_0000;

/// Pseudo-HMODULE cố định cho các DLL hệ thống giả lập.
pub const HMOD_KERNEL32: u32 = 0x7700_0000;
pub const HMOD_USER32: u32 = 0x7710_0000;
pub const HMOD_MSVCRT: u32 = 0x7720_0000;
pub const HMOD_NTDLL: u32 = 0x7730_0000;

/// Offset bảng TLS (Thread Local Storage) trong trang TEB (`fs:[0x0E10 + index*4]`).
/// Kiểm tra: `CommandLineW` đặt tại `0x0B00`, nên `0x0E10` không bao giờ chạm trùng.
pub const WIN32_TLS_OFFSET: u32 = 0x0E10;
/// Số lượng slot TLS tối đa (64 slot, khớp `tls_bitmap: u64`).
pub const WIN32_TLS_SLOTS: usize = 64;
/// Mã trả về khi hết slot TLS (`TLS_OUT_OF_INDEXES`).
pub const TLS_OUT_OF_INDEXES: u32 = 0xFFFF_FFFF;

// --- Mã định danh API nội bộ (0..223 cho API đã cài đặt, 224..255 cho bẫy API chưa cài đặt) ---
pub const API_ENTRY_RETURN_TRAMPOLINE: u16 = 0;
pub const API_KERNEL32_EXIT_PROCESS: u16 = 1;
pub const API_KERNEL32_GET_STD_HANDLE: u16 = 2;
pub const API_KERNEL32_WRITE_FILE: u16 = 3;
pub const API_KERNEL32_WRITE_CONSOLE_A: u16 = 4;
pub const API_KERNEL32_WRITE_CONSOLE_W: u16 = 5;
pub const API_KERNEL32_GET_LAST_ERROR: u16 = 6;
pub const API_KERNEL32_SET_LAST_ERROR: u16 = 7;
pub const API_KERNEL32_GET_COMMAND_LINE_A: u16 = 8;
pub const API_KERNEL32_GET_COMMAND_LINE_W: u16 = 9;
pub const API_KERNEL32_GET_MODULE_HANDLE_A: u16 = 10;
pub const API_KERNEL32_GET_MODULE_HANDLE_W: u16 = 11;
pub const API_KERNEL32_VIRTUAL_ALLOC: u16 = 12;
pub const API_KERNEL32_VIRTUAL_FREE: u16 = 13;
pub const API_KERNEL32_GET_PROCESS_HEAP: u16 = 14;
pub const API_KERNEL32_HEAP_ALLOC: u16 = 15;
pub const API_KERNEL32_HEAP_FREE: u16 = 16;
pub const API_KERNEL32_GET_CURRENT_PROCESS_ID: u16 = 17;
pub const API_KERNEL32_GET_CURRENT_THREAD_ID: u16 = 18;
pub const API_KERNEL32_GET_CURRENT_PROCESS: u16 = 19;
pub const API_KERNEL32_GET_VERSION: u16 = 20;
pub const API_KERNEL32_GET_TICK_COUNT: u16 = 21;
pub const API_KERNEL32_SLEEP: u16 = 22;
pub const API_KERNEL32_IS_DEBUGGER_PRESENT: u16 = 23;
pub const API_KERNEL32_OUTPUT_DEBUG_STRING_A: u16 = 24;
pub const API_KERNEL32_CLOSE_HANDLE: u16 = 25;
pub const API_KERNEL32_FLUSH_FILE_BUFFERS: u16 = 26;
pub const API_KERNEL32_GET_FILE_TYPE: u16 = 27;

/// Nạp động & TLS (28..39, tránh 40/41 MessageBox):
pub const API_KERNEL32_LOAD_LIBRARY_A: u16 = 28;
pub const API_KERNEL32_LOAD_LIBRARY_W: u16 = 29;
pub const API_KERNEL32_FREE_LIBRARY: u16 = 30;
pub const API_KERNEL32_GET_PROC_ADDRESS: u16 = 31;
pub const API_KERNEL32_TLS_ALLOC: u16 = 32;
pub const API_KERNEL32_TLS_FREE: u16 = 33;
pub const API_KERNEL32_TLS_GET_VALUE: u16 = 34;
pub const API_KERNEL32_TLS_SET_VALUE: u16 = 35;
pub const API_KERNEL32_GET_STARTUP_INFO_A: u16 = 36;
pub const API_KERNEL32_GET_STARTUP_INFO_W: u16 = 37;
pub const API_KERNEL32_GET_SYSTEM_TIME_AS_FILE_TIME: u16 = 38;
pub const API_KERNEL32_QUERY_PERFORMANCE_COUNTER: u16 = 39;

pub const API_USER32_MESSAGE_BOX_A: u16 = 40;
pub const API_USER32_MESSAGE_BOX_W: u16 = 41;

/// CRT startup & Heap mở rộng (42..50, tránh 60/61 PutS/Exit):
pub const API_KERNEL32_QUERY_PERFORMANCE_FREQUENCY: u16 = 42;
pub const API_KERNEL32_INITIALIZE_CRITICAL_SECTION: u16 = 43;
pub const API_KERNEL32_ENTER_CRITICAL_SECTION: u16 = 44;
pub const API_KERNEL32_LEAVE_CRITICAL_SECTION: u16 = 45;
pub const API_KERNEL32_DELETE_CRITICAL_SECTION: u16 = 46;
pub const API_KERNEL32_ENCODE_POINTER: u16 = 47;
pub const API_KERNEL32_DECODE_POINTER: u16 = 48;
pub const API_KERNEL32_HEAP_REALLOC: u16 = 49;
pub const API_KERNEL32_HEAP_SIZE: u16 = 50;

pub const API_MSVCRT_PUTS: u16 = 60;
pub const API_MSVCRT_EXIT: u16 = 61;

/// Dải slot `224..256` (32 slot) dành cho bẫy chẩn đoán các hàm DLL chưa được hỗ trợ.
pub const API_UNIMPLEMENTED_BASE: u16 = 224;
pub const MAX_UNIMPLEMENTED_SLOTS: usize = 32;

/// Kiểm tra thời biên: tổng số API đã cài đặt (tối đa ID) không được đụng vành bẫy 224.
const _: () = {
    assert!((API_MSVCRT_EXIT as usize) < (API_UNIMPLEMENTED_BASE as usize));
};

/// Mô tả tĩnh một hàm Win32 đã được hỗ trợ trên trang Synthetic Thunk.
#[derive(Clone, Copy)]
pub struct Win32ApiSpec {
    pub api_id: u16,
    pub dll: &'static str,
    pub name: &'static str,
    /// Số byte dọn stack của quy ước `stdcall` (`ret imm16`); bằng `0` nếu không có tham số hoặc `cdecl`.
    pub stdcall_bytes: u16,
}

pub const SUPPORTED_WIN32_APIS: &[Win32ApiSpec] = &[
    Win32ApiSpec { api_id: API_KERNEL32_EXIT_PROCESS, dll: "kernel32.dll", name: "ExitProcess", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_STD_HANDLE, dll: "kernel32.dll", name: "GetStdHandle", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_WRITE_FILE, dll: "kernel32.dll", name: "WriteFile", stdcall_bytes: 20 },
    Win32ApiSpec { api_id: API_KERNEL32_WRITE_CONSOLE_A, dll: "kernel32.dll", name: "WriteConsoleA", stdcall_bytes: 20 },
    Win32ApiSpec { api_id: API_KERNEL32_WRITE_CONSOLE_W, dll: "kernel32.dll", name: "WriteConsoleW", stdcall_bytes: 20 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_LAST_ERROR, dll: "kernel32.dll", name: "GetLastError", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_SET_LAST_ERROR, dll: "kernel32.dll", name: "SetLastError", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_COMMAND_LINE_A, dll: "kernel32.dll", name: "GetCommandLineA", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_COMMAND_LINE_W, dll: "kernel32.dll", name: "GetCommandLineW", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_MODULE_HANDLE_A, dll: "kernel32.dll", name: "GetModuleHandleA", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_MODULE_HANDLE_W, dll: "kernel32.dll", name: "GetModuleHandleW", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_VIRTUAL_ALLOC, dll: "kernel32.dll", name: "VirtualAlloc", stdcall_bytes: 16 },
    Win32ApiSpec { api_id: API_KERNEL32_VIRTUAL_FREE, dll: "kernel32.dll", name: "VirtualFree", stdcall_bytes: 12 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_PROCESS_HEAP, dll: "kernel32.dll", name: "GetProcessHeap", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_HEAP_ALLOC, dll: "kernel32.dll", name: "HeapAlloc", stdcall_bytes: 12 },
    Win32ApiSpec { api_id: API_KERNEL32_HEAP_FREE, dll: "kernel32.dll", name: "HeapFree", stdcall_bytes: 12 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_CURRENT_PROCESS_ID, dll: "kernel32.dll", name: "GetCurrentProcessId", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_CURRENT_THREAD_ID, dll: "kernel32.dll", name: "GetCurrentThreadId", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_CURRENT_PROCESS, dll: "kernel32.dll", name: "GetCurrentProcess", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_VERSION, dll: "kernel32.dll", name: "GetVersion", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_TICK_COUNT, dll: "kernel32.dll", name: "GetTickCount", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_SLEEP, dll: "kernel32.dll", name: "Sleep", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_IS_DEBUGGER_PRESENT, dll: "kernel32.dll", name: "IsDebuggerPresent", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_OUTPUT_DEBUG_STRING_A, dll: "kernel32.dll", name: "OutputDebugStringA", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_CLOSE_HANDLE, dll: "kernel32.dll", name: "CloseHandle", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_FLUSH_FILE_BUFFERS, dll: "kernel32.dll", name: "FlushFileBuffers", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_FILE_TYPE, dll: "kernel32.dll", name: "GetFileType", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_USER32_MESSAGE_BOX_A, dll: "user32.dll", name: "MessageBoxA", stdcall_bytes: 16 },
    Win32ApiSpec { api_id: API_USER32_MESSAGE_BOX_W, dll: "user32.dll", name: "MessageBoxW", stdcall_bytes: 16 },
    Win32ApiSpec { api_id: API_KERNEL32_LOAD_LIBRARY_A, dll: "kernel32.dll", name: "LoadLibraryA", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_LOAD_LIBRARY_W, dll: "kernel32.dll", name: "LoadLibraryW", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_FREE_LIBRARY, dll: "kernel32.dll", name: "FreeLibrary", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_PROC_ADDRESS, dll: "kernel32.dll", name: "GetProcAddress", stdcall_bytes: 8 },
    Win32ApiSpec { api_id: API_KERNEL32_TLS_ALLOC, dll: "kernel32.dll", name: "TlsAlloc", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_KERNEL32_TLS_FREE, dll: "kernel32.dll", name: "TlsFree", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_TLS_GET_VALUE, dll: "kernel32.dll", name: "TlsGetValue", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_TLS_SET_VALUE, dll: "kernel32.dll", name: "TlsSetValue", stdcall_bytes: 8 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_STARTUP_INFO_A, dll: "kernel32.dll", name: "GetStartupInfoA", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_STARTUP_INFO_W, dll: "kernel32.dll", name: "GetStartupInfoW", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_GET_SYSTEM_TIME_AS_FILE_TIME, dll: "kernel32.dll", name: "GetSystemTimeAsFileTime", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_QUERY_PERFORMANCE_COUNTER, dll: "kernel32.dll", name: "QueryPerformanceCounter", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_QUERY_PERFORMANCE_FREQUENCY, dll: "kernel32.dll", name: "QueryPerformanceFrequency", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_INITIALIZE_CRITICAL_SECTION, dll: "kernel32.dll", name: "InitializeCriticalSection", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_ENTER_CRITICAL_SECTION, dll: "kernel32.dll", name: "EnterCriticalSection", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_LEAVE_CRITICAL_SECTION, dll: "kernel32.dll", name: "LeaveCriticalSection", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_DELETE_CRITICAL_SECTION, dll: "kernel32.dll", name: "DeleteCriticalSection", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_ENCODE_POINTER, dll: "kernel32.dll", name: "EncodePointer", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_DECODE_POINTER, dll: "kernel32.dll", name: "DecodePointer", stdcall_bytes: 4 },
    Win32ApiSpec { api_id: API_KERNEL32_HEAP_REALLOC, dll: "kernel32.dll", name: "HeapReAlloc", stdcall_bytes: 16 },
    Win32ApiSpec { api_id: API_KERNEL32_HEAP_SIZE, dll: "kernel32.dll", name: "HeapSize", stdcall_bytes: 12 },
    Win32ApiSpec { api_id: API_MSVCRT_PUTS, dll: "msvcrt.dll", name: "puts", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_MSVCRT_EXIT, dll: "msvcrt.dll", name: "exit", stdcall_bytes: 0 },
    Win32ApiSpec { api_id: API_MSVCRT_EXIT, dll: "msvcrt.dll", name: "_exit", stdcall_bytes: 0 },
];

/// Tính địa chỉ ảo 32-bit của stub tương ứng với `slot_id` (`0..256`) trên trang Thunk.
#[inline]
pub const fn thunk_slot_virt(slot_id: u16) -> u32 {
    (WIN32_THUNK_PAGE_VIRT as u32) + (slot_id as u32) * (THUNK_SLOT_SIZE as u32)
}

/// Tìm `api_id` đã cài đặt khớp với `(dll_name, symbol)`.
pub fn lookup_supported_win32_api(dll_name: &str, symbol: ImportSymbol<'_>) -> Option<u16> {
    let fn_name = match symbol {
        ImportSymbol::Name { name, .. } => name,
        ImportSymbol::Ordinal(_) => return None,
    };

    let normalized_dll = if ascii_eq_ignore_case(dll_name, "kernelbase.dll")
        || ascii_eq_ignore_case(dll_name, "kernel32")
    {
        "kernel32.dll"
    } else if ascii_eq_ignore_case(dll_name, "user32") {
        "user32.dll"
    } else if ascii_eq_ignore_case(dll_name, "msvcrt")
        || ascii_eq_ignore_case(dll_name, "ucrtbase.dll")
    {
        "msvcrt.dll"
    } else {
        dll_name
    };

    for spec in SUPPORTED_WIN32_APIS {
        if ascii_eq_ignore_case(normalized_dll, spec.dll) && fn_name == spec.name {
            return Some(spec.api_id);
        }
    }
    None
}

/// Ghi một stub máy 32-bit (16 byte) vào `page_buf` tại vị trí `slot_id`:
/// ```asm
/// mov eax, 0x57320000 | slot_id   ; B8 <imm32>
/// lea edx, [esp + 4]              ; 8D 54 24 04
/// int 0x80                        ; CD 80
/// ret <stdcall_bytes> / ret       ; C2 <imm16> / C3 90 90
/// ```
fn encode_thunk_slot(page_buf: &mut [u8; 4096], slot_id: u16, stdcall_bytes: u16) {
    let base = (slot_id as usize) * THUNK_SLOT_SIZE;
    if base + THUNK_SLOT_SIZE > page_buf.len() {
        return;
    }
    let code = WIN32_INT80_MAGIC | (slot_id as u32);
    let mut stub = [0x90u8; THUNK_SLOT_SIZE];
    stub[0] = 0xB8;
    stub[1..5].copy_from_slice(&code.to_le_bytes());
    stub[5..9].copy_from_slice(&[0x8D, 0x54, 0x24, 0x04]); // lea edx, [esp + 4]
    stub[9..11].copy_from_slice(&[0xCD, 0x80]); // int 0x80
    if stdcall_bytes > 0 {
        stub[11] = 0xC2;
        stub[12..14].copy_from_slice(&stdcall_bytes.to_le_bytes());
    } else {
        stub[11] = 0xC3; // ret
    }
    page_buf[base..base + THUNK_SLOT_SIZE].copy_from_slice(&stub);
}

/// Sinh toàn bộ nội dung trang 4 KiB **Synthetic User-Space DLL Thunk** (`R + X`):
/// - Slot `0` (`API_ENTRY_RETURN_TRAMPOLINE`): khi `EntryPoint` kết thúc bằng lệnh `ret`,
///   `push eax; mov edx, esp; mov eax, 0x5732_0001; int 0x80` tự động gọi `ExitProcess(EAX)`!
/// - Các slot `SUPPORTED_WIN32_APIS`: stub `stdcall` / `cdecl` tương ứng.
/// - Các slot `224..256`: bẫy chẩn đoán API chưa hỗ trợ.
pub fn build_win32_thunk_page(page_buf: &mut [u8; 4096]) {
    page_buf.fill(0xCC); // int3 cho mọi khe trống không sử dụng

    // Slot 0: EntryPoint Return Trampoline (dành cho hàm main/WinMain kết thúc bằng `ret`):
    // push eax (50); mov edx, esp (89 E2); mov eax, 0x57320001 (B8 01 00 32 57); int 0x80 (CD 80); jmp $ (EB FE)
    let exit_magic = (WIN32_INT80_MAGIC | (API_KERNEL32_EXIT_PROCESS as u32)).to_le_bytes();
    let tramp: [u8; 16] = [
        0x50,
        0x89, 0xE2,
        0xB8, exit_magic[0], exit_magic[1], exit_magic[2], exit_magic[3],
        0xCD, 0x80,
        0xEB, 0xFE,
        0xCC, 0xCC, 0xCC, 0xCC,
    ];
    page_buf[0..16].copy_from_slice(&tramp);

    for spec in SUPPORTED_WIN32_APIS {
        encode_thunk_slot(page_buf, spec.api_id, spec.stdcall_bytes);
    }

    for i in 0..MAX_UNIMPLEMENTED_SLOTS {
        encode_thunk_slot(page_buf, API_UNIMPLEMENTED_BASE + i as u16, 0);
    }
}

/// Khởi tạo nội dung trang 4 KiB `TEB + PEB + CommandLine` (`0x7FFD_0000`) chuẩn Win32:
/// - `TEB + 0x00`: `0xFFFF_FFFF` (cuối danh sách SEH `ExceptionList`)
/// - `TEB + 0x04`: `StackBase` (đỉnh cao của stack)
/// - `TEB + 0x08`: `StackLimit` (đáy thấp của stack)
/// - `TEB + 0x18`: `0x7FFD_0000` (`NT_TIB.Self` — `fs:[0x18]`)
/// - `TEB + 0x20`: `ProcessId`
/// - `TEB + 0x24`: `ThreadId`
/// - `TEB + 0x30`: `0x7FFD_0800` (`ProcessEnvironmentBlock` — `fs:[0x30]`)
/// - `TEB + 0x34`: `LastErrorValue` (`0`)
/// - `PEB + 0x08`: `ImageBaseAddress` (`image_base`)
/// - `PEB + 0x18`: `ProcessHeap` (`WIN32_PROCESS_HEAP_HANDLE`)
pub fn build_win32_teb_peb_page(
    page_buf: &mut [u8; 4096],
    image_base: u32,
    stack_bottom: u32,
    stack_top: u32,
    pid: u32,
    tid: u32,
    exe_name: &str,
) {
    page_buf.fill(0);

    let put32 = |buf: &mut [u8; 4096], off: usize, val: u32| {
        buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
    };

    // --- TEB (0x000..0x800) ---
    put32(page_buf, 0x00, 0xFFFF_FFFF); // ExceptionList = -1
    put32(page_buf, 0x04, stack_top); // StackBase
    put32(page_buf, 0x08, stack_bottom); // StackLimit
    put32(page_buf, 0x18, WIN32_TEB_BASE); // Self pointer (fs:[0x18])
    put32(page_buf, 0x20, pid); // ClientId.UniqueProcess
    put32(page_buf, 0x24, tid); // ClientId.UniqueThread
    put32(page_buf, 0x30, WIN32_PEB_VIRT); // PEB pointer (fs:[0x30])
    put32(page_buf, 0x34, 0); // LastErrorValue (fs:[0x34])

    // --- PEB (0x800..0xA00) ---
    page_buf[WIN32_PEB_OFFSET + 0x02] = 0; // BeingDebugged = FALSE
    put32(page_buf, WIN32_PEB_OFFSET + 0x08, image_base); // ImageBaseAddress
    put32(page_buf, WIN32_PEB_OFFSET + 0x18, WIN32_PROCESS_HEAP_HANDLE); // ProcessHeap
    put32(page_buf, WIN32_PEB_OFFSET + 0xA4, 6); // OSMajorVersion = 6
    put32(page_buf, WIN32_PEB_OFFSET + 0xA8, 1); // OSMinorVersion = 1

    // --- CommandLineA ("\"<exe_name>\"\0") tại 0xA00 ---
    let clean_name = if exe_name.is_empty() { "app.exe" } else { exe_name };
    let mut pos_a = WIN32_CMDLINE_A_OFFSET;
    page_buf[pos_a] = b'"';
    pos_a += 1;
    for &b in clean_name.as_bytes().iter().take(200) {
        page_buf[pos_a] = b;
        pos_a += 1;
    }
    page_buf[pos_a] = b'"';
    pos_a += 1;
    page_buf[pos_a] = 0;

    // --- CommandLineW (UTF-16LE) tại 0xB00 ---
    let mut pos_w = WIN32_CMDLINE_W_OFFSET;
    page_buf[pos_w..pos_w + 2].copy_from_slice(&(b'"' as u16).to_le_bytes());
    pos_w += 2;
    for unit in clean_name.encode_utf16().take(200) {
        if pos_w + 4 >= 4096 {
            break;
        }
        page_buf[pos_w..pos_w + 2].copy_from_slice(&unit.to_le_bytes());
        pos_w += 2;
    }
    page_buf[pos_w..pos_w + 2].copy_from_slice(&(b'"' as u16).to_le_bytes());
    pos_w += 2;
    page_buf[pos_w..pos_w + 2].copy_from_slice(&0u16.to_le_bytes());
}
