//! `.BIE` Loader tối giản cho nhân Easy OS (ADR-010, Chặng 10A).
//!
//! Đọc tệp `.BIE` từ VFS, xác thực header/SHA-256/W^X/cap_mask (Zero-Trust),
//! ánh xạ section vào không gian `PML4[0]` cô lập, áp relocation và dịch vụ
//! Native ABI, rồi khởi chạy luồng Ring 3 tại `entry_vaddr`.
//!
//! Không ghi log ra Serial (dùng `log_info!`/`log_warn!` → System Log, tuân
//! theo `AI_RULES.md` §8.3).

use crate::app_staging::AppStaging;
use bie_format::{self, perms, reloc, BieArch, BieError, ParsedBie};
use crate::dialog::{DialogButtons, DialogIcon};
use crate::gdt::GDT;
use crate::i18n::tr;
use crate::log_info;
use crate::log_warn;
use crate::memory::{
    create_isolated_process_pml4, destroy_isolated_process_pml4, ensure_user_page_in_pml4,
    phys_memory_offset, validate_user_range, FRAME_ALLOCATOR,
};
use crate::process::{run_scheduled_threads_until_idle, ProcessExitReason};
use crate::scheduler;
use crate::thread::Thread;
use crate::ui::app::AppContext;
use crate::vfs::{File, NodeId, Vfs};
use core::fmt::Write;
use core::ptr;

use x86_64::structures::paging::{Page, Size4KiB};
use x86_64::VirtAddr;

/// Tag nhận diện hộp thoại kết quả `.BIE` gửi qua `AppContext::open_message_box`.
pub const TAG_BIE_DIALOG: u32 = 0x4249_4500; // "BIE\0"

/// Giới hạn kích thước tệp `.BIE` đọc từ VFS (64 MiB, cùng mức với staging .EXE).
pub const MAX_BIE_BYTES: usize = 64 * 1024 * 1024;

/// VA base của `AppStaging` (đầu vùng `PML4[259]` = `0xFFFF_8180_0000_0000`,
/// tách biệt hoàn toàn với `Win32Staging` ở `PML4[258]` / `0xFFFF_8100_...`).
pub const APP_STAGING_VA_BASE: u64 = 0xFFFF_8180_0000_0000;
/// Chỉ mục PML4 dùng cho `AppStaging` (kernel space, không `USER_ACCESSIBLE`).
const APP_STAGING_PML4_INDEX: usize = 259;

/// Ngân sách PIT ticks cho một lần chạy `.BIE` (500 ticks = 5 giây) để tránh
/// treo cứng GUI nếu ứng dụng `.BIE` vào vòng lặp vô hạn.
const BIE_WATCHDOG_TICKS: u32 = 500;

/// Kích thước ngăn xếp User dành cho ứng dụng `.BIE` (16 KiB, R/W + NX).
const BIE_USER_STACK_SIZE: usize = 16 * 1024;
/// Địa chỉ ngăn xếp User cho `.BIE` x86_64.
const BIE_STACK_VIRT_ADDR_64: u64 = 0x0000_0000_5000_0000;
/// Địa chỉ ngăn xếp User cho `.BIE` x86_32 (trong không gian 2 GiB của PE32).
const BIE_STACK_VIRT_ADDR_32: u64 = 0x0000_0000_0070_0000;

/// Chuyển lỗi parse `.BIE` sang thông báo tĩnh cho kernel.
fn map_bie_error(e: BieError) -> &'static str {
    match e {
        BieError::FileTooSmall => tr("Tệp `.BIE` quá nhỏ!"),
        BieError::BadMagic => tr("Sai chữ ký magic `.BIE`!"),
        BieError::UnsupportedVersion(_) => tr("Phiên bản `.BIE` không được hỗ trợ!"),
        BieError::UnknownArch(_) => tr("Kiến trúc `.BIE` không được hỗ trợ!"),
        BieError::TruncatedTable => tr("Bảng section/import/reloc `.BIE` bị cắt cụt!"),
        BieError::TableLimitExceeded => tr("Số lượng import/reloc `.BIE` vượt quá giới hạn!"),
        BieError::ImageSizeZero => tr("Kích thước image `.BIE` bằng 0!"),
        BieError::ImageSizeOverflow => tr("Tràn số preferred_base + image_size!"),
        BieError::EntryOutsideImage => tr("Điểm vào `.BIE` nằm ngoài image!"),
        BieError::SectionBelowPreferredBase => tr("Section `.BIE` nằm dưới preferred_base!"),
        BieError::UnknownCapMask(_) => tr("cap_mask `.BIE` chứa quyền không xác định!"),
        BieError::InvalidSectionPerms => tr("Quyền section `.BIE` không xác định!"),
        BieError::SectionFileSizeLargerThanVsize => tr("file_size section lớn hơn vsize!"),
        BieError::SectionOffsetOverflow => tr("Tràn số offset section `.BIE`!"),
        BieError::SectionBeyondFile => tr("Section `.BIE` nằm ngoài tệp!"),
        BieError::SectionVaddrNotAligned => tr("vaddr section `.BIE` không căn 4 KiB!"),
        BieError::SectionVaddrOverflow => tr("Tràn số vaddr section `.BIE`!"),
        BieError::SectionBeyondImage => tr("Section `.BIE` nằm ngoài image_size!"),
        BieError::WxSection => tr("Section `.BIE` vi phạm W^X (WRITE | EXEC)!"),
        BieError::Sha256Mismatch => tr("Sai mã băm SHA-256 của tệp `.BIE`!"),
    }
}

/// Nhãn mẫu nhúng dùng kiểm thử Chặng 10A (x86_64: `SYS_EXIT(0)` qua `syscall`).
pub static SAMPLE_BIE_X64: &[u8] = include_bytes!("bie_sample_x64.bie");
/// Nhãn mẫu nhúng dùng kiểm thử Chặng 10A (x86_32: `int 0x80 exit(0)` qua Compatibility Mode).
pub static SAMPLE_BIE_X86: &[u8] = include_bytes!("bie_sample_x86.bie");

/// Tải và chạy một tệp `.BIE` từ VFS trong không gian `PML4[0]` cô lập.
/// Đây là lõi không hiển thị hộp thoại (dùng cho kiểm thử tự động);
/// `execute_bie_from_vfs` là bọc thì hiển thị kết quả lên GUI.
pub fn bie_load_from_vfs(target: NodeId, fs: &mut Vfs) -> Result<ProcessExitReason, &'static str> {
    let meta = fs.stat(target)?;
    if meta.is_dir {
        return Err(tr("Đường dẫn trỏ đến thư mục, không phải tệp `.BIE`."));
    }
    if meta.size == 0 {
        return Err(tr("Tệp `.BIE` bị rỗng."));
    }
    if meta.size > MAX_BIE_BYTES as u64 {
        return Err(tr("Tệp `.BIE` vượt quá giới hạn nạp 64 MiB."));
    }

    let file_len = meta.size as usize;
    let pages_needed = (file_len + 4095) / 4096;

    {
        let free_frames = FRAME_ALLOCATOR.lock().stats().2;
        if free_frames < pages_needed + 2048 {
            return Err(tr("Không đủ RAM trống để nạp tệp `.BIE`!"));
        }
    }

    // Tất cả thao tác cần slice staging diễn ra trong block này;
    // staging được giải phóng trước khi tạo luồng Ring 3.
    let mut staging = AppStaging::map(APP_STAGING_VA_BASE, APP_STAGING_PML4_INDEX, pages_needed)?;
    let slice = staging.as_mut_slice(file_len)?;

    // Đọc toàn bộ tệp vào vùng staging kernel.
    let mut file = fs.open(target)?;
    let mut offset = 0usize;
    while offset < file_len {
        let chunk = (file_len - offset).min(65536);
        let n = file.read(&mut slice[offset..offset + chunk])?;
        if n == 0 {
            break;
        }
        offset += n;
    }
    if offset < file_len {
        return Err(tr("Không đọc đủ dữ liệu từ tệp `.BIE`."));
    }
    if offset < bie_format::BIE_HEADER_SIZE {
        return Err(tr("Không đọc đủ dữ liệu Header của tệp `.BIE`."));
    }

    // Phân tích + xác thực: magic, version, arch, phạm vi bảng, W^X, SHA-256 payload.
    let parsed: ParsedBie =
        bie_format::parse_bie(&slice[..file_len]).map_err(|e| {
            log_warn!(".BIE: parse lỗi - {}", map_bie_error(e.clone()));
            map_bie_error(e)
        })?;
    let header = parsed.header;
    log_info!(
        ".BIE: nạp {} arch={:?} entry=0x{:016X} base=0x{:016X} image={} sections={} imports={} relocs={} cap_mask=0x{:X}",
        meta.name.text(),
        header.arch,
        header.entry_vaddr,
        header.preferred_base,
        header.image_size,
        parsed.section_count,
        parsed.import_count,
        parsed.reloc_count,
        header.cap_mask,
    );

    let phys_off = phys_memory_offset();
    let is_32bit = header.arch == BieArch::X86_32;

    // Toàn bộ image phải nằm trong không gian User cho phép của kiến trúc.
    let image_aligned = (header.image_size + 4095) & !4095u64;
    validate_user_range(header.preferred_base, image_aligned, is_32bit)?;

    // Kiểm tra không chồng lấn giữa vùng image .BIE và vùng User Stack.
    let stack_virt = if is_32bit {
        BIE_STACK_VIRT_ADDR_32
    } else {
        BIE_STACK_VIRT_ADDR_64
    };
    let stack_end = stack_virt.checked_add(BIE_USER_STACK_SIZE as u64).ok_or("Tràn số vùng stack")?;
    let image_end = header
        .preferred_base
        .checked_add(image_aligned)
        .ok_or("Tràn số image_size")?;
    if header.preferred_base < stack_end && stack_virt < image_end {
        return Err(tr("Vùng image .BIE chồng lấn vùng ngăn xếp User!"));
    }

    let pml4_frame = {
        let mut allocator = FRAME_ALLOCATOR.lock();
        unsafe { create_isolated_process_pml4(phys_off, &mut *allocator)? }
    };
    let pml4_phys = pml4_frame.start_address().as_u64();
    // Ánh xạ section/reloc/import/stack vào PML4[0]. Mọi lỗi sau đây phải
    // destroy pml4_frame để không rò rì khung trang.
    let map_result: Result<(), &'static str> = (|| {
        let mut allocator = FRAME_ALLOCATOR.lock();

        // 1. Ánh xạ từng section vào PML4[0] cô lập theo quyền W^X.
        for i in 0..parsed.section_count {
            let sec = parsed.section_at(&slice[..file_len], i).map_err(map_bie_error)?;
            let vsize = sec.vsize;
            if vsize == 0 {
                continue;
            }
            let mut v = sec.vaddr & !0xFFFu64;
            let v_end = sec.vaddr.checked_add(vsize).ok_or("Tràn số vùng section")?;
            let sec_end = sec
                .vaddr
                .checked_add(sec.file_size)
                .ok_or("Tràn số phạm vi section")?;
            while v < v_end {
                let page = Page::<Size4KiB>::containing_address(VirtAddr::new(v));
                let writable = (sec.perms & perms::WRITE) != 0;
                let executable = (sec.perms & perms::EXEC) != 0;
                let frame = unsafe {
                    ensure_user_page_in_pml4(
                        pml4_frame,
                        phys_off,
                        page,
                        writable,
                        executable,
                        &mut *allocator,
                    )?
                };
                let frame_base = phys_off + frame.start_address().as_u64();
                let copy_start = v.max(sec.vaddr);
                let copy_end = (v + 4096).min(sec_end);
                if copy_end > copy_start {
                    let len = (copy_end - copy_start) as usize;
                    let src_off = sec.file_offset as usize + (copy_start - sec.vaddr) as usize;
                    let data = &slice[src_off..src_off + len];
                    let dst = (frame_base + (copy_start - v)).as_mut_ptr::<u8>();
                    unsafe { ptr::copy_nonoverlapping(data.as_ptr(), dst, len) };
                }
                let zero_start = v.max(sec_end);
                let zero_end = (v + 4096).min(v_end);
                if zero_end > zero_start {
                    let dst = (frame_base + (zero_start - v)).as_mut_ptr::<u8>();
                    unsafe { ptr::write_bytes(dst, 0, (zero_end - zero_start) as usize) };
                }
                v += 4096;
            }
        }

        // 2. Áp relocation (.reloc). Trong v1 delta = 0 (nạp tại preferred_base);
        //    loader vẫn duỗi bảng và kiểm tra từng offset.
        for i in 0..parsed.reloc_count {
            let reloc = parsed.reloc_at(&slice[..file_len], i).map_err(map_bie_error)?;
            if reloc.ty != reloc::ABS64 {
                return Err("Loại relocation .BIE không được hỗ trợ!");
            }
            let patch_addr = header
                .preferred_base
                .checked_add(reloc.offset)
                .ok_or("Tràn số offset relocation")?;
            let image_end = header
                .preferred_base
                .checked_add(header.image_size)
                .ok_or("Tràn số image_size")?;
            if patch_addr.checked_add(8).map_or(true, |e| e > image_end) {
                return Err("Offset relocation nằm ngoài image_size!");
            }
        }

        // 3. Vá bảng Import: Chàng 10A từ chối gói có import.
        for i in 0..parsed.import_count {
            let _ = parsed.import_at(&slice[..file_len], i).map_err(map_bie_error)?;
            return Err(tr("Tệp `.BIE` yêu cầu import dịch vụ Native ABI chưa hỗ trợ (Chàng 10A)!"));
        }

        // 4. Cấp ngăn xếp User (R/W + NX).
        validate_user_range(stack_virt, BIE_USER_STACK_SIZE as u64, is_32bit)?;
        for p in 0..(BIE_USER_STACK_SIZE / 4096) as u64 {
            let page =
                Page::<Size4KiB>::containing_address(VirtAddr::new(stack_virt + p * 4096));
            unsafe {
                ensure_user_page_in_pml4(pml4_frame, phys_off, page, true, false, &mut *allocator)?;
            }
        }

        drop(allocator);
        Ok(())
    })();

    if let Err(e) = map_result {
        let mut allocator = FRAME_ALLOCATOR.lock();
        unsafe {
            destroy_isolated_process_pml4(pml4_frame, phys_off, &mut *allocator);
        }
        return Err(e);
    }

    // Giải phóng staging ngay sau khi nạp xong section/reloc/import/stack,
    // TRƯỚC khi tạo luồng Ring 3.
    drop(slice);
    staging.release();

    let user_cs = match header.arch {
        BieArch::X86_64 => (GDT.1.user_code.0 | 3) as u64,
        BieArch::X86_32 => (GDT.1.user_code_32.0 | 3) as u64,
    };
    let user_ss = (GDT.1.user_data.0 | 3) as u64;
    let user_stack_top = if is_32bit {
        BIE_STACK_VIRT_ADDR_32 + (BIE_USER_STACK_SIZE as u64) - 16
    } else {
        BIE_STACK_VIRT_ADDR_64 + (BIE_USER_STACK_SIZE as u64) - 16
    };

    let thread = Thread::new(
        0,
        "bie_app",
        header.entry_vaddr,
        user_stack_top,
        user_cs,
        user_ss,
    )
    .with_isolated_pml4(pml4_phys)
    .with_runs_left(BIE_WATCHDOG_TICKS);
    scheduler::add_thread(thread);

    log_info!(
        ".BIE: khởi chạy luồng Ring 3 tại 0x{:016X} (arch={:?})",
        header.entry_vaddr,
        header.arch
    );

    let exit_reason =
        run_scheduled_threads_until_idle().unwrap_or(ProcessExitReason::Normal(0));
    Ok(exit_reason)
}

/// Bọc `bie_load_from_vfs` hiển thị kết quả lên GUI qua `AppContext` (gần giống
/// `win32::execute_pe_from_vfs`). Được gọi từ Easy Explorer khi người dùng mở
/// tệp có phần mở rộng `.bie`.
pub fn execute_bie_from_vfs(
    target: NodeId,
    fs: &mut Vfs,
    ctx: &mut AppContext,
) -> Result<&'static str, &'static str> {
    let meta = fs.stat(target)?;
    if meta.is_dir {
        let err = tr("Không thể thực thi thư mục.");
        log_warn!(".BIE: nạp tệp bị từ chối - {}", err);
        return Err(err);
    }

    match bie_load_from_vfs(target, fs) {
        Ok(exit_reason) => match exit_reason {
            ProcessExitReason::Normal(code) => {
                if code == 0 {
                    ctx.open_message_box(
                        TAG_BIE_DIALOG,
                        meta.name.text(),
                        tr("Đã chạy xong ứng dụng .BIE."),
                        DialogIcon::Info,
                        DialogButtons::Ok,
                        0,
                        None,
                    );
                } else {
                    let mut body = crate::ui::fixed_str::FixedStr::<96>::new();
                    let _ = core::write!(
                        body,
                        "{}\n\n({}: {})",
                        tr("Ứng dụng .BIE đã hoàn tất"),
                        tr("Mã thoát"),
                        code
                    );
                    ctx.open_message_box(
                        TAG_BIE_DIALOG,
                        meta.name.text(),
                        body.text(),
                        DialogIcon::Info,
                        DialogButtons::Ok,
                        0,
                        None,
                    );
                }
                Ok(tr("Đã chạy xong ứng dụng .BIE."))
            }
            ProcessExitReason::Fault(fault) => {
                let mut body = crate::ui::fixed_str::FixedStr::<320>::new();
                let _ = core::write!(
                    body,
                    "{} ({})\nRIP=0x{:016X}  RSP=0x{:016X}  CR2=0x{:016X}  mã=0x{:X}",
                    tr("Ứng dụng .BIE gặp lỗi bộ nhớ hoặc lệnh không hợp lệ và đã được đóng an toàn"),
                    fault.tag,
                    fault.rip,
                    fault.rsp,
                    fault.cr2,
                    fault.error_code,
                );
                ctx.open_message_box(
                    TAG_BIE_DIALOG,
                    meta.name.text(),
                    body.text(),
                    DialogIcon::Error,
                    DialogButtons::Ok,
                    0,
                    None,
                );
                Ok(tr("Đã đóng ứng dụng .BIE bị lỗi mà không ảnh hưởng hệ thống."))
            }
            ProcessExitReason::CompatInt80(code) => {
                let mut body = crate::ui::fixed_str::FixedStr::<96>::new();
                let _ = core::write!(
                    body,
                    "{}\n\n({}: {})",
                    tr("Đã chạy xong ứng dụng .BIE (x86 32-bit qua int 0x80)."),
                    tr("Mã thoát"),
                    code
                );
                ctx.open_message_box(
                    TAG_BIE_DIALOG,
                    meta.name.text(),
                    body.text(),
                    DialogIcon::Info,
                    DialogButtons::Ok,
                    0,
                    None,
                );
                Ok(tr("Đã chạy xong ứng dụng .BIE."))
            }
            ProcessExitReason::PreemptBudgetExhausted => {
                ctx.open_message_box(
                    TAG_BIE_DIALOG,
                    meta.name.text(),
                    tr("Ứng dụng .BIE vượt quá thời gian phản hồi tối đa (5 giây) và đã được dừng an toàn."),
                    DialogIcon::Warning,
                    DialogButtons::Ok,
                    0,
                    None,
                );
                Ok(tr("Đã dừng ứng dụng .BIE quá thời gian chờ."))
            }
            _ => Ok(tr("Đã chạy xong ứng dụng .BIE.")),
        },
        Err(err) => {
            log_warn!(".BIE: nạp tệp {} thất bại - {}", meta.name.text(), err);
            let mut body = crate::ui::fixed_str::FixedStr::<256>::new();
            let _ = write!(body, "{}: {}", tr("Không thể chạy ứng dụng .BIE"), err);
            ctx.open_message_box(
                TAG_BIE_DIALOG,
                meta.name.text(),
                body.text(),
                DialogIcon::Error,
                DialogButtons::Ok,
                0,
                None,
            );
            Err(err)
        }
    }
}

/// Kiểm tra tên tệp có phần mở rộng `.bie` (không phân biệt hoa thường) hay không.
pub fn is_bie_filename(name: &str) -> bool {
    name.len() >= 4 && name[name.len() - 4..].eq_ignore_ascii_case(".bie")
}
