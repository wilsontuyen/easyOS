use crate::context::{self, write_cr3};
use crate::log;
use crate::scheduler;
use crate::serial_println;
use x86_64::instructions::port::Port;
use x86_64::structures::idt::InterruptStackFrame;

/// Port I/O cua PIC (Programmable Interrupt Controller)
const PIC_CMD_MASTER: u16 = 0x20;
const PIC_DATA_MASTER: u16 = 0x21;
const PIC_CMD_SLAVE: u16 = 0xA0;
const PIC_DATA_SLAVE: u16 = 0xA1;

/// Port I/O cua PIT (Programmable Interval Timer)
const PIT_CH0_DATA: u16 = 0x40;
const PIT_CMD: u16 = 0x43;

/// IDT entry cua timer IRQ (IRQ 0 sau khi remap PIC master -> 0x20).
pub const IDT_TIMER_IRQ: usize = 0x20;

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

/// Gui lenh EOI (End Of Interrupt) den master PIC de cho phep ngoc tiep theo.
unsafe fn pic_eoi_master() {
    let mut cmd = Port::<u8>::new(PIC_CMD_MASTER);
    cmd.write(0x20);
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

        // Bo che IRQ0 (bit 0) cua master PIC de phep ngat timer
        let mut pic_data = Port::<u8>::new(PIC_DATA_MASTER);
        let mask = pic_data.read();
        pic_data.write(mask & !0x01);
    }

    serial_println!(
        "[TIMER] PIC remapped + PIT init at {} Hz (handler dang ky boi caller tai IDT 0x{:02X})",
        TIMER_FREQUENCY_HZ,
        IDT_TIMER_IRQ
    );
}

/// Timer IRQ handler (Bước 3: preemptive context switch).
/// Khi ngat timer den, luu context thread hien tai vao CpuContext,
/// chon thread tiep theo qua scheduler, sau đó switch_to_user (iretq ve thread moi).
pub extern "x86-interrupt" fn timer_handler(stack_frame: InterruptStackFrame) {
    unsafe { pic_eoi_master() };

    // Lay gia tri user context tu InterruptStackFrame (CPU da luu khi ngat tu Ring 3)
    let rip = stack_frame.instruction_pointer.as_u64();
    let cs = stack_frame.code_segment.0 as u64;
    let rflags = stack_frame.cpu_flags.bits();
    let rsp = stack_frame.stack_pointer.as_u64();
    let ss = stack_frame.stack_segment.0 as u64;

    // Doc cac thanh ghi callee-saved cua user thread (rbp, rbx, r12-r15)
    let mut reg_rbp: u64 = 0;
    let mut reg_rbx: u64 = 0;
    let mut reg_r12: u64 = 0;
    let mut reg_r13: u64 = 0;
    let mut reg_r14: u64 = 0;
    let mut reg_r15: u64 = 0;
    unsafe {
        core::arch::asm!(
            "mov {0}, rbp",
            "mov {1}, rbx",
            "mov {2}, r12",
            "mov {3}, r13",
            "mov {4}, r14",
            "mov {5}, r15",
            out(reg) reg_rbp,
            out(reg) reg_rbx,
            out(reg) reg_r12,
            out(reg) reg_r13,
            out(reg) reg_r14,
            out(reg) reg_r15,
            options(nostack, preserves_flags)
        );
    }

    let result = {
        let mut sched = scheduler::SCHEDULER.lock();
        // 1. Luu context thread hien tai (bao hat ca callee-saved registers)
        if let Some(cur_id) = sched.current_id() {
            if let Some(t) = sched.thread_by_id_mut(cur_id) {
                t.context.rip = rip;
                t.context.rflags = rflags;
                t.context.rsp = rsp;
                t.context.cs = cs;
                t.context.ss = ss;
                // Callee-saved registers (System V AMD64 ABI)
                t.context.rbp = reg_rbp;
                t.context.rbx = reg_rbx;
                t.context.r12 = reg_r12;
                t.context.r13 = reg_r13;
                t.context.r14 = reg_r14;
                t.context.r15 = reg_r15;
            }
        }
        // 2. Chon thread tiep theo (khong lock lai, da co lock o tren)
        unsafe { sched.schedule_next() }
    };

    if let Some((ctx_ptr, new_cr3)) = result {
        // Neu CR3 thay doi (doi process), reload PML4 truoc khi switch_to_user
        let old_cr3 = scheduler::current_cr3();
        if new_cr3 != old_cr3 {
            serial_println!("[TIMER] Reload CR3: 0x{:016X} -> 0x{:016X}", old_cr3, new_cr3);
            unsafe { write_cr3(new_cr3) };
        }
        // switch_to_user la noreturn: se iretq ve thread moi, khong quay lai day
        unsafe { context::switch_to_user(ctx_ptr) };
    }

    // Khong co thread moi de chuyen (chi co 1 hoac 0 thread), tro ve thread cu.
    // x86-interrupt convention se tu dong iretq khi ham ket thuc.
    serial_println!("[TIMER] tick (no reschedule)");
    crate::log::log_info("TIMER: tick");
}
