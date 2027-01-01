use core::arch::global_asm;
use crate::bie_abi::ABI_GATEWAY_ID;
use crate::context::{CpuContext, SAVED_USER_RIP, SAVED_USER_RFLAGS, YIELD_REQUESTED, YIELD_TARGET_CTX, write_cr3};
use crate::gdt::GDT;
use crate::serial_println;
use crate::scheduler::{add_thread, SCHEDULER};
use crate::thread::Thread;
use crate::trace;

pub const SYS_PRINT: u64 = 1;
pub const SYS_YIELD: u64 = 2;
pub const SYS_EXIT: u64 = 3;
pub const SYS_GETPID: u64 = 4;
pub const SYS_THREAD_CREATE: u64 = 5;
pub const SYS_THREAD_EXIT: u64 = 6;

/// MSR constants cho kiến trúc x86_64
const IA32_EFER: u32 = 0xC000_0080;
const IA32_STAR: u32 = 0xC000_0081;
const IA32_LSTAR: u32 = 0xC000_0082;
const IA32_FMASK: u32 = 0xC000_0084;

const EFER_SCE: u64 = 1 << 0;
const EFER_NXE: u64 = 1 << 11;

/// Kích thước stack dành riêng cho vòng lặp GUI (`run_gui()`).
/// GUI dựng bản tạm cấu trúc lớn (`EasyExplorer::new()` ~30 KiB rồi move vào
/// `Window` trong `open()`) cùng độ sâu render — 64 KiB từng tràn khi mở cửa
/// sổ; 256 KiB đủ cho mẫu hình "bản tạm + bản move" và tăng trưởng tương lai.
/// Tiến trình User ở Ring 3 KHÔNG còn dùng chung stack này khi gọi `syscall`/IRQ.
pub const SYSCALL_STACK_SIZE: usize = 256 * 1024;
const _: () = assert!(SYSCALL_STACK_SIZE == 262144, "GUI stack size mismatch");

/// Kích thước Kernel Stack riêng cho mỗi slot luồng User (32 KiB, căn lề 16 byte).
pub const THREAD_KERNEL_STACK_SIZE: usize = 32 * 1024;

/// Bộ đệm stack riêng của GUI Kernel (`run_gui()`)
#[allow(dead_code)]
#[repr(align(16))]
struct SyscallStack([u8; SYSCALL_STACK_SIZE]);

#[no_mangle]
static mut KERNEL_SYSCALL_STACK: SyscallStack = SyscallStack([0; SYSCALL_STACK_SIZE]);

/// Hồ (pool) Kernel Stack riêng biệt cho từng slot luồng User (`0..MAX_THREADS`),
/// dùng cho cả `syscall_entry`, `TSS.RSP0` (`int 0x80`, timer IRQ và CPU exceptions từ Ring 3).
#[repr(align(16))]
#[derive(Clone, Copy)]
struct ThreadKernelStack([u8; THREAD_KERNEL_STACK_SIZE]);

static mut USER_THREAD_KSTACKS: [ThreadKernelStack; crate::scheduler::MAX_THREADS] =
    [ThreadKernelStack([0; THREAD_KERNEL_STACK_SIZE]); crate::scheduler::MAX_THREADS];

/// Đỉnh Kernel Stack của luồng User đang hoạt động (được `syscall_entry` nạp vào `RSP`).
#[no_mangle]
pub static mut ACTIVE_SYSCALL_RSP: u64 = 0;

/// Trả về địa chỉ đỉnh Kernel Stack (căn lề 16 byte) của slot luồng `slot`.
#[inline]
pub fn thread_kernel_stack_top(slot: usize) -> u64 {
    let idx = slot % crate::scheduler::MAX_THREADS;
    let base = unsafe { core::ptr::addr_of!(USER_THREAD_KSTACKS[idx]).cast::<u8>() as u64 };
    (base + THREAD_KERNEL_STACK_SIZE as u64) & !0xFu64
}

/// Kích hoạt Kernel Stack riêng của `slot` cho cả `syscall_entry` (`ACTIVE_SYSCALL_RSP`)
/// lẫn ngắt/ngoại lệ từ Ring 3 (`TSS.privilege_stack_table[0]`).
#[inline]
pub fn activate_thread_kernel_stack(slot: usize) {
    let top = thread_kernel_stack_top(slot);
    unsafe {
        core::ptr::write_volatile(core::ptr::addr_of_mut!(ACTIVE_SYSCALL_RSP), top);
    }
    crate::gdt::set_kernel_stack(x86_64::VirtAddr::new(top));
}

/// Chuyển `RSP` sang đỉnh `KERNEL_SYSCALL_STACK` (256 KiB dành riêng cho GUI) rồi chạy `run_gui()`.
pub unsafe fn enter_gui_on_dedicated_stack(
    boot_info: &'static mut bootloader_api::BootInfo,
) -> ! {
    extern "C" fn gui_trampoline(boot_info_ptr: *mut bootloader_api::BootInfo) -> ! {
        let boot_info = unsafe { &mut *boot_info_ptr };
        crate::run_gui(boot_info)
    }

    let gui_stack_top =
        (core::ptr::addr_of!(KERNEL_SYSCALL_STACK).cast::<u8>() as u64 + SYSCALL_STACK_SIZE as u64)
            & !0xFu64;
    let ptr = boot_info as *mut bootloader_api::BootInfo;
    core::arch::asm!(
        "mov rsp, {stack}",
        "xor rbp, rbp",
        "call {entry}",
        "ud2",
        stack = in(reg) gui_stack_top,
        entry = sym gui_trampoline,
        in("rdi") ptr,
        options(noreturn)
    );
}

static GUI_STACK_GUARD: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Check the existing stack's low end without changing its mapping, size or ABI.
pub fn init_gui_stack_guard() {
    let base = core::ptr::addr_of_mut!(KERNEL_SYSCALL_STACK).cast::<u8>();
    let sp: usize;
    unsafe { core::arch::asm!("mov {}, rsp", out(reg) sp, options(nomem, nostack, preserves_flags)); }
    if sp > base as usize + 128 && sp < base as usize + SYSCALL_STACK_SIZE {
        unsafe { core::ptr::write_bytes(base, 0xa5, 128); }
        GUI_STACK_GUARD.store(true, core::sync::atomic::Ordering::Relaxed);
    }
}

pub fn gui_stack_intact() -> bool {
    if !GUI_STACK_GUARD.load(core::sync::atomic::Ordering::Relaxed) { return true; }
    let base = core::ptr::addr_of!(KERNEL_SYSCALL_STACK).cast::<u8>();
    (0..128).all(|i| unsafe { core::ptr::read_volatile(base.add(i)) == 0xa5 })
}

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
    #[link_name = "syscall_entry"]
    fn syscall_entry();
}

/// Assembly: chuyển ngữ cảnh sang user mode theo CpuContext (noreturn, iretq).
extern "C" {
    #[link_name = "switch_to_user"]
    fn switch_to_user(ctx: *const CpuContext) -> !;
}

/// Con tro den vung stack da luu toan bo thanh ghi user o `syscall_entry`
/// (duoc gan ngay khi chuyen sang kernel syscall stack). Dung de sao luu cac
/// thanh ghi callee-saved (rbx, rbp, r12-r15) cua thread hien tai khi SYS_YIELD.
#[no_mangle]
pub static mut SYSCALL_SAVE_SP: u64 = 0;

global_asm!(
    ".intel_syntax noprefix",
    ".global syscall_entry",
    "syscall_entry:",
    // 1. Lưu User RSP vào biến scratch và chuyển ngay sang Kernel Stack riêng của luồng hiện tại
    // (KHÔNG đụng vào KERNEL_SYSCALL_STACK của run_gui!)
    "mov [rip + USER_RSP_SCRATCH], rsp",
    "mov rsp, [rip + ACTIVE_SYSCALL_RSP]",
    // A completed yield must not redirect a later, ordinary syscall.
    "mov qword ptr [rip + YIELD_REQUESTED], 0",
    "mov qword ptr [rip + YIELD_TARGET_CTX], 0",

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
    // Lưu con trỏ vung luu thanh ghi (de syscall_dispatcher co the sao luu callee-saved cua thread).
    // Sau 8 push: [RSP]=r15, [+8]=r14, [+16]=r13, [+24]=r12, [+32]=rbx, [+40]=rbp
    "mov [rip + SYSCALL_SAVE_SP], rsp",

    // Lưu user RIP / RFLAGS vao static de syscall_dispatcher doc duoc
    "mov [rip + SAVED_USER_RIP], rcx",
    "mov [rip + SAVED_USER_RFLAGS], r11",

    // 4. Chuẩn bị đối số cho syscall_dispatcher:
    // System V ABI: rdi=id, rsi=arg1, rdx=arg2, rcx=arg3
    // Luc nay: RAX=id, RDI=arg1, RSI=arg2, RDX=arg3
    "mov rcx, rdx",       // arg3
    "mov rdx, rsi",       // arg2
    "mov rsi, rdi",       // arg1
    "mov rdi, rax",       // id
    "call syscall_dispatcher",
    // Gia tri tra ve cua syscall nam trong RAX

    // Kiem tra co yeu cau yield (SYS_YIELD / SYS_THREAD_EXIT)
    "cmp qword ptr [rip + YIELD_REQUESTED], 0",
    "je .no_yield",

    // Co yield: nap context thread moi va iretq ve user mode (noreturn)
    "mov rdi, [rip + YIELD_TARGET_CTX]",
    "call switch_to_user",

    ".no_yield:",
    // 5. Khoi phuc cac thanh ghi da luu
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",

    // 6. Khoi phuc R11 (User RFLAGS) va RCX (User RIP)
    "pop r11",
    "pop rcx",

    // 7. Khoi phuc User RSP
    "mov rsp, [rip + USER_RSP_SCRATCH]",

    // 8. Tro ve User Mode Ring 3 bang lenh sysretq
    "sysretq"
);

/// Kết quả trả về của system call theo System V ABI: `status` trong RAX, `out` trong RDX.
#[repr(C)]
pub struct SyscallRet {
    pub status: u64,
    pub out: u64,
}

/// Bộ điều phối System Call của Kernel
#[no_mangle]
/// Trả về `SyscallRet`: `status` về Ring 3 qua RAX, `out` qua RDX (System V ABI).
/// `syscall_entry` không chạm RAX/RDX giữa `call syscall_dispatcher` và `sysretq`.
pub extern "C" fn syscall_dispatcher(id: u64, arg1: u64, arg2: u64, arg3: u64) -> SyscallRet {
    // Ghi trace: syscall bắt đầu
    trace::trace_syscall_enter(id, arg1, arg2, arg3);

    // Doc user context da luu boi syscall_entry truoc khi goi dispatcher
    let user_rip = unsafe { SAVED_USER_RIP };
    let user_rflags = unsafe { SAVED_USER_RFLAGS };
    let user_rsp = unsafe { USER_RSP_SCRATCH };
    let user_cs = (GDT.1.user_code.0 | 3) as u64;
    let user_ss = (GDT.1.user_data.0 | 3) as u64;

    let ret = match id {
        SYS_PRINT => {
            let str_ptr = arg1 as *const u8;
            let len = arg2 as usize;
            if !str_ptr.is_null() && len > 0 && len < 4096 {
                let slice = unsafe { core::slice::from_raw_parts(str_ptr, len) };
                if let Ok(s) = core::str::from_utf8(slice) {
                    serial_println!("[SYSCALL SYS_PRINT] {}", s);
                } else {
                    serial_println!("[SYSCALL SYS_PRINT] (Dữ liệu không phải chuỗi UTF-8 hợp lệ)");
                }
            }
            SyscallRet { status: 0, out: 0 }
        }
        SYS_YIELD => {
            serial_println!("[SYSCALL SYS_YIELD] Thread yêu cầu nhượng CPU.");
            crate::log_info!("GỌI HỆ THỐNG: SYS_YIELD");

            // Toan bo luoc trinh trong mot lock de tranh deadlock (schedule_next cung lock SCHEDULER)
            let result = {
                let mut sched = SCHEDULER.lock();
                // 1. Luu context thread hien tai (rip/rflags/rsp/cs/ss tu syscall_entry)
                if let Some(cur_id) = sched.current_id() {
                    if let Some(t) = sched.thread_by_id_mut(cur_id) {
                        t.context.rip = user_rip;
                        t.context.rflags = user_rflags;
                        t.context.rsp = user_rsp;
                        t.context.cs = user_cs;
                        t.context.ss = user_ss;
                        t.context.rax = 0; // SYS_YIELD's return value.
                        t.context.rcx = user_rip;
                        t.context.r11 = user_rflags;
                        // Luu cac thanh ghi callee-saved (rbx, rbp, r12-r15) tu vung stack da luu o syscall_entry.
                        // Layout vung luu (push rcx, r11, rbp, rbx, r12, r13, r14, r15):
                        //   [+00]=r15 [+08]=r14 [+10]=r13 [+18]=r12 [+20]=rbx [+28]=rbp
                        let save_sp = unsafe { SYSCALL_SAVE_SP };
                        if save_sp != 0 {
                            let regs = unsafe { &*(save_sp as *const [u64; 6]) };
                            t.context.r15 = regs[0];
                            t.context.r14 = regs[1];
                            t.context.r13 = regs[2];
                            t.context.r12 = regs[3];
                            t.context.rbx = regs[4];
                            t.context.rbp = regs[5];
                        }
                    }
                }
                // 2. Chon thread tiep theo (co lock trong method)
                unsafe { sched.schedule_next() }
            };

            if let Some((ctx_ptr, new_cr3)) = result {
                let old_cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
                if new_cr3 != old_cr3 {
                    unsafe { write_cr3(new_cr3) };
                }
                crate::process::reap_pending_isolated_pml4s();
                unsafe {
                    YIELD_REQUESTED = 1;
                    YIELD_TARGET_CTX = ctx_ptr;
                }
            } else {
                crate::process::reap_pending_isolated_pml4s();
            }
            SyscallRet { status: 0, out: 0 }
        }
        SYS_EXIT => {
            #[cfg(feature = "context-self-test")]
            crate::context_self_test::on_exit(arg1);
            serial_println!("[SYSCALL SYS_EXIT] Thread Ring 3 kết thúc với mã thoát: {}", arg1);
            trace::trace_syscall_exit(arg1);
            crate::log_info!("GỌI HỆ THỐNG: SYS_EXIT");
            crate::process::terminate_current_process(crate::process::ProcessExitReason::Normal(arg1));
        }
        SYS_GETPID => {
            SyscallRet { status: 1, out: 0 }
        }
        SYS_THREAD_CREATE => {
            // arg1 = entry_point, arg2 = user_stack_top
            let entry_point = arg1;
            let stack_top = arg2;
            let thread = Thread::new(0, "user_thread", entry_point, stack_top, user_cs, user_ss);
            let tid = add_thread(thread);
            serial_println!("[SYSCALL SYS_THREAD_CREATE] Tao thread #{}", tid);
            crate::log_info!("GỌI HỆ THỐNG: SYS_THREAD_CREATE");
            SyscallRet {
                status: tid as u64,
                out: 0,
            }
        }
        SYS_THREAD_EXIT => {
            serial_println!("[SYSCALL SYS_THREAD_EXIT] Thread hiện tại kết thúc.");
            crate::log_info!("GỌI HỆ THỐNG: SYS_THREAD_EXIT");
            crate::process::terminate_current_process(crate::process::ProcessExitReason::Normal(0));
        }
        ABI_GATEWAY_ID => {
            // arg1 = service_id, arg2 = fn_id, arg3 = user_arg1
            // (quy ước của bie_abi::abi_dispatch; xem kernel/src/bie_abi.rs).
            let ret = crate::bie_abi::abi_dispatch(arg1, arg2, arg3);
            // out được truyền về Ring 3 qua RDX (System V ABI, không bị ghi đè giữa `call` và `sysretq`).
            SyscallRet {
                status: ret.0,
                out: ret.1,
            }
        }
        _ => {
            serial_println!("[SYSCALL] Yeu cau System Call khong xac dinh: ID={}", id);
            crate::log_error!("SYSCALL: yêu cầu không xác định");
            SyscallRet {
                status: u64::MAX,
                out: 0,
            }
        }
    };

    // Ghi trace: syscall ket qua tra ve (tru SYS_EXIT/SYS_THREAD_EXIT/SYS_YIELD da switch context)
    if id != SYS_EXIT && id != SYS_THREAD_EXIT && id != SYS_YIELD {
        trace::trace_syscall_exit(ret.status);
    }

    ret
}

/// Kiểm tra CPU có hỗ trợ bit `NX` (`IA32_EFER.NXE`, CPUID `0x8000_0001` EDX bit 20) hay không.
fn cpuid_nx_supported() -> bool {
    let max_ext = unsafe { core::arch::x86_64::__cpuid(0x8000_0000).eax };
    if max_ext < 0x8000_0001 {
        return false;
    }
    let ext_features = unsafe { core::arch::x86_64::__cpuid(0x8000_0001).edx };
    (ext_features & (1 << 20)) != 0
}

/// Khoi tao cac thanh ghi MSR cho System Call (IA32_EFER, IA32_STAR, IA32_LSTAR, IA32_FMASK)
pub fn init() {
    let nx_ok = cpuid_nx_supported();
    unsafe {
        // 0. Kích hoạt Kernel Stack riêng của slot 0 làm mặc định ban đầu cho Ring 3
        activate_thread_kernel_stack(0);

        // 1. Kích hoạt System Call Extensions (SCE, bit 0) và No-Execute Enable (NXE, bit 11) trong IA32_EFER
        let efer = read_msr(IA32_EFER);
        let mut new_efer = efer | EFER_SCE;
        if nx_ok {
            new_efer |= EFER_NXE;
        }
        write_msr(IA32_EFER, new_efer);
        crate::memory::set_nx_enabled(nx_ok);

        // 2. Cau hinh IA32_STAR:
        // Bits [47:32] = Kernel CS/SS base selector: 0x0008 (Kernel CS = 0x08, Kernel SS = 0x10)
        // Bits [63:48] = User CS/SS base selector: 0x0010 (User SS = (0x10+8)|3 = 0x1B, User CS = (0x10+16)|3 = 0x23)
        let star_val = (0x0010u64 << 48) | (0x0008u64 << 32);
        write_msr(IA32_STAR, star_val);

        // 3. Cau hinh IA32_LSTAR: Dia chi diem vao ham xu ly syscall_entry
        let lstar_val = syscall_entry as *const () as usize as u64;
        write_msr(IA32_LSTAR, lstar_val);

        // 4. Cau hinh IA32_FMASK: Mask co ngat (IF = 0x200) de vo hieu hoa ngat tam thoi khi moi vao syscall
        write_msr(IA32_FMASK, 0x200);
    }

    serial_println!(
        "[SYSCALL] Đã thiết lập IA32_LSTAR=0x{:X}, IA32_STAR & NXE={} đã kích hoạt cho Ring 3!",
        syscall_entry as *const () as usize as u64,
        nx_ok
    );
}
