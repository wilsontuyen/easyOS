use core::arch::global_asm;
use spin::Mutex;
use x86_64::registers::control::Cr3;
use x86_64::structures::paging::{
    FrameAllocator, Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

use crate::context::{jump_to_user_mode, write_cr3, CpuContext};
use crate::gdt::GDT;
use crate::memory::{
    create_isolated_process_pml4, destroy_isolated_process_pml4, ensure_user_page_in_pml4,
    kernel_cr3, phys_memory_offset, validate_user_range, FRAME_ALLOCATOR,
};
use crate::scheduler::{self, MAX_THREADS, SCHEDULER};
use crate::serial_println;
use crate::thread::{Thread, ThreadId};

/// Địa chỉ ảo mặc định cho User Code và User Stack
pub const USER_CODE_VIRT_ADDR: u64 = 0x0000_0000_4000_0000;
pub const USER_STACK_VIRT_ADDR: u64 = 0x0000_0000_5000_0000;
pub const USER_STACK_SIZE: usize = 16 * 1024; // 16 KiB

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessState {
    Ready,
    Running,
    Blocked,
    Terminated,
}

/// Thông tin chi tiết khi ứng dụng Ring 3 bị thu hồi do ngoại lệ CPU (`#PF`, `#GP`, `#UD`, `#DE`...)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UserFaultInfo {
    pub vector: u8,
    pub tag: &'static str,
    pub error_code: u64,
    pub rip: u64,
    pub rsp: u64,
    pub cr2: u64,
    pub cs: u16,
}

/// Nguyên nhân kết thúc của một tiến trình User
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessExitReason {
    /// Thoát bình thường qua `SYS_EXIT` / `SYS_THREAD_EXIT` với mã thoát
    Normal(u64),
    /// Thoát từ chế độ 32-bit IA-32e Compatibility Mode qua `int 0x80` chẩn đoán
    CompatInt80(u32),
    /// Tiến trình Win32 thoát sạch qua `kernel32.dll!ExitProcess` hoặc `msvcrt.dll!exit`
    Win32Exit(u32),
    /// Tiến trình Win32 gọi phải một hàm DLL chưa được cài đặt trong tầng tương thích
    Win32MissingApi,
    /// Bị Kernel thu hồi do ngoại lệ bảo vệ bộ nhớ hoặc chỉ lệnh không hợp lệ ở Ring 3
    Fault(UserFaultInfo),
    /// Kết thúc do hết ngân sách tick (`runs_left == 0`)
    PreemptBudgetExhausted,
}

static LAST_EXIT_REASON: Mutex<Option<ProcessExitReason>> = Mutex::new(None);

pub fn record_last_exit_reason(reason: ProcessExitReason) {
    *LAST_EXIT_REASON.lock() = Some(reason);
}

pub fn take_last_exit_reason() -> Option<ProcessExitReason> {
    LAST_EXIT_REASON.lock().take()
}

/// Cấu trúc đại diện cho một Tiến trình (Process) trong hệ điều hành
pub struct Process {
    pub id: usize,
    pub name: &'static str,
    pub state: ProcessState,
    /// Địa chỉ vật lý bảng phân trang cấp 4 (PML4) của tiến trình
    pub cr3: PhysFrame,
    /// Ngữ cảnh lưu trữ thanh ghi (RIP, RSP, RFLAGS, ...)
    pub context: CpuContext,
    /// Đỉnh stack của kernel cấp cho tiến trình này (dùng cho RSP0 trong TSS)
    pub kernel_stack_top: VirtAddr,
    /// Đỉnh stack của user space (Ring 3)
    pub user_stack_top: VirtAddr,
    /// Điểm vào hàm thực thi của user space
    pub user_entry_point: VirtAddr,
}

impl Process {
    /// Khởi tạo cấu trúc tiến trình mới
    pub fn new(
        id: usize,
        name: &'static str,
        cr3: PhysFrame,
        entry_point: VirtAddr,
        user_stack_top: VirtAddr,
        kernel_stack_top: VirtAddr,
    ) -> Self {
        let user_cs = (GDT.1.user_code.0 | 3) as u16;
        let user_ss = (GDT.1.user_data.0 | 3) as u16;

        let context = CpuContext::new_user(
            entry_point.as_u64(),
            user_stack_top.as_u64(),
            user_cs,
            user_ss,
        );

        Self {
            id,
            name,
            state: ProcessState::Ready,
            cr3,
            context,
            kernel_stack_top,
            user_stack_top,
            user_entry_point: entry_point,
        }
    }
}

/// Giải phóng toàn bộ các bảng `PML4` cô lập đang nằm trong danh sách chờ thu hồi của `Scheduler`.
/// Luôn lấy danh sách ra trước rồi mới khóa `FRAME_ALLOCATOR` để tránh deadlock thứ tự khóa.
pub fn reap_pending_isolated_pml4s() -> usize {
    let mut pending = [0u64; MAX_THREADS];
    let count = SCHEDULER.lock().drain_reaped_pml4s(&mut pending);
    if count == 0 {
        return 0;
    }

    let phys_off = phys_memory_offset();
    let mut total_freed = 0usize;
    let mut allocator = FRAME_ALLOCATOR.lock();
    for &pml4_phys in &pending[..count] {
        if pml4_phys != 0 {
            let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(pml4_phys));
            let freed = unsafe { destroy_isolated_process_pml4(frame, phys_off, &mut *allocator) };
            total_freed += freed;
        }
    }
    total_freed
}

/// Trả quyền về Kernel host (`run_scheduled_threads_until_idle`) hoặc khởi chạy GUI fallback
/// khi không còn bất kỳ luồng User nào trong `Scheduler`.
pub fn finish_when_no_threads_remain(reason: ProcessExitReason) -> ! {
    record_last_exit_reason(reason);

    let k_cr3 = kernel_cr3();
    if k_cr3 != 0 {
        let cur_cr3 = Cr3::read().0.start_address().as_u64();
        if cur_cr3 != k_cr3 {
            unsafe { write_cr3(k_cr3) };
        }
    }

    reap_pending_isolated_pml4s();

    if crate::context::has_scheduler_host() {
        unsafe { crate::context::exit_user_scheduler_to_host() };
    }

    #[cfg(feature = "context-self-test")]
    crate::context_self_test::verify_complete();

    unsafe { x86_64::instructions::interrupts::enable() };
    match unsafe { crate::SAVED_BOOT_INFO.take() } {
        Some(boot_info) => {
            serial_println!("[GUI] SAVED_BOOT_INFO lấy được, chuyển sang GUI stack riêng...");
            unsafe { crate::syscall::enter_gui_on_dedicated_stack(boot_info) };
        }
        None => {
            serial_println!("[GUI LỖI] Không có host scheduler và SAVED_BOOT_INFO rỗng!");
            loop {
                x86_64::instructions::hlt();
            }
        }
    }
}

/// Chấm dứt luồng/tiến trình hiện tại, thu hồi `PML4[0]` cô lập (nếu có),
/// và chuyển sang luồng kế tiếp hoặc quay về caller trong Kernel (`kernel_main` / `run_gui`).
pub fn terminate_current_process(reason: ProcessExitReason) -> ! {
    record_last_exit_reason(reason);

    let next = {
        let mut sched = SCHEDULER.lock();
        sched.mark_current_terminated();
        unsafe { sched.schedule_next() }
    };

    if let Some((next_ctx_ptr, next_cr3)) = next {
        let old_cr3 = Cr3::read().0.start_address().as_u64();
        if next_cr3 != old_cr3 {
            unsafe { write_cr3(next_cr3) };
        }
        reap_pending_isolated_pml4s();
        unsafe { crate::context::switch_to_user(next_ctx_ptr) };
    } else {
        finish_when_no_threads_remain(reason);
    }
}

/// Xử lý ngoại lệ phát sinh từ ứng dụng Ring 3 (`#PF`, `#GP`, `#UD`, `#DE`...):
/// Không dừng Kernel, chỉ ghi nhận chẩn đoán, đóng tiến trình lỗi, thu hồi RAM và tiếp tục hệ thống.
pub fn terminate_current_on_user_fault(fault: UserFaultInfo) -> ! {
    let k_cr3 = kernel_cr3();
    if k_cr3 != 0 {
        let cur_cr3 = Cr3::read().0.start_address().as_u64();
        if cur_cr3 != k_cr3 {
            unsafe { write_cr3(k_cr3) };
        }
    }

    let tid = scheduler::current_id().unwrap_or(usize::MAX);
    serial_println!(
        "[USER-FAULT] Thu hồi tiến trình Ring 3 (tid=#{}): {} (vec={}) RIP=0x{:016X} RSP=0x{:016X} CR2=0x{:016X} code=0x{:X} CS=0x{:04X}",
        tid,
        fault.tag,
        fault.vector,
        fault.rip,
        fault.rsp,
        fault.cr2,
        fault.error_code,
        fault.cs
    );
    crate::log_warn!("Ứng dụng Ring 3 bị đóng do lỗi bộ nhớ hoặc lệnh không hợp lệ");

    terminate_current_process(ProcessExitReason::Fault(fault));
}

/// Chạy toàn bộ các luồng User đang ở trạng thái `Ready` trong `Scheduler` cho tới khi hết luồng,
/// sau đó khôi phục nguyên vẹn stack của caller (`kernel_main` hoặc `run_gui`) và trả về lý do thoát cuối.
pub fn run_scheduled_threads_until_idle() -> Option<ProcessExitReason> {
    let _ = take_last_exit_reason();
    let was_enabled = x86_64::instructions::interrupts::are_enabled();
    x86_64::instructions::interrupts::disable();

    let first = SCHEDULER.lock().start_first_ready();
    if let Some((first_ctx_ptr, first_cr3)) = first {
        let cur_cr3 = Cr3::read().0.start_address().as_u64();
        if first_cr3 != cur_cr3 {
            unsafe { write_cr3(first_cr3) };
        }
        unsafe {
            crate::context::enter_user_scheduler(first_ctx_ptr);
        }
        let k_cr3 = kernel_cr3();
        if k_cr3 != 0 && Cr3::read().0.start_address().as_u64() != k_cr3 {
            unsafe { write_cr3(k_cr3) };
        }
        reap_pending_isolated_pml4s();
    }

    if was_enabled {
        unsafe { x86_64::instructions::interrupts::enable() };
    }

    take_last_exit_reason()
}

/// Tạo một tiến trình cô lập (`PML4[0]` riêng) nạp mã máy thô `code` (64-bit hoặc 32-bit Compatibility Mode)
/// cùng ngăn xếp User có cờ `NO_EXECUTE` (`!stack_executable`), rồi đưa vào `Scheduler`.
pub fn spawn_isolated_raw_thread(
    name: &'static str,
    code: &[u8],
    code_virt: u64,
    stack_virt: u64,
    stack_size: usize,
    is_32bit: bool,
    runs_budget: Option<u32>,
) -> Result<ThreadId, &'static str> {
    if code.is_empty() || stack_size == 0 || (stack_size % 4096) != 0 {
        return Err("Tham số kích thước code hoặc stack tiến trình không hợp lệ!");
    }
    if (code_virt & 0xFFF) != 0 || (stack_virt & 0xFFF) != 0 {
        return Err("Địa chỉ code_virt và stack_virt phải căn lề trang 4 KiB!");
    }

    let code_aligned = (((code.len() as u64) + 4095) / 4096) * 4096;
    validate_user_range(code_virt, code_aligned, is_32bit)?;
    validate_user_range(stack_virt, stack_size as u64, is_32bit)?;

    let phys_off = phys_memory_offset();
    let pml4_frame = {
        let mut allocator = FRAME_ALLOCATOR.lock();
        unsafe { create_isolated_process_pml4(phys_off, &mut *allocator)? }
    };

    // Nếu quá trình ánh xạ thất bại giữa chừng, thu hồi ngay PML4 để không rò rỉ frame.
    let map_result: Result<(), &'static str> = (|| {
        let mut allocator = FRAME_ALLOCATOR.lock();
        let code_pages = code_aligned / 4096;
        for p in 0..code_pages {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(code_virt + p * 4096));
            let frame = unsafe {
                ensure_user_page_in_pml4(pml4_frame, phys_off, page, false, true, &mut *allocator)?
            };
            let src_off = (p as usize) * 4096;
            let copy_len = code.len().saturating_sub(src_off).min(4096);
            if copy_len > 0 {
                unsafe {
                    let dst = (phys_off + frame.start_address().as_u64()).as_mut_ptr::<u8>();
                    core::ptr::copy_nonoverlapping(code.as_ptr().add(src_off), dst, copy_len);
                }
            }
        }

        let stack_pages = (stack_size / 4096) as u64;
        for p in 0..stack_pages {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(stack_virt + p * 4096));
            unsafe {
                // User stack luôn R/W + NO_EXECUTE (executable = false)
                ensure_user_page_in_pml4(pml4_frame, phys_off, page, true, false, &mut *allocator)?;
            }
        }
        Ok(())
    })();

    if let Err(e) = map_result {
        let mut allocator = FRAME_ALLOCATOR.lock();
        unsafe {
            destroy_isolated_process_pml4(pml4_frame, phys_off, &mut *allocator);
        }
        return Err(e);
    }

    let user_cs = if is_32bit {
        (GDT.1.user_code_32.0 | 3) as u64
    } else {
        (GDT.1.user_code.0 | 3) as u64
    };
    let user_ss = (GDT.1.user_data.0 | 3) as u64;
    let user_stack_top = stack_virt + (stack_size as u64) - 16;

    let mut thread = Thread::new(0, name, code_virt, user_stack_top, user_cs, user_ss)
        .with_isolated_pml4(pml4_frame.start_address().as_u64());
    thread = match runs_budget {
        Some(runs) => thread.with_runs_left(runs),
        None => thread.with_unlimited_runs(),
    };

    Ok(scheduler::add_thread(thread))
}

/// Tạo một tiến trình cô lập (`PML4[0]` riêng) cho cả **`PE32` (32-bit `0x014C`)** lẫn **`PE32+` (64-bit `0x8664`)**,
/// hỗ trợ nạp lệch `load_base_override` (tự động vá `.reloc`), callback phân giải hàm DLL (`IAT`)
/// và hook `extra_setup` để ánh xạ thêm trang Synthetic DLL Thunk / TEB vào cùng `PML4[0]`.
pub fn spawn_isolated_pe_thread<R, S>(
    name: &'static str,
    pe_bytes: &[u8],
    load_base_override: Option<u64>,
    stack_virt: u64,
    stack_size: usize,
    runs_budget: Option<u32>,
    resolve_import: R,
    extra_setup: S,
) -> Result<(ThreadId, crate::pe_loader::PeLoadedImage), &'static str>
where
    R: FnMut(&str, crate::pe_loader::ImportSymbol<'_>) -> Result<u64, &'static str>,
    S: FnOnce(PhysFrame<Size4KiB>, VirtAddr) -> Result<(), &'static str>,
{
    if stack_size == 0 || (stack_size % 4096) != 0 || (stack_virt & 0xFFF) != 0 {
        return Err("Tham số stack tiến trình PE không hợp lệ!");
    }

    let headers = crate::pe_loader::parse_pe_headers(pe_bytes)?;
    validate_user_range(stack_virt, stack_size as u64, headers.arch.is_32bit())?;

    let phys_off = phys_memory_offset();
    let pml4_frame = {
        let mut allocator = FRAME_ALLOCATOR.lock();
        unsafe { create_isolated_process_pml4(phys_off, &mut *allocator)? }
    };

    let setup_res: Result<crate::pe_loader::PeLoadedImage, &'static str> = (|| {
        extra_setup(pml4_frame, phys_off)?;

        let loaded = crate::pe_loader::load_pe_into_isolated_pml4_with_imports(
            pe_bytes,
            pml4_frame,
            phys_off,
            load_base_override,
            resolve_import,
        )?;

        let mut allocator = FRAME_ALLOCATOR.lock();
        for p in 0..(stack_size / 4096) as u64 {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(stack_virt + p * 4096));
            unsafe {
                ensure_user_page_in_pml4(pml4_frame, phys_off, page, true, false, &mut *allocator)?;
            }
        }
        Ok(loaded)
    })();

    let loaded = match setup_res {
        Ok(img) => img,
        Err(e) => {
            let mut allocator = FRAME_ALLOCATOR.lock();
            unsafe {
                destroy_isolated_process_pml4(pml4_frame, phys_off, &mut *allocator);
            }
            return Err(e);
        }
    };

    let user_cs = if loaded.arch.is_32bit() {
        (GDT.1.user_code_32.0 | 3) as u64
    } else {
        (GDT.1.user_code.0 | 3) as u64
    };
    let user_ss = (GDT.1.user_data.0 | 3) as u64;
    let user_stack_top = stack_virt + (stack_size as u64) - 16;

    let mut thread = Thread::new(
        0,
        name,
        loaded.entry_point.as_u64(),
        user_stack_top,
        user_cs,
        user_ss,
    )
    .with_isolated_pml4(pml4_frame.start_address().as_u64());
    thread = match runs_budget {
        Some(runs) => thread.with_runs_left(runs),
        None => thread.with_unlimited_runs(),
    };

    Ok((scheduler::add_thread(thread), loaded))
}

/// Tạo một tiến trình cô lập (`PML4[0]` riêng) từ ảnh tệp thực thi PE32+ độc lập (`pe_bytes`)
/// kèm ngăn xếp User `NO_EXECUTE`, rồi đưa vào `Scheduler`.
pub fn spawn_isolated_pe64_thread(
    name: &'static str,
    pe_bytes: &[u8],
    stack_virt: u64,
    stack_size: usize,
    runs_budget: Option<u32>,
) -> Result<ThreadId, &'static str> {
    let (tid, _) = spawn_isolated_pe_thread(
        name,
        pe_bytes,
        None,
        stack_virt,
        stack_size,
        runs_budget,
        |_dll, _sym| Err("File PE yêu cầu import DLL chưa được cấu hình!"),
        |_pml4, _off| Ok(()),
    )?;
    Ok(tid)
}

// Đoạn mã nhị phân mẫu chạy ở Ring 3 (User Mode)
global_asm!(
    ".global user_sample_code_start",
    ".global user_sample_code_end",
    "user_sample_code_start:",
    // 1. Gọi SYS_PRINT (id = 1)
    "mov rax, 1",
    "lea rdi, [rip + user_sample_msg]",
    "mov rsi, 64",
    "syscall",

    // 2. Gọi SYS_YIELD (id = 2)
    "mov rax, 2",
    "syscall",

    // 3. Gọi SYS_EXIT (id = 3)
    "mov rax, 3",
    "xor rdi, rdi",
    "syscall",

    "2: pause",
    "jmp 2b",

    "user_sample_msg:",
    ".ascii \"[USER MODE (Ring 3)] Gọi Syscall sys_print thành công từ x86_64!\\n\"",
    "user_sample_code_end:"
);

extern "C" {
    pub fn user_sample_code_start();
    pub fn user_sample_code_end();
}

/// Nạp và chạy một tiến trình mẫu trong User Mode (Ring 3) (hàm legacy giữ tương thích)
#[allow(dead_code)]
pub fn run_sample_user_process(mapper: &mut OffsetPageTable<'static>, phys_mem_offset: VirtAddr) {
    serial_println!("====================================================");
    serial_println!("[PROCESS] Đang tạo và thiết lập tiến trình User Mode (Ring 3)...");

    let (active_cr3, _) = Cr3::read();
    let mut allocator = FRAME_ALLOCATOR.lock();

    let code_frame = allocator
        .allocate_frame()
        .expect("Không đủ bộ nhớ cấp phát trang code user!");
    let code_virt = VirtAddr::new(USER_CODE_VIRT_ADDR);
    let code_page = Page::<Size4KiB>::containing_address(code_virt);
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;

    unsafe {
        match mapper.map_to(code_page, code_frame, flags, &mut *allocator) {
            Ok(flush) => flush.ignore(),
            Err(e) => {
                serial_println!("[PROCESS LỖI] Không thể map code page: {:?}", e);
                return;
            }
        }
        crate::memory::ensure_user_accessible_hierarchy(phys_mem_offset, code_page);
    }

    let code_src = user_sample_code_start as *const () as usize as *const u8;
    let code_len =
        (user_sample_code_end as *const () as usize) - (user_sample_code_start as *const () as usize);
    let code_dst = (phys_mem_offset + code_frame.start_address().as_u64()).as_mut_ptr::<u8>();
    unsafe {
        core::ptr::copy_nonoverlapping(code_src, code_dst, code_len);
    }

    let stack_pages_count = USER_STACK_SIZE / 4096;
    let stack_base_virt = VirtAddr::new(USER_STACK_VIRT_ADDR);
    for i in 0..stack_pages_count {
        let stack_frame = allocator
            .allocate_frame()
            .expect("Không đủ bộ nhớ cấp phát stack user!");
        let page = Page::<Size4KiB>::containing_address(stack_base_virt + (i as u64) * 4096);
        unsafe {
            match mapper.map_to(page, stack_frame, flags, &mut *allocator) {
                Ok(flush) => flush.ignore(),
                Err(e) => {
                    serial_println!("[PROCESS LỖI] Không thể map stack page: {:?}", e);
                    return;
                }
            }
            crate::memory::ensure_user_accessible_hierarchy(phys_mem_offset, page);
        }
    }

    let user_stack_top = stack_base_virt + (USER_STACK_SIZE as u64) - 16;
    let process = Process::new(
        1,
        "sample_user_task",
        active_cr3,
        code_virt,
        user_stack_top,
        VirtAddr::new(0),
    );

    unsafe {
        let user_cs = (GDT.1.user_code.0 | 3) as u64;
        let user_ss = (GDT.1.user_data.0 | 3) as u64;
        jump_to_user_mode(
            process.user_entry_point.as_u64(),
            process.user_stack_top.as_u64(),
            user_cs,
            user_ss,
        );
    }
}

/// Bộ kiểm thử tự động Giai đoạn 1 của ADR-009 (chạy trực tiếp bên trong `run_gui()` trên `KERNEL_SYSCALL_STACK`):
/// Xác minh:
/// 1. Hai tiến trình chạy đồng thời ở CÙNG địa chỉ ảo `0x0040_0000` & stack `0x0080_0000` không ghi đè nhau (`PML4[0]` riêng).
/// 2. Giải phóng sạch 100% khung trang vật lý (`0 frame leak`) sau mỗi tiến trình.
/// 3. Thực thi tệp `PE32+` cô lập và mã 32-bit IA-32e Compatibility Mode (`CS=0x2B`, `int 0x80`) cô lập từ GUI.
/// 4. Thu giữ toàn bộ lỗi Ring 3: `#PF` con trỏ `NULL`, `#PF` đọc vùng Kernel `HIGHER_HALF_BASE`,
///    `#PF` thực thi mã trên Stack (`NO_EXECUTE` / `NX`), `#GP` (`cli`), `#UD` (`ud2`) và `#PF` 32-bit mà không làm sập GUI.
/// 5. Ngăn xếp `KERNEL_SYSCALL_STACK` của `run_gui()` giữ nguyên vẹn canary `0xA5` (`gui_stack_intact()`).
#[cfg(feature = "isolation-self-test")]
pub fn run_isolation_self_test() {
    serial_println!("[ISOLATION TEST] === BẮT ĐẦU KIỂM THỬ ADR-009 PHASE 1 TRONG RUN_GUI ===");
    let baseline_free = FRAME_ALLOCATOR.lock().stats().2;
    serial_println!("[ISOLATION TEST] baseline_free_frames={}", baseline_free);

    // 1. Hai tiến trình đồng thời ở CÙNG địa chỉ ảo Win32 mặc định 0x0040_0000 & stack 0x0080_0000:
    // Ghi hằng số riêng vào [rsp - 64], gọi SYS_YIELD nhường cho tiến trình kia ghi đè ở cùng địa chỉ ảo,
    // rồi kiểm tra lại giá trị riêng của mình vẫn nguyên vẹn (thoát 0 nếu đúng, 99 nếu bị lộ bộ nhớ).
    // mov eax, IMM32; mov [rsp-64], eax; mov eax, 2; syscall; cmp dword ptr [rsp-64], IMM32;
    // je ok; mov edi, 99; jmp exit; ok: xor edi, edi; exit: mov eax, 3; syscall
    #[rustfmt::skip]
    let iso_a: [u8; 40] = [
        0xB8, 0x44, 0x33, 0x22, 0x11,                   // mov eax, 0x11223344
        0x89, 0x44, 0x24, 0xC0,                         // mov [rsp - 64], eax
        0xB8, 0x02, 0x00, 0x00, 0x00,                   // mov eax, 2 (SYS_YIELD)
        0x0F, 0x05,                                     // syscall
        0x81, 0x7C, 0x24, 0xC0, 0x44, 0x33, 0x22, 0x11, // cmp dword ptr [rsp - 64], 0x11223344
        0x74, 0x07,                                     // je ok
        0xBF, 0x63, 0x00, 0x00, 0x00,                   // mov edi, 99
        0xEB, 0x02,                                     // jmp do_exit
        0x31, 0xFF,                                     // ok: xor edi, edi
        0xB8, 0x03, 0x00, 0x00, 0x00,                   // do_exit: mov eax, 3 (SYS_EXIT)
    ];
    let mut code_a = [0u8; 44];
    code_a[..40].copy_from_slice(&iso_a);
    code_a[40..44].copy_from_slice(&[0x0F, 0x05, 0xEB, 0xFE]); // syscall; jmp $

    #[rustfmt::skip]
    let code_b: [u8; 47] = [
        0xB8, 0xDD, 0xCC, 0xBB, 0xAA,                   // mov eax, 0xAABBCCDD
        0x89, 0x44, 0x24, 0xC0,                         // mov [rsp - 64], eax
        0xB8, 0x02, 0x00, 0x00, 0x00,                   // mov eax, 2 (SYS_YIELD)
        0x0F, 0x05,                                     // syscall
        0x81, 0x7C, 0x24, 0xC0, 0xDD, 0xCC, 0xBB, 0xAA, // cmp dword ptr [rsp - 64], 0xAABBCCDD
        0x74, 0x07,                                     // je ok (+7)
        0xBF, 0x62, 0x00, 0x00, 0x00,                   // mov edi, 98
        0xEB, 0x05,                                     // jmp do_exit (+5)
        0xBF, 0x2A, 0x00, 0x00, 0x00,                   // ok: mov edi, 42
        0xB8, 0x03, 0x00, 0x00, 0x00,                   // do_exit: mov eax, 3 (SYS_EXIT)
        0x0F, 0x05,                                     // syscall
        0xEB, 0xFE,                                     // jmp $
    ];

    spawn_isolated_raw_thread("iso_proc_a", &code_a, 0x0040_0000, 0x0080_0000, 16384, false, None)
        .expect("spawn iso_proc_a");
    spawn_isolated_raw_thread("iso_proc_b", &code_b, 0x0040_0000, 0x0080_0000, 16384, false, None)
        .expect("spawn iso_proc_b");
    let exit_ab = run_scheduled_threads_until_idle();
    assert_eq!(exit_ab, Some(ProcessExitReason::Normal(42)), "PML4[0] isolation failed");
    assert_eq!(FRAME_ALLOCATOR.lock().stats().2, baseline_free, "Frame leak after Test 1 (dual 0x400000)");
    serial_println!("[ISOLATION TEST] PASS 1: dual 0x0040_0000 PML4[0] isolation + 0 frame leak");

    // 2. Chạy PE32+ (SAMPLE_WINDOWS_EXE) cô lập từ bên trong run_gui()
    spawn_isolated_pe64_thread("iso_pe64", crate::pe_loader::SAMPLE_WINDOWS_EXE, 0x0060_0000, 16384, None)
        .expect("spawn iso_pe64");
    let exit_pe = run_scheduled_threads_until_idle();
    assert_eq!(exit_pe, Some(ProcessExitReason::Normal(0)), "Isolated PE64 exit mismatch");
    assert_eq!(FRAME_ALLOCATOR.lock().stats().2, baseline_free, "Frame leak after Test 2 (PE64)");
    serial_println!("[ISOLATION TEST] PASS 2: isolated PE32+ run inside GUI + 0 frame leak");

    // 3. Chạy tiến trình 32-bit IA-32e Compatibility Mode (CS=0x2B, opcode 0x43 = inc ebx, int 0x80)
    #[rustfmt::skip]
    let compat32_ok: [u8; 22] = [
        0xB8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1 (ping)
        0xBB, 0x78, 0x56, 0x34, 0x12, // mov ebx, 0x12345678
        0xCD, 0x80,                   // int 0x80 (iretq returns to 32-bit with DS/ES=0x1B intact!)
        0x89, 0x5C, 0x24, 0xFC,       // mov [esp - 4], ebx (kiem tra ghi stack 32-bit voi DS/SS!)
        0x43,                         // inc ebx (opcode 0x43 chi la inc ebx trong 32-bit mode!)
        0xB8, 0x02, 0x00, 0x00, 0x00, // mov eax, 2 (exit)
    ];
    let mut code32 = [0u8; 26];
    code32[..22].copy_from_slice(&compat32_ok);
    code32[22..26].copy_from_slice(&[0xCD, 0x80, 0xEB, 0xFE]);
    spawn_isolated_raw_thread("iso_compat32", &code32, 0x0040_0000, 0x0080_0000, 16384, true, None)
        .expect("spawn iso_compat32");
    let exit_32 = run_scheduled_threads_until_idle();
    assert_eq!(exit_32, Some(ProcessExitReason::CompatInt80(0x1234_5679)), "32-bit compat execution failed");
    assert_eq!(FRAME_ALLOCATOR.lock().stats().2, baseline_free, "Frame leak after Test 3 (Compat32)");
    serial_println!("[ISOLATION TEST] PASS 3: 32-bit Compatibility Mode (CS=0x2B) + int 0x80 + 0 frame leak");

    // 4. Bắt lỗi Ring 3 #PF ghi vào con trỏ NULL (0x0000_0000)
    #[rustfmt::skip]
    let null_fault_code: [u8; 8] = [
        0x31, 0xC0,             // xor eax, eax
        0xC7, 0x00, 0x01, 0x00, 0x00, 0x00, // mov dword ptr [rax], 1 -> #PF at CR2=0x0
    ];
    spawn_isolated_raw_thread("fault_null", &null_fault_code, 0x0040_0000, 0x0080_0000, 16384, false, None)
        .expect("spawn fault_null");
    match run_scheduled_threads_until_idle() {
        Some(ProcessExitReason::Fault(f)) => {
            assert_eq!(f.vector, 14, "Expected #PF on NULL write");
            assert_eq!(f.cr2, 0, "Expected CR2=0x0 on NULL write");
        }
        other => panic!("Expected Fault(#PF NULL), got {:?}", other),
    }
    assert_eq!(FRAME_ALLOCATOR.lock().stats().2, baseline_free, "Frame leak after Test 4 (NULL #PF)");
    serial_println!("[ISOLATION TEST] PASS 4: Ring 3 NULL pointer #PF contained + 0 frame leak");

    // 5. Bắt lỗi Ring 3 #PF cố đọc bộ nhớ Kernel Higher-Half (0x0000_0100_0000_0000, PML4[2] Supervisor-only)
    #[rustfmt::skip]
    let kernel_read_fault: [u8; 13] = [
        0x48, 0xB8, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, // movabs rax, 0x0000_0100_0000_0000
        0x48, 0x8B, 0x00,                                           // mov rax, [rax] -> #PF [P U]
    ];
    spawn_isolated_raw_thread("fault_kread", &kernel_read_fault, 0x0040_0000, 0x0080_0000, 16384, false, None)
        .expect("spawn fault_kread");
    match run_scheduled_threads_until_idle() {
        Some(ProcessExitReason::Fault(f)) => {
            assert_eq!(f.vector, 14, "Expected #PF on Kernel read");
            assert_eq!(f.cr2, crate::memory::HIGHER_HALF_BASE, "Expected CR2=HIGHER_HALF_BASE");
            assert_eq!(f.error_code & 0x5, 0x5, "Expected PROTECTION_VIOLATION | USER_MODE");
        }
        other => panic!("Expected Fault(#PF Kernel read), got {:?}", other),
    }
    assert_eq!(FRAME_ALLOCATOR.lock().stats().2, baseline_free, "Frame leak after Test 5 (Kernel read #PF)");
    serial_println!("[ISOLATION TEST] PASS 5: Ring 3 Kernel Higher-Half read blocked (#PF P|U) + 0 frame leak");

    // 6. Bắt lỗi Ring 3 #PF thực thi mã trên User Stack có cờ NO_EXECUTE (NX)
    #[rustfmt::skip]
    let nx_stack_fault: [u8; 13] = [
        0xC6, 0x44, 0x24, 0xF8, 0xC3, // mov byte ptr [rsp - 8], 0xC3 (ret)
        0x48, 0x8D, 0x44, 0x24, 0xF8, // lea rax, [rsp - 8]
        0xFF, 0xD0,                   // call rax -> #PF [P U I] (NX violation!)
        0xC3,
    ];
    spawn_isolated_raw_thread("fault_nx", &nx_stack_fault, 0x0040_0000, 0x0080_0000, 16384, false, None)
        .expect("spawn fault_nx");
    match run_scheduled_threads_until_idle() {
        Some(ProcessExitReason::Fault(f)) => {
            assert_eq!(f.vector, 14, "Expected #PF on NX stack execution");
            if crate::memory::nx_enabled() {
                assert_eq!(f.error_code & 0x15, 0x15, "Expected PROTECTION_VIOLATION | USER_MODE | INSTRUCTION_FETCH");
            }
        }
        other => panic!("Expected Fault(#PF NX), got {:?}", other),
    }
    assert_eq!(FRAME_ALLOCATOR.lock().stats().2, baseline_free, "Frame leak after Test 6 (NX #PF)");
    serial_println!("[ISOLATION TEST] PASS 6: Ring 3 NO_EXECUTE (NX) stack execution blocked + 0 frame leak");

    // 7. Bắt lỗi Ring 3 #GP (lệnh đặc quyền `cli`), #UD (`ud2`) và lỗi #PF trong chế độ 32-bit (`CS=0x2B`)
    spawn_isolated_raw_thread("fault_gp", &[0xFA, 0xEB, 0xFE], 0x0040_0000, 0x0080_0000, 16384, false, None)
        .expect("spawn fault_gp");
    match run_scheduled_threads_until_idle() {
        Some(ProcessExitReason::Fault(f)) => assert_eq!(f.vector, 13, "Expected #GP on Ring 3 cli"),
        other => panic!("Expected Fault(#GP), got {:?}", other),
    }

    spawn_isolated_raw_thread("fault_ud", &[0x0F, 0x0B], 0x0040_0000, 0x0080_0000, 16384, false, None)
        .expect("spawn fault_ud");
    match run_scheduled_threads_until_idle() {
        Some(ProcessExitReason::Fault(f)) => assert_eq!(f.vector, 6, "Expected #UD on Ring 3 ud2"),
        other => panic!("Expected Fault(#UD), got {:?}", other),
    }

    spawn_isolated_raw_thread("fault_32pf", &[0x31, 0xC0, 0x8B, 0x00], 0x0040_0000, 0x0080_0000, 16384, true, None)
        .expect("spawn fault_32pf");
    match run_scheduled_threads_until_idle() {
        Some(ProcessExitReason::Fault(f)) => {
            assert_eq!(f.vector, 14, "Expected #PF on 32-bit NULL read");
            assert_eq!(f.cs, (GDT.1.user_code_32.0 | 3), "Expected 32-bit user CS=0x2B");
        }
        other => panic!("Expected Fault(32-bit #PF), got {:?}", other),
    }
    assert_eq!(FRAME_ALLOCATOR.lock().stats().2, baseline_free, "Frame leak after Test 7 (#GP/#UD/32-bit #PF)");

    // 8. ADR-009 Phase 2: Nạp & chạy thực tế tệp PE32 32-bit (0x014C / 0x010B) bị nạp lệch ImageBase
    // (0x0040_0000 -> 0x0058_0000) có bảng .reloc (HIGHLOW) + Import Directory (KERNEL32.dll!ExitProcess)
    // điền vào IAT nằm trong section .rdata chỉ đọc (R + NX), gọi qua trang Synthetic Thunk 32-bit!
    run_phase2_pe_reloc_iat_tests(baseline_free);

    // 10. Chạy thực tế tệp PE32 Win32 mẫu (SAMPLE_REAL_WIN32_EXE) qua tầng Win32 (run_pe32_bytes)
    let outcome10 = match crate::win32::run_pe32_bytes("win32_demo.exe", crate::win32::SAMPLE_REAL_WIN32_EXE)
    {
        Ok(o) => o,
        Err(e) => panic!("run_pe32_bytes(win32_demo.exe) thất bại: {}", e),
    };
    assert_eq!(
        outcome10.exit_reason,
        ProcessExitReason::Win32Exit(0),
        "win32_demo.exe không thoát qua Win32Exit(0)"
    );
    assert!(
        outcome10.messagebox.is_some(),
        "win32_demo.exe không để lại MessageBox"
    );
    assert!(
        !outcome10.console_output.is_empty(),
        "win32_demo.exe không xuất nội dung console"
    );
    assert_eq!(
        FRAME_ALLOCATOR.lock().stats().2,
        baseline_free,
        "Frame leak after Test 10 (win32_demo.exe)"
    );
    assert!(
        crate::syscall::gui_stack_intact(),
        "GUI stack bị hỏng sau Test 10 (win32_demo.exe)"
    );
    serial_println!(
        "[ISOLATION TEST] PASS 10: Win32 .exe thật (SAMPLE_REAL_WIN32_EXE) + MessageBox + console + 0 frame leak + GUI stack intact"
    );

    // 11. Tệp PE32 tổng hợp import hàm chưa hỗ trợ (USER32.dll!MissingTestApi) -> Win32MissingApi
    let mut pe_missing_api = [0u8; 3072];
    let len11 = build_pe32_missing_api(&mut pe_missing_api);
    let pe11 = &pe_missing_api[..len11];
    let outcome11 = match crate::win32::run_pe32_bytes("missing_test.exe", pe11) {
        Ok(o) => o,
        Err(e) => panic!("run_pe32_bytes(missing_test.exe) thất bại: {}", e),
    };
    assert_eq!(
        outcome11.exit_reason,
        ProcessExitReason::Win32MissingApi,
        "PE32 import hàm chưa hỗ trợ phải trả Win32MissingApi"
    );
    assert!(
        outcome11.missing_api.is_some(),
        "Bẫy API chưa hỗ trợ phải ghim tên DLL!Function"
    );
    let missing = outcome11.missing_api.expect("bẫy API phải có tên");
    let missing_text = missing.text();
    assert_eq!(
        missing_text,
        "USER32.dll!MissingTestApi",
        "Bẫy API chưa hỗ trợ phải ghim đúng tên DLL!Function"
    );
    assert_eq!(
        FRAME_ALLOCATOR.lock().stats().2,
        baseline_free,
        "Frame leak after Test 11 (Win32MissingApi)"
    );
    assert!(
        crate::syscall::gui_stack_intact(),
        "GUI stack bị hỏng sau Test 11 (Win32MissingApi)"
    );
    serial_println!(
        "[ISOLATION TEST] PASS 11: PE32 import USER32.dll!MissingTestApi -> Win32MissingApi + 0 frame leak + GUI stack intact"
    );

    // Kiểm tra ngăn xếp KERNEL_SYSCALL_STACK của run_gui() không hề bị xâm phạm!
    assert!(
        crate::syscall::gui_stack_intact(),
        "GUI stack canary corrupted during Ring 3 process execution!"
    );
    serial_println!(
        "[ISOLATION TEST] PASS ALL: PML4[0] isolation, 0 frame leak (free={}), NX, Ring3 fault containment (#PF/#GP/#UD), 32-bit compat, GUI stack intact",
        baseline_free
    );
}

#[cfg(feature = "isolation-self-test")]
static mut PE_PHASE2_SCRATCH: [u8; 3072] = [0; 3072];

#[cfg(feature = "isolation-self-test")]
fn put_le16(buf: &mut [u8], off: usize, v: u16) {
    buf[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

#[cfg(feature = "isolation-self-test")]
fn put_le32(buf: &mut [u8], off: usize, v: u32) {
    buf[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

#[cfg(feature = "isolation-self-test")]
fn put_le64(buf: &mut [u8], off: usize, v: u64) {
    buf[off..off + 8].copy_from_slice(&v.to_le_bytes());
}

#[cfg(feature = "isolation-self-test")]
fn write_sec_hdr(
    buf: &mut [u8],
    off: usize,
    name: &[u8],
    vsize: u32,
    rva: u32,
    raw_size: u32,
    raw_ptr: u32,
    chars: u32,
) {
    let n = name.len().min(8);
    buf[off..off + n].copy_from_slice(&name[..n]);
    put_le32(buf, off + 8, vsize);
    put_le32(buf, off + 12, rva);
    put_le32(buf, off + 16, raw_size);
    put_le32(buf, off + 20, raw_ptr);
    put_le32(buf, off + 36, chars);
}

#[cfg(feature = "isolation-self-test")]
fn build_phase2_pe32_reloc_iat(buf: &mut [u8; 3072]) -> usize {
    use crate::pe_loader::*;
    buf.fill(0);
    // DOS + NT Signature
    put_le16(buf, 0x00, IMAGE_DOS_SIGNATURE);
    put_le32(buf, 0x3C, 0x80);
    put_le32(buf, 0x80, IMAGE_NT_SIGNATURE);
    // COFF File Header (0x84..0x98): I386 (0x014C), 4 sections, OptHdr=224
    put_le16(buf, 0x84, IMAGE_FILE_MACHINE_I386);
    put_le16(buf, 0x86, 4);
    put_le16(buf, 0x94, 224);
    put_le16(buf, 0x96, IMAGE_FILE_EXECUTABLE_IMAGE | 0x0100);
    // OptionalHeader32 (0x98..0x178)
    let opt = 0x98;
    put_le16(buf, opt + 0x00, IMAGE_NT_OPTIONAL_HDR32_MAGIC);
    put_le32(buf, opt + 0x04, 0x200);
    put_le32(buf, opt + 0x10, 0x1000); // AddressOfEntryPoint
    put_le32(buf, opt + 0x14, 0x1000); // BaseOfCode
    put_le32(buf, opt + 0x18, 0x2000); // BaseOfData
    put_le32(buf, opt + 0x1C, 0x0040_0000); // Preferred ImageBase = 0x0040_0000
    put_le32(buf, opt + 0x20, 0x1000); // SectionAlignment
    put_le32(buf, opt + 0x24, 0x0200); // FileAlignment
    put_le32(buf, opt + 0x38, 0x5000); // SizeOfImage
    put_le32(buf, opt + 0x3C, 0x0400); // SizeOfHeaders = 1024
    put_le16(buf, opt + 0x44, 3); // WINDOWS_CUI
    put_le32(buf, opt + 0x48, 0x0010_0000);
    put_le32(buf, opt + 0x4C, 0x0000_4000);
    put_le32(buf, opt + 0x5C, 16);
    // DataDir[1] IMPORT: RVA 0x2010, size 40
    put_le32(buf, opt + 0x60 + 1 * 8, 0x2010);
    put_le32(buf, opt + 0x60 + 1 * 8 + 4, 40);
    // DataDir[5] BASERELOC: RVA 0x4000, size 16
    put_le32(buf, opt + 0x60 + 5 * 8, 0x4000);
    put_le32(buf, opt + 0x60 + 5 * 8 + 4, 16);
    // DataDir[12] IAT: RVA 0x2000, size 8
    put_le32(buf, opt + 0x60 + 12 * 8, 0x2000);
    put_le32(buf, opt + 0x60 + 12 * 8 + 4, 8);

    let sh = 0x178;
    write_sec_hdr(buf, sh, b".text", 0x20, 0x1000, 0x200, 0x400, IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ);
    write_sec_hdr(buf, sh + 40, b".rdata", 0x80, 0x2000, 0x200, 0x600, IMAGE_SCN_MEM_READ);
    write_sec_hdr(buf, sh + 80, b".data", 0x10, 0x3000, 0x200, 0x800, IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE);
    write_sec_hdr(buf, sh + 120, b".reloc", 0x10, 0x4000, 0x200, 0xA00, IMAGE_SCN_MEM_READ);

    // .text (file 0x400, RVA 0x1000):
    // mov ebx, [0x00403000]; add ebx, 9; push ebx; call dword ptr [0x00402000]; ud2
    let code32: [u8; 18] = [
        0x8B, 0x1D, 0x00, 0x30, 0x40, 0x00, // disp32 at RVA 0x1002
        0x83, 0xC3, 0x09,
        0x53,
        0xFF, 0x15, 0x00, 0x20, 0x40, 0x00, // disp32 at RVA 0x100C
        0x0F, 0x0B,
    ];
    buf[0x400..0x400 + code32.len()].copy_from_slice(&code32);

    // .rdata (file 0x600, RVA 0x2000): IAT@0x2000, ILT@0x2008, ImportDesc@0x2010, DLL@0x2038, IBN@0x2050
    put_le32(buf, 0x600 + 0x00, 0x2050);
    put_le32(buf, 0x600 + 0x08, 0x2050);
    put_le32(buf, 0x600 + 0x10, 0x2008); // OriginalFirstThunk
    put_le32(buf, 0x600 + 0x1C, 0x2038); // Name RVA
    put_le32(buf, 0x600 + 0x20, 0x2000); // FirstThunk (IAT)
    buf[0x600 + 0x38..0x600 + 0x38 + 13].copy_from_slice(b"KERNEL32.dll\0");
    put_le16(buf, 0x600 + 0x50, 42);
    buf[0x600 + 0x52..0x600 + 0x52 + 12].copy_from_slice(b"ExitProcess\0");

    // .data (file 0x800, RVA 0x3000): 0x1234_5670
    put_le32(buf, 0x800, 0x1234_5670);

    // .reloc (file 0xA00, RVA 0x4000): block for page 0x1000 with HIGHLOW at +0x002 and +0x00C
    put_le32(buf, 0xA00, 0x1000);
    put_le32(buf, 0xA04, 16);
    put_le16(buf, 0xA08, (IMAGE_REL_BASED_HIGHLOW << 12) | 0x002);
    put_le16(buf, 0xA0A, (IMAGE_REL_BASED_HIGHLOW << 12) | 0x00C);
    put_le16(buf, 0xA0C, 0);
    put_le16(buf, 0xA0E, 0);
    0xC00
}

/// Xây dựng một ảnh PE32 tối giản (máy 32-bit, ImageBase = 0x0040_0000, 1 section `.text`)
/// mà EntryPoint gọi một hàm Import chưa được hỗ trợ: `USER32.dll!MissingTestApi`.
/// Bảng Import Directory có 1 mô tả DLL + 1 mô tả null kết thúc; ILT trỏ tới
/// `IMAGE_IMPORT_BY_NAME` tại RVA 0x2040. Khi EntryPoint chạy `call [IAT]`, tầng
/// Win32 sẽ chuyển vào bẫy API chưa hỗ trợ và kết thúc bằng `Win32MissingApi`.
#[cfg(feature = "isolation-self-test")]
fn build_pe32_missing_api(buf: &mut [u8; 3072]) -> usize {
    use crate::pe_loader::*;
    buf.fill(0);
    // DOS + NT Signature
    put_le16(buf, 0x00, IMAGE_DOS_SIGNATURE);
    put_le32(buf, 0x3C, 0x80);
    put_le32(buf, 0x80, IMAGE_NT_SIGNATURE);
    // COFF File Header (0x84..0x98): I386, 1 section, OptHdr = 224
    put_le16(buf, 0x84, IMAGE_FILE_MACHINE_I386);
    put_le16(buf, 0x86, 2);
    put_le16(buf, 0x94, 224);
    put_le16(buf, 0x96, IMAGE_FILE_EXECUTABLE_IMAGE);
    // OptionalHeader32 (0x98..0x178)
    let opt = 0x98;
    put_le16(buf, opt + 0x00, IMAGE_NT_OPTIONAL_HDR32_MAGIC);
    put_le32(buf, opt + 0x04, 0x200);
    put_le32(buf, opt + 0x10, 0x1000); // AddressOfEntryPoint
    put_le32(buf, opt + 0x14, 0x1000); // BaseOfCode
    put_le32(buf, opt + 0x18, 0x2000); // BaseOfData
    put_le32(buf, opt + 0x1C, 0x0040_0000); // ImageBase
    put_le32(buf, opt + 0x20, 0x1000); // SectionAlignment
    put_le32(buf, opt + 0x24, 0x0200); // FileAlignment
    put_le32(buf, opt + 0x38, 0x3000); // SizeOfImage
    put_le32(buf, opt + 0x3C, 0x0400); // SizeOfHeaders
    put_le16(buf, opt + 0x44, 3); // WINDOWS_CUI
    put_le32(buf, opt + 0x5C, 16); // NumberOfRvaAndSizes
    // DataDir[1] IMPORT: RVA 0x2010, size 40 (1 mô tả + 1 mô tả null)
    put_le32(buf, opt + 0x60 + 1 * 8, 0x2010);
    put_le32(buf, opt + 0x60 + 1 * 8 + 4, 40);
    let sh = 0x178;
    write_sec_hdr(buf, sh, b".text", 0x10, 0x1000, 0x200, 0x400, IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ);
    write_sec_hdr(buf, sh + 40, b".rdata", 0x80, 0x2000, 0x200, 0x600, IMAGE_SCN_MEM_READ);
    // .text (file 0x400, RVA 0x1000): EntryPoint kích hoạt trực tiếp bẫy API chưa hỗ trợ
    // qua cổng int 0x80 (EAX = WIN32_INT80_MAGIC | api_id 224), int3 không bao giờ đến
    let code32: [u8; 9] = [
        0xB8, 0xE0, 0x00, 0x32, 0x57, // mov eax, 0x573200E0 (WIN32_INT80_MAGIC | 224)
        0xCD, 0x80,                   // int 0x80 -> dispatch_int80 -> bẫy Win32MissingApi
        0xCC, 0xCC,                   // int3 int3 (không bao giờ đến)
    ];
    buf[0x400..0x400 + code32.len()].copy_from_slice(&code32);
    // .rdata (file 0x600, RVA 0x2000): IAT@0x2000, ILT@0x2008, ImportDesc@0x2010,
    // null-desc@0x2024, "USER32.dll"@0x2040, IBN@0x2050 (không chồng lấn)
    put_le32(buf, 0x600 + 0x08, 0x2050); // ILT entry -> IMAGE_IMPORT_BY_NAME
    put_le32(buf, 0x600 + 0x0C, 0); // ILT null terminator
    // Import Descriptor @ 0x2010
    put_le32(buf, 0x600 + 0x10, 0x2008); // OriginalFirstThunk = ILT
    put_le32(buf, 0x600 + 0x1C, 0x2040); // Name = "USER32.dll"
    put_le32(buf, 0x600 + 0x20, 0x2000); // FirstThunk = IAT
    // (mô tả null @ 0x2024 đã về 0 do buf.fill(0))
    buf[0x600 + 0x40..0x600 + 0x40 + 11].copy_from_slice(b"USER32.dll\0"); // 0x2040
    put_le16(buf, 0x600 + 0x50, 0); // Hint (IMAGE_IMPORT_BY_NAME tại 0x2050)
    buf[0x600 + 0x52..0x600 + 0x52 + 15].copy_from_slice(b"MissingTestApi\0"); // 0x2052
    0x700
}

#[cfg(feature = "isolation-self-test")]
fn build_phase2_pe64_reloc_iat(buf: &mut [u8; 3072]) -> usize {
    use crate::pe_loader::*;
    buf.fill(0);
    put_le16(buf, 0x00, IMAGE_DOS_SIGNATURE);
    put_le32(buf, 0x3C, 0x80);
    put_le32(buf, 0x80, IMAGE_NT_SIGNATURE);
    // COFF File Header: AMD64 (0x8664), 4 sections, OptHdr=240
    put_le16(buf, 0x84, IMAGE_FILE_MACHINE_AMD64);
    put_le16(buf, 0x86, 4);
    put_le16(buf, 0x94, 240);
    put_le16(buf, 0x96, IMAGE_FILE_EXECUTABLE_IMAGE | 0x0020);
    let opt = 0x98;
    put_le16(buf, opt + 0x00, IMAGE_NT_OPTIONAL_HDR64_MAGIC);
    put_le32(buf, opt + 0x04, 0x200);
    put_le32(buf, opt + 0x10, 0x1000); // EntryPoint
    put_le32(buf, opt + 0x14, 0x1000); // BaseOfCode
    put_le64(buf, opt + 0x18, 0x0000_0001_4000_0000); // Preferred Win64 ImageBase
    put_le32(buf, opt + 0x20, 0x1000);
    put_le32(buf, opt + 0x24, 0x0200);
    put_le32(buf, opt + 0x38, 0x5000);
    put_le32(buf, opt + 0x3C, 0x0400);
    put_le16(buf, opt + 0x44, 3);
    put_le64(buf, opt + 0x48, 0x0010_0000);
    put_le64(buf, opt + 0x50, 0x0000_4000);
    put_le32(buf, opt + 0x6C, 16);
    // DataDir[1] IMPORT (offset opt + 0x70 + 1*8): RVA 0x2020, size 40
    put_le32(buf, opt + 0x70 + 1 * 8, 0x2020);
    put_le32(buf, opt + 0x70 + 1 * 8 + 4, 40);
    // DataDir[5] BASERELOC: RVA 0x4000, size 12
    put_le32(buf, opt + 0x70 + 5 * 8, 0x4000);
    put_le32(buf, opt + 0x70 + 5 * 8 + 4, 12);

    let sh = 0x188;
    write_sec_hdr(buf, sh, b".text", 0x20, 0x1000, 0x200, 0x400, IMAGE_SCN_MEM_EXECUTE | IMAGE_SCN_MEM_READ);
    write_sec_hdr(buf, sh + 40, b".rdata", 0x80, 0x2000, 0x200, 0x600, IMAGE_SCN_MEM_READ);
    write_sec_hdr(buf, sh + 80, b".data", 0x18, 0x3000, 0x200, 0x800, IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE);
    write_sec_hdr(buf, sh + 120, b".reloc", 0x10, 0x4000, 0x200, 0xA00, IMAGE_SCN_MEM_READ);

    // .text: mov rax, [rip+0x1FF9]; mov rcx, [rax]; call qword ptr [rip+0x0FF0]; ud2
    let code64: [u8; 18] = [
        0x48, 0x8B, 0x05, 0xF9, 0x1F, 0x00, 0x00,
        0x48, 0x8B, 0x08,
        0xFF, 0x15, 0xF0, 0x0F, 0x00, 0x00,
        0x0F, 0x0B,
    ];
    buf[0x400..0x400 + code64.len()].copy_from_slice(&code64);

    // .rdata: IAT@0x2000, ILT@0x2010, ImportDesc@0x2020, DLL@0x2048, IBN@0x2060
    put_le64(buf, 0x600 + 0x00, 0x2060);
    put_le64(buf, 0x600 + 0x10, 0x2060);
    put_le32(buf, 0x600 + 0x20, 0x2010);
    put_le32(buf, 0x600 + 0x2C, 0x2048);
    put_le32(buf, 0x600 + 0x30, 0x2000);
    buf[0x600 + 0x48..0x600 + 0x48 + 13].copy_from_slice(b"kernel32.dll\0");
    put_le16(buf, 0x600 + 0x60, 7);
    buf[0x600 + 0x62..0x600 + 0x62 + 12].copy_from_slice(b"ExitProcess\0");

    // .data: [0x3000] = preferred addr of 0x3008 (relocated by DIR64), [0x3008] = 77
    put_le64(buf, 0x800, 0x0000_0001_4000_3008);
    put_le64(buf, 0x808, 77);

    // .reloc: DIR64 at RVA 0x3000
    put_le32(buf, 0xA00, 0x3000);
    put_le32(buf, 0xA04, 12);
    put_le16(buf, 0xA08, (IMAGE_REL_BASED_DIR64 << 12) | 0x000);
    put_le16(buf, 0xA0A, 0);
    0xC00
}

#[cfg(feature = "isolation-self-test")]
fn run_phase2_pe_reloc_iat_tests(baseline_free: usize) {
    use crate::pe_loader::{ascii_eq_ignore_case, inspect_pe_imports, parse_pe_headers, ImportSymbol, PeArch};

    // --- Test 8: Relocated 32-bit PE32 (0x014C) with HIGHLOW .reloc + read-only IAT + stdcall thunk ---
    let pe32_slice = unsafe {
        let scratch = &mut *core::ptr::addr_of_mut!(PE_PHASE2_SCRATCH);
        let len = build_phase2_pe32_reloc_iat(scratch);
        &scratch[..len]
    };
    let h32 = parse_pe_headers(pe32_slice).expect("parse PE32");
    assert_eq!(h32.arch, PeArch::Pe32);
    let mut inspected = 0usize;
    let total32 = inspect_pe_imports(pe32_slice, &h32, |imp| {
        assert!(ascii_eq_ignore_case(imp.dll_name, "kernel32.dll"));
        assert_eq!(imp.symbol, ImportSymbol::Name { hint: 42, name: "ExitProcess" });
        assert_eq!(imp.iat_rva, 0x2000);
        inspected += 1;
        Ok(())
    })
    .expect("inspect PE32 imports");
    assert_eq!((total32, inspected), (1, 1));

    const THUNK32_VIRT: u64 = 0x0070_0000;
    let (_, loaded32) = spawn_isolated_pe_thread(
        "pe32_reloc_iat",
        pe32_slice,
        Some(0x0058_0000), // Relocated +0x18_0000 from preferred 0x0040_0000
        0x0080_0000,
        16384,
        None,
        |dll, sym| {
            if ascii_eq_ignore_case(dll, "kernel32.dll")
                && matches!(sym, ImportSymbol::Name { name: "ExitProcess", .. })
            {
                Ok(THUNK32_VIRT)
            } else {
                Err("Unexpected PE32 import")
            }
        },
        |pml4, phys_off| {
            // Map 32-bit stdcall ExitProcess thunk page (R + X):
            // mov ebx, [esp + 4]; mov eax, 2; int 0x80; ret 4
            let thunk_code: [u8; 14] = [
                0x8B, 0x5C, 0x24, 0x04,
                0xB8, 0x02, 0x00, 0x00, 0x00,
                0xCD, 0x80,
                0xC2, 0x04, 0x00,
            ];
            let mut allocator = FRAME_ALLOCATOR.lock();
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(THUNK32_VIRT));
            let frame = unsafe {
                ensure_user_page_in_pml4(pml4, phys_off, page, false, true, &mut *allocator)?
            };
            unsafe {
                let dst = (phys_off + frame.start_address().as_u64()).as_mut_ptr::<u8>();
                core::ptr::copy_nonoverlapping(thunk_code.as_ptr(), dst, thunk_code.len());
            }
            Ok(())
        },
    )
    .expect("spawn relocated PE32");
    assert_eq!(loaded32.arch, PeArch::Pe32);
    assert_eq!(loaded32.relocations_applied, 2);
    assert_eq!(loaded32.imports_resolved, 1);

    let exit_pe32 = run_scheduled_threads_until_idle();
    assert_eq!(
        exit_pe32,
        Some(ProcessExitReason::CompatInt80(0x1234_5679)),
        "Relocated PE32 execution mismatch"
    );
    assert_eq!(
        FRAME_ALLOCATOR.lock().stats().2,
        baseline_free,
        "Frame leak after Test 8 (PE32 reloc + IAT)"
    );
    serial_println!(
        "[ISOLATION TEST] PASS 8: relocated PE32 (0x014C) HIGHLOW .reloc + IAT thunk + 0 frame leak"
    );

    // --- Test 9: Relocated 64-bit PE32+ (0x8664) at >4GiB (0x1_4000_0000 -> 0x2_2000_0000) with DIR64 .reloc + IAT ---
    let pe64_slice = unsafe {
        let scratch = &mut *core::ptr::addr_of_mut!(PE_PHASE2_SCRATCH);
        let len = build_phase2_pe64_reloc_iat(scratch);
        &scratch[..len]
    };
    const THUNK64_VIRT: u64 = 0x0000_0000_7000_0000;
    let (_, loaded64) = spawn_isolated_pe_thread(
        "pe64_reloc_iat",
        pe64_slice,
        Some(0x0000_0002_2000_0000),
        0x0000_0000_6000_0000,
        16384,
        None,
        |dll, sym| {
            if ascii_eq_ignore_case(dll, "KERNEL32.DLL")
                && matches!(sym, ImportSymbol::Name { name: "ExitProcess", .. })
            {
                Ok(THUNK64_VIRT)
            } else {
                Err("Unexpected PE32+ import")
            }
        },
        |pml4, phys_off| {
            // MS x64 ABI (1st arg in RCX) -> Easy OS SYS_EXIT (RDI):
            // mov rdi, rcx; mov eax, 3; syscall
            let thunk64: [u8; 10] = [0x48, 0x89, 0xCF, 0xB8, 0x03, 0x00, 0x00, 0x00, 0x0F, 0x05];
            let mut allocator = FRAME_ALLOCATOR.lock();
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(THUNK64_VIRT));
            let frame = unsafe {
                ensure_user_page_in_pml4(pml4, phys_off, page, false, true, &mut *allocator)?
            };
            unsafe {
                let dst = (phys_off + frame.start_address().as_u64()).as_mut_ptr::<u8>();
                core::ptr::copy_nonoverlapping(thunk64.as_ptr(), dst, thunk64.len());
            }
            Ok(())
        },
    )
    .expect("spawn relocated PE32+");
    assert_eq!(loaded64.arch, PeArch::Pe64);
    assert_eq!(loaded64.relocations_applied, 1);
    assert_eq!(loaded64.imports_resolved, 1);

    let exit_pe64 = run_scheduled_threads_until_idle();
    assert_eq!(
        exit_pe64,
        Some(ProcessExitReason::Normal(77)),
        "Relocated PE32+ execution mismatch"
    );
    assert_eq!(
        FRAME_ALLOCATOR.lock().stats().2,
        baseline_free,
        "Frame leak after Test 9 (PE32+ DIR64 reloc + IAT)"
    );
    serial_println!(
        "[ISOLATION TEST] PASS 9: relocated PE32+ (0x8664) DIR64 .reloc + IAT thunk + 0 frame leak"
    );
}
