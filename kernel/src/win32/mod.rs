//! Môi trường thực thi ứng dụng Windows 32-bit (`PE32` / `I386`) trên Easy OS (ADR-009 Giai đoạn 3).
//!
//! Kết hợp:
//! - Không gian địa chỉ cô lập `PML4[0]` + bảo vệ trang `W^X` (`NX`) + thu giữ lỗi Ring 3.
//! - Chế độ phần cứng **IA-32e Compatibility Mode** (`CS = 0x2B`, `SS/DS/ES = 0x1B`, `FS = 0x43`).
//! - Trang `TEB/PEB` (`0x7FFD_0000`) và trang **Synthetic User-Space DLL Thunk** (`0x7FFE_0000`)
//!   ánh xạ vào bảng `IAT` của tệp `.exe` biên dịch thật trên Windows (`KERNEL32.dll`, `USER32.dll`, `MSVCRT.dll`).

pub mod api;
pub mod thunk32;

use core::fmt::Write;
use x86_64::structures::paging::{Page, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

use crate::dialog::{DialogButtons, DialogIcon};
use crate::gdt::GDT;
use crate::memory::{
    create_isolated_process_pml4, destroy_isolated_process_pml4, ensure_user_page_in_pml4,
    phys_memory_offset, FRAME_ALLOCATOR,
};
use crate::pe_loader::{
    load_pe_into_isolated_pml4_with_imports, parse_pe_headers, ImportSymbol, PeArch,
};
use crate::process::{run_scheduled_threads_until_idle, ProcessExitReason};
use crate::scheduler;
use crate::serial_println;
use crate::thread::Thread;
use crate::ui::app::AppContext;
use crate::ui::fixed_str::FixedStr;
use crate::vfs::{File, NodeId, Vfs};

pub use api::dispatch_int80;
pub use thunk32::WIN32_INT80_MAGIC;

/// Tệp thực thi Windows 32-bit chuẩn `PE32` (`i686-pc-windows-msvc` + Microsoft `link.exe`, 3.5 KiB)
/// nhúng sẵn trong `/Root/Games/win32_demo.exe` để kiểm nghiệm trực tiếp từ Easy Explorer.
pub static SAMPLE_REAL_WIN32_EXE: &[u8] = include_bytes!("win32_demo.exe");

/// Giới hạn kích thước tệp `.exe` đọc từ VFS (tối đa `8 MiB`).
pub const MAX_WIN32_EXE_BYTES: usize = 8 * 1024 * 1024;

/// Tag nhận diện hộp thoại kết quả Win32 gửi qua `AppContext::open_message_box`.
pub const TAG_WIN32_DIALOG: u32 = 0x5732_0001;

/// Ngân sách thời gian CPU tối đa cho một lần thực thi đồng bộ từ Explorer (`500` PIT ticks = 5 giây)
/// để một tệp `.exe` bị treo vòng lặp vô hạn không bao giờ khóa cứng giao diện Easy OS.
const WIN32_WATCHDOG_TICKS: u32 = 500;

/// Kiểm tra tên tệp có phần mở rộng `.exe` (không phân biệt hoa thường) hay không.
pub fn is_exe_filename(name: &str) -> bool {
    name.len() >= 4 && name[name.len() - 4..].eq_ignore_ascii_case(".exe")
}

/// Kết quả tóm tắt sau khi chạy xong một tệp `PE32` trong không gian cô lập.
pub struct Win32RunOutcome {
    pub exit_reason: ProcessExitReason,
    pub messagebox: Option<api::Win32MessageBoxRecord>,
    pub console_output: FixedStr<768>,
    pub missing_api: Option<FixedStr<80>>,
    pub relocations_applied: usize,
    pub imports_resolved: usize,
}

/// Nạp và thực thi một mảng byte tệp `PE32` (32-bit Windows `.exe`) trong không gian `PML4[0]` cô lập.
pub fn run_pe32_bytes(exe_name: &str, pe_bytes: &[u8]) -> Result<Win32RunOutcome, &'static str> {
    let headers = parse_pe_headers(pe_bytes)?;
    if headers.arch != PeArch::Pe32 {
        return Err("Tệp .EXE là 64-bit (PE32+); tầng Win32 Giai đoạn 3 hiện ưu tiên ứng dụng 32-bit (PE32)!");
    }

    let phys_off = phys_memory_offset();
    let pml4_frame = {
        let mut allocator = FRAME_ALLOCATOR.lock();
        unsafe { create_isolated_process_pml4(phys_off, &mut *allocator)? }
    };
    let pml4_phys = pml4_frame.start_address().as_u64();

    // Khởi tạo trạng thái runtime cho tiến trình Win32 này
    api::WIN32_STATE
        .lock()
        .reset_for_process(pml4_phys, 100, 101);

    let load_res: Result<(u64, usize, usize, u32), &'static str> = (|| {
        // 1. Cấp phát và ghi trang Synthetic User-Space DLL Thunk (`0x7FFE_0000`, R + X)
        let thunk_frame = {
            let mut allocator = FRAME_ALLOCATOR.lock();
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(
                thunk32::WIN32_THUNK_PAGE_VIRT,
            ));
            unsafe {
                ensure_user_page_in_pml4(pml4_frame, phys_off, page, false, true, &mut *allocator)?
            }
        };
        unsafe {
            let thunk_dst = &mut *((phys_off + thunk_frame.start_address().as_u64())
                .as_mut_ptr::<[u8; 4096]>());
            thunk32::build_win32_thunk_page(thunk_dst);
        }

        // 2. Chọn ImageBase an toàn (nếu tệp yêu cầu địa chỉ trùng vùng hệ thống >= 0x1800_0000 thì dời về 0x0040_0000)
        let pref_base = headers.preferred_image_base;
        let load_override = if pref_base < 0x0001_0000
            || pref_base.saturating_add(headers.size_of_image as u64)
                > thunk32::WIN32_PROCESS_HEAP_HANDLE as u64
        {
            Some(0x0040_0000)
        } else {
            None
        };

        // 3. Ánh xạ ảnh PE32, áp dụng `.reloc` (nếu cần) và điền địa chỉ Thunk vào bảng `IAT`
        let loaded = load_pe_into_isolated_pml4_with_imports(
            pe_bytes,
            pml4_frame,
            phys_off,
            load_override,
            |dll, sym| {
                if let Some(api_id) = thunk32::lookup_supported_win32_api(dll, sym) {
                    return Ok(thunk32::thunk_slot_virt(api_id) as u64);
                }
                // Đăng ký vào slot bẫy chẩn đoán để nếu ứng dụng KHÔNG gọi tới thì vẫn chạy được,
                // còn nếu gọi tới sẽ báo chính xác tên `DLL!Function` còn thiếu.
                let mut sym_desc = FixedStr::<64>::new();
                match sym {
                    ImportSymbol::Name { name, .. } => sym_desc.set(name),
                    ImportSymbol::Ordinal(ord) => {
                        let _ = write!(sym_desc, "#{}", ord);
                    }
                }
                let mut st = api::WIN32_STATE.lock();
                if let Some(trap_id) = st.register_unimplemented_import(dll, sym_desc.text()) {
                    Ok(thunk32::thunk_slot_virt(trap_id) as u64)
                } else {
                    Err("Ứng dụng import quá 32 hàm Win32 chưa được hỗ trợ!")
                }
            },
        )?;

        api::WIN32_STATE.lock().image_base = loaded.image_base as u32;

        // 4. Cấp phát ngăn xếp User 32-bit (64 KiB, RW + NX) và đặt địa chỉ EntryReturnTrampoline ở `[ESP]`
        let stack_base = thunk32::WIN32_USER_STACK_BASE;
        let stack_size = thunk32::WIN32_USER_STACK_SIZE;
        let mut last_stack_frame = None;
        {
            let mut allocator = FRAME_ALLOCATOR.lock();
            for p in 0..(stack_size / 4096) as u64 {
                let page =
                    Page::<Size4KiB>::containing_address(VirtAddr::new(stack_base + p * 4096));
                let frame = unsafe {
                    ensure_user_page_in_pml4(
                        pml4_frame,
                        phys_off,
                        page,
                        true,
                        false,
                        &mut *allocator,
                    )?
                };
                last_stack_frame = Some(frame);
            }
        }
        // Chuẩn ABI 32-bit: trước `call EntryPoint`, ESP căn lề 16 byte (`stack_top = ...FF0`);
        // sau `call`, `[...FEC]` chứa địa chỉ trả về (`EntryReturnTrampoline`), nên `ESP = ...FEC` (`ESP % 16 == 12`).
        let aligned_top = (stack_base + stack_size as u64 - 16) as u32;
        let entry_esp = aligned_top - 4;
        if let Some(top_frame) = last_stack_frame {
            let off_in_page = (entry_esp & 0xFFF) as u64;
            let tramp_addr =
                thunk32::thunk_slot_virt(thunk32::API_ENTRY_RETURN_TRAMPOLINE).to_le_bytes();
            unsafe {
                let dst = (phys_off + top_frame.start_address().as_u64() + off_in_page)
                    .as_mut_ptr::<u8>();
                core::ptr::copy_nonoverlapping(tramp_addr.as_ptr(), dst, 4);
            }
        }

        // 5. Cấp phát và điền trang `TEB + PEB + CommandLine` (`0x7FFD_0000`, RW + NX, gắn vào `FS = 0x43`)
        let teb_frame = {
            let mut allocator = FRAME_ALLOCATOR.lock();
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(
                thunk32::WIN32_TEB_PAGE_VIRT,
            ));
            unsafe {
                ensure_user_page_in_pml4(pml4_frame, phys_off, page, true, false, &mut *allocator)?
            }
        };
        unsafe {
            let teb_dst =
                &mut *((phys_off + teb_frame.start_address().as_u64()).as_mut_ptr::<[u8; 4096]>());
            thunk32::build_win32_teb_peb_page(
                teb_dst,
                loaded.image_base as u32,
                stack_base as u32,
                aligned_top,
                100,
                101,
                exe_name,
            );
        }

        Ok((
            loaded.entry_point.as_u64(),
            loaded.relocations_applied,
            loaded.imports_resolved,
            entry_esp,
        ))
    })();

    let (entry_virt, relocs, imports, entry_esp) = match load_res {
        Ok(v) => v,
        Err(e) => {
            api::WIN32_STATE.lock().active = false;
            let mut allocator = FRAME_ALLOCATOR.lock();
            unsafe {
                destroy_isolated_process_pml4(pml4_frame, phys_off, &mut *allocator);
            }
            return Err(e);
        }
    };

    let user_cs = (GDT.1.user_code_32.0 | 3) as u64;
    let user_ss = (GDT.1.user_data.0 | 3) as u64;
    let thread = Thread::new(0, "win32_app", entry_virt, entry_esp as u64, user_cs, user_ss)
        .with_isolated_pml4(pml4_phys)
        .with_runs_left(WIN32_WATCHDOG_TICKS);
    scheduler::add_thread(thread);

    serial_println!(
        "[WIN32] Bắt đầu chạy '{}' (Entry=0x{:08X}, ESP=0x{:08X}, CS=0x{:X}, FS=0x{:X}, relocs={}, imports={})",
        exe_name,
        entry_virt,
        entry_esp,
        user_cs,
        GDT.1.user_teb_fs_32.0 | 3,
        relocs,
        imports
    );
    crate::log_info!("Win32: khởi chạy tệp thực thi .EXE ở Ring 3");

    let exit_reason =
        run_scheduled_threads_until_idle().unwrap_or(ProcessExitReason::Win32Exit(0));

    let (messagebox, console_output, missing_api) = {
        let mut st = api::WIN32_STATE.lock();
        st.active = false;
        let mut console = FixedStr::<768>::new();
        console.set(st.console_text());
        if !console.is_empty() {
            serial_println!("[WIN32 STDOUT] {}", console.text());
        }
        (st.messagebox.take(), console, st.triggered_missing.take())
    };

    serial_println!(
        "[WIN32] Kết thúc '{}': reason={:?}",
        exe_name,
        exit_reason
    );

    Ok(Win32RunOutcome {
        exit_reason,
        messagebox,
        console_output,
        missing_api,
        relocations_applied: relocs,
        imports_resolved: imports,
    })
}

/// Đọc tệp `.exe` từ `Vfs` vào khung trang vật lý tạm thời (giải phóng ngay sau khi nạp xong, `0` rò rỉ RAM),
/// thực thi trong môi trường Win32 cô lập và hiển thị kết quả lên GUI thông qua `AppContext`.
pub fn execute_pe_from_vfs(
    target: NodeId,
    fs: &mut Vfs,
    ctx: &mut AppContext,
) -> Result<&'static str, &'static str> {
    let meta = fs.stat(target)?;
    if meta.is_dir {
        return Err(crate::i18n::tr("Không thể thực thi thư mục."));
    }
    if meta.size == 0 {
        return Err("Tệp .EXE bị rỗng.");
    }
    if meta.size > MAX_WIN32_EXE_BYTES as u64 {
        return Err("Tệp .EXE vượt quá giới hạn nạp 8 MiB hiện tại.");
    }

    let file_len = meta.size as usize;
    let pages_needed = (file_len + 4095) / 4096;
    let phys_off = phys_memory_offset();

    let staging_phys = FRAME_ALLOCATOR
        .lock()
        .alloc_contiguous_32bit(pages_needed)
        .ok_or("Không đủ vùng RAM liên tục để đọc tệp .EXE!")?;

    let free_staging = |phys: PhysAddr, count: usize| {
        let mut allocator = FRAME_ALLOCATOR.lock();
        for i in 0..count {
            let frame =
                PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(phys.as_u64() + (i as u64) * 4096));
            allocator.free(frame);
        }
    };

    let staging_slice = unsafe {
        core::slice::from_raw_parts_mut(
            (phys_off + staging_phys.as_u64()).as_mut_ptr::<u8>(),
            file_len,
        )
    };

    let read_res: Result<(), &'static str> = (|| {
        let mut file = fs.open(target)?;
        let mut offset = 0usize;
        while offset < file_len {
            let n = file.read(&mut staging_slice[offset..file_len])?;
            if n == 0 {
                break;
            }
            offset += n;
        }
        if offset < 64 {
            return Err("Không đọc đủ dữ liệu Header của tệp .EXE.");
        }
        Ok(())
    })();

    if let Err(e) = read_res {
        free_staging(staging_phys, pages_needed);
        return Err(e);
    }

    let outcome_res = run_pe32_bytes(meta.name.text(), staging_slice);
    // Giải phóng ngay các trang tạm chứa file .EXE thô
    free_staging(staging_phys, pages_needed);

    let outcome = match outcome_res {
        Ok(o) => o,
        Err(err) => {
            ctx.open_message_box(
                TAG_WIN32_DIALOG,
                crate::i18n::tr("Không thể chạy ứng dụng Windows"),
                crate::i18n::tr(err),
                DialogIcon::Error,
                DialogButtons::Ok,
                0,
                None,
            );
            return Err(err);
        }
    };

    match outcome.exit_reason {
        ProcessExitReason::Win32Exit(code) => {
            if let Some(mb) = outcome.messagebox {
                ctx.open_message_box(
                    TAG_WIN32_DIALOG,
                    mb.title.text(),
                    mb.message.text(),
                    mb.icon,
                    mb.buttons,
                    0,
                    None,
                );
            } else if !outcome.console_output.is_empty() {
                let mut body = FixedStr::<960>::new();
                let _ = write!(
                    body,
                    "{}\n\n({}: {})",
                    outcome.console_output.text(),
                    crate::i18n::tr("Mã thoát"),
                    code
                );
                ctx.open_message_box(
                    TAG_WIN32_DIALOG,
                    meta.name.text(),
                    body.text(),
                    DialogIcon::Info,
                    DialogButtons::Ok,
                    0,
                    None,
                );
            } else {
                let mut body = FixedStr::<256>::new();
                let _ = write!(
                    body,
                    "{}: {}",
                    crate::i18n::tr("Ứng dụng Win32 đã hoàn tất với mã thoát"),
                    code
                );
                ctx.open_message_box(
                    TAG_WIN32_DIALOG,
                    meta.name.text(),
                    body.text(),
                    DialogIcon::Info,
                    DialogButtons::Ok,
                    0,
                    None,
                );
            }
            crate::log_info!("Win32: ứng dụng .EXE đã kết thúc an toàn");
            Ok(crate::i18n::tr("Đã chạy xong ứng dụng Win32 (.EXE)."))
        }

        ProcessExitReason::Win32MissingApi => {
            let api_name = outcome
                .missing_api
                .as_ref()
                .map(|s| s.text())
                .unwrap_or("DLL!Function");
            let mut body = FixedStr::<320>::new();
            let _ = write!(
                body,
                "{}:\n{}",
                crate::i18n::tr("Ứng dụng yêu cầu hàm Windows API chưa được hỗ trợ"),
                api_name
            );
            ctx.open_message_box(
                TAG_WIN32_DIALOG,
                meta.name.text(),
                body.text(),
                DialogIcon::Warning,
                DialogButtons::Ok,
                0,
                None,
            );
            Ok(crate::i18n::tr("Ứng dụng dừng do thiếu hàm Win32 API."))
        }

        ProcessExitReason::Fault(fault) => {
            let mut body = FixedStr::<320>::new();
            let _ = write!(
                body,
                "{} ({})\nEIP=0x{:08X}  ESP=0x{:08X}  CR2=0x{:08X}",
                crate::i18n::tr("Ứng dụng gặp lỗi bộ nhớ hoặc lệnh không hợp lệ và đã được đóng an toàn"),
                fault.tag,
                fault.rip as u32,
                fault.rsp as u32,
                fault.cr2 as u32
            );
            ctx.open_message_box(
                TAG_WIN32_DIALOG,
                meta.name.text(),
                body.text(),
                DialogIcon::Error,
                DialogButtons::Ok,
                0,
                None,
            );
            Ok(crate::i18n::tr("Đã đóng ứng dụng Win32 bị lỗi mà không ảnh hưởng hệ thống."))
        }

        ProcessExitReason::PreemptBudgetExhausted => {
            ctx.open_message_box(
                TAG_WIN32_DIALOG,
                meta.name.text(),
                crate::i18n::tr("Ứng dụng vượt quá thời gian phản hồi tối đa (5 giây) và đã được dừng an toàn."),
                DialogIcon::Warning,
                DialogButtons::Ok,
                0,
                None,
            );
            Ok(crate::i18n::tr("Đã dừng ứng dụng Win32 quá thời gian chờ."))
        }

        _ => Ok(crate::i18n::tr("Đã chạy xong ứng dụng Win32 (.EXE).")),
    }
}
