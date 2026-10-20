#![no_std]
#![no_main]

mod serial;
mod fs;
mod canvas;
mod ps2;
mod explorer;
pub mod memory;
pub mod gdt;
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

    // 1. Khởi tạo GDT & TSS (Ring 0 & Ring 3 segments)
    gdt::init();

    // 2. Thiết lập MSR cho cơ chế System Call (IA32_LSTAR, STAR, FMASK, EFER)
    syscall::init();

    // 3. Khởi tạo hệ thống bộ nhớ ảo, bảng phân trang 4 cấp, ánh xạ Higher-Half và Frame Allocator
    let phys_mem_offset = boot_info.physical_memory_offset.into_option();
    let mut mapper = memory::init(&boot_info.memory_regions, phys_mem_offset);

    // 4. Khởi chạy thử nghiệm tiến trình ở Ring 3 (User Mode) bằng IRETQ & gọi System Call
    if let Some(offset) = phys_mem_offset {
        let phys_offset_virt = x86_64::VirtAddr::new(offset);
        process::run_sample_user_process(&mut mapper, phys_offset_virt);

        // 5. Thử nghiệm phân tích và nạp file thực thi PE 64-bit (.exe) vào bộ nhớ ảo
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