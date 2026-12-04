use core::arch::global_asm;
use crate::serial_println;
use crate::trace;

pub const SYS_PRINT: u64 = 1;
pub const SYS_YIELD: u64 = 2;
pub const SYS_EXIT: u64 = 3;
pub const SYS_GETPID: u64 = 4;

/// MSR constants cho kiến trúc x86_64
const IA32_EFER: u32 = 0xC000_0080;
const IA32_STAR: u32 = 0xC000_0081;
const IA32_LSTAR: u32 = 0xC000_0082;
const IA32_FMASK: u32 = 0xC000_0084;

/// Bộ đệm stack riêng của Kernel khi xử lý System Call từ User Mode
#[allow(dead_code)]
#[repr(align(16))]
struct SyscallStack([u8; 16 * 1024]);

#[no_mangle]
static mut KERNEL_SYSCALL_STACK: SyscallStack = SyscallStack([0; 16 * 1024]);

#[no_mangle]
static mut USER_RSP_SCRATCH: u64 = 0;

unsafe fn write_msr(msr: u32, value: u64) {
    let low = value as u32;
    let high = (value >> 32) as u32;
    core::arch::asm!(
        "wrmsr",
        in("ecx") msr,
        in("eax") low,
        in("edx") high,
        options(nostack, preserves_flags)
    );
}

unsafe fn read_msr(msr: u32) -> u64 {
    let low: u32;
    let high: u32;
    core::arch::asm!(
        "rdmsr",
        in("ecx") msr,
        out("eax") low,
        out("edx") high,
        options(nostack, preserves_flags)
    );
    ((high as u64) << 32) | (low as u64)
}

extern "C" {
    fn syscall_entry();
}

global_asm!(
    ".global syscall_entry",
    "syscall_entry:",
    // 1. Lưu User RSP vào biến scratch và chuyển ngay sang Kernel Syscall Stack
    "mov [rip + USER_RSP_SCRATCH], rsp",
    "lea rsp, [rip + KERNEL_SYSCALL_STACK + 16384]",

    // 2. Lưu RCX (User RIP) và R11 (User RFLAGS) do CPU tự động gán khi gọi SYSCALL
    "push rcx",
    "push r11",

    // 3. Lưu các thanh ghi của tiến trình để bảo toàn
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",

    // 4. Chuẩn bị đối số cho syscall_dispatcher:
    // System V ABI: rdi=id, rsi=arg1, rdx=arg2, rcx=arg3
    // Lúc này: RAX=id, RDI=arg1, RSI=arg2, RDX=arg3
    "mov rcx, rdx",       // arg3
    "mov rdx, rsi",       // arg2
    "mov rsi, rdi",       // arg1
    "mov rdi, rax",       // id
    "call syscall_dispatcher",
    // Giá trị trả về của syscall nằm trong RAX

    // 5. Khôi phục các thanh ghi đã lưu
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",

    // 6. Khôi phục R11 (User RFLAGS) và RCX (User RIP)
    "pop r11",
    "pop rcx",

    // 7. Khôi phục User RSP
    "mov rsp, [rip + USER_RSP_SCRATCH]",

    // 8. Trở về User Mode Ring 3 bằng lệnh sysretq
    "sysretq"
);

/// Bộ điều phối System Call của Kernel
#[no_mangle]
pub extern "C" fn syscall_dispatcher(id: u64, arg1: u64, arg2: u64, arg3: u64) -> u64 {
    // Ghi trace: syscall bắt đầu
    trace::trace_syscall_enter(id, arg1, arg2, arg3);

    let ret = match id {
        SYS_PRINT => {
            let str_ptr = arg1 as *const u8;
            let len = arg2 as usize;
            if !str_ptr.is_null() && len > 0 && len < 4096 {
                let slice = unsafe { core::slice::from_raw_parts(str_ptr, len) };
                if let Ok(s) = core::str::from_utf8(slice) {
                    serial_println!("[SYSCALL SYS_PRINT] {}", s);
                } else {
                    serial_println!("[SYSCALL SYS_PRINT] (Du lieu khong phai chuoi UTF-8 hop le)");
                }
            }
            0
        }
        SYS_YIELD => {
            serial_println!("[SYSCALL SYS_YIELD] Tien trinh yeu cau nhuong CPU.");
            0
        }
        SYS_EXIT => {
            serial_println!("[SYSCALL SYS_EXIT] Tien trinh Ring 3 ket thuc voi ma thoat: {}", arg1);
            trace::trace_syscall_exit(arg1); // trace exit code before potentially noreturn
            unsafe {
                if crate::context::KERNEL_RETURN_RSP != 0 {
                    let kernel_rsp = crate::context::KERNEL_RETURN_RSP;
                    crate::context::KERNEL_RETURN_RSP = 0;
                    let kdata = crate::gdt::GDT.1.kernel_data.0;
                    core::arch::asm!(
                        "mov ds, ax",
                        "mov es, ax",
                        "mov fs, ax",
                        "mov gs, ax",
                        "mov ss, ax",
                        "mov rsp, {rsp}",
                        "pop r15",
                        "pop r14",
                        "pop r13",
                        "pop r12",
                        "pop rbx",
                        "pop rbp",
                        "ret",
                        in("ax") kdata,
                        rsp = in(reg) kernel_rsp,
                        options(noreturn)
                    );
                }
            }
            0
        }
        SYS_GETPID => {
            1
        }
        _ => {
            serial_println!("[SYSCALL] Yeu cau System Call khong xac dinh: ID={}", id);
            u64::MAX
        }
    };

    // Ghi trace: syscall kết quả trả về (trừ SYS_EXIT đã dùng noreturn)
    if id != SYS_EXIT {
        trace::trace_syscall_exit(ret);
    }

    ret
}

/// Khởi tạo các thanh ghi MSR cho System Call (IA32_EFER, IA32_STAR, IA32_LSTAR, IA32_FMASK)
pub fn init() {
    unsafe {
        // 1. Kích hoạt System Call Extensions (SCE, bit 0) trong IA32_EFER
        let efer = read_msr(IA32_EFER);
        write_msr(IA32_EFER, efer | 1);

        // 2. Cấu hình IA32_STAR:
        // Bits [47:32] = Kernel CS/SS base selector: 0x0008 (Kernel CS = 0x08, Kernel SS = 0x10)
        // Bits [63:48] = User CS/SS base selector: 0x0010 (User SS = (0x10+8)|3 = 0x1B, User CS = (0x10+16)|3 = 0x23)
        let star_val = (0x0010u64 << 48) | (0x0008u64 << 32);
        write_msr(IA32_STAR, star_val);

        // 3. Cấu hình IA32_LSTAR: Địa chỉ điểm vào hàm xử lý syscall_entry
        let lstar_val = syscall_entry as *const () as usize as u64;
        write_msr(IA32_LSTAR, lstar_val);

        // 4. Cấu hình IA32_FMASK: Mask cờ ngắt (IF = 0x200) để vô hiệu hóa ngắt tạm thời khi mới vào syscall
        write_msr(IA32_FMASK, 0x200);
    }

    serial_println!(
        "[SYSCALL] Da thiet lap IA32_LSTAR=0x{:X}, IA32_STAR da kich hoat cho Ring 3!",
        syscall_entry as *const () as usize as u64
    );
}
