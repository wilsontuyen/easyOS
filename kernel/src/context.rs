use core::arch::global_asm;

/// Khung ngữ cảnh thanh ghi CPU của một tiến trình (lưu trên stack)
///
/// Bố cục GÁN VỚI bản lưu toàn bộ thanh ghi mà `timer_irq_entry` (timer.rs) xây dựng
/// trên ngăn xếp ngắt, do đó con trỏ ảnh trực tiếp từ vùng lưu là một `CpuContext` hợp lệ:
///   [+00]=rax [+08]=rcx [+10]=rdx [+18]=rbx [+20]=rbp [+28]=rsi [+30]=rdi
///   [+38]=r8  [+40]=r9  [+48]=r10 [+50]=r11 [+58]=r12 [+60]=r13 [+68]=r14 [+70]=r15
///   [+78]=rip [+80]=cs  [+88]=rflags [+90]=rsp(user) [+98]=ss(user)
///
/// Các thanh ghi caller-saved (rax, rcx, rdx, rsi, rdi, r8-r11) cũng được lưu/restore
/// đầy đủ để chuyển ngữ cảnh không làm hỏng trạng thái của luồng user.
#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct CpuContext {
    pub rax: u64,
    pub rcx: u64,
    pub rdx: u64,
    pub rbx: u64,
    pub rbp: u64,
    pub rsi: u64,
    pub rdi: u64,
    pub r8: u64,
    pub r9: u64,
    pub r10: u64,
    pub r11: u64,
    pub r12: u64,
    pub r13: u64,
    pub r14: u64,
    pub r15: u64,
    pub rip: u64,
    pub cs: u64,
    pub rflags: u64,
    pub rsp: u64,
    pub ss: u64,
}

// Assembly below and timer.rs share this exact layout.
const _: () = {
    assert!(core::mem::size_of::<CpuContext>() == 160);
    assert!(core::mem::offset_of!(CpuContext, rax) == 0);
    assert!(core::mem::offset_of!(CpuContext, rsi) == 40);
    assert!(core::mem::offset_of!(CpuContext, rdi) == 48);
    assert!(core::mem::offset_of!(CpuContext, r8) == 56);
    assert!(core::mem::offset_of!(CpuContext, r15) == 112);
    assert!(core::mem::offset_of!(CpuContext, rip) == 120);
    assert!(core::mem::offset_of!(CpuContext, ss) == 152);
};

impl CpuContext {
    /// Tạo ngữ cảnh mới cho tiến trình chạy ở User Mode (Ring 3)
    pub fn new_user(entry_point: u64, user_stack_top: u64, user_cs: u16, user_ss: u16) -> Self {
        Self {
            rflags: 0x202, // Bit 9 = IF: cho phép ngắt, Bit 1 = Reserved (luôn bằng 1)
            rip: entry_point,
            cs: (user_cs | 3) as u64,
            rsp: user_stack_top,
            ss: (user_ss | 3) as u64,
            ..Default::default()
        }
    }
}

// Biến lưu giữ con trỏ stack của kernel để có thể quay về khi User Mode thoát (SYS_EXIT)
#[no_mangle]
pub static mut KERNEL_RETURN_RSP: u64 = 0;

// --- Static dùng cho cooperative yield (SYS_YIELD) ---
/// Lưu user RIP khi vào syscall (được syscall_entry ghi trước khi gọi dispatcher)
#[no_mangle]
pub static mut SAVED_USER_RIP: u64 = 0;
/// Lưu user RFLAGS khi vào syscall
#[no_mangle]
pub static mut SAVED_USER_RFLAGS: u64 = 0;
/// Cờ yêu cầu yield (1 = có yield, 0 = không)
#[no_mangle]
pub static mut YIELD_REQUESTED: u64 = 0;
/// Con trỏ đến CpuContext của thread mục tiêu sau khi yield
#[no_mangle]
pub static mut YIELD_TARGET_CTX: *const CpuContext = core::ptr::null();

// Các hàm Assembly phục vụ chuyển đổi ngữ cảnh.
// (CTX_PTR_SAVE duoc dinh nghia trong block global_asm o duoi, section .data.)
// Tat ca block duoc viet cu syntax Intel (.intel_syntax noprefix) vi toan bo toan bo
// toan operands o day dung dang [rip + sym], [rdi + off] cua Intel.
global_asm!(
    ".intel_syntax noprefix",

    ".global context_switch",
    "context_switch:",
    // 1. Đẩy các callee-saved registers của System V AMD64 ABI vào stack hiện tại
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    // 2. Lưu giá trị RSP hiện tại vào con trỏ *old_rsp (RDI)
    "mov [rdi], rsp",
    // 3. Nạp giá trị RSP mới từ new_rsp (RSI)
    "mov rsp, rsi",
    // 4. Khôi phục các callee-saved registers từ stack mới
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    // 5. Quay về theo địa chỉ trả về (RIP) trên đỉnh stack mới
    "ret",

    ".global jump_to_user_mode",
    "jump_to_user_mode:",
    // RDI = user_rip, RSI = user_rsp, RDX = user_cs, RCX = user_ss
    // Lưu các thanh ghi callee-saved của Kernel
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    // Lưu RSP của Kernel để SYS_EXIT có thể khôi phục và quay lại Kernel Mode
    "mov [rip + KERNEL_RETURN_RSP], rsp",

    // Nạp các thanh ghi đoạn dữ liệu với quyền User (RPL 3)
    "mov ax, cx",
    "mov ds, ax",
    "mov es, ax",
    "mov fs, ax",
    "mov gs, ax",

    // Dựng khung IRETQ: [SS] -> [RSP] -> [RFLAGS] -> [CS] -> [RIP]
    "push rcx",           // user_ss
    "push rsi",           // user_rsp
    "push 0x2",           // RFLAGS (IF=0, Bit 1=1)
    "push rdx",           // user_cs
    "push rdi",           // user_rip
    "iretq",

    ".global switch_to_user",
    "switch_to_user:",
    // Keep the context pointer in RDI until its own value is restored last.
    // IRETQ restores the destination IF only after all GPRs are ready.
    "cli",
    "push qword ptr [rdi + 152]", // SS
    "push qword ptr [rdi + 144]", // RSP
    "push qword ptr [rdi + 136]", // RFLAGS
    "push qword ptr [rdi + 128]", // CS
    "push qword ptr [rdi + 120]", // RIP
    "mov rax, [rdi + 0]",
    "mov rcx, [rdi + 8]",
    "mov rdx, [rdi + 16]",
    "mov rbx, [rdi + 24]",
    "mov rbp, [rdi + 32]",
    "mov rsi, [rdi + 40]",
    "mov r8, [rdi + 56]",
    "mov r9, [rdi + 64]",
    "mov r10, [rdi + 72]",
    "mov r11, [rdi + 80]",
    "mov r12, [rdi + 88]",
    "mov r13, [rdi + 96]",
    "mov r14, [rdi + 104]",
    "mov r15, [rdi + 112]",
    "mov rdi, [rdi + 48]",
    "iretq",
);

extern "C" {
    /// Chuyển đổi ngữ cảnh giữa 2 tác vụ: lưu RSP hiện tại vào `*old_rsp` và chuyển sang `new_rsp`
    #[link_name = "context_switch"]
    pub fn context_switch(old_rsp: *mut u64, new_rsp: u64);

    /// Chuyển ngữ cảnh sang User Mode (Ring 3) bằng lệnh IRETQ
    #[link_name = "jump_to_user_mode"]
    pub fn jump_to_user_mode(user_rip: u64, user_rsp: u64, user_cs: u64, user_ss: u64);

    /// Chuyển ngữ cảnh sang user mode theo CpuContext (noreturn, iretq).
    /// Duoc khai bao trong global_asm! o tren.
    #[link_name = "switch_to_user"]
    pub fn switch_to_user(ctx: *const CpuContext) -> !;
}

/// Chuyển ngữ cảnh sang IA-32e Compatibility Mode (Ring 3 32-bit) bằng lệnh IRETQ
#[inline]
pub fn jump_to_compat_user_mode(user_eip: u32, user_esp: u32, user_cs: u64, user_ss: u64) {
    unsafe {
        jump_to_user_mode(user_eip as u64, user_esp as u64, user_cs, user_ss);
    }
}

/// Ghi giá trị mới vào thanh ghi CR3 (reload PML4).
/// Activates a page-table root. Isolation also requires separate user mappings.
#[inline]
pub unsafe fn write_cr3(val: u64) {
    core::arch::asm!(
        "mov cr3, rax",
        in("rax") val,
        options(nostack, preserves_flags)
    );
}
