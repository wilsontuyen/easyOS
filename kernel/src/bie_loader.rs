//! `.BIE` Loader tối giản cho nhân Easy OS (ADR-010, Chặng 10A).
//!
//! Đọc tệp `.BIE` từ VFS, xác thực header/SHA-256/W^X/cap_mask (Zero-Trust),
//! ánh xạ section vào không gian `PML4[0]` cô lập, áp relocation và dịch vụ
//! Native ABI, rồi khởi chạy luồng Ring 3 tại `entry_vaddr`.
//!
//! Không ghi log ra Serial (dùng `log_info!`/`log_warn!` → System Log, tuân
//! theo `AI_RULES.md` §8.3).

use crate::app_staging::AppStaging;
use crate::bie_abi::{ABI_GATEWAY_ID, ABI_THUNK_VA, THUNK_STUB_SIZE, set_process_cmd_line};
use bie_format::{self, cap_mask, perms, reloc, service, BieArch, BieError, ParsedBie};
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

use x86_64::structures::paging::{Page, PageTableFlags, PhysFrame, Size4KiB};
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

/// Số trang thunk Native ABI tối đa (mỗi import occupies 1 trang 4 KiB tại `ABI_THUNK_VA`).
const MAX_IMPORT_THUNKS: usize = 64;

/// Kích thước ngăn xếp User dành cho ứng dụng `.BIE` (16 KiB, R/W + NX).
const BIE_USER_STACK_SIZE: usize = 16 * 1024;

/// Ghi `val` dưới dạng hex viết hoa (không tiền tố `0x`) vào `buf` (16 byte,
/// đủ cho u64), trả về `&str` trỏ vào `buf` (không cấp phát Kernel Heap).
fn fmt_hex_u64(val: u64, buf: &mut [u8; 16]) -> &str {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut n = val;
    let mut pos = buf.len();
    if n == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while n > 0 {
            pos -= 1;
            buf[pos] = HEX[(n & 0xF) as usize];
            n >>= 4;
        }
    }
    core::str::from_utf8(&buf[pos..]).unwrap()
}

/// Ghi `val` dưới dạng số thập phân vào `buf`, trả về `&str` trỏ vào `buf`
/// (không cấp phát Kernel Heap).
fn fmt_dec_u32(val: u32, buf: &mut [u8; 16]) -> &str {
    let mut n = val as u64;
    let mut pos = buf.len();
    if n == 0 {
        pos -= 1;
        buf[pos] = b'0';
    } else {
        while n > 0 {
            pos -= 1;
            buf[pos] = b'0' + (n % 10) as u8;
            n /= 10;
        }
    }
    core::str::from_utf8(&buf[pos..]).unwrap()
}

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
        BieError::NotSigned => tr("Tệp `.BIE` chưa được ký Ed25519!"),
        BieError::InvalidSignature => tr("Chữ ký Ed25519 của tệp `.BIE` không hợp lệ!"),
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
            log_warn!(".BIE: parse lỗi - {}", map_bie_error(e));
            map_bie_error(e)
        })?;
    let header = parsed.header;
    // Định dạng trước các giá trị số thành chuỗi (tránh log_template bỏ qua
    // định dạng {:016X}/{:X} và giới hạn 8 tham số), không cấp phát Kernel Heap.
    let mut entry_buf = [0u8; 16];
    let entry_hex = fmt_hex_u64(header.entry_vaddr, &mut entry_buf);
    let mut base_buf = [0u8; 16];
    let base_hex = fmt_hex_u64(header.preferred_base, &mut base_buf);
    let mut cap_buf = [0u8; 16];
    let cap_hex = fmt_hex_u64(header.cap_mask as u64, &mut cap_buf);
    let mut sec_buf = [0u8; 16];
    let sec_s = fmt_dec_u32(parsed.section_count as u32, &mut sec_buf);
    let mut imp_buf = [0u8; 16];
    let imp_s = fmt_dec_u32(parsed.import_count as u32, &mut imp_buf);
    let mut rel_buf = [0u8; 16];
    let rel_s = fmt_dec_u32(parsed.reloc_count as u32, &mut rel_buf);
    // Gộp sections/imports/relocs thành một chuỗi "sec/imp/rel" để giữ <= 8 tham số.
    let mut combined_buf = [0u8; 48];
    let mut pos = 0;
    combined_buf[..sec_s.len()].copy_from_slice(sec_s.as_bytes());
    pos += sec_s.len();
    combined_buf[pos] = b'/';
    pos += 1;
    combined_buf[pos..pos + imp_s.len()].copy_from_slice(imp_s.as_bytes());
    pos += imp_s.len();
    combined_buf[pos] = b'/';
    pos += 1;
    combined_buf[pos..pos + rel_s.len()].copy_from_slice(rel_s.as_bytes());
    pos += rel_s.len();
    let sec_imp_rel = core::str::from_utf8(&combined_buf[..pos]).unwrap();
    log_info!(
        ".BIE: nạp {} arch={} entry=0x{} base=0x{} image={} sec/imp/rel={} cap_mask=0x{}",
        meta.name.text(),
        header.arch,
        entry_hex,
        base_hex,
        header.image_size,
        sec_imp_rel,
        cap_hex,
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

        // 3. Vá bảng Import: xác thực `cap_mask` từng dịch vụ (Zero-Trust),
        //    cấp trang thunk R+X (không W) trong PML4[0] của tiến trình, sinh
        //    stub máy gọi và vá `patch_vaddr` vào địa chỉ thunk.
        if parsed.import_count as usize > MAX_IMPORT_THUNKS {
            return Err(tr("Quá nhiều import `.BIE` (tối đa 64)!"));
        }
        for i in 0..parsed.import_count {
            let imp = parsed.import_at(&slice[..file_len], i).map_err(map_bie_error)?;

            // 3a. Zero-Trust: easy.sys/easy.mem luôn được phép trong sandbox;
            //     easy.vfs/easy.ui/easy.net yêu cầu bit tương ứng trong cap_mask.
            // Thunk x86_64 (`syscall`) không dùng được ở chế độ 32-bit.
            if header.arch == BieArch::X86_32 {
                return Err(tr("Tệp `.BIE` x86_32 không được phép khai báo dịch vụ import Native ABI!"));
            }
            match imp.service_id {
                service::EASY_SYS | service::EASY_MEM => {}
                service::EASY_VFS => {
                    if (header.cap_mask & cap_mask::VFS) == 0 {
                        return Err(tr("Tệp `.BIE` gọi easy.vfs nhưng không khai báo quyền VFS trong cap_mask!"));
                    }
                }
                service::EASY_UI => {
                    if (header.cap_mask & cap_mask::UI) == 0 {
                        return Err(tr("Tệp `.BIE` gọi easy.ui nhưng không khai báo quyền UI trong cap_mask!"));
                    }
                }
                service::EASY_NET => {
                    if (header.cap_mask & cap_mask::NET) == 0 {
                        return Err(tr("Tệp `.BIE` gọi easy.net nhưng không khai báo quyền NET trong cap_mask!"));
                    }
                }
                // Dịch vụ chưa biết (chưa có trong Easy OS Native ABI): loader vẫn sinh
                // thunk gọi cổng Native ABI; tại runtime, `bie_abi::abi_dispatch` trả
                // `E_UNSUPPORTED` sạch về Ring 3 và kích hoạt Adaptive Fallback
                // (ghi Nhật ký hệ thống 1 lần + toast GUI) thay vì từ chối gói `.BIE`.
                _ => {}
            }

            // 3b. Cấp trang thunk R+X (W^X: không có WRITE) tại ABI_THUNK_VA + slot*THUNK_STUB_SIZE.
            let thunk_va = ABI_THUNK_VA
                .checked_add((i as u64) * THUNK_STUB_SIZE as u64)
                .ok_or("Tràn số vùng thunk Native ABI!")?;
            let thunk_page = Page::<Size4KiB>::containing_address(VirtAddr::new(thunk_va));
            let thunk_frame = unsafe {
                ensure_user_page_in_pml4(
                    pml4_frame,
                    phys_off,
                    thunk_page,
                    false, // writable = false (W^X: thunk chỉ đọc/thực thi)
                    true,  // executable
                    &mut *allocator,
                )?
            };
            // Thunk nằm ở đầu trang (thunk_va căn 4 KiB vì ABI_THUNK_VA căn 4 KiB
            // và THUNK_STUB_SIZE chia hết cho 4096? Không — nên phải cộng offset trong trang.
            let thunk_paddr =
                thunk_frame.start_address().as_u64() + (thunk_va & 0xFFFu64);
            let stub = unsafe {
                core::slice::from_raw_parts_mut(
                    (phys_off + thunk_paddr).as_mut_ptr::<u8>(),
                    THUNK_STUB_SIZE,
                )
            };
            emit_thunk_stub(stub, imp.service_id as u64, imp.fn_id as u64, imp.call_conv)
                .map_err(|_| tr("Không thể sinh mã stub thunk Native ABI!"))?;

            // 3c. Vá patch_vaddr: chỉ ghi nếu toàn vùng nằm trong trang User có cờ WRITABLE.
            let patch_addr = imp.patch_vaddr;
            if !user_vaddr_writable_range(pml4_frame, phys_off, patch_addr, 8) {
                return Err(tr("Vùng vá import `.BIE` không ghi được hoặc nằm ngoài không gian User!"));
            }
            let patch_paddr = paddr_of_user_vaddr(pml4_frame, phys_off, patch_addr)
                .ok_or("Vùng vá import `.BIE` không được ánh xạ trong PML4[0]!")?;
            unsafe {
                core::ptr::write_unaligned(
                    (phys_off + patch_paddr).as_mut_ptr::<u64>(),
                    thunk_va,
                );
            }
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
    .with_cap_mask(header.cap_mask)
    .with_isolated_pml4(pml4_phys)
    .with_runs_left(BIE_WATCHDOG_TICKS);
    // Gán chuỗi dòng lệnh (tên tệp .BIE) theo CR3 = PML4[0] của tiến trình,
    // để `easy.sys::GET_CMD_LINE` đọc được tên tệp/dòng lệnh tại runtime
    // (không cấp phát Kernel Heap, không ghi Serial).
    set_process_cmd_line(pml4_phys, meta.name.text());
    scheduler::add_thread(thread);

    let mut entry_buf = [0u8; 16];
    let entry_hex = fmt_hex_u64(header.entry_vaddr, &mut entry_buf);
    log_info!(
        ".BIE: khởi chạy luồng Ring 3 tại 0x{} (arch={})",
        entry_hex,
        header.arch,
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

/// Sinh mã máy stub cho một thunk Native ABI vào `buf` (tối thiểu 18 byte).
/// Quy ước stub (x86_64 syscall):
///   mov eax, imm32 ABI_GATEWAY_ID   ; mã cổng Native ABI
///   mov edi, imm32 service_id       ; dịch vụ Native ABI
///   mov esi, imm32 fn_id            ; hàm số trong dịch vụ
///   syscall                         ; vào kernel qua cổng ABI_GATEWAY_ID
///   ret
/// Đối số của hàm dịch vụ (fd, buffer, …) caller đã thiết lập theo `call_conv`
/// trước khi gọi thunk; `syscall` bảo toàn RDX nên `user_arg1` vẫn intact khi
/// `abi_dispatch` đọc arg1 từ RDX. `call_conv` được giữ để tương thích với bảng
/// import `.BIE` nhưng stub hiện tại chỉ hỗ trợ syscall x86_64.
fn emit_thunk_stub(buf: &mut [u8], _service_id: u64, _fn_id: u64, _call_conv: u8) -> Result<(), &'static str> {
    if buf.len() < 18 {
        return Err("Buffer stub thunk Native ABI quá nhỏ!");
    }
    buf[0] = 0xB8; // mov eax, imm32
    buf[1..5].copy_from_slice(&(ABI_GATEWAY_ID as u32).to_le_bytes());
    buf[5] = 0xBF; // mov edi, imm32
    buf[6..10].copy_from_slice(&(_service_id as u32).to_le_bytes());
    buf[10] = 0xBE; // mov esi, imm32
    buf[11..15].copy_from_slice(&(_fn_id as u32).to_le_bytes());
    buf[15] = 0x0F;
    buf[16] = 0x05; // syscall
    buf[17] = 0xC3; // ret
    Ok(())
}

/// Kiểm tra `[vaddr, vaddr + len)` nằm hoàn toàn trong các trang User có cờ
/// `PRESENT | WRITABLE | USER_ACCESSIBLE` của `PML4[0]` (có thể ghi an toàn).
fn user_vaddr_writable_range(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    vaddr: u64,
    len: u64,
) -> bool {
    let end = match vaddr.checked_add(len) {
        Some(e) => e,
        None => return false,
    };
    let mut v = vaddr;
    while v < end {
        let page_start = v & !4095u64;
        let Some(flags) = crate::bie_abi::walk_leaf(pml4_frame, phys_off, page_start).map(|(f, _)| f) else {
            return false;
        };
        if !flags.contains(
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE,
        ) {
            return false;
        }
        v = page_start + 4096;
    }
    true
}

/// Dịch địa chỉ ảo User sang địa chỉ vật lý trong `PML4[0]` (không kiểm tra quyền).
fn paddr_of_user_vaddr(
    pml4_frame: PhysFrame<Size4KiB>,
    phys_off: VirtAddr,
    vaddr: u64,
) -> Option<u64> {
    let frame = crate::bie_abi::walk_leaf(pml4_frame, phys_off, vaddr).map(|(_, f)| f)?;
    Some(frame.start_address().as_u64() + (vaddr & 4095))
}
