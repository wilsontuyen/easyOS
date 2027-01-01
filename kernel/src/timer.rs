use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering};
use crate::context::{write_cr3, CpuContext};
use crate::serial_println;
use crate::scheduler;
use x86_64::instructions::port::Port;

static TICKS: AtomicU64 = AtomicU64::new(0);

/// Monotonic 100 Hz PIT tick counter (1 tick = 10 ms).
pub fn ticks() -> u64 {
    TICKS.load(Ordering::Relaxed)
}

const PIC_CMD_MASTER: u16 = 0x20;
const PIC_DATA_MASTER: u16 = 0x21;
const PIC_CMD_SLAVE: u16 = 0xA0;
const PIC_DATA_SLAVE: u16 = 0xA1;
const PIT_CH0_DATA: u16 = 0x40;
const PIT_CMD: u16 = 0x43;

/// IDT entry cua timer IRQ (IRQ 0 sau khi remap PIC master -> 0x20).
pub const IDT_TIMER_IRQ: u8 = 0x20;

/// Tan so ngat timer (Hz). 100 Hz = ngat moi 10 ms.
pub const TIMER_FREQUENCY_HZ: u32 = 100;

/// Remap PIC: master IRQ0-7 -> IDT 0x20-0x27, slave IRQ8-15 -> IDT 0x28-0x2F.
/// Bat buoc truoc khi su dung timer IRQ, neu khong se trung voi IDT entry cua exception.
unsafe fn remap_pic() {
    let mut cmd1 = Port::<u8>::new(PIC_CMD_MASTER);
    let mut data1 = Port::<u8>::new(PIC_DATA_MASTER);
    let mut cmd2 = Port::<u8>::new(PIC_CMD_SLAVE);
    let mut data2 = Port::<u8>::new(PIC_DATA_SLAVE);

    let mask1 = data1.read();
    let mask2 = data2.read();

    // ICW1: khoi tao PIC
    cmd1.write(0x11);
    cmd2.write(0x11);

    // ICW2: vector offset
    data1.write(0x20); // master -> 0x20
    data2.write(0x28); // slave  -> 0x28

    // ICW3: cau hinh ket noi cap (cascade)
    data1.write(0x04); // master co slave tren IRQ2
    data2.write(0x02); // slave ket noi qua IRQ2 cua master

    // ICW4: che do 8086/8088
    data1.write(0x01);
    data2.write(0x01);

    // Phuc hoi cac mask ngat
    data1.write(mask1);
    data2.write(mask2);
}

/// Khoi tao bo dieu khien ngat PIC va PIT timer.
/// Timer se ngat voi tan so TIMER_FREQUENCY_HZ.
/// Lưu ý: Hàm này KHÔNG đăng ký handler vào IDT — việc đó được thực hiện bởi
/// caller (main.rs) thông qua `interrupts::set_handler(IDT_TIMER_IRQ, ...)`
/// trước khi `interrupts::init()` load IDT vào CPU.
pub fn init() {
    // 1. Remap PIC truoc khi cau hinh PIT
    unsafe { remap_pic() };

    // 2. Tinh chia tan so cho PIT (1,193,180 Hz la tan so clock cua PIT)
    let divisor = 1_193_180u32 / TIMER_FREQUENCY_HZ;
    let low = (divisor & 0xFF) as u8;
    let high = ((divisor >> 8) & 0xFF) as u8;

    unsafe {
        let mut cmd_port = Port::<u8>::new(PIT_CMD);
        let mut data_port = Port::<u8>::new(PIT_CH0_DATA);

        // Chan 0, mode 2 (rate generator), lam tron 16-bit (low byte sau high byte)
        cmd_port.write(0x34);
        data_port.write(low);
        data_port.write(high);

        // Bo che IRQ0 (timer), IRQ1 (keyboard), IRQ2 (cascade slave) tren master PIC
        let mut pic_master = Port::<u8>::new(PIC_DATA_MASTER);
        let mask_master = pic_master.read();
        pic_master.write(mask_master & !0x07);

        // Bo che IRQ12 (mouse - bit 4) tren slave PIC
        let mut pic_slave = Port::<u8>::new(PIC_DATA_SLAVE);
        let mask_slave = pic_slave.read();
        pic_slave.write(mask_slave & !0x10);
    }

    serial_println!(
        "[TIMER] PIC remapped + PIT init at {} Hz (IDT 0x{:02X}, handler đăng ký bởi caller)",
        TIMER_FREQUENCY_HZ,
        IDT_TIMER_IRQ
    );
}

global_asm!(
    ".intel_syntax noprefix",
    ".global timer_irq_entry",
    "timer_irq_entry:",
    // Luu toan bo thanh ghi user GPRs len ngan sap ngat (RSP0).
    // Sau 15 push (push r15 dau tien ... push rax cuoi cung):
    //   [RSP]=rax [+8]=rcx [+16]=rdx [+24]=rbx [+32]=rbp [+40]=rsi [+48]=rdi
    //   [+56]=r8  [+64]=r9  [+72]=r10 [+80]=r11 [+88]=r12 [+96]=r13 [+104]=r14 [+112]=r15
    // Khung ngat cua CPU da o tren (RIP,CS,RFLAGS,RSP,SS) o [+120]..[+152].
    // Vung [RSP .. RSP+159] chinh la mot CpuContext hoan toan (xem layout o context.rs).
    "push r15",
    "push r14",
    "push r13",
    "push r12",
    "push r11",
    "push r10",
    "push r9",
    "push r8",
    "push rdi",
    "push rsi",
    "push rbp",
    "push rbx",
    "push rdx",
    "push rcx",
    "push rax",

    // Save RAX before using AL for EOI. Otherwise each timer tick replaces
    // the interrupted code's low byte with 0x20, corrupting arbitrary values.
    "mov al, 0x20",
    "out 0x20, al",

    "mov rdi, rsp",                   // RDI = con tro den CpuContext image luon stack
    "call timer_rust_handler",        // tra ve RAX = con tro CpuContext luong tiep theo, hoac 0 neu khong can chuyen
    "test rax, rax",
    "jz .timer_irq_same",
    "mov rdi, rax",
    "call switch_to_user",            // noreturn: iretq ve luong moi, khong quay lai day

".timer_irq_same:",
    // Khong can chuyen luong: khoi phuc toan bo thanh ghi va iretq ve luong cu (trong suot trong thanh ghi)
    "pop rax",
    "pop rcx",
    "pop rdx",
    "pop rbx",
    "pop rbp",
    "pop rsi",
    "pop rdi",
    "pop r8",
    "pop r9",
    "pop r10",
    "pop r11",
    "pop r12",
    "pop r13",
    "pop r14",
    "pop r15",
    "iretq",
);

extern "C" {
    /// Entry.asm cua timer IRQ, duoc dang ky vao IDT entry 0x20.
    #[link_name = "timer_irq_entry"]
    fn timer_irq_entry();
}

/// Dia chi cua timer_irq_entry (dung de dang ky vao IDT).
/// (Dang thanh fn vi const khong duoc cast con tro sang so nguyen.)
pub fn timer_irq_entry_addr() -> u64 {
    timer_irq_entry as *const () as usize as u64
}

/// Exercise the real IRQ entry before any user thread is scheduled. In
/// particular, sending the PIC EOI must not overwrite the interrupted RAX.
#[cfg(debug_assertions)]
pub fn verify_irq_registers() {
    for expected in [0u64, 1, 0x1234_5678_9ABC_DEF0, u64::MAX] {
        let mut actual = expected;
        unsafe {
            core::arch::asm!("int 0x20", inout("rax") actual);
        }
        assert_eq!(actual, expected, "timer IRQ corrupted RAX");
    }
    serial_println!("[TIMER TEST] RAX preserved across IRQ entry");
}

/// Duoc goi tu `timer_irq_entry` (asm) sau khi da luu toan bo thanh ghi cua luong bi ngat
/// vao mot CpuContext image o `regs`.
///
/// Xu ly preemptive scheduling: luu ngữ cảnh luong hien tai, chon luong tiep theo,
/// reload CR3 neu can, tra ve con tro CpuContext cua luong moi (hoac 0 neu giu nguyen luong cu).
#[no_mangle]
pub extern "C" fn timer_rust_handler(regs: *const u64) -> *mut CpuContext {
    TICKS.fetch_add(1, Ordering::Relaxed);
    crate::display::tick_boot_loading_from_irq();
    unsafe {
        // Toan bo anh xa luong dang ngat chinh la mot CpuContext (xem layout o context.rs).
        let ctx = core::ptr::read(regs as *const CpuContext);

        // Kernel code (including boot, GUI and syscall critical sections) is
        // not a schedulable user context. Never replace a thread with its frame.
        if ctx.cs & 3 != 3 {
            return core::ptr::null_mut();
        }

        let (result, had_user_thread) = {
            let mut sched = scheduler::SCHEDULER.lock();
            if let Some(cur_id) = sched.current_id() {
                #[cfg(feature = "context-self-test")]
                crate::context_self_test::on_timer(cur_id, &ctx);
                if let Some(t) = sched.thread_by_id_mut(cur_id) {
                    // Luu toan bo trang thai thanh ghi cua luong bi ngat timer
                    t.context = ctx;
                    // Preempt exactly once; the demo budget is charged here.
                    sched.preempt_current();
                }

                // Chon luong tiep theo tu ready queue.
                (unsafe { sched.schedule_next() }, true)
            } else {
                // Che do GUI: khong co thread nao, giu nguyen luong hien tai.
                (None, false)
            }
        };

        match result {
            Some((next_ctx_ptr, new_cr3)) => {
                // Neu CR3 thay doi (doi process), reload PML4 TRUOC KHI switch_to_user va thu hoi PML4 cu
                let old_cr3 = x86_64::registers::control::Cr3::read().0.start_address().as_u64();
                if new_cr3 != old_cr3 {
                    serial_println!(
                        "[TIMER] reload CR3 0x{:016X} -> 0x{:016X}",
                        old_cr3,
                        new_cr3
                    );
                    write_cr3(new_cr3);
                }
                crate::process::reap_pending_isolated_pml4s();
                next_ctx_ptr
            }
            None => {
                if had_user_thread {
                    // Luồng User cuối cùng vừa hết lượt chạy trong timer IRQ:
                    // Thu hồi PML4 cô lập và trả quyền về host Kernel / GUI (tránh iretq về luồng đã hủy).
                    crate::process::finish_when_no_threads_remain(
                        crate::process::ProcessExitReason::PreemptBudgetExhausted,
                    );
                }
                core::ptr::null_mut()
            }
        }
    }
}
