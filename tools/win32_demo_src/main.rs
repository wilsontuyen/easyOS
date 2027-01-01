#![no_std]
#![no_main]

use core::panic::PanicInfo;

#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(nStdHandle: u32) -> usize;
    fn WriteFile(
        hFile: usize,
        lpBuffer: *const u8,
        nNumberOfBytesToWrite: u32,
        lpNumberOfBytesWritten: *mut u32,
        lpOverlapped: *mut core::ffi::c_void,
    ) -> i32;
    fn VirtualAlloc(
        lpAddress: *mut core::ffi::c_void,
        dwSize: usize,
        flAllocationType: u32,
        flProtect: u32,
    ) -> *mut u8;
    fn VirtualFree(
        lpAddress: *mut core::ffi::c_void,
        dwSize: usize,
        dwFreeType: u32,
    ) -> i32;
    fn GetCommandLineA() -> *const u8;
    fn GetModuleHandleA(lpModuleName: *const u8) -> usize;
    fn SetLastError(dwErrCode: u32);
    fn GetLastError() -> u32;
    fn ExitProcess(uExitCode: u32) -> !;
}

#[link(name = "user32")]
extern "system" {
    fn MessageBoxA(
        hWnd: usize,
        lpText: *const u8,
        lpCaption: *const u8,
        uType: u32,
    ) -> i32;
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    unsafe { ExitProcess(0xDEAD) }
}

const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_READWRITE: u32 = 0x04;
const MB_OK: u32 = 0x0000_0000;
const MB_ICONINFORMATION: u32 = 0x0000_0040;

#[no_mangle]
pub unsafe extern "system" fn mainCRTStartup() -> ! {
    // 1. Xác minh TEB/PEB qua thanh ghi FS (fs:[0x18] == TEB, fs:[0x30] == PEB, PEB+0x08 == ImageBase)
    let teb_self: u32;
    let peb_ptr: u32;
    core::arch::asm!(
        "mov {teb}, fs:[0x18]",
        "mov {peb}, fs:[0x30]",
        teb = out(reg) teb_self,
        peb = out(reg) peb_ptr,
        options(nostack, readonly),
    );
    let hmod = GetModuleHandleA(core::ptr::null()) as u32;
    let peb_image_base = *((peb_ptr + 0x08) as *const u32);
    if teb_self == 0 || peb_ptr == 0 || peb_image_base != hmod {
        ExitProcess(10);
    }

    // 2. Xác minh SetLastError / GetLastError đồng bộ với TEB[0x34]
    SetLastError(0x1337);
    let teb_last_err: u32;
    core::arch::asm!(
        "mov {err}, fs:[0x34]",
        err = out(reg) teb_last_err,
        options(nostack, readonly),
    );
    if GetLastError() != 0x1337 || teb_last_err != 0x1337 {
        ExitProcess(11);
    }

    // 3. Xác minh GetCommandLineA
    let cmd = GetCommandLineA();
    if cmd.is_null() || *cmd == 0 {
        ExitProcess(12);
    }

    // 4. Cấp phát bộ nhớ động qua VirtualAlloc, ghi thông điệp và xuất qua GetStdHandle + WriteFile
    let mem = VirtualAlloc(core::ptr::null_mut(), 4096, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
    if mem.is_null() {
        ExitProcess(13);
    }
    let msg = b"[Win32 PE32] WriteFile stdout OK from real i686-pc-windows-msvc EXE!\n";
    core::ptr::copy_nonoverlapping(msg.as_ptr(), mem, msg.len());

    let stdout = GetStdHandle(STD_OUTPUT_HANDLE);
    let mut written: u32 = 0;
    let ok = WriteFile(
        stdout,
        mem,
        msg.len() as u32,
        &mut written,
        core::ptr::null_mut(),
    );
    if ok == 0 || written != msg.len() as u32 {
        ExitProcess(14);
    }
    if VirtualFree(mem as *mut core::ffi::c_void, 0, MEM_RELEASE) == 0 {
        ExitProcess(15);
    }

    // 5. Hiển thị hộp thoại GUI gốc của Easy OS qua user32.dll!MessageBoxA
    let text = "Ứng dụng Windows 32-bit chuẩn PE32 (I386)\nđã thực thi thành công ở Ring 3 trên Easy OS!\n\n• KERNEL32: GetStdHandle, WriteFile, VirtualAlloc, ExitProcess\n• USER32: MessageBoxA kết nối trực tiếp GUI Easy OS\n• Phần cứng: IA-32e Compatibility Mode (CS=0x2B, FS TEB=0x43)\0";
    let caption = "Win32 Application (PE32)\0";
    let _ = MessageBoxA(0, text.as_ptr(), caption.as_ptr(), MB_OK | MB_ICONINFORMATION);

    ExitProcess(0)
}
