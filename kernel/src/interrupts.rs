use core::arch::global_asm;
use spin::Once;
use x86_64::instructions::port::Port;
use x86_64::registers::control::Cr2;
use x86_64::structures::idt::{
    InterruptDescriptorTable, InterruptStackFrame, PageFaultErrorCode,
};
use x86_64::{PrivilegeLevel, VirtAddr};

use crate::serial_println;
use crate::timer::{IDT_TIMER_IRQ, timer_irq_entry_addr};

extern "C" {
    #[link_name = "compat_int80_entry"]
    fn compat_int80_entry();
}

/// In gọn thông tin chết chóc lên MÀN HÌNH (máy thật thường không nối serial):
/// 4 dòng trong khung tối góc trái trên, chụp ảnh được như khi báo lỗi GUI.
/// `detail` được cắt còn 88 ký tự, không cấp phát bộ nhớ.
fn fatal_screen(tag: &str, detail: core::fmt::Arguments<'_>) {
    struct Buf([u8; 88], usize);
    impl core::fmt::Write for Buf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let b = s.as_bytes();
            let n = b.len().min(self.0.len() - self.1);
            self.0[self.1..self.1 + n].copy_from_slice(&b[..n]);
            self.1 += n;
            Ok(())
        }
    }
    let mut buf = Buf([0; 88], 0);
    let _ = core::fmt::Write::write_fmt(&mut buf, format_args!("{}", detail));
    let text = core::str::from_utf8(&buf.0[..buf.1]).unwrap_or("");
    crate::display::emergency_screen([tag, text, "", "HLT - Can khoi dong lai"]);
}

/// IDT bang bang cong o che do pub de cac module khac (vd: timer) co the
/// dang ky handler cho IRQ entry truoc khi IDT duoc load vao CPU.
pub static mut IDT: InterruptDescriptorTable = InterruptDescriptorTable::new();

static IDT_CONFIGURED: Once = Once::new();

/// Cau hinh IDT (cac exception + int 0x80) chua vao bo nho, chua lenh lidt.
/// Duoc goi mot lan duy nhất.
fn configure_idt() {
    let mut idt = InterruptDescriptorTable::new();

    // 1. Breakpoint (#BP, Exception 3)
    idt.breakpoint.set_handler_fn(breakpoint_handler);

    // 2. Double Fault (#DF, Exception 8) - gan IST stack rieng biet
    unsafe {
        idt.double_fault
            .set_handler_fn(double_fault_handler)
            .set_stack_index(crate::gdt::DOUBLE_FAULT_IST_INDEX);
    }

    // 3. General Protection Fault (#GP, Exception 13)
    idt.general_protection_fault
        .set_handler_fn(general_protection_fault_handler);

    // 4. Page Fault (#PF, Exception 14)
    idt.page_fault.set_handler_fn(page_fault_handler);

    // 4b. Các exception còn lại — vector để trống trên máy thật = triple fault
    // (khởi động lại im lặng). Bắt hết để dừng có kiểm soát, có thông báo.
    idt.divide_error.set_handler_fn(divide_error_handler);
    idt.invalid_opcode.set_handler_fn(invalid_opcode_handler);
    unsafe {
        idt.stack_segment_fault
            .set_handler_fn(stack_segment_fault_handler);
        idt.segment_not_present
            .set_handler_fn(segment_not_present_handler);
        idt.alignment_check
            .set_handler_fn(alignment_check_handler);
        idt.simd_floating_point
            .set_handler_fn(simd_floating_point_handler);
        idt.security_exception
            .set_handler_fn(security_exception_handler);
    }
    idt.non_maskable_interrupt
        .set_handler_fn(non_maskable_interrupt_handler);
    idt.machine_check.set_handler_fn(machine_check_handler);

    // 5. Cong ngat chan doan phan mem (int 0x80) cho phep goi tu Ring 3 (DPL = 3)
    unsafe {
        idt[0x80]
            .set_handler_addr(VirtAddr::new(
                compat_int80_entry as *const () as usize as u64,
            ))
            .set_privilege_level(PrivilegeLevel::Ring3);
    }

    // 6. Ngat timer IRQ (IDT 0x20). PHAI dang ky o day, TRUOC KHI IDT duoc load bo CPU bang lidt:
    // configure_idt tao mot bang IDT moi, nen viec sua doi static `IDT` sau khi load khong co tac
    // dung gi den bo ngat thuc te cu CPU. Neu bo qua, timer IRQ se gap gate chua co hanh vi
    // (not-present) -> #GP -> Double Fault -> he thong treo ngay lap tuc sau STI.
    unsafe {
        idt[IDT_TIMER_IRQ]
            .set_handler_addr(VirtAddr::new(timer_irq_entry_addr()));
    }

    // 7. Ngat ban phim PS/2 (IRQ1 -> IDT 0x21) va chuot PS/2 (IRQ12 -> IDT 0x2C).
    // PHAI co handler, nguoc lai ngat PS/2 den se lay gate trong (not-present) -> #GP ->
    // Double Fault (vi xay ra trong khoang xu ly ngat) -> he thong HALT.
    // Handlers read PS/2 bytes into the queue consumed by the GUI's ps2.poll().
    unsafe {
        idt[0x21u8].set_handler_fn(keyboard_irq_handler);
        idt[0x2Cu8].set_handler_fn(mouse_irq_handler);
    }

    unsafe { IDT = idt; }
}

/// Dang ky handler cho mot IDT entry bat ky (trước khi load).
/// `index` la so luong IDT (vd: 0x20 la IRQ0 sau khi remap PIC).
/// `addr` la dia chi ham handler (phai co signature x86-interrupt).
pub fn set_handler(index: u8, addr: u64) {
    unsafe {
        IDT[index].set_handler_addr(VirtAddr::new(addr));
    }
}

/// Khoi tao va nap bang phan phoi ngat IDT vao CPU bang lenh lidt.
pub fn init() {
    IDT_CONFIGURED.call_once(|| {
        configure_idt();
    });

    unsafe {
        IDT.load();
    }

    serial_println!("[IDT] Da khoi tao IDT va dang ky cac Exception Handlers thanh cong (kem int 0x80 DPL=3)");
}

/// Handler xử lý Breakpoint Exception (#BP)
/// Cho phép CPU ghi nhận thông tin chẩn đoán và tiếp tục thực thi câu lệnh kế tiếp.
extern "x86-interrupt" fn breakpoint_handler(stack_frame: InterruptStackFrame) {
    serial_println!("================ [EXCEPTION #BP: BREAKPOINT] ================");
    serial_println!(
        "  Instruction Pointer (RIP): 0x{:016X}",
        stack_frame.instruction_pointer.as_u64()
    );
    serial_println!(
        "  Code Segment (CS): 0x{:04X} | CPU Flags (RFLAGS): 0x{:016X}",
        stack_frame.code_segment.0,
        stack_frame.cpu_flags.bits()
    );
    serial_println!(
        "  Stack Pointer (RSP): 0x{:016X} | Stack Segment (SS): 0x{:04X}",
        stack_frame.stack_pointer.as_u64(),
        stack_frame.stack_segment.0
    );
    serial_println!("  Trang thai: Da xu ly Breakpoint, tiep tuc thuc thi chuong trinh.");
    serial_println!("=============================================================");
}

/// Handler xử lý Double Fault Exception (#DF)
/// Sử dụng ngăn xếp riêng biệt (IST) được cấu hình trong TSS để đảm bảo an toàn kể cả khi tràn/hỏng kernel stack.
extern "x86-interrupt" fn double_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) -> ! {
    use crate::emergency_println as serial_println;
    crate::crash_log::capture(format_args!("DOUBLE FAULT code={:#x} RIP={:#x} RSP={:#x}",
        error_code, stack_frame.instruction_pointer.as_u64(), stack_frame.stack_pointer.as_u64()));
    fatal_screen(
        "#DF DOUBLE FAULT (He thong dung lai)",

        format_args!(
            "RIP={:#x} RSP={:#x} code={:#x}",
            stack_frame.instruction_pointer.as_u64(),
            stack_frame.stack_pointer.as_u64(),
            error_code
        ),
    );
    serial_println!("!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!");
    serial_println!("!!!!!!!!!! [FATAL EXCEPTION #DF: DOUBLE FAULT] !!!!!!!!!!!!!!");
    serial_println!("!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!");
    serial_println!("  Error Code: {}", error_code);
    serial_println!(
        "  Instruction Pointer (RIP): 0x{:016X}",
        stack_frame.instruction_pointer.as_u64()
    );
    serial_println!(
        "  Code Segment (CS): 0x{:04X} | CPU Flags (RFLAGS): 0x{:016X}",
        stack_frame.code_segment.0,
        stack_frame.cpu_flags.bits()
    );
    serial_println!(
        "  Stack Pointer (RSP): 0x{:016X} | Stack Segment (SS): 0x{:04X}",
        stack_frame.stack_pointer.as_u64(),
        stack_frame.stack_segment.0
    );
    serial_println!("  Ngan xep duoc su dung: IST (Interrupt Stack Table) rieng biet");
    serial_println!("  He thong buoc phai dung lai (HALT) de phong ngua Triple Fault.");
    serial_println!("!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!");
    loop {
        x86_64::instructions::hlt();
    }
}

/// Handler xử lý General Protection Fault (#GP)
extern "x86-interrupt" fn general_protection_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) {
    use crate::emergency_println as serial_println;
    crate::crash_log::capture(format_args!("GENERAL PROTECTION code={:#x} RIP={:#x} RSP={:#x}",
        error_code, stack_frame.instruction_pointer.as_u64(), stack_frame.stack_pointer.as_u64()));
    fatal_screen(
        "#GP GENERAL PROTECTION FAULT",

        format_args!(
            "RIP={:#x} code={:#x}",
            stack_frame.instruction_pointer.as_u64(),
            error_code
        ),
    );
    serial_println!("-------------------------------------------------------------");
    serial_println!("-------- [EXCEPTION #GP: GENERAL PROTECTION FAULT] ----------");
    serial_println!("-------------------------------------------------------------");
    serial_println!("  Error Code: 0x{:X} ({})", error_code, error_code);
    serial_println!(
        "  Instruction Pointer (RIP): 0x{:016X}",
        stack_frame.instruction_pointer.as_u64()
    );
    serial_println!(
        "  Code Segment (CS): 0x{:04X} | CPU Flags (RFLAGS): 0x{:016X}",
        stack_frame.code_segment.0,
        stack_frame.cpu_flags.bits()
    );
    serial_println!(
        "  Stack Pointer (RSP): 0x{:016X} | Stack Segment (SS): 0x{:04X}",
        stack_frame.stack_pointer.as_u64(),
        stack_frame.stack_segment.0
    );
    serial_println!("  Loi nghiem trong khong the phuc hoi tu dong. Dung he thong.");
    serial_println!("-------------------------------------------------------------");
    loop {
        x86_64::instructions::hlt();
    }
}

// ---- Các exception còn lại -------------------------------------------------
//
// Vector không có handler trên máy thật dẫn tới triple fault (khởi động lại
// im lặng, mất hết dấu vết). Bắt hết để luôn dừng có kiểm soát với thông báo
// trên màn hình và chẩn đoán trong Nhật ký hệ thống.

fn freeze_common(tag: &str, frame: &InterruptStackFrame, code: Option<u64>, capture: bool) -> ! {
    let rip = frame.instruction_pointer.as_u64();
    let rsp = frame.stack_pointer.as_u64();
    if capture {
        match code {
            Some(code) => crate::crash_log::capture(format_args!(
                "{} RIP={:#x} RSP={:#x} code={:#x}",
                tag, rip, rsp, code
            )),
            None => crate::crash_log::capture(format_args!(
                "{} RIP={:#x} RSP={:#x}",
                tag, rip, rsp
            )),
        }
    }
    fatal_screen(tag, format_args!("RIP={:#x} RSP={:#x}", rip, rsp));
    match code {
        Some(code) => serial_println!(
            "[EXCEPTION] {} RIP={:#x} RSP={:#x} code={:#x}",
            tag,
            rip,
            rsp,
            code
        ),
        None => serial_println!("[EXCEPTION] {} RIP={:#x} RSP={:#x}", tag, rip, rsp),
    }
    loop {
        x86_64::instructions::hlt();
    }
}

extern "x86-interrupt" fn divide_error_handler(f: InterruptStackFrame) {
    freeze_common("#DE DIVIDE ERROR (Chia cho 0)", &f, None, true)
}

extern "x86-interrupt" fn invalid_opcode_handler(f: InterruptStackFrame) {
    freeze_common("#UD INVALID OPCODE (Lenh khong hop le)", &f, None, true)
}

extern "x86-interrupt" fn stack_segment_fault_handler(f: InterruptStackFrame, code: u64) {
    freeze_common("#SS STACK SEGMENT FAULT", &f, Some(code), true)
}

extern "x86-interrupt" fn segment_not_present_handler(f: InterruptStackFrame, code: u64) {
    freeze_common("#NP SEGMENT NOT PRESENT", &f, Some(code), true)
}

extern "x86-interrupt" fn alignment_check_handler(f: InterruptStackFrame, code: u64) {
    freeze_common("#AC ALIGNMENT CHECK", &f, Some(code), true)
}

extern "x86-interrupt" fn simd_floating_point_handler(f: InterruptStackFrame) {
    freeze_common("#XM SIMD FLOATING POINT", &f, None, true)
}

extern "x86-interrupt" fn security_exception_handler(f: InterruptStackFrame, code: u64) {
    freeze_common("#SECURITY EXCEPTION", &f, Some(code), true)
}

extern "x86-interrupt" fn non_maskable_interrupt_handler(f: InterruptStackFrame) {
    // NMI: không làm phiền đường capture (đĩa) — chỉ báo trên màn hình.
    freeze_common("#NMI NON-MASKABLE INTERRUPT", &f, None, false)
}

extern "x86-interrupt" fn machine_check_handler(f: InterruptStackFrame) -> ! {
    // #MC: lỗi phần cứng CPU/bộ nhớ — không đụng đĩa.
    freeze_common("#MC MACHINE CHECK (Loi phan cung)", &f, None, false)
}

/// Handler xử lý Page Fault (#PF)
/// Đọc địa chỉ tuyến tính gây lỗi từ thanh ghi CR2 và phân tích mã cờ PageFaultErrorCode.
extern "x86-interrupt" fn page_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: PageFaultErrorCode,
) {
    let fault_addr_raw = Cr2::read_raw();
    use crate::emergency_println as serial_println;
    crate::crash_log::capture(format_args!("PAGE FAULT code={:#x} CR2={:#x} RIP={:#x} RSP={:#x}",
        error_code.bits(), fault_addr_raw, stack_frame.instruction_pointer.as_u64(), stack_frame.stack_pointer.as_u64()));
    fatal_screen(
        "#PF PAGE FAULT (He thong dung lai)",

        format_args!(
            "CR2={:#x} RIP={:#x} code={:#x}",
            fault_addr_raw,
            stack_frame.instruction_pointer.as_u64(),
            error_code.bits()
        ),
    );

    serial_println!("-------------------------------------------------------------");
    serial_println!("--------------- [EXCEPTION #PF: PAGE FAULT] -----------------");
    serial_println!("-------------------------------------------------------------");
    serial_println!("  Dia chi truy cap gay loi (CR2): 0x{:016X}", fault_addr_raw);
    serial_println!("  Error Code Raw: 0x{:X}", error_code.bits());
    serial_println!(
        "    - Phan loai nguyen nhan : {}",
        if error_code.contains(PageFaultErrorCode::PROTECTION_VIOLATION) {
            "Protection Violation (Trang ton tai nhung sai quyen han)"
        } else {
            "Not Present (Trang chua duoc anh xa)"
        }
    );
    serial_println!(
        "    - Kieu thao tac         : {}",
        if error_code.contains(PageFaultErrorCode::CAUSED_BY_WRITE) {
            "Ghi (Write)"
        } else {
            "Doc (Read)"
        }
    );
    serial_println!(
        "    - Dac quyen CPU         : {}",
        if error_code.contains(PageFaultErrorCode::USER_MODE) {
            "User Mode (Ring 3)"
        } else {
            "Supervisor Mode (Ring 0)"
        }
    );
    serial_println!(
        "    - Chi lenh thuc thi     : {}",
        if error_code.contains(PageFaultErrorCode::INSTRUCTION_FETCH) {
            "Nap chi lenh (Instruction Fetch - NX violation)"
        } else {
            "Truy cap du lieu (Data Access)"
        }
    );
    serial_println!(
        "  Instruction Pointer (RIP): 0x{:016X}",
        stack_frame.instruction_pointer.as_u64()
    );
    serial_println!(
        "  Code Segment (CS): 0x{:04X} | CPU Flags (RFLAGS): 0x{:016X}",
        stack_frame.code_segment.0,
        stack_frame.cpu_flags.bits()
    );
    serial_println!(
        "  Stack Pointer (RSP): 0x{:016X} | Stack Segment (SS): 0x{:04X}",
        stack_frame.stack_pointer.as_u64(),
        stack_frame.stack_segment.0
    );
    serial_println!("  Hien tai Easy OS chua co On-Demand Paging / Ring 3 Crash Recovery.");
    serial_println!("  Dung he thong de bao toan trang thai bo nho.");
    serial_println!("-------------------------------------------------------------");
    loop {
        x86_64::instructions::hlt();
    }
}

/// Xu ly ngat ban phim PS/2 (IRQ1 sau khi remap PIC -> IDT 0x21).
/// Doc byte tu cong 0x60 va day vao hang doi ps2 de `ps2.poll()` xu ly.
/// Sau do gui EOI den master PIC de cho phep ngat tiep theo.
extern "x86-interrupt" fn keyboard_irq_handler(_stack_frame: InterruptStackFrame) {
    unsafe {
        queue_ps2_byte();

        let mut cmd = Port::<u8>::new(0x20);
        cmd.write(0x20); // EOI master PIC
    }
}

/// Xu ly ngat chuot PS/2 (IRQ12 sau khi remap PIC -> IDT 0x2C).
/// Doc byte tu cong 0x60 va day vao hang doi ps2 de `ps2.poll()` xu ly.
/// Sau do gui EOI den ca slave PIC va master PIC (cascade qua IRQ2).
extern "x86-interrupt" fn mouse_irq_handler(_stack_frame: InterruptStackFrame) {
    unsafe {
        queue_ps2_byte();

        // IRQ12 thuoc slave PIC: phai gui EOI cho ca slave PIC (0xA0) va master PIC (0x20)
        let mut slave_cmd = Port::<u8>::new(0xA0);
        slave_cmd.write(0x20);
        let mut master_cmd = Port::<u8>::new(0x20);
        master_cmd.write(0x20);
    }
}

/// Both devices share port 0x60. Check that data is ready and use the status
/// register to identify its source, even if an older IRQ is still pending.
unsafe fn queue_ps2_byte() {
    let status = Port::<u8>::new(0x64).read();
    if status & 0x01 != 0 {
        let data = Port::<u8>::new(0x60).read();
        crate::ps2::Ps2Controller::push_irq_byte(data, status & 0x20 != 0);
    }
}

// ============================================================================
// XỬ LÝ CỔNG NGẮT CHẨN ĐOÁN INT 0x80 (IA-32e Compatibility Mode)
// ============================================================================

global_asm!(
    ".intel_syntax noprefix",
    ".global compat_int80_entry",
    "compat_int80_entry:",
    // CPU đã tự động đẩy [SS, RSP, RFLAGS, CS, RIP] vào RSP0 của TSS khi chuyển từ Ring 3
    // Lưu các thanh ghi GPRs của 32-bit process
    "push rbp",
    "push rbx",
    "push r12",
    "push r13",
    "push r14",
    "push r15",
    "push rdi",
    "push rsi",
    "push rdx",
    "push rcx",
    "push rax",

    // System V ABI: rdi = stack_frame_ptr, rsi = rax, rdx = rbx
    "lea rdi, [rsp + 11 * 8]",
    "mov rsi, rax",
    "mov rdx, rbx",
    "call compat_int80_dispatcher",

    // Kiểm tra giá trị trả về trong RAX:
    // 0 = tiếp tục thực thi mã 32-bit (iretq)
    // 1 = hoàn tất bài test, thoát về kernel 64-bit
    "test rax, rax",
    "jnz 1f",

    // Trường hợp 0: Khôi phục toàn bộ GPRs và gọi iretq quay lại mã 32-bit
    "pop rax",
    "pop rcx",
    "pop rdx",
    "pop rsi",
    "pop rdi",
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "iretq",

    // Trường hợp 1: Thoát bài test và quay lại Kernel Mode 64-bit
    "1:",
    "mov rsp, [rip + KERNEL_RETURN_RSP]",
    "mov qword ptr [rip + KERNEL_RETURN_RSP], 0",
    // Nạp lại các thanh ghi đoạn dữ liệu chuẩn của Kernel
    "mov ax, 0x10", // Kernel Data selector
    "mov ds, ax",
    "mov es, ax",
    "mov fs, ax",
    "mov gs, ax",
    "mov ss, ax",
    // Khôi phục các callee-saved registers của Kernel đã lưu lúc jump_to_user_mode
    "pop r15",
    "pop r14",
    "pop r13",
    "pop r12",
    "pop rbx",
    "pop rbp",
    "ret"
);

/// Bộ phân phối xử lý ngắt chẩn đoán `int 0x80` từ User Mode 32-bit
#[no_mangle]
pub extern "C" fn compat_int80_dispatcher(
    stack_frame_ptr: *const x86_64::structures::idt::InterruptStackFrameValue,
    eax: u64,
    ebx: u64,
) -> u64 {
    let frame = unsafe { &*stack_frame_ptr };
    let cs = frame.code_segment.0;
    let ss = frame.stack_segment.0;
    let eip = frame.instruction_pointer.as_u64() as u32;
    let esp = frame.stack_pointer.as_u64() as u32;
    let rflags = frame.cpu_flags.bits();

    // Xác thực nguồn gốc: Phải xuất phát từ User Mode (RPL = 3)
    if (cs & 3) != 3 {
        serial_println!("[INT 0x80 CANH BAO] Tu choi xu ly: yeu cau khong phai tu Ring 3 (CS=0x{:X})", cs);
        return 1;
    }

    match eax as u32 {
        1 => {
            // Yêu cầu 1: Diagnostic Ping từ 32-bit payload
            serial_println!("================ [INT 0x80: COMPATIBILITY MODE PING] ================");
            serial_println!("  Nguon phat            : IA-32e Compatibility Mode (Ring 3)");
            serial_println!("  Ma lenh yeu cau (EAX) : 0x{:08X}", eax as u32);
            serial_println!("  Du lieu truyen  (EBX) : 0x{:08X}", ebx as u32);
            serial_println!("  Code Segment    (CS)  : 0x{:04X} (User Code 32-bit, DPL=3)", cs);
            serial_println!("  Stack Segment   (SS)  : 0x{:04X} (User Data, DPL=3)", ss);
            serial_println!("  Return EIP            : 0x{:08X}", eip);
            serial_println!("  Return ESP            : 0x{:08X}", esp);
            serial_println!("  RFLAGS                : 0x{:016X}", rflags);
            serial_println!("  Hanh dong             : Ghi nhan su kien va thuc hien IRETQ tro ve ma 32-bit...");
            serial_println!("======================================================================");
            0 // Trả về 0 để iretq tiếp tục thực thi mã 32-bit
        }
        2 => {
            // Yêu cầu 2: Diagnostic Exit sau khi thực thi lệnh 32-bit thành công
            serial_println!("================ [INT 0x80: COMPATIBILITY MODE EXIT] ================");
            serial_println!("  Ma lenh ket thuc (EAX): 0x{:08X}", eax as u32);
            serial_println!("  Gia tri EBX nhan duoc : 0x{:08X}", ebx as u32);
            if (ebx as u32) == 0x12345679 {
                serial_println!("  Kiem tra lenh 32-bit  : HOP LE! Lenh 32-bit 'inc ebx' (opcode 0x43) da tang EBX tu 0x12345678 len 0x12345679.");
            } else {
                serial_println!("  Kiem tra lenh 32-bit  : KHONG KHOP! Gia tri EBX khong dung ket qua mong doi.");
            }
            serial_println!("  Hanh dong             : Hoan tat chu trinh 32-bit, tro ve an toan 64-bit Kernel!");
            serial_println!("======================================================================");
            1 // Trả về 1 để thoát về 64-bit kernel
        }
        _ => {
            serial_println!("[INT 0x80] Ma lenh chẩn đoán khong xac dinh: EAX=0x{:X}", eax);
            1
        }
    }
}
