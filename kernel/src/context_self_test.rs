//! Feature-gated Ring 3 regression for context restoration, not a Win32 test.

use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use bootloader_api::BootInfo;
use x86_64::structures::paging::{FrameAllocator, Mapper, OffsetPageTable, Page, PageTableFlags};
use x86_64::VirtAddr;
use crate::{context::CpuContext, memory, scheduler, serial_println, thread::Thread};

const TIMER_ROUNDS: u64 = 16;
const YIELD_ROUNDS: u64 = 16;
const STACKS: [u64; 2] = [0x5000_0000, 0x5001_0000];
const STACK_BYTES: u64 = 16384;
const DATA_BYTES: u64 = 512;
static TICKS: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static EXPECTED_CR3: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static COMPLETED: AtomicUsize = AtomicUsize::new(0);

global_asm!(r#"
.macro check reg, offset, number
    cmp \reg, [rsp + \offset]
    jne .Lbad\number
.endm
.macro check_all
    check rax, 0, 0
    check rcx, 8, 1
    check rdx, 16, 2
    check rbx, 24, 3
    check rbp, 32, 4
    check rsi, 40, 5
    check rdi, 48, 6
    check r8, 56, 7
    check r9, 64, 8
    check r10, 72, 9
    check r11, 80, 10
    check r12, 88, 11
    check r13, 96, 12
    check r14, 104, 13
    check r15, 112, 14
    check rsp, 120, 15
.endm
.macro check_callee
    check rbx, 24, 3
    check rbp, 32, 4
    check r12, 88, 11
    check r13, 96, 12
    check r14, 104, 13
    check r15, 112, 14
    check rsp, 120, 15
.endm
.global context_test_code_start
.global context_test_code_end
context_test_code_start:
    check_all
    mov qword ptr [rsp + 136], 1
.Ltimer_loop:
    check_all
    pause
    cmp qword ptr [rsp + 168], 16
    jb .Ltimer_loop
    mov qword ptr [rsp + 136], 2
    mov qword ptr [rsp + 128], 0
.Lyield_loop:
    mov eax, 2
    syscall
    cmp rax, 0
    jne .Lbad16
    check_callee
    mov eax, 4
    syscall
    cmp rax, 1
    jne .Lbad17
    check_callee
    inc qword ptr [rsp + 128]
    cmp qword ptr [rsp + 128], 16
    jb .Lyield_loop
    mov qword ptr [rsp + 136], 3
    mov eax, 3
    xor edi, edi
    syscall
    ud2
.macro bad number
.Lbad\number:
    mov edi, \number + 1
    jmp .Lfailed
.endm
    bad 0
    bad 1
    bad 2
    bad 3
    bad 4
    bad 5
    bad 6
    bad 7
    bad 8
    bad 9
    bad 10
    bad 11
    bad 12
    bad 13
    bad 14
    bad 15
    bad 16
    bad 17
.Lfailed:
    mov eax, 3
    syscall
    ud2
context_test_code_end:
.purgem check
.purgem check_all
.purgem check_callee
.purgem bad
"#);

fn data_address(id: usize) -> u64 { STACKS[id] + STACK_BYTES - DATA_BYTES }

pub fn run(boot_info: &'static mut BootInfo, mapper: &mut OffsetPageTable<'static>, offset: VirtAddr) -> ! {
    x86_64::instructions::interrupts::disable();
    serial_println!("[CONTEXT TEST] begin: 2 x86-64 Ring 3 threads, 16 PIT ticks + 16 yields each");
    extern "C" { fn context_test_code_start(); fn context_test_code_end(); }
    let code = context_test_code_start as *const u8;
    let code_len = context_test_code_end as *const () as usize - code as usize;
    assert!(code_len <= 4096);
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;
    let mut allocator = memory::FRAME_ALLOCATOR.lock();
    let code_frame = allocator.allocate_frame().expect("test code frame");
    let code_page = Page::containing_address(VirtAddr::new(0x4000_0000));
    unsafe {
        mapper.map_to(code_page, code_frame, flags, &mut *allocator).expect("test code map").flush();
        memory::ensure_user_accessible_hierarchy(offset, code_page);
        core::ptr::copy_nonoverlapping(code, (offset + code_frame.start_address().as_u64()).as_mut_ptr(), code_len);
    }
    for id in 0..2 {
        for page_index in 0..STACK_BYTES / 4096 {
            let frame = allocator.allocate_frame().expect("test stack frame");
            let page = Page::containing_address(VirtAddr::new(STACKS[id] + page_index * 4096));
            unsafe {
                mapper.map_to(page, frame, flags, &mut *allocator).expect("test stack map").flush();
                memory::ensure_user_accessible_hierarchy(offset, page);
                core::ptr::write_bytes((offset + frame.start_address().as_u64()).as_mut_ptr::<u8>(), 0, 4096);
            }
        }
    }
    // Shared lower-level mappings are intentional: this tests hardware CR3 reload only.
    let other_cr3 = unsafe { memory::create_process_pml4(offset, &mut *allocator).expect("test PML4") };
    drop(allocator);
    let selectors = &crate::gdt::GDT.1;
    for id in 0..2 {
        let cr3 = if id == 0 { memory::active_kernel_cr3() } else { other_cr3.start_address().as_u64() };
        EXPECTED_CR3[id].store(cr3, Ordering::Relaxed);
        let mut thread = Thread::with_cr3(id, "context_test", 0x4000_0000, data_address(id),
            (selectors.user_code.0 | 3) as u64, (selectors.user_data.0 | 3) as u64, cr3)
            .with_runs_left(10000);
        let mut values = [0u64; 15];
        for (index, value) in values.iter_mut().enumerate() {
            *value = ((id as u64 + 1) << 48) | (0xA500 + index as u64);
        }
        // CpuContext starts with exactly the fifteen GPRs in this order.
        unsafe {
            core::ptr::copy_nonoverlapping(values.as_ptr(), core::ptr::addr_of_mut!(thread.context).cast::<u64>(), 15);
            let data = data_address(id) as *mut u64;
            core::ptr::copy_nonoverlapping(values.as_ptr(), data, 15);
            data.add(15).write(data_address(id));
        }
        scheduler::add_thread(thread);
    }
    unsafe { crate::SAVED_BOOT_INFO = Some(boot_info); }
    scheduler::set_current(0);
    // A timer vector during boot/kernel work must not overwrite the selected
    // user's context or schedule another thread before the initial IRETQ.
    unsafe { core::arch::asm!("int 0x20"); }
    {
        let sched = scheduler::SCHEDULER.lock();
        assert_eq!(sched.current_id(), Some(0));
        let context = &sched.thread_by_id(0).unwrap().context;
        assert_eq!(context.rip, 0x4000_0000);
        assert_eq!(context.rax, (1 << 48) | 0xA500);
    }
    serial_println!("[CONTEXT TEST] PASS Ring 0 IRQ leaves selected user context unchanged");
    let context = {
        let sched = scheduler::SCHEDULER.lock();
        core::ptr::addr_of!(sched.thread_by_id(0).unwrap().context)
    };
    // IRETQ enables IF from the user context after restoration is complete.
    unsafe { crate::context::switch_to_user(context) }
}

pub fn on_timer(id: usize, ctx: &CpuContext) {
    assert!(id < 2);
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    assert_eq!(cr3, EXPECTED_CR3[id].load(Ordering::Relaxed), "test: wrong hardware CR3");
    assert_eq!(ctx.rsp, data_address(id), "test: wrong user RSP");
    let ticks = TICKS[id].fetch_add(1, Ordering::Relaxed) + 1;
    unsafe { ((data_address(id) + 168) as *mut u64).write_volatile(ticks); }
    if ticks == 1 || ticks == TIMER_ROUNDS {
        serial_println!("[CONTEXT TEST] PIT tid={} ticks={}", id, ticks);
    }
}

pub fn on_exit(code: u64) {
    let id = scheduler::current_id().expect("test exiting thread");
    assert_eq!(code, 0, "context test FAIL: tid={} register/check index (1-based)", id);
    let cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
    assert_eq!(cr3, EXPECTED_CR3[id].load(Ordering::Relaxed), "test: wrong CR3 after yield");
    let data = data_address(id) as *const u64;
    let (yields, stage) = unsafe { (data.add(16).read_volatile(), data.add(17).read_volatile()) };
    let ticks = TICKS[id].load(Ordering::Relaxed);
    assert!(ticks >= TIMER_ROUNDS);
    assert_eq!(yields, YIELD_ROUNDS);
    assert_eq!(stage, 3);
    COMPLETED.fetch_or(1 << id, Ordering::Relaxed);
    serial_println!("[CONTEXT TEST] PASS tid={} PIT={} yields={} exit=0", id, ticks, yields);
}

pub fn verify_complete() {
    assert_eq!(COMPLETED.load(Ordering::Relaxed), 3, "test: both threads must exit normally");
    serial_println!("[CONTEXT TEST] PASS complete: both threads exited normally");
}
