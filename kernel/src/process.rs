use core::arch::global_asm;
use x86_64::registers::control::Cr3;
use x86_64::structures::paging::{
    FrameAllocator, Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::VirtAddr;

use crate::context::{jump_to_user_mode, CpuContext};
use crate::gdt::GDT;
use crate::memory::FRAME_ALLOCATOR;
use crate::serial_println;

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

// Đoạn mã nhị phân mẫu chạy ở Ring 3 (User Mode)
// Được viết bằng assembly phẳng để đảm bảo hoàn toàn độc lập và an toàn trong không gian người dùng.
global_asm!(
    ".global user_sample_code_start",
    ".global user_sample_code_end",
    "user_sample_code_start:",
    // 1. Gọi SYS_PRINT (id = 1)
    "mov rax, 1",                          // RAX = SYS_PRINT
    "lea rdi, [rip + user_sample_msg]",    // RDI = địa chỉ chuỗi
    "mov rsi, 64",                         // RSI = độ dài chuỗi (64 bytes)
    "syscall",

    // 2. Gọi SYS_YIELD (id = 2)
    "mov rax, 2",                          // RAX = SYS_YIELD
    "syscall",

    // 3. Gọi SYS_EXIT (id = 3)
    "mov rax, 3",                          // RAX = SYS_EXIT
    "xor rdi, rdi",                        // RDI = exit code 0
    "syscall",

    // Vòng lặp an toàn phòng khi kernel chưa dọn dẹp tiến trình
    "2: pause",
    "jmp 2b",

    "user_sample_msg:",
    ".ascii \"[USER MODE (Ring 3)] Gọi Syscall sys_print thành công từ x86_64!\\n\"",
    "user_sample_code_end:"
);

extern "C" {
    fn user_sample_code_start();
    fn user_sample_code_end();
}

/// Nạp và chạy một tiến trình mẫu trong User Mode (Ring 3)
pub fn run_sample_user_process(mapper: &mut OffsetPageTable<'static>, phys_mem_offset: VirtAddr) {
    serial_println!("====================================================");
    serial_println!("[PROCESS] Đang tạo và thiết lập tiến trình User Mode (Ring 3)...");

    let (active_cr3, _) = Cr3::read();
    let mut allocator = FRAME_ALLOCATOR.lock();

    // 1. Cấp phát khung trang vật lý cho User Code (4KiB)
    let code_frame = allocator
        .allocate_frame()
        .expect("Không đủ bộ nhớ cấp phát trang code user!");
    let code_virt = VirtAddr::new(USER_CODE_VIRT_ADDR);
    let code_page = Page::<Size4KiB>::containing_address(code_virt);

    // Cờ: PRESENT | WRITABLE | USER_ACCESSIBLE (Cho phép Ring 3 thực thi và đọc/ghi)
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;

    unsafe {
        match mapper.map_to(code_page, code_frame, flags, &mut *allocator) {
            Ok(flush) => flush.ignore(),
            Err(e) => {
                serial_println!("[PROCESS LỖI] Không thể map code page: {:?}", e);
                return;
            }
        }
        // Đảm bảo toàn bộ hệ thống bảng trang cha (PML4, PDPT, PD) có cờ USER_ACCESSIBLE
        crate::memory::ensure_user_accessible_hierarchy(phys_mem_offset, code_page);
    }

    // Sao chép mã máy của user_sample_code vào trang nhớ vừa ánh xạ thông qua physical_memory_offset
    let code_src = user_sample_code_start as *const () as usize as *const u8;
    let code_len = (user_sample_code_end as *const () as usize) - (user_sample_code_start as *const () as usize);
    let code_dst = (phys_mem_offset + code_frame.start_address().as_u64()).as_mut_ptr::<u8>();

    unsafe {
        core::ptr::copy_nonoverlapping(code_src, code_dst, code_len);
    }
    serial_println!(
        "[PROCESS] Da nap {} bytes ma nguoi dung vao Virt 0x{:016X} (Phys 0x{:016X})",
        code_len,
        USER_CODE_VIRT_ADDR,
        code_frame.start_address().as_u64()
    );

    // 2. Cấp phát khung trang vật lý cho User Stack (16KiB = 4 pages)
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
    serial_println!(
        "[PROCESS] Đã khởi tạo User Stack tại Virt 0x{:016X} -> Top 0x{:016X}",
        USER_STACK_VIRT_ADDR,
        user_stack_top.as_u64()
    );

    // 3. Khởi tạo đối tượng Process
    let process = Process::new(
        1,
        "sample_user_task",
        active_cr3,
        code_virt,
        user_stack_top,
        VirtAddr::new(0),
    );

    serial_println!(
        "[PROCESS] Tiến trình #{} '{}' sẵn sàng. Chuyển quyền từ Ring 0 sang Ring 3 bằng lệnh IRETQ...",
        process.id,
        process.name
    );
    serial_println!("====================================================");

    // 4. Nhảy sang Ring 3 bằng lệnh IRETQ (và quay về khi có SYS_EXIT)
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

    serial_println!("====================================================");
    serial_println!("[PROCESS] Tiến trình Ring 3 đã thoát sạch sẽ. Đã chuyển quyền an toàn về Kernel (Ring 0)!");
    serial_println!("====================================================");
}
