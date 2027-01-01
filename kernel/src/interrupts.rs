use core::arch::global_asm;
use core::sync::atomic::{AtomicU64, Ordering};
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

const NO_PREV_EXCEPTION: u64 = u64::MAX;

/// Lưu thông tin lỗi đầu tiên (nếu có) trước khi bị leo thang thành #DF DOUBLE FAULT.
static LAST_EXCEPTION_RIP: AtomicU64 = AtomicU64::new(0);
static LAST_EXCEPTION_VEC: AtomicU64 = AtomicU64::new(NO_PREV_EXCEPTION);

#[inline]
fn record_last_exception(vec: u64, rip: u64) {
    LAST_EXCEPTION_VEC.store(vec, Ordering::Relaxed);
    LAST_EXCEPTION_RIP.store(rip, Ordering::Relaxed);
}

/// Bộ đệm chuỗi kích thước cố định, không cấp phát heap và cắt an toàn theo ranh giới ký tự UTF-8.
struct FixedBuf<const N: usize> {
    buf: [u8; N],
    len: usize,
}

impl<const N: usize> FixedBuf<N> {
    const fn new() -> Self {
        Self {
            buf: [0; N],
            len: 0,
        }
    }

    fn as_str(&self) -> &str {
        core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
    }
}

impl<const N: usize> core::fmt::Write for FixedBuf<N> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        for ch in s.chars() {
            let mut tmp = [0u8; 4];
            let encoded = ch.encode_utf8(&mut tmp).as_bytes();
            if self.len + encoded.len() > N {
                break;
            }
            self.buf[self.len..self.len + encoded.len()].copy_from_slice(encoded);
            self.len += encoded.len();
        }
        Ok(())
    }
}

/// In gọn thông tin chết chóc lên MÀN HÌNH (máy thật thường không nối serial):
/// 4 dòng trên màn hình khẩn, không cấp phát bộ nhớ.
fn fatal_screen(tag: &str, detail: core::fmt::Arguments<'_>) {
    let mut buf = FixedBuf::<88>::new();
    let _ = core::fmt::Write::write_fmt(&mut buf, format_args!("{}", detail));
    crate::display::emergency_screen([tag, buf.as_str(), "", "HLT - Cần khởi động lại"]);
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

    // 6. Ngat timer IRQ (IDT 0x20). PHAI dang ky o day, TRUOC KHI IDT duoc load bo CPU bang lidt.
    unsafe {
        idt[IDT_TIMER_IRQ]
            .set_handler_addr(VirtAddr::new(timer_irq_entry_addr()));
    }

    // 7. Ngat ban phim PS/2 (IRQ1 -> IDT 0x21) va chuot PS/2 (IRQ12 -> IDT 0x2C).
    unsafe {
        idt[0x21u8].set_handler_fn(keyboard_irq_handler);
        idt[0x2Cu8].set_handler_fn(mouse_irq_handler);
    }

    // 8. Ngat PIC chua su dung (spurious IRQ7 tren master, IRQ15 tren slave,
    // va cac IRQ PIC khong dang ky) — handler trong suot, tra ve an toan tranh #GP.
    for unused in [
        0x22u8, 0x23, 0x24, 0x25, 0x26, 0x27, // Master PIC IRQ2-IRQ7 (tru IRQ1 ban phim)
        0x28, 0x29, 0x2A, 0x2B, 0x2D, 0x2E, 0x2F, // Slave PIC IRQ8-IRQ15 (tru IRQ12 chuot)
    ] {
        unsafe {
            idt[unused].set_handler_fn(spurious_or_unused_irq_handler);
        }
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

    serial_println!("[IDT] Đã khởi tạo IDT và đăng ký các Exception Handlers thành công (kèm int 0x80 DPL=3)");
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
    serial_println!("  Trạng thái: Đã xử lý Breakpoint, tiếp tục thực thi chương trình.");
    serial_println!("=============================================================");
}

/// Handler xử lý Double Fault Exception (#DF)
/// Sử dụng ngăn xếp riêng biệt (IST) được cấu hình trong TSS để đảm bảo an toàn kể cả khi tràn/hỏng kernel stack.
extern "x86-interrupt" fn double_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) -> ! {
    use crate::emergency_println as serial_println;
    let rip_val = stack_frame.instruction_pointer.as_u64();
    let rsp_val = stack_frame.stack_pointer.as_u64();
    let cr2_val = Cr2::read_raw();
    let cs_val = stack_frame.code_segment.0;
    let ss_val = stack_frame.stack_segment.0;
    let flags_val = stack_frame.cpu_flags.bits();
    let prev_vec = LAST_EXCEPTION_VEC.load(Ordering::Relaxed);
    let prev_rip = LAST_EXCEPTION_RIP.load(Ordering::Relaxed);

    let mut rip_buf = [0u8; 24];
    let mut cr2_buf = [0u8; 24];
    let rip_s = hex_u64_grouped(&mut rip_buf, rip_val);
    let cr2_s = hex_u64_grouped(&mut cr2_buf, cr2_val);

    let mut line1 = FixedBuf::<80>::new();
    let mut line2 = FixedBuf::<80>::new();
    let mut line3 = FixedBuf::<80>::new();

    let _ = core::fmt::Write::write_fmt(&mut line1, format_args!("RIP={} RSP={:#x}", rip_s, rsp_val));
    let _ = core::fmt::Write::write_fmt(
        &mut line2,
        format_args!("CR2={} CS={:#x} SS={:#x}", cr2_s, cs_val, ss_val),
    );
    if prev_vec != NO_PREV_EXCEPTION {
        let _ = core::fmt::Write::write_fmt(
            &mut line3,
            format_args!(
                "code={:#x} Prev={}@{:#x} FL={:#x}",
                error_code, prev_vec, prev_rip, flags_val
            ),
        );
    } else {
        let _ = core::fmt::Write::write_fmt(
            &mut line3,
            format_args!("code={:#x} FL={:#x} | HLT - Khởi động lại", error_code, flags_val),
        );
    }

    // Vẽ màn hình khẩn trước để đảm bảo luôn hiển thị kể cả khi ghi log đĩa gặp sự cố.
    crate::display::emergency_screen([
        "#DF DOUBLE FAULT (Hệ thống dừng lại)",
        line1.as_str(),
        line2.as_str(),
        line3.as_str(),
    ]);

    crate::crash_log::capture(format_args!(
        "DOUBLE FAULT code={:#x} RIP={:#x} RSP={:#x} CR2={:#x}",
        error_code, rip_val, rsp_val, cr2_val
    ));

    serial_println!("!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!");
    serial_println!("!!!!!!!!!! [FATAL EXCEPTION #DF: DOUBLE FAULT] !!!!!!!!!!!!!!");
    serial_println!("!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!");
    serial_println!("  Error Code: {}", error_code);
    serial_println!("  Instruction Pointer (RIP): 0x{:016X}", rip_val);
    serial_println!("  CR2 (Fault Address):       0x{:016X}", cr2_val);
    serial_println!(
        "  Code Segment (CS): 0x{:04X} | CPU Flags (RFLAGS): 0x{:016X}",
        cs_val,
        flags_val
    );
    serial_println!(
        "  Stack Pointer (RSP): 0x{:016X} | Stack Segment (SS): 0x{:04X}",
        rsp_val,
        ss_val
    );
    if prev_vec != NO_PREV_EXCEPTION {
        serial_println!("  Prev exception: vec={} RIP=0x{:016X}", prev_vec, prev_rip);
    } else {
        serial_println!("  Prev exception: none");
    }
    serial_println!("  Ngăn xếp được sử dụng: IST (Interrupt Stack Table) riêng biệt");
    serial_println!("  Hệ thống buộc phải dừng lại (HALT) để phòng ngừa Triple Fault.");
    serial_println!("!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!!");
    x86_64::instructions::interrupts::disable();
    loop {
        x86_64::instructions::hlt();
    }
}

/// Handler xử lý General Protection Fault (#GP)
extern "x86-interrupt" fn general_protection_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: u64,
) {
    let rip = stack_frame.instruction_pointer.as_u64();
    let rsp = stack_frame.stack_pointer.as_u64();
    let cs = stack_frame.code_segment.0;
    if (cs & 3) == 3 {
        crate::process::terminate_current_on_user_fault(crate::process::UserFaultInfo {
            vector: 13,
            tag: "#GP",
            error_code,
            rip,
            rsp,
            cr2: 0,
            cs,
        });
    }

    use crate::emergency_println as serial_println;
    record_last_exception(13, rip);

    fatal_screen(
        "#GP GENERAL PROTECTION FAULT",
        format_args!("RIP={:#x} RSP={:#x} code={:#x}", rip, rsp, error_code),
    );
    crate::crash_log::capture(format_args!(
        "GENERAL PROTECTION code={:#x} RIP={:#x} RSP={:#x}",
        error_code, rip, rsp
    ));

    serial_println!("-------------------------------------------------------------");
    serial_println!("-------- [EXCEPTION #GP: GENERAL PROTECTION FAULT] ----------");
    serial_println!("-------------------------------------------------------------");
    serial_println!("  Error Code: 0x{:X} ({})", error_code, error_code);
    serial_println!("  Instruction Pointer (RIP): 0x{:016X}", rip);
    serial_println!(
        "  Code Segment (CS): 0x{:04X} | CPU Flags (RFLAGS): 0x{:016X}",
        stack_frame.code_segment.0,
        stack_frame.cpu_flags.bits()
    );
    serial_println!(
        "  Stack Pointer (RSP): 0x{:016X} | Stack Segment (SS): 0x{:04X}",
        rsp,
        stack_frame.stack_segment.0
    );
    serial_println!("  Lỗi nghiêm trọng không thể phục hồi tự động. Dừng hệ thống.");
    serial_println!("-------------------------------------------------------------");
    x86_64::instructions::interrupts::disable();
    loop {
        x86_64::instructions::hlt();
    }
}

// ---- Các exception còn lại -------------------------------------------------
//
// Vector không có handler trên máy thật dẫn tới triple fault (khởi động lại
// im lặng, mất hết dấu vết). Bắt hết để luôn dừng có kiểm soát với thông báo
// trên màn hình và chẩn đoán trong Nhật ký hệ thống.

fn freeze_common(tag: &'static str, vec: u64, frame: &InterruptStackFrame, code: Option<u64>, capture: bool) -> ! {
    let rip = frame.instruction_pointer.as_u64();
    let rsp = frame.stack_pointer.as_u64();
    let cs = frame.code_segment.0;
    // Thu giữ lỗi ứng dụng Ring 3 (trừ #NMI vec=2 và #MC vec=18 là sự cố phần cứng/ngoại vi).
    if vec != 2 && vec != 18 && (cs & 3) == 3 {
        crate::process::terminate_current_on_user_fault(crate::process::UserFaultInfo {
            vector: vec as u8,
            tag,
            error_code: code.unwrap_or(0),
            rip,
            rsp,
            cr2: 0,
            cs,
        });
    }

    use crate::emergency_println as serial_println;
    record_last_exception(vec, rip);

    match code {
        Some(code) => fatal_screen(tag, format_args!("RIP={:#x} RSP={:#x} code={:#x}", rip, rsp, code)),
        None => fatal_screen(tag, format_args!("RIP={:#x} RSP={:#x}", rip, rsp)),
    }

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
    x86_64::instructions::interrupts::disable();
    loop {
        x86_64::instructions::hlt();
    }
}

extern "x86-interrupt" fn divide_error_handler(f: InterruptStackFrame) {
    freeze_common("#DE DIVIDE ERROR (Chia cho 0)", 0, &f, None, true)
}

extern "x86-interrupt" fn invalid_opcode_handler(f: InterruptStackFrame) {
    freeze_common("#UD INVALID OPCODE (Lệnh không hợp lệ)", 6, &f, None, true)
}

extern "x86-interrupt" fn stack_segment_fault_handler(f: InterruptStackFrame, code: u64) {
    freeze_common("#SS STACK SEGMENT FAULT", 12, &f, Some(code), true)
}

extern "x86-interrupt" fn segment_not_present_handler(f: InterruptStackFrame, code: u64) {
    freeze_common("#NP SEGMENT NOT PRESENT", 11, &f, Some(code), true)
}

extern "x86-interrupt" fn alignment_check_handler(f: InterruptStackFrame, code: u64) {
    freeze_common("#AC ALIGNMENT CHECK", 17, &f, Some(code), true)
}

extern "x86-interrupt" fn simd_floating_point_handler(f: InterruptStackFrame) {
    freeze_common("#XM SIMD FLOATING POINT", 19, &f, None, true)
}

extern "x86-interrupt" fn security_exception_handler(f: InterruptStackFrame, code: u64) {
    freeze_common("#SECURITY EXCEPTION", 30, &f, Some(code), true)
}

extern "x86-interrupt" fn non_maskable_interrupt_handler(f: InterruptStackFrame) {
    // NMI: không làm phiền đường capture (đĩa) — chỉ báo trên màn hình.
    freeze_common("#NMI NON-MASKABLE INTERRUPT", 2, &f, None, false)
}

extern "x86-interrupt" fn machine_check_handler(f: InterruptStackFrame) -> ! {
    // #MC: lỗi phần cứng CPU/bộ nhớ — không đụng đĩa.
    freeze_common("#MC MACHINE CHECK (Lỗi phần cứng)", 18, &f, None, false)
}

/// Format u64 thành hex "0xXXXX_XXXX_XXXX_XXXX" (gạch dưới mỗi 4 chữ số) vào
/// buffer do caller cung cấp, trả về &str của buffer. Không cấp phát bộ nhớ,
/// thích hợp dùng trong exception handler trên máy thật.
fn hex_u64_grouped<'a>(buf: &'a mut [u8; 24], val: u64) -> &'a str {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut pos = 0usize;
    buf[pos] = b'0';
    pos += 1;
    buf[pos] = b'x';
    pos += 1;
    for i in (0..16usize).rev() {
        if i != 0 && i % 4 == 0 {
            buf[pos] = b'_';
            pos += 1;
        }
        let nibble = ((val >> (i * 4)) & 0xF) as usize;
        buf[pos] = HEX[nibble];
        pos += 1;
    }
    core::str::from_utf8(&buf[..pos]).expect("hex ascii")
}

/// Mô tả ngắn cờ PageFaultErrorCode dưới dạng các chữ cái P/W/U/I (chỉ in
/// cái nào đang bật): P=Present, W=Write, U=User, I=Instruction Fetch.
/// Không cấp phát bộ nhớ, dùng mảng byte cố định.
fn format_pf_flags(error_code: PageFaultErrorCode) -> &'static str {
    // Lưu vào static buf — handler dừng hệ thống ngay sau khi in, không cần reentrant.
    static mut BUF: [u8; 16] = [0; 16];
    unsafe {
        let mut pos = 0usize;
        let mut first = true;
        macro_rules! emit {
            ($cond:expr, $letter:expr) => {
                if $cond {
                    if !first {
                        BUF[pos] = b' ';
                        pos += 1;
                    }
                    BUF[pos] = $letter;
                    pos += 1;
                    first = false;
                }
            };
        }
        emit!(error_code.contains(PageFaultErrorCode::PROTECTION_VIOLATION), b'P');
        emit!(error_code.contains(PageFaultErrorCode::CAUSED_BY_WRITE), b'W');
        emit!(error_code.contains(PageFaultErrorCode::USER_MODE), b'U');
        emit!(error_code.contains(PageFaultErrorCode::INSTRUCTION_FETCH), b'I');
        core::str::from_utf8_unchecked(&BUF[..pos])
    }
}

/// Handler xử lý Page Fault (#PF)
/// Đọc địa chỉ tuyến tính gây lỗi từ thanh ghi CR2 và phân tích mã cờ PageFaultErrorCode.
extern "x86-interrupt" fn page_fault_handler(
    stack_frame: InterruptStackFrame,
    error_code: PageFaultErrorCode,
) {
    let fault_addr_raw = Cr2::read_raw();
    let rip_val = stack_frame.instruction_pointer.as_u64();
    let rsp_val = stack_frame.stack_pointer.as_u64();
    let cs_val = stack_frame.code_segment.0;
    if error_code.contains(PageFaultErrorCode::USER_MODE) || (cs_val & 3) == 3 {
        crate::process::terminate_current_on_user_fault(crate::process::UserFaultInfo {
            vector: 14,
            tag: "#PF",
            error_code: error_code.bits(),
            rip: rip_val,
            rsp: rsp_val,
            cr2: fault_addr_raw,
            cs: cs_val,
        });
    }

    use crate::emergency_println as serial_println;
    record_last_exception(14, rip_val);

    // Vẽ màn hình khẩn trước với CR2 / RIP / CODE có nhãn rõ ràng, hex có dấu gạch dưới.
    let mut cr2_buf = [0u8; 24];
    let mut rip_buf = [0u8; 24];
    let cr2 = hex_u64_grouped(&mut cr2_buf, fault_addr_raw);
    let rip = hex_u64_grouped(&mut rip_buf, rip_val);
    let flags = format_pf_flags(error_code);

    let mut line1 = FixedBuf::<64>::new();
    let mut line2 = FixedBuf::<64>::new();
    let mut line3 = FixedBuf::<64>::new();
    let _ = core::fmt::Write::write_fmt(&mut line1, format_args!("CR2={}", cr2));
    let _ = core::fmt::Write::write_fmt(&mut line2, format_args!("RIP={}", rip));
    if flags.is_empty() {
        let _ = core::fmt::Write::write_fmt(
            &mut line3,
            format_args!("CODE={:#x} [none] RSP={:#x}", error_code.bits(), rsp_val),
        );
    } else {
        let _ = core::fmt::Write::write_fmt(
            &mut line3,
            format_args!("CODE={:#x} [{}] RSP={:#x}", error_code.bits(), flags, rsp_val),
        );
    }

    crate::display::emergency_screen([
        "#PF PAGE FAULT (Hệ thống dừng lại)",
        line1.as_str(),
        line2.as_str(),
        line3.as_str(),
    ]);

    crate::crash_log::capture(format_args!(
        "PAGE FAULT code={:#x} CR2={:#x} RIP={:#x} RSP={:#x}",
        error_code.bits(),
        fault_addr_raw,
        rip_val,
        rsp_val
    ));

    serial_println!("-------------------------------------------------------------");
    serial_println!("--------------- [EXCEPTION #PF: PAGE FAULT] -----------------");
    serial_println!("-------------------------------------------------------------");
    serial_println!("  Địa chỉ truy cập gây lỗi (CR2): 0x{:016X}", fault_addr_raw);
    serial_println!("  Error Code Raw: 0x{:X}", error_code.bits());
    serial_println!(
        "    - Phân loại nguyên nhân : {}",
        if error_code.contains(PageFaultErrorCode::PROTECTION_VIOLATION) {
            "Protection Violation (Trang tồn tại nhưng sai quyền hạn)"
        } else {
            "Not Present (Trang chưa được ánh xạ)"
        }
    );
    serial_println!(
        "    - Kieu thao tac         : {}",
        if error_code.contains(PageFaultErrorCode::CAUSED_BY_WRITE) {
            "Ghi (Write)"
        } else {
            "Đọc (Read)"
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
        "    - Chỉ lệnh thực thi     : {}",
        if error_code.contains(PageFaultErrorCode::INSTRUCTION_FETCH) {
            "Nạp chỉ lệnh (Instruction Fetch - NX violation)"
        } else {
            "Truy cập dữ liệu (Data Access)"
        }
    );
    serial_println!("  Instruction Pointer (RIP): 0x{:016X}", rip_val);
    serial_println!(
        "  Code Segment (CS): 0x{:04X} | CPU Flags (RFLAGS): 0x{:016X}",
        stack_frame.code_segment.0,
        stack_frame.cpu_flags.bits()
    );
    serial_println!(
        "  Stack Pointer (RSP): 0x{:016X} | Stack Segment (SS): 0x{:04X}",
        rsp_val,
        stack_frame.stack_segment.0
    );
    serial_println!("  Ring 3 Crash Recovery đã có: lỗi từ ứng dụng Ring 3 bị thu giữ tiến trình, kernel/GUI vẫn chạy.");
    serial_println!("  Chỉ lỗi ở Ring 0 (#PF) mới dừng hệ thống (HLT) để bảo toàn trạng thái bộ nhớ.");
    serial_println!("-------------------------------------------------------------");
    x86_64::instructions::interrupts::disable();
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

/// Xu ly ngat PIC chua su dung / spurious (IRQ7 tren master, IRQ15 tren slave,
/// hoac cac IRQ PIC khong dang ky). Tra ve an toan, khong lam gi, tranh #GP neu
/// ngat den mot entry IDT chua co handler.
extern "x86-interrupt" fn spurious_or_unused_irq_handler(_stack_frame: InterruptStackFrame) {
    // Bo qua an toan — khong lam gi, chi tra ve de CPU tiep tuc.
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

    // System V ABI: rdi = stack_frame_ptr, rsi = rax, rdx = rbx, rcx = saved_regs_ptr (rsp)
    // Layout tại saved_regs_ptr: [0]=rax, [1]=rcx, [2]=rdx, [3]=rsi, [4]=rdi, ...
    "lea rdi, [rsp + 11 * 8]",
    "mov rsi, rax",
    "mov rdx, rbx",
    "mov rcx, rsp",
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
    saved_regs_ptr: *mut u64,
) -> u64 {
    let frame = unsafe { &*stack_frame_ptr };
    let cs = frame.code_segment.0;
    let ss = frame.stack_segment.0;
    let eip = frame.instruction_pointer.as_u64() as u32;
    let esp = frame.stack_pointer.as_u64() as u32;
    let rflags = frame.cpu_flags.bits();

    // Xác thực nguồn gốc: Phải xuất phát từ User Mode (RPL = 3)
    if (cs & 3) != 3 {
        serial_println!("[INT 0x80 CANH BAO] Từ chối xử lý: yêu cầu không phải từ Ring 3 (CS=0x{:X})", cs);
        return 1;
    }

    // Nhánh cầu nối Win32 API (Synthetic DLL Thunk -> int 0x80 với tiền tố 0x5732_xxxx)
    let code32 = eax as u32;
    if (code32 & 0xFFFF_0000) == crate::win32::WIN32_INT80_MAGIC {
        let api_id = (code32 & 0xFFFF) as u16;
        let args_user_ptr = unsafe { (*saved_regs_ptr.add(2)) as u32 }; // saved RDX = [esp + 4]
        let ret_u32 = crate::win32::dispatch_int80(api_id, args_user_ptr, eip, esp);
        unsafe {
            *saved_regs_ptr.add(0) = ret_u32 as u64; // ghi giá trị trả về vào RAX sẽ được pop trước iretq
        }
        return 0;
    }

    match eax as u32 {
        1 => {
            // Yêu cầu 1: Diagnostic Ping từ 32-bit payload
            serial_println!("================ [INT 0x80: COMPATIBILITY MODE PING] ================");
            serial_println!("  Nguồn phát            : IA-32e Compatibility Mode (Ring 3)");
            serial_println!("  Mã lệnh yêu cầu (EAX) : 0x{:08X}", eax as u32);
            serial_println!("  Dữ liệu truyền  (EBX) : 0x{:08X}", ebx as u32);
            serial_println!("  Code Segment    (CS)  : 0x{:04X} (User Code 32-bit, DPL=3)", cs);
            serial_println!("  Stack Segment   (SS)  : 0x{:04X} (User Data, DPL=3)", ss);
            serial_println!("  Return EIP            : 0x{:08X}", eip);
            serial_println!("  Return ESP            : 0x{:08X}", esp);
            serial_println!("  RFLAGS                : 0x{:016X}", rflags);
            serial_println!("  Hành động             : Ghi nhận sự kiện và thực hiện IRETQ trở về mã 32-bit...");
            serial_println!("======================================================================");
            0 // Trả về 0 để iretq tiếp tục thực thi mã 32-bit
        }
        2 => {
            // Yêu cầu 2: Diagnostic Exit sau khi thực thi lệnh 32-bit thành công
            serial_println!("================ [INT 0x80: COMPATIBILITY MODE EXIT] ================");
            serial_println!("  Mã lệnh kết thúc (EAX): 0x{:08X}", eax as u32);
            serial_println!("  Giá trị EBX nhận được : 0x{:08X}", ebx as u32);
            if (ebx as u32) == 0x12345679 {
                serial_println!("  Kiểm tra lệnh 32-bit  : HỢP LỆ! Lệnh 32-bit 'inc ebx' (opcode 0x43) đã tăng EBX từ 0x12345678 lên 0x12345679.");
            } else {
                serial_println!("  Kiểm tra lệnh 32-bit  : KHÔNG KHỚP! Giá trị EBX không đúng kết quả mong đợi.");
            }
            serial_println!("  Hành động             : Hoàn tất chu trình 32-bit, trở về an toàn 64-bit Kernel!");
            serial_println!("======================================================================");
            if crate::scheduler::current_id().is_some() {
                crate::process::terminate_current_process(
                    crate::process::ProcessExitReason::CompatInt80(ebx as u32),
                );
            }
            1 // Trả về 1 để thoát về 64-bit kernel (nhánh jump_to_compat_user_mode cũ)
        }
        _ => {
            serial_println!("[INT 0x80] Mã lệnh chẩn đoán không xác định: EAX=0x{:X}", eax);
            if crate::scheduler::current_id().is_some() {
                crate::process::terminate_current_process(
                    crate::process::ProcessExitReason::CompatInt80(eax as u32),
                );
            }
            1
        }
    }
}