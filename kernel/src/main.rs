#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

mod serial;
mod fs;
mod canvas;
mod ps2;
mod explorer;
pub mod memory;
pub mod gdt;
pub mod interrupts;
pub mod context;
pub mod syscall;
pub mod process;
pub mod pe_loader;

use core::panic::PanicInfo;
use bootloader_api::{entry_point, BootInfo, BootloaderConfig};
use x86_64::structures::paging::{FrameAllocator, Mapper};

use crate::canvas::{GuiCanvas, BACK_BUFFER, CURSOR_H, CURSOR_W};
use crate::fs::RamFileSystem;
use crate::ps2::Ps2Controller;
use crate::explorer::EasyExplorer;

pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.kernel_stack_size = 128 * 1024;
    config.mappings.physical_memory = Some(bootloader_api::config::Mapping::Dynamic);
    config
};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    serial::init();
    serial_println!("[OK] Khoi dong Kernel x86_64 MyRustOS...");

    // 1. Khởi tạo GDT & TSS (Ring 0 & Ring 3 segments, Double Fault IST)
    gdt::init();

    // 2. Khởi tạo IDT và đăng ký Exception Handlers (#BP, #DF, #GP, #PF)
    interrupts::init();

    // 3. Thiết lập MSR cho cơ chế System Call (IA32_LSTAR, STAR, FMASK, EFER)
    syscall::init();

    // 4. Khởi tạo hệ thống bộ nhớ ảo, bảng phân trang 4 cấp, ánh xạ Higher-Half và Frame Allocator
    let phys_mem_offset = boot_info.physical_memory_offset.into_option();
    let mut mapper = memory::init(&boot_info.memory_regions, phys_mem_offset);

    // 5. Khởi chạy thử nghiệm Task 03B: IA-32e Compatibility Mode (Ring 3 32-bit)
    if let Some(offset) = phys_mem_offset {
        let phys_offset_virt = x86_64::VirtAddr::new(offset);
        run_task_03b_compat_test(&mut mapper, phys_offset_virt);

        // 6. Khởi chạy thử nghiệm tiến trình ở Ring 3 64-bit (User Mode) bằng IRETQ & gọi System Call
        process::run_sample_user_process(&mut mapper, phys_offset_virt);

        // Có thể kích hoạt khi cần kiểm thử Page Fault chẩn đoán từ Ring 3:
        // test_ring3_page_fault(&mut mapper, phys_offset_virt);

        // 7. Thử nghiệm phân tích và nạp file thực thi PE 64-bit (.exe) vào bộ nhớ ảo
        match pe_loader::load_pe_binary(pe_loader::SAMPLE_WINDOWS_EXE, &mut mapper, phys_offset_virt) {
            Ok(loaded) => {
                serial_println!(
                    "[PE TEST] Da san sang thuc thi PE EntryPoint: 0x{:016X}",
                    loaded.entry_point.as_u64()
                );
                // Khởi tạo stack cho tiến trình PE
                let stack_base = x86_64::VirtAddr::new(0x0000_0000_6000_0000);
                let stack_size: u64 = 16 * 1024;
                let flags = x86_64::structures::paging::PageTableFlags::PRESENT
                    | x86_64::structures::paging::PageTableFlags::WRITABLE
                    | x86_64::structures::paging::PageTableFlags::USER_ACCESSIBLE;

                {
                    let mut allocator = memory::FRAME_ALLOCATOR.lock();
                    for p in 0..(stack_size / 4096) {
                        if let Some(frame) = allocator.allocate_frame() {
                            let page = x86_64::structures::paging::Page::containing_address(stack_base + p * 4096);
                            unsafe {
                                let _ = mapper.map_to(page, frame, flags, &mut *allocator);
                                memory::ensure_user_accessible_hierarchy(phys_offset_virt, page);
                            }
                        }
                    }
                }

                let user_stack_top = stack_base + stack_size - 16;
                serial_println!("[PE TEST] Chuyen quyen xuong Ring 3 de chay file .EXE...");
                unsafe {
                    let user_cs = (gdt::GDT.1.user_code.0 | 3) as u64;
                    let user_ss = (gdt::GDT.1.user_data.0 | 3) as u64;
                    context::jump_to_user_mode(
                        loaded.entry_point.as_u64(),
                        user_stack_top.as_u64(),
                        user_cs,
                        user_ss,
                    );
                }
                serial_println!("[PE TEST] File .EXE da chay va thoat thanh cong!");
            }
            Err(e) => {
                serial_println!("[PE LOI] Khong the nap file PE: {}", e);
            }
        }
    }

    serial_println!("[OK] Khoi dong Easy Explorer GUI v1.4 (Desktop & Dragging)...");

    let fb = boot_info.framebuffer.as_mut().expect("Khong co Framebuffer!");
    let info = fb.info();
    let vram = fb.buffer_mut();

    let back_buf = unsafe { &mut *core::ptr::addr_of_mut!(BACK_BUFFER) };
    let mut canvas = GuiCanvas::new(vram, back_buf, info);
    let mut fs = RamFileSystem::new();

    let screen_w = canvas.info.width;
    let screen_h = canvas.info.height;
    let mut explorer = EasyExplorer::new(screen_w, screen_h);

    // Vẽ toàn cảnh Desktop & Window lần đầu và đẩy lên toàn bộ VRAM
    explorer.render_scene(&mut canvas, &fs);
    canvas.present_full();

    let mut ps2 = Ps2Controller::new(screen_w, screen_h);

    let mut need_window_redraw = false;
    let mut need_input_only_redraw = false;
    let mut need_cursor_redraw = false;

    loop {
        // 1. Đọc sạch toàn bộ hàng đợi sự kiện PS/2 trước khi vẽ (Event Batching)
        while let Some(event) = ps2.poll() {
            explorer.handle_event(
                event,
                &mut fs,
                &mut need_window_redraw,
                &mut need_input_only_redraw,
                &mut need_cursor_redraw,
            );
        }

        // 2. Thực hiện Render thông minh theo từng mức độ (Dirty-Rect)
        if need_window_redraw {
            let old_cur = canvas.restore_cursor_bg();
            let (dx, dy, dw, dh) = explorer.render_scene(&mut canvas, &fs);
            canvas.draw_cursor(ps2.mouse_x, ps2.mouse_y);

            // Copy vùng thay đổi lên VRAM (Dirty-Rect)
            canvas.present_rect(dx, dy, dw, dh);
            if let Some((ox, oy)) = old_cur {
                canvas.present_rect(ox, oy, CURSOR_W, CURSOR_H);
            }
            canvas.present_rect(ps2.mouse_x, ps2.mouse_y, CURSOR_W, CURSOR_H);

            need_window_redraw = false;
            need_input_only_redraw = false;
            need_cursor_redraw = false;
        } else if need_input_only_redraw {
            // CHỈ vẽ lại đúng ô nhập chữ hoặc khung văn bản khi đang gõ phím!
            let old_cur = canvas.restore_cursor_bg();
            let (bx, by, bw, bh) = explorer.render_dialog_input_only(&mut canvas);
            canvas.draw_cursor(ps2.mouse_x, ps2.mouse_y);

            canvas.present_rect(bx, by, bw, bh);
            if let Some((ox, oy)) = old_cur {
                canvas.present_rect(ox, oy, CURSOR_W, CURSOR_H);
            }
            canvas.present_rect(ps2.mouse_x, ps2.mouse_y, CURSOR_W, CURSOR_H);

            need_input_only_redraw = false;
            need_cursor_redraw = false;
        } else if need_cursor_redraw {
            // CHỈ copy đúng 2 mảnh 12x19 pixel khi di chuột!
            let old_cur = canvas.restore_cursor_bg();
            canvas.draw_cursor(ps2.mouse_x, ps2.mouse_y);
            if let Some((ox, oy)) = old_cur {
                canvas.present_rect(ox, oy, CURSOR_W, CURSOR_H);
            }
            canvas.present_rect(ps2.mouse_x, ps2.mouse_y, CURSOR_W, CURSOR_H);
            need_cursor_redraw = false;
        }
    }
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    serial_println!("\n[KERNEL PANIC]: {}", info);
    loop {
        x86_64::instructions::hlt();
    }
}

/// Bài kiểm thử có kiểm soát: Kích hoạt Page Fault từ Ring 3
#[allow(dead_code)]
fn test_ring3_page_fault(
    mapper: &mut x86_64::structures::paging::OffsetPageTable<'static>,
    phys_offset_virt: x86_64::VirtAddr,
) {
    use x86_64::structures::paging::{Page, PageTableFlags, Size4KiB};
    serial_println!("================ [TEST D: RING 3 PAGE FAULT] ================");
    let mut allocator = memory::FRAME_ALLOCATOR.lock();
    if let Some(frame) = allocator.allocate_frame() {
        let test_virt = x86_64::VirtAddr::new(0x0000_0000_7000_0000);
        let test_page = Page::<Size4KiB>::containing_address(test_virt);
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;
        unsafe {
            let _ = mapper.map_to(test_page, frame, flags, &mut *allocator);
            memory::ensure_user_accessible_hierarchy(phys_offset_virt, test_page);

            let dst = (phys_offset_virt + frame.start_address().as_u64()).as_mut_ptr::<u8>();
            // Mã máy Ring 3: mov rax, [0x00000000DEADC000] (địa chỉ cố ý chưa được ánh xạ)
            // Opcode x86_64: 48 8B 04 25 00 C0 AD DE
            let code: [u8; 8] = [0x48, 0x8B, 0x04, 0x25, 0x00, 0xC0, 0xAD, 0xDE];
            core::ptr::copy_nonoverlapping(code.as_ptr(), dst, code.len());

            let user_cs = (gdt::GDT.1.user_code.0 | 3) as u64;
            let user_ss = (gdt::GDT.1.user_data.0 | 3) as u64;
            let user_stack = 0x0000_0000_5000_3FF0u64;

            serial_println!("[TEST D] Chuyen quyen xuong Ring 3 de truy cap dia chi chua anh xa: 0x00000000DEADC000...");
            context::jump_to_user_mode(test_virt.as_u64(), user_stack, user_cs, user_ss);
        }
    }
}

/// Bài kiểm thử có kiểm soát Task 03B: Thực thi mã máy 32-bit trong IA-32e Compatibility Mode
fn run_task_03b_compat_test(
    mapper: &mut x86_64::structures::paging::OffsetPageTable<'static>,
    phys_offset_virt: x86_64::VirtAddr,
) {
    use x86_64::structures::paging::{Page, PageTableFlags, Size4KiB};

    serial_println!("====================================================");
    serial_println!("[TASK 03B] Bat dau kiem thu IA-32e Compatibility Mode (Ring 3 32-bit)...");

    let mut allocator = memory::FRAME_ALLOCATOR.lock();

    // 1. Cấp phát trang nhớ cho User Code 32-bit tại 0x20000000 (512 MiB, < 4 GiB)
    let code_virt = x86_64::VirtAddr::new(0x0000_0000_2000_0000);
    let code_page = Page::<Size4KiB>::containing_address(code_virt);
    let code_frame = allocator
        .allocate_frame()
        .expect("Khong du RAM cap phat trang code 32-bit!");

    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;

    unsafe {
        mapper
            .map_to(code_page, code_frame, flags, &mut *allocator)
            .expect("Loi map code page 32-bit")
            .flush();
        memory::ensure_user_accessible_hierarchy(phys_offset_virt, code_page);
    }

    // 2. Cấp phát trang nhớ cho User Stack 32-bit tại 0x30000000 (768 MiB, < 4 GiB)
    let stack_virt = x86_64::VirtAddr::new(0x0000_0000_3000_0000);
    let stack_page = Page::<Size4KiB>::containing_address(stack_virt);
    let stack_frame = allocator
        .allocate_frame()
        .expect("Khong du RAM cap phat trang stack 32-bit!");

    unsafe {
        mapper
            .map_to(stack_page, stack_frame, flags, &mut *allocator)
            .expect("Loi map stack page 32-bit")
            .flush();
        memory::ensure_user_accessible_hierarchy(phys_offset_virt, stack_page);
    }

    // 3. Chuẩn bị payload mã máy x86 32-bit thuần túy (24 bytes):
    // Instruction 1: mov eax, 1          (B8 01 00 00 00)
    // Instruction 2: mov ebx, 0x12345678  (BB 78 56 34 12)
    // Instruction 3: int 0x80            (CD 80) - Gọi ngắt chẩn đoán lần 1
    // Instruction 4: inc ebx             (43)    - Lệnh 32-bit thuần túy! (Trong 64-bit mode là REX.XB prefix)
    // Instruction 5: mov eax, 2          (B8 02 00 00 00) - Mã hoàn tất test
    // Instruction 6: int 0x80            (CD 80) - Gọi ngắt chẩn đoán lần 2
    // Safety loop  : pause; jmp -3       (F3 90 EB FD)
    #[rustfmt::skip]
    let payload_32: [u8; 24] = [
        0xB8, 0x01, 0x00, 0x00, 0x00, // mov eax, 1
        0xBB, 0x78, 0x56, 0x34, 0x12, // mov ebx, 0x12345678
        0xCD, 0x80,                   // int 0x80 (ping)
        0x43,                         // inc ebx (32-bit instruction!)
        0xB8, 0x02, 0x00, 0x00, 0x00, // mov eax, 2
        0xCD, 0x80,                   // int 0x80 (exit test)
        0xF3, 0x90, 0xEB, 0xFD,       // 2: pause; jmp 2b
    ];

    let code_dst = (phys_offset_virt + code_frame.start_address().as_u64()).as_mut_ptr::<u8>();
    unsafe {
        core::ptr::copy_nonoverlapping(payload_32.as_ptr(), code_dst, payload_32.len());
    }

    let user_eip: u32 = 0x2000_0000;
    let user_esp: u32 = 0x3000_0FF0; // Căn lề 16-byte
    let user_cs = (gdt::GDT.1.user_code_32.0 | 3) as u64;
    let user_ss = (gdt::GDT.1.user_data.0 | 3) as u64;

    serial_println!(
        "[TASK 03B] Chuyen CPU sang Compatibility Mode: EIP=0x{:08X}, ESP=0x{:08X}, CS=0x{:04X}, SS=0x{:04X}...",
        user_eip, user_esp, user_cs, user_ss
    );

    context::jump_to_compat_user_mode(user_eip, user_esp, user_cs, user_ss);

    serial_println!("[TASK 03B] Kiem thu thanh cong! Da tro ve 64-bit Kernel an toan!");
    serial_println!("====================================================");
}