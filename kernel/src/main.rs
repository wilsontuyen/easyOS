#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

mod serial;
mod rtc;
mod timestamp;
mod display;
mod virtio_gpu;
mod ramfs;
mod vfs;
mod fat32_fs;
mod fat32;
mod ntfs;
mod partitions;
mod mdadm;
mod lvm;
mod btrfs;
mod ext;
mod hfs;
mod drive_manager;
mod directory_tree;
mod pci;
mod net;
mod pcnet;
mod realtek;
mod netwire;
mod network;
mod network_settings;
mod wifi_dialog;
mod address_bar;
mod clipboard;
mod canvas;
mod theme;
mod i18n;
mod text;
mod ps2;
mod i2c_hid;
mod usb;
mod xhci;
mod usbhid;
mod usb_msd;
mod usb_net;
mod explorer;
mod text_navigation;
mod trace;
mod replayer;
mod timer;
mod thread;
mod scheduler;
mod log;
mod crash_record;
mod crash_log;
mod system_log;
mod window_manager;
mod acpi_power;
mod power;
mod scrollbar;
mod discovery;
mod smb;
mod desktop_menu;
mod dialog;
mod context_menu;
mod ui;
mod block;
mod ata;
mod ahci;
mod ahci_identify;
mod install_disk;
mod installer_lang;
mod installer_gui;
mod remote;
pub mod memory;
pub mod gdt;
pub mod interrupts;
pub mod context;
#[cfg(feature = "context-self-test")]
mod context_self_test;
pub mod syscall;
pub mod process;
pub mod pe_loader;

use core::panic::PanicInfo;
use bootloader_api::{entry_point, BootInfo, BootloaderConfig};
use x86_64::structures::paging::{FrameAllocator, Mapper, OffsetPageTable};
use x86_64::{VirtAddr};
use crate::context::CpuContext;

/// Đọc TSC (Time Stamp Counter) — dùng cho đo thời gian giai đoạn pre-STI
/// (chưa có timer IRQ). Trả về số cycles CPU, chưa đổi sang ms vì chưa biết
/// tần số CPU thực.
#[inline]
fn rdtsc() -> u64 {
    let lo: u64;
    let hi: u64;
    unsafe {
        core::arch::asm!("rdtsc", out("rax") lo, out("rdx") hi);
    }
    (hi << 32) | lo
}

/// In thời gian boot perf (ms) và lưu vào log. `start_ms` là mốc ticks*10 trước bước.
/// Trả về mốc ticks*10 hiện tại để dùng làm `start_ms` cho bước tiếp theo.
fn boot_perf_ms(label: &str, start_ms: u64) -> u64 {
    let now = crate::timer::ticks() * 10; // PIT 100 Hz => 1 tick = 10 ms
    let elapsed = now.saturating_sub(start_ms);
    serial_println!("[BOOT-PERF] {}: {} ms", label, elapsed);
    crate::log_info!("[BOOT-PERF] {}: {} ms", label, elapsed);
    now
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Format `v` (u8) thanh chuoi "XX" (2 chu so hex, khong tien to) luu vao `out` (2 byte), tra &str.
fn fmt_u8_hex(out: &mut [u8; 2], v: u8) -> &str {
    out[0] = HEX_DIGITS[(v >> 4) as usize];
    out[1] = HEX_DIGITS[(v & 0x0F) as usize];
    core::str::from_utf8(out).expect("u8 hex luon la ASCII")
}

/// Format `v` (u16) thanh chuoi "0xXXXX" luu vao `out` (6 byte), tra &str.
fn fmt_u16_hex(out: &mut [u8; 6], v: u16) -> &str {
    out[0] = b'0';
    out[1] = b'x';
    for i in 0..4usize {
        out[2 + i] = HEX_DIGITS[((v >> (12 - 4 * i)) & 0x0F) as usize];
    }
    core::str::from_utf8(out).expect("u16 hex luon la ASCII")
}

/// Format `v` (u32) thanh chuoi "0xXXXXXXXX" luu vao `out` (10 byte), tra &str.
fn fmt_u32_hex(out: &mut [u8; 10], v: u32) -> &str {
    out[0] = b'0';
    out[1] = b'x';
    for i in 0..8usize {
        out[2 + i] = HEX_DIGITS[((v >> (28 - 4 * i)) & 0x0F) as usize];
    }
    core::str::from_utf8(out).expect("u32 hex luon la ASCII")
}

/// Ghi 1 dong chuan `[I2C-PROBE] ...` cho mot thiet bo PCI (serial + log ring buffer).
/// Dung de chuan doan phan cung touchpad (Intel I2C-HID qua LPSS / Serial IO).
fn probe_i2c_device(dev: pci::Device) {
    let ids = dev.read(0);
    let vendor = ids as u16;
    let device_id = (ids >> 16) as u16;
    let bar0 = dev.read_bar(0x10);
    let bar1 = dev.read_bar(0x14);
    let irq = dev.irq_line();

    serial_println!(
        "[I2C-PROBE] {:02x}:{:02x}.{} cls={:02x}:{:02x} {:04x}:{:04x} bar0=0x{:08x} bar1=0x{:08x} irq={}",
        dev.bus,
        dev.slot,
        dev.function,
        dev.class_code(),
        dev.subclass_code(),
        vendor,
        device_id,
        bar0,
        bar1,
        irq
    );

    let mut ob = [0u8; 2];
    let mut os = [0u8; 2];
    let mut oc = [0u8; 2];
    let mut osub = [0u8; 2];
    let mut ov = [0u8; 6];
    let mut od = [0u8; 6];
    let mut o0 = [0u8; 10];
    let mut o1 = [0u8; 10];
    crate::log_info!(
        "[I2C-PROBE] {}:{}.{} cls={}:{} {}:{} bar0={} bar1={} irq={}",
        fmt_u8_hex(&mut ob, dev.bus),
        fmt_u8_hex(&mut os, dev.slot),
        dev.function,
        fmt_u8_hex(&mut oc, dev.class_code()),
        fmt_u8_hex(&mut osub, dev.subclass_code()),
        fmt_u16_hex(&mut ov, vendor),
        fmt_u16_hex(&mut od, device_id),
        fmt_u32_hex(&mut o0, bar0),
        fmt_u32_hex(&mut o1, bar1),
        irq
    );
}

use crate::canvas::{GuiCanvas, CURSOR_H, CURSOR_W};
use crate::vfs::{Vfs, NodeId};
use crate::ps2::{InputEvent, Ps2Controller};
use crate::window_manager::WindowManager;
use crate::xhci::XhciController;
use crate::usbhid::{poll_hid, hid_state, set_screen_size as hid_set_screen_size};

// Keep all window buffers off the shared 16 KiB syscall stack used by the GUI.
static mut DESKTOP: WindowManager = WindowManager::empty();

// VFS and backend storage remain static: the GUI uses a 16 KiB syscall stack.
static mut VFS: Vfs = Vfs::empty();

fn vfs() -> &'static mut Vfs {
    unsafe { &mut *core::ptr::addr_of_mut!(VFS) }
}

fn init_vfs() {
    unsafe {
        VFS.initialize();
        let sys_id = VFS.create_folder(NodeId::ROOT, "System").unwrap_or(NodeId::ROOT);
        VFS.create_folder(sys_id, "Drivers");
        VFS.create_folder(sys_id, "Boot");
        let doc_id = VFS.create_folder(NodeId::ROOT, "Documents").unwrap_or(NodeId::ROOT);
        VFS.create_file(
            doc_id,
            "readme.txt",
            "Chào mừng đến với Easy OS!\nĐây là trình soạn thảo Ghi chú.\nGõ văn bản và nhấn Ctrl+S để lưu lại.\nChúc bạn có trải nghiệm tuyệt vời!".as_bytes(),
        );
        VFS.create_file(
            doc_id,
            "todo.txt",
            "- Nâng cấp giao diện và vùng vẽ lại\n- Thêm trình soạn thảo Ghi chú\n- Hỗ trợ phím tắt Ctrl+S\n- Thử nghiệm hệ thống tệp RAM".as_bytes(),
        );
        VFS.create_folder(NodeId::ROOT, "Projects");
        VFS.create_folder(NodeId::ROOT, "Games");
        VFS.create_file(
            NodeId::ROOT,
            "welcome.txt",
            "Hệ điều hành Easy OS (Rust Nightly no_std).\nNhấn phím F hoặc nhấp '+ Tệp [F]' để tạo tệp mới.\nNhấn Enter để mở tệp trong Ghi chú!".as_bytes(),
        );
    }
}

/// Luu boot_info de co the khoi dong GUI sau khi het thread (huong 2)
pub static mut SAVED_BOOT_INFO: Option<&'static mut BootInfo> = None;

/// Dieu khien xHCI (USB 3.0 / 2.0 / 1.1) duoc khoi tao trong kernel_main va
/// chia cho vong lap GUI qua static (run_gui duoc goi tu syscall_dispatcher,
/// khong co truy cap thuan tuyen den `mapper` o day).
pub static mut XHCI: Option<XhciController> = None;

pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    config.kernel_stack_size = 256 * 1024;
    config.mappings.physical_memory = Some(bootloader_api::config::Mapping::Dynamic);
    config
};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    // Su dung stack cua bootloader (RSP da duoc bootloader thiet lap hop luc nhay den kernel_main).
    // Vung nay da duoc bootloader anh xa, nen su dung duoc toan bo thoi gian chay kernel.
    // Khong chuyen RSP sau memory::init() vi do lam sai cac con tro den bien o stack cu
    // (vi du: &mut mapper duoc toan bo tai vi tri cu, sau mov rsp thi dia chi sai).
    // Stack duoc map trong memory::init() duoc TSS su dung (RSP0) khi co ngat / SYSRET.

    serial::init();
    serial_println!("[OK] Khởi động Kernel x86_64 MyRustOS...");
    crate::log_info!("Kernel x86_64 MyRustOS bắt đầu khởi động");

    // 1. Khởi tạo GDT & TSS (Ring 0 & Ring 3 segments, Double Fault IST)
    gdt::init();
    serial_println!("[DEBUG] GDT init xong");
    crate::log_info!("GDT & TSS đã khởi tạo");

    // 1b. Khởi tạo PIC + PIT timer (trước khi load IDT)
    timer::init();
    serial_println!("[DEBUG] Timer init xong");
    crate::log_info!("PIC + PIT timer đã khởi tạo (100 Hz)");

    // 2. Khởi tạo IDT và đăng ký Exception Handlers (#BP, #DF, #GP, #PF) + int 0x80
    interrupts::init();

    #[cfg(debug_assertions)]
    timer::verify_irq_registers();

    // Timer IRQ handler (IDT 0x20) da duoc dang ky trong interrupts::configure_idt()
    // truoc khi IDT duoc load bo CPU, nen khong can goi them set_handler() o day.
    serial_println!("[DEBUG] IDT init xong (bộ ngoại lệ + int 0x80 + timer IRQ 0x20)");
    crate::log_info!("IDT đã khởi tạo (exception + int 0x80 + timer IRQ 0x20)");

    // 3. Thiết lập MSR cho cơ chế System Call (IA32_LSTAR, STAR, FMASK, EFER)
    syscall::init();
    serial_println!("[DEBUG] Syscall init xong");
    crate::log_info!("MSR System Call (IA32_EFER/STAR/LSTAR/FMASK) đã thiết lập");

    // 4. memory::init + display::init + draw_boot_logo (pre-STI, đo bằng rdtsc cycles)
    let boot_t_mem_display_start = rdtsc();
    let phys_mem_offset = boot_info.physical_memory_offset.into_option();
    let mut mapper = memory::init(&boot_info.memory_regions, phys_mem_offset);
    display::init(boot_info, &mut mapper);
    serial_println!("[DEBUG] Memory init xong");
    crate::log_info!("Hệ thống bộ nhớ ảo + Frame Allocator đã khởi tạo");

    // Hiển thị logo Easy OS khi boot
    if let Some(fb) = boot_info.framebuffer.as_mut() {
        display::draw_boot_logo(fb);
        // Đường khẩn sớm: các panic sau này trong lúc boot vẫn in thông báo lên màn hình.
        display::arm_emergency_screen(fb.buffer().as_ptr(), fb.info());
        serial_println!("[OK] Đã vẽ logo Easy OS");
    }
    let boot_t_mem_display_end = rdtsc();
    let cycles_mem_display = boot_t_mem_display_end.saturating_sub(boot_t_mem_display_start);
    serial_println!(
        "[BOOT-PERF] memory+display+logo: {} cycles (pre-STI)",
        cycles_mem_display
    );
    crate::log_info!(
        "[BOOT-PERF] memory+display+logo: {} cycles (pre-STI)",
        cycles_mem_display
    );

    // Bật ngắt CPU sớm để timer IRQ (100 Hz) tự động chạy hiệu ứng 3 chấm loading
    // và hiệu ứng hô hấp logo trong lúc khởi tạo power/network/ahci/xhci.
    // (timer_rust_handler bỏ qua Ring 0 nên không gây chuyển luồng sớm).
    unsafe { x86_64::instructions::interrupts::enable(); }

    // Boot perf post-STI baseline (ms = ticks * 10)
    let mut boot_ticks = crate::timer::ticks() * 10;

    // power::init
    power::init(boot_info);
    boot_ticks = boot_perf_ms("power::init", boot_ticks);
    display::advance_boot_loading_step();

    // network::init
    network::init(&mut mapper);
    boot_ticks = boot_perf_ms("network::init", boot_ticks);
    display::advance_boot_loading_step();

    // ahci::init
    ahci::init(&mut mapper);
    boot_ticks = boot_perf_ms("ahci::init", boot_ticks);
    display::advance_boot_loading_step();

    // Lien ket phys_offset_virt truoc khi dung cho xHCI va cac khoi tao sau nay.
    let phys_offset_virt = match phys_mem_offset {
        Some(offset) => x86_64::VirtAddr::new(offset),
        None => {
            serial_println!("[LỖI] Không có physical memory offset!");
            loop { x86_64::instructions::hlt(); }
        }
    };

    // 4b. Khoi tao USB xHCI (USB 3.0 / 2.0 / 1.1) cho ban phim + chuot USB.
    //     xHCI chay o che do polling (khong can IRQ ngay luc dau), nen co the
    //     khoi tao truoc khi bat ngat CPU (STI).
    let boot_t_xhci_start = crate::timer::ticks() * 10;
    unsafe {
        match crate::xhci::start(&mut mapper, phys_offset_virt) {
            Ok(()) => {
                let boot_t_xhci_started = crate::timer::ticks() * 10;
                serial_println!(
                    "[BOOT-PERF] xhci::start: {} ms",
                    boot_t_xhci_started - boot_t_xhci_start
                );
                crate::log_info!(
                    "[BOOT-PERF] xhci::start: {} ms",
                    boot_t_xhci_started - boot_t_xhci_start
                );
                let ctrl_count = crate::xhci::xhci_mut()
                    .map(|x| x.controller_count())
                    .unwrap_or(0);
                display::advance_boot_loading_step();
                // Enumerate USB devices (keyboard, mouse) and register HID
                let boot_t_enum_start = crate::timer::ticks() * 10;
                let count = crate::xhci::enumerate_usb_devices(crate::xhci::xhci_mut().unwrap());
                let boot_t_enum_end = crate::timer::ticks() * 10;
                serial_println!(
                    "[BOOT-PERF] xhci::enumerate: {} ms",
                    boot_t_enum_end - boot_t_enum_start
                );
                crate::log_info!(
                    "[BOOT-PERF] xhci::enumerate: {} ms",
                    boot_t_enum_end - boot_t_enum_start
                );
                boot_ticks = boot_t_enum_end;
                serial_println!("[xHCI] enumerated {} USB device(s)", count);
                // Sua: co so thiet bi USB duoc lay tu usb::device_count() (enumerate_tra ve so luong HID dang ky,
                // khong phai tong so thiet bi USB da them vao bang DEVICES).
                crate::log_info!("[xHCI] OK: {} ctrl, {} USB dev", ctrl_count, crate::usb::device_count());
                serial_println!("[xHCI] USB stack đã khởi tạo.");

                // Quet va khoi tao (neu co) the mang USB LAN: ASIX AX88772 / CDC-ECM (Realtek).
                // xHCI da duoc luu o static `XHCI_STORAGE`, lay lai boi `xhci_mut()` (khong alias)
                // de tranh UB -> #DF double fault.
                crate::log_info!("[USB-NET] start boot probe");
                if let Some(xhci) = crate::xhci::xhci_mut() {
                    crate::usb_net::poll_and_register(xhci);
                }
            }
            Err(e) => {
                let boot_t_xhci_failed = crate::timer::ticks() * 10;
                serial_println!(
                    "[BOOT-PERF] xhci::start failed: {} ms",
                    boot_t_xhci_failed - boot_t_xhci_start
                );
                crate::log_info!(
                    "[BOOT-PERF] xhci::start failed: {} ms",
                    boot_t_xhci_failed - boot_t_xhci_start
                );
                boot_ticks = boot_t_xhci_failed;
                display::advance_boot_loading_step();
                crate::log_warn!("[xHCI] Khởi tạo thất bại: {}", e);
            }
        }
    }

    // Chẩn đoán phần cứng touchpad laptop Asus Vivobook A510U (nghi dùng Intel
    // I2C-HID qua LPSS I2C class 0x0C/0x80, hoặc Intel Serial IO class 0x11).
    // Gọi sau khi module pci và log đã sẵn sàng.
    pci::for_each_class(0x0C, Some(0x80), probe_i2c_device);
    pci::for_each_class(0x11, None, probe_i2c_device);

    // Khởi tạo driver I2C-HID polling (touchpad Intel LPSS I2C, v.v.).
    // Gọi sau xHCI, khi timer::ticks() đã chạy.
    unsafe { i2c_hid::init(&mut mapper, phys_offset_virt); }

    // 5. Khởi chạy thử nghiệm Task 03B: IA-32e Compatibility Mode (Ring 3 32-bit)

    #[cfg(feature = "context-self-test")]
    if cfg!(feature = "context-self-test") {
        context_self_test::run(boot_info, &mut mapper, phys_offset_virt);
    }

        // 6. Khởi động đa luồng preemptive + PE test (đo thời gian)
        let boot_t_threads_pe_start = crate::timer::ticks() * 10;
        extern "C" {
            fn user_sample_code_start();
            fn user_sample_code_end();
        }
        let code_start = user_sample_code_start as *const () as usize as u64;
        let code_len = (user_sample_code_end as *const () as usize) - (user_sample_code_start as *const () as usize);

        // Copy ma user_sample_code vao trang co USER_ACCESSIBLE (giong run_sample_user_process)
        let mut allocator = memory::FRAME_ALLOCATOR.lock();
        let code_frame = allocator.allocate_frame().expect("Không thể cấp phát frame cho thread code");
        drop(allocator);
        let code_page = x86_64::structures::paging::Page::<x86_64::structures::paging::Size4KiB>::containing_address(
            x86_64::VirtAddr::new(crate::process::USER_CODE_VIRT_ADDR),
        );
        let flags = x86_64::structures::paging::PageTableFlags::PRESENT
            | x86_64::structures::paging::PageTableFlags::WRITABLE
            | x86_64::structures::paging::PageTableFlags::USER_ACCESSIBLE;
        let mut allocator = memory::FRAME_ALLOCATOR.lock();
        unsafe {
            let _ = mapper.map_to(code_page, code_frame, flags, &mut *allocator);
            crate::memory::ensure_user_accessible_hierarchy(phys_offset_virt, code_page);
            let code_dst = (phys_offset_virt + code_frame.start_address().as_u64()).as_mut_ptr::<u8>();
            let code_src = code_start as *const u8;
            core::ptr::copy_nonoverlapping(code_src, code_dst, code_len);
        }
        drop(allocator);

        // --- MỚI: Ánh xạ 4 trang stack user mode (16 KiB) tại USER_STACK_VIRT_ADDR ---
        let stack_pages_count = crate::process::USER_STACK_SIZE / 4096;
        let stack_base_virt = x86_64::VirtAddr::new(crate::process::USER_STACK_VIRT_ADDR);
        let mut allocator = memory::FRAME_ALLOCATOR.lock();
        for i in 0..stack_pages_count {
            let stack_frame = allocator
                .allocate_frame()
                .expect("Không thể cấp phát frame cho user stack!");
            let stack_page = x86_64::structures::paging::Page::<
                x86_64::structures::paging::Size4KiB,
            >::containing_address(stack_base_virt + (i as u64) * 4096);
            unsafe {
                let _ = mapper.map_to(stack_page, stack_frame, flags, &mut *allocator);
                crate::memory::ensure_user_accessible_hierarchy(phys_offset_virt, stack_page);
            }
        }
        drop(allocator);

        display::advance_boot_loading_step();

        serial_println!(
            "[THREAD] Đã copy {} bytes mã user vào Virt 0x{:016X}",
            code_len,
            crate::process::USER_CODE_VIRT_ADDR
        );
        crate::log_info!("Đã copy mã user_sample_code vào bộ nhớ user");

        let user_cs = (gdt::GDT.1.user_code.0 | 3) as u64;
        let user_ss = (gdt::GDT.1.user_data.0 | 3) as u64;

        // Tao thread 0 (thread dau tien) vao scheduler
        let user_stack_top = crate::process::USER_STACK_VIRT_ADDR + (crate::process::USER_STACK_SIZE as u64) - 16;

        let thread0 = thread::Thread::new(
            0,
            "user_sample_thread",
            crate::process::USER_CODE_VIRT_ADDR,
            user_stack_top,
            user_cs,
            user_ss,
        ).with_runs_left(2);
        scheduler::add_thread(thread0);
        crate::log_info!("Tạo thread 0 'user_sample_thread' vào scheduler");

        // --- Tao thread 1 de kiem tra round-robin preemptive scheduling ---
        let code_frame_1 = {
            let mut allocator = memory::FRAME_ALLOCATOR.lock();
            allocator.allocate_frame().expect("Không thể cấp phát frame cho thread 1 code")
        };
        let code_page_1 = x86_64::structures::paging::Page::<
            x86_64::structures::paging::Size4KiB,
        >::containing_address(x86_64::VirtAddr::new(0x0000_0000_4000_2000));
        let code_src_1 = code_start as *const u8;
        let mut allocator = memory::FRAME_ALLOCATOR.lock();
        unsafe {
            let _ = mapper.map_to(code_page_1, code_frame_1, flags, &mut *allocator);
            crate::memory::ensure_user_accessible_hierarchy(phys_offset_virt, code_page_1);
            let code_dst_1 = (phys_offset_virt + code_frame_1.start_address().as_u64()).as_mut_ptr::<u8>();
            core::ptr::copy_nonoverlapping(code_src_1, code_dst_1, code_len);
        }
        drop(allocator);

        // Map stack cho thread 1 (4 trang tai 0x7000_0000) - TRUNG GIAN voi stack thread 0 (0x5000_0000)
        let stack_base_virt_1 = x86_64::VirtAddr::new(0x0000_0000_7000_0000);
        let mut allocator = memory::FRAME_ALLOCATOR.lock();
        for i in 0..stack_pages_count {
            let stack_frame = allocator
                .allocate_frame()
                .expect("Không thể cấp phát frame cho user stack thread 1!");
            let stack_page = x86_64::structures::paging::Page::<
                x86_64::structures::paging::Size4KiB,
            >::containing_address(stack_base_virt_1 + (i as u64) * 4096);
            unsafe {
                let _ = mapper.map_to(stack_page, stack_frame, flags, &mut *allocator);
                crate::memory::ensure_user_accessible_hierarchy(phys_offset_virt, stack_page);
            }
        }
        drop(allocator);

        let user_stack_top_1 = 0x0000_0000_7000_3FF0u64;

        let thread1 = thread::Thread::new(
            1,
            "user_sample_thread_1",
            0x0000_0000_4000_2000,
            user_stack_top_1,
            user_cs,
            user_ss,
        ).with_runs_left(2);
        scheduler::add_thread(thread1);
        crate::log_info!("Tạo thread 1 'user_sample_thread_1' vào scheduler");

        display::advance_boot_loading_step();

        // --- PE TEST: Map file PE vao bo nho va tao thread 2 chay EntryPoint qua scheduler ---
        trace::TRACE_RECORDER.lock().enable();
        match pe_loader::load_pe_binary(pe_loader::SAMPLE_WINDOWS_EXE, &mut mapper, phys_offset_virt) {
            Ok(loaded) => {
                serial_println!(
                    "[PE TEST] Đã sẵn sàng thực thi PE EntryPoint: 0x{:016X}",
                    loaded.entry_point.as_u64()
                );
                // Map stack cho thread PE (16 KiB tai 0x6000_0000)
                let stack_base = x86_64::VirtAddr::new(0x0000_0000_6000_0000);
                let stack_size: u64 = 16 * 1024;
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
                drop(allocator);

                let pe_stack_top = stack_base + stack_size - 16;

                // Tao PML4 moi cho process PE (process isolation - CR3 rieng)
                let pe_pml4 = {
                    let mut allocator = memory::FRAME_ALLOCATOR.lock();
                    unsafe {
                        memory::create_process_pml4(phys_offset_virt, &mut *allocator)
                    }
                }.expect("Không thể tạo PML4 cho process PE");

                serial_println!(
                    "[PE TEST] Tạo PML4 mới tại 0x{:016X} cho process PE",
                    pe_pml4.start_address().as_u64()
                );

                let thread2 = thread::Thread::with_cr3(
                    2,
                    "pe_test_thread",
                    loaded.entry_point.as_u64(),
                    pe_stack_top.as_u64(),
                    user_cs,
                    user_ss,
                    pe_pml4.start_address().as_u64(),
                ).with_runs_left(1);
                scheduler::add_thread(thread2);
                crate::log_info!("Tạo thread 2 'pe_test_thread' (PE EntryPoint, CR3 riêng) vào scheduler");
                serial_println!("[PE TEST] Thread 2 sẵn sàng chạy PE .EXE qua scheduler");
            }
            Err(e) => {
                trace::TRACE_RECORDER.lock().disable();
                serial_println!("[PE LỖI] Không thể nạp file PE: {}", e);
            }
        }

        display::advance_boot_loading_step();

        // Lay con tro context cua thread 0 va switch_to_user (lan dau tien, khong co thread cu de luu)
        let ctx_ptr = {
            let sched = scheduler::SCHEDULER.lock();
            // Thread 0 hien la Running, lay con tro den context
            if let Some(t) = sched.thread_by_id(0) {
                &t.context as *const CpuContext
            } else {
                core::ptr::null()
            }
        };

        if !ctx_ptr.is_null() {
            // Dat thread 0 la hien tai truoc khi switch_to_user lan dau
            scheduler::set_current(0);

            // Luu boot_info de GUI co the khoi dong sau khi het thread (huong 2)
            unsafe { SAVED_BOOT_INFO = Some(boot_info); }

            // Bat ngat CPU (STI) LUON SAU khi GDT/IDT/timer/PIT/scheduler da khoi tao xong.
            // Neu bat som, timer IRQ co the phat sinh trong khoang kernel_main chua san sang
            // va lay luong ngay khoi dau -> he thong khoi dong khong dinh du.
            unsafe { x86_64::instructions::interrupts::enable(); }
            serial_println!("[DEBUG] CPU interrupts enabled (STI)");
            crate::log_info!("CPU ngắt được bật (STI), timer có thể ngắt tiến trình");

            // Boot perf: threads + pe_loader (post-STI, ms)
            let boot_t_threads_pe_end = crate::timer::ticks() * 10;
            serial_println!(
                "[BOOT-PERF] user_threads+pe_loader: {} ms",
                boot_t_threads_pe_end - boot_t_threads_pe_start
            );
            crate::log_info!(
                "[BOOT-PERF] user_threads+pe_loader: {} ms",
                boot_t_threads_pe_end - boot_t_threads_pe_start
            );

            serial_println!("[THREAD] Bắt đầu chạy thread 0 qua switch_to_user...");
            crate::log_info!("Bắt đầu chuyển ngang đến thread 0 (switch_to_user)");
            // switch_to_user la noreturn, se khong quay lai day neu thanh cong
            unsafe {
                context::switch_to_user(ctx_ptr);
            }
        } else {
            serial_println!("[THREAD LỖI] Không thể lấy context thread 0");
            crate::log_error!("Không thể lấy context thread 0 để switch_to_user");
        }

        // Có thể kích hoạt khi cần kiểm thử Page Fault chẩn đoán từ Ring 3:
        // test_ring3_page_fault(&mut mapper, phys_offset_virt);

    // GUI duoc chay sau khi het thread (xem run_gui() duoc goi tu syscall_dispatcher).
    // switch_to_user la noreturn, se khong quay lai day neu thanh cong
    unreachable!();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    crash_log::capture(format_args!("PANIC: {}", info));
    emergency_println!("\n[KERNEL PANIC]: {}", info);
    // Máy thật không nối serial: in luôn thông báo lên màn hình.
    struct PanicBuf([u8; 88], usize);
    impl core::fmt::Write for PanicBuf {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let b = s.as_bytes();
            let n = b.len().min(self.0.len() - self.1);
            self.0[self.1..self.1 + n].copy_from_slice(&b[..n]);
            self.1 += n;
            Ok(())
        }
    }
    let mut buf = PanicBuf([0; 88], 0);
    let _ = core::fmt::Write::write_fmt(&mut buf, format_args!("{}", info));
    let message = core::str::from_utf8(&buf.0[..buf.1]).unwrap_or("(thông báo lỗi)");
    display::emergency_screen([
        "KERNEL PANIC (Hệ thống dừng lại)",
        message,
        "",
        "HLT - Cần khởi động lại",
    ]);
    loop {
        x86_64::instructions::hlt();
    }
}

/// Cấp phát back buffer cho `GuiCanvas` với kích thước đầy đủ `MAX_BUFFER_SIZE`
/// lên 4 KiB, tối đa `MAX_BUFFER_SIZE`), bằng cách cấp từng khung 4 KiB rời rạc từ
/// `FRAME_ALLOCATOR` rồi dịch qua `physical_memory_offset` của bootloader thành một
/// slice `&'static mut [u8]` liên tiếp.
///
/// Các khung vật lý có thể rời rạc nhưng được map liên tiếp vào vùng VA riêng (`BACK_BUFFER_VA_BASE`)
/// qua `OffsetPageTable`, nên đủ để dựng thành một slice duy nhất. Không đụng vùng DMA 32-bit
/// (`alloc_contiguous_32bit`), không dùng kernel heap (chỉ 4 MiB, không đủ cho 1080p/
/// 1440p) và không gây dồn `.bss` vượt vùng ánh xạ Legacy BIOS stage-4. Các khung không
/// bao giờ được giải phóng (leak by design) vì buffer sống trọn vòng đời GUI.
fn allocate_back_buffer(phys_offset: u64) -> &'static mut [u8] {
    use x86_64::structures::paging::{mapper, Mapper, Page, PageTableFlags};
    use x86_64::VirtAddr;

    // Luôn cấp đầy đủ MAX_BUFFER_SIZE để mọi độ phân giải tối đa (2560x1440 @32bpp)
    // có thể được bật sau này qua set_mode() mà không cần map lại.
    let len = crate::canvas::MAX_BUFFER_SIZE;
    let num_frames = len / 4096;
    assert!(num_frames > 0, "back buffer quá nhỏ");

    // Vùng địa chỉ ảo riêng cho back buffer (canonical cao, không bị nhân dùng bởi
    // kernel: higher-half kernel nằm ở 0x1000_0000_0000.., physical_memory_offset
    // ở 0x28_0000_0000..).
    const BACK_BUFFER_VA_BASE: u64 = 0xFFFF_8040_0000_0000;
    let va_base = VirtAddr::new(BACK_BUFFER_VA_BASE);

    let phys_offset_virt = VirtAddr::new(phys_offset);
    // Ánh xạ lại bảng trang hiện tại (CR3) để có mapper thêm trang mới.
    let mut mapper = unsafe { crate::memory::init_offset_page_table(phys_offset_virt) };
    let flags =
        PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;

    {
        let mut allocator = crate::memory::FRAME_ALLOCATOR.lock();
        // Cấp từng khung rời rạc (không dùng alloc_contiguous_32bit để tránh vùng
        // DMA 32-bit của Wi-Fi/PCIe) và map ngay liên tiếp vào vùng VA riêng.
        for i in 0..num_frames {
            let frame = match allocator.allocate_frame() {
                Some(f) => f,
                None => panic!(
                    "Không đủ RAM vật lý cấp phát back buffer {} KB",
                    len / 1024
                ),
            };
            let page = Page::containing_address(va_base + (i as u64) * 4096u64);
            match unsafe { mapper.map_to(page, frame, flags, &mut *allocator) } {
                Ok(flush) => flush.flush(),
                Err(mapper::MapToError::PageAlreadyMapped(_)) => {
                    panic!("Back buffer VA 0x{:016X} đã được ánh xạ", page.start_address())
                }
                Err(_) => panic!("Không thể ánh xạ trang back buffer vào vùng VA riêng"),
            }
        }
    }

    let slice: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(va_base.as_mut_ptr(), len) };
    slice.fill(0);
    slice
}

/// Chạy Easy Explorer GUI sau khi hết thread (Hướng 2).
/// Hàm này không bao giờ trả về (vòng lặp PS/2 vô hạn).
pub fn run_gui(boot_info: &'static mut BootInfo) -> ! {
    // Bật lại ngắt CPU (vì syscall tắt IF) để 3 chấm loading tiếp tục chạy mượt
    // trong lúc nạp VFS, quét ổ đĩa cấu hình màn hình và dựng Desktop.
    unsafe { x86_64::instructions::interrupts::enable(); }

    // Boot perf cho giai đoạn GUI (post-STI, ms = ticks * 10)
    let mut gui_ticks = crate::timer::ticks() * 10;

    // init_vfs
    let gui_t_init_vfs_start = gui_ticks;
    // Khoi tao VFS va du lieu RAMFS mac dinh.
    init_vfs();
    #[cfg(feature = "log-self-test")]
    log::seed_viewer_test();
    gui_ticks = boot_perf_ms("run_gui::init_vfs", gui_t_init_vfs_start);

    let installer_image = match boot_info.ramdisk_addr.into_option() {
        Some(addr) if boot_info.ramdisk_len > 0 => {
            let raw = unsafe {
                core::slice::from_raw_parts(addr as *const u8, boot_info.ramdisk_len as usize)
            };
            install_disk::payload(raw)
        }
        _ => None,
    };
    installer_gui::set_installer_image(installer_image);
    crash_log::init();

    serial_println!("[OK] Khởi động Easy Explorer GUI v1.4 (Desktop & Dragging)...");

    let fb = boot_info.framebuffer.as_mut().expect("Không có Framebuffer!");
    let info = display::current_boot_info(fb.info());
    // display::init validated and mapped this contiguous VGA aperture at boot.
    // Trên virtio-gpu, canvas_vram trả về backing buffer tĩnh của driver thay vì LFB.
    let fb_len = fb.buffer().len();
    let fb_ptr = fb.buffer_mut().as_mut_ptr();
    let vram = display::canvas_vram(fb_ptr, fb_len);
    let vram_ptr = vram.as_ptr();

    // Cấp phát back buffer động với kích thước đầy đủ MAX_BUFFER_SIZE thay vì mảng
    // 14.74 MB tĩnh trong `.bss` — tránh tràn vùng ánh xạ Legacy BIOS stage-4 (buffer
    // nằm ngoài ELF kernel image, cấp tại runtime sau khi memory::init đã sẵn sàng).
    // Các khung được map liên tiếp vào một vùng VA riêng (không qua physical_memory_offset
    // 1:1), đủ để `set_mode()` sau này tăng độ phân giải (1080p/1440p) mà không gây
    // `#PF` hay cắt khung hình. Hoạt động trên cả Legacy BIOS và UEFI.
    let phys_offset = boot_info
        .physical_memory_offset
        .into_option()
        .expect("Bootloader chưa ánh xạ bộ nhớ vật lý");
    let gui_t_alloc_start = gui_ticks;
    let back_buf = allocate_back_buffer(phys_offset);
    gui_ticks = boot_perf_ms("run_gui::allocate_back_buffer", gui_t_alloc_start);
    // Lấy con trỏ trước khi `back_buf` được chuyển (mut borrow) vào canvas, để
    // các lời gọi set_framebuffer_info sau này vẫn có thể dùng con trỏ này.
    let back_buf_ptr = back_buf.as_ptr();
    let mut canvas = GuiCanvas::new(vram, back_buf, info);
    // Đường khẩn (panic/exception) in trực tiếp lên framebuffer từ giờ.
    display::arm_emergency_screen(vram_ptr, info);

    let fs = vfs();

    // Dừng hiệu ứng boot loading (fade-out logo) trước khi set_mode có thể xóa trắng VRAM.
    let gui_t_stop_start = gui_ticks;
    display::stop_boot_loading();
    gui_ticks = boot_perf_ms("run_gui::stop_boot_loading", gui_t_stop_start);

    let gui_t_load_mode_start = gui_ticks;
    if let Some((saved_w, saved_h)) = display::load_saved_mode() {
        if (saved_w, saved_h) != (canvas.info.width, canvas.info.height) {
            match display::set_mode(&mut canvas, saved_w, saved_h) {
                Ok(()) => serial_println!(
                    "[DISPLAY] restored saved resolution {} x {}",
                    saved_w,
                    saved_h
                ),
                Err(err) => serial_println!(
                    "[DISPLAY] could not restore {} x {}: {}",
                    saved_w,
                    saved_h,
                    err
                ),
            }
        }
    }
    gui_ticks = boot_perf_ms("run_gui::load_saved_mode+set_mode", gui_t_load_mode_start);

    // Luon lay kich thuoc SAU KHI khôi phuc che do man hinh de con tro chuot va Taskbar dong bo 100%!
    let mut screen_w = canvas.info.width;
    let mut screen_h = canvas.info.height;
    hid_set_screen_size(screen_w, screen_h);
    i2c_hid::set_screen_size(screen_w, screen_h);

    // Cung cấp thông tin màn hình & con trỏ BACK_BUFFER (RAM) cho Remote Desktop
    // sau khi đã khôi phục độ phân giải thực tế.
    let fb_is_bgr = !matches!(
        canvas.info.pixel_format,
        bootloader_api::info::PixelFormat::Rgb
    );
    remote::signaling::set_screen_info(
        canvas.info.width,
        canvas.info.height,
        canvas.info.stride,
        canvas.info.bytes_per_pixel,
    );
    remote::session::set_framebuffer_info(
        back_buf_ptr,
        canvas.info.width,
        canvas.info.height,
        canvas.info.stride,
        canvas.info.bytes_per_pixel,
        fb_is_bgr,
    );
    serial_println!(
        "[DISPLAY] active GUI viewport={}x{} stride={} bpp={} active_len={}",
        screen_w,
        screen_h,
        canvas.info.stride,
        canvas.info.bytes_per_pixel,
        canvas.active_len
    );

    let explorer = unsafe { &mut *core::ptr::addr_of_mut!(DESKTOP) };
    syscall::init_gui_stack_guard();
    let gui_t_explorer_init_start = gui_ticks;
    explorer.init(screen_w, screen_h, fs);
    gui_ticks = boot_perf_ms("run_gui::explorer.init", gui_t_explorer_init_start);
    assert!(syscall::gui_stack_intact(), "GUI stack overflow during desktop initialization");

    // Ve toan canh Desktop & Window lan dau va day len toan bo VRAM
    let gui_t_render_start = gui_ticks;
    explorer.render_scene(&mut canvas, fs);
    canvas.present_full();
    gui_ticks = boot_perf_ms("run_gui::render_scene+present_full", gui_t_render_start);

    // [BOOT-PERF] Tổng kết toàn bộ thời gian boot
    serial_println!(
        "[BOOT-PERF] TONG KET: gui_setup={} ms",
        gui_ticks.saturating_sub(gui_t_init_vfs_start)
    );
    crate::log_info!(
        "[BOOT-PERF] TONG KET: gui_setup={} ms",
        gui_ticks.saturating_sub(gui_t_init_vfs_start)
    );

    // Tao PS/2 controller sau khi render xong
    let mut ps2 = Ps2Controller::new(screen_w, screen_h);

    let mut need_window_redraw = false;
    let mut need_input_only_redraw = false;
    let mut need_clock_redraw = false;
    let mut need_net_tray_redraw = false;
    let mut need_cursor_redraw = false;
    let mut need_remote_redraw = false;
    // Throttle các hàm poll nền: chỉ chạy tối đa 1 lần mỗi tick timer (10 ms),
    // không gọi lặp ở mỗi sự kiện MouseMove khi chuột di chuyển liên tục.
    let mut last_poll_tick = timer::ticks();

    loop {
        // 1. Doc sach toan bo hang doi su kien PS/2 truoc khi ve (Event Batching)
        let mut had_event = false;
        while let Some(event) = ps2.poll() {
            had_event = true;
            // Tọa độ con trỏ của sự kiện (dùng để quyết định xem cửa sổ "Hỗ
            // trợ từ xa" có bắt sự kiện này không; sự kiện phím → (MAX, MAX)).
            let (mx, my) = match event {
                crate::ps2::InputEvent::MouseMove(m, n)
                | crate::ps2::InputEvent::MouseLeftClick(m, n)
                | crate::ps2::InputEvent::MouseLeftUp(m, n)
                | crate::ps2::InputEvent::MouseRightClick(m, n)
                | crate::ps2::InputEvent::MouseWheel(m, n, _) => (m, n),
                _ => (usize::MAX, usize::MAX),
            };
            // Nếu con trỏ trên khung cửa sổ "Hỗ trợ từ xa" (đang vẽ trên cùng),
            // sự kiện chuột được module đó xử lý độc lập, không lan xuống Desktop.
            let remote_mouse_hit = remote::desktop::is_initialized()
                && (remote::desktop::is_dragging()
                    || (remote::desktop::is_visible()
                        && !remote::desktop::is_minimized()
                        && remote::desktop::frame_rect().contains(mx, my)));
            if remote_mouse_hit {
                if matches!(event, InputEvent::MouseLeftClick(_, _)) {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=remote drag={}",
                        mx,
                        my,
                        remote::desktop::is_dragging()
                    );
                }
            }
            if !remote_mouse_hit {
                explorer.handle_event(
                    event,
                    fs,
                    &mut need_window_redraw,
                    &mut need_input_only_redraw,
                    &mut need_cursor_redraw,
                );
            }
            // Luôn đặt need_cursor_redraw khi di chuot, ngay khi remote_mouse_hit
            // bo qua explorer.handle_event (con tro khong bi dung im tren cua so Remote).
            if matches!(event, InputEvent::MouseMove(_, _)) {
                need_cursor_redraw = true;
            }
            if remote::desktop::is_initialized() {
                let before_ui = remote::desktop::ui_snapshot();
                let before_overlay = remote::desktop::has_overlay();
                if remote::desktop::handle_event(event, screen_w, screen_h) {
                    let after_ui = remote::desktop::ui_snapshot();
                    let after_overlay = remote::desktop::has_overlay();
                    if after_ui.frame != before_ui.frame
                        || after_ui.visible != before_ui.visible
                        || after_ui.minimized != before_ui.minimized
                        || before_overlay || after_overlay
                    {
                        // Cửa sổ di chuyển (drag), mở/đóng, thu nhỏ/khôi phục, hoặc
                        // có popup/dialog nổi → cần vẽ lại toàn màn hình để không
                        // để lại vệt chồng lấp ở vị trí cũ khi kéo.
                        need_window_redraw = true;
                    } else {
                        // Chỉ hover nút / nhấn sao chép trong cùng khung cố định:
                        // chỉ vẽ lại panel Remote, không full repaint.
                        need_remote_redraw = true;
                    }
                }
            }
            if let Some((width, height)) = explorer.take_display_request() {
                canvas.restore_cursor_bg();
                let result = display::set_mode(&mut canvas, width, height);
                let persisted = if result.is_ok() {
                    display::save_mode(width, height)
                } else {
                    false
                };
                explorer.finish_display_change(result, width, height, persisted);
                screen_w = canvas.info.width;
                screen_h = canvas.info.height;
                ps2.set_screen_size(screen_w, screen_h);
                hid_set_screen_size(screen_w, screen_h);
                need_window_redraw = true;
            }
        }

        // 2. Poll su kien tu USB HID (ban phim/chuot USB).
        // Gat nhieu su kien mot luc (event batching, giong PS/2) de khong bi treo
        // vong lap khi co nhieu su kien duoc dong bo trong cung khung hinh.
        if let Some(xhci) = crate::xhci::xhci_mut() {
            let mut hid_count = 0usize;
            while hid_count < 32 {
                let event = unsafe { poll_hid(xhci) };
                let Some(event) = event else { break };
                hid_count += 1;
                had_event = true;
                // Tọa độ con trỏ của sự kiện (dùng để quyết định xem cửa sổ
                // "Hỗ trợ từ xa" có bắt sự kiện này không; sự kiện phím →
                // (MAX, MAX)).
                let (mx, my) = match event {
                    crate::ps2::InputEvent::MouseMove(m, n)
                    | crate::ps2::InputEvent::MouseLeftClick(m, n)
                    | crate::ps2::InputEvent::MouseRightClick(m, n)
                    | crate::ps2::InputEvent::MouseLeftUp(m, n)
                    | crate::ps2::InputEvent::MouseWheel(m, n, _) => {
                        ps2.mouse_x = m;
                        ps2.mouse_y = n;
                        (m, n)
                    }
                    _ => (usize::MAX, usize::MAX),
                };
                // Nếu con trỏ trên khung cửa sổ "Hỗ trợ từ xa" (đang vẽ trên
                // cùng), sự kiện chuột do module đó xử lý, không lan xuống
                // Desktop phía sau.
                let remote_mouse_hit = remote::desktop::is_initialized()
                    && (remote::desktop::is_dragging()
                        || (remote::desktop::is_visible()
                            && !remote::desktop::is_minimized()
                            && remote::desktop::frame_rect().contains(mx, my)));
                if remote_mouse_hit {
                    if matches!(event, InputEvent::MouseLeftClick(_, _)) {
                        crate::log_info!(
                            "[WM-GATE] x={} y={} g=remote drag={}",
                            mx,
                            my,
                            remote::desktop::is_dragging()
                        );
                    }
                }
                if !remote_mouse_hit {
                    explorer.handle_event(
                        event,
                        fs,
                        &mut need_window_redraw,
                        &mut need_input_only_redraw,
                        &mut need_cursor_redraw,
                    );
                }
                // Luôn đặt need_cursor_redraw khi di chuot USB, neu ctx_consumed
                // hoac remote_mouse_hit bo qua explorer.handle_event (con tro khong bi khung).
                if matches!(event, InputEvent::MouseMove(_, _)) {
                    need_cursor_redraw = true;
                }
                if remote::desktop::is_initialized() {
                    let before_ui = remote::desktop::ui_snapshot();
                    let before_overlay = remote::desktop::has_overlay();
                    if remote::desktop::handle_event(event, screen_w, screen_h) {
                        let after_ui = remote::desktop::ui_snapshot();
                        let after_overlay = remote::desktop::has_overlay();
                        if after_ui.frame != before_ui.frame
                            || after_ui.visible != before_ui.visible
                            || after_ui.minimized != before_ui.minimized
                            || before_overlay || after_overlay
                        {
                            need_window_redraw = true;
                        } else {
                            need_remote_redraw = true;
                        }
                    }
                }
                if let Some((width, height)) = explorer.take_display_request() {
                    canvas.restore_cursor_bg();
                    let result = display::set_mode(&mut canvas, width, height);
                    let persisted = if result.is_ok() {
                        display::save_mode(width, height)
                    } else {
                        false
                    };
                    explorer.finish_display_change(result, width, height, persisted);
                    screen_w = canvas.info.width;
                    screen_h = canvas.info.height;
                    ps2.set_screen_size(screen_w, screen_h);
                    hid_set_screen_size(screen_w, screen_h);
                    i2c_hid::set_screen_size(screen_w, screen_h);
                    let fb_is_bgr = !matches!(
                        canvas.info.pixel_format,
                        bootloader_api::info::PixelFormat::Rgb
                    );
                    remote::signaling::set_screen_info(
                        canvas.info.width,
                        canvas.info.height,
                        canvas.info.stride,
                        canvas.info.bytes_per_pixel,
                    );
                    remote::session::set_framebuffer_info(
                        back_buf_ptr,
                        canvas.info.width,
                        canvas.info.height,
                        canvas.info.stride,
                        canvas.info.bytes_per_pixel,
                        fb_is_bgr,
                    );
                    need_window_redraw = true;
                }
            }
        }

        let poll_tick = timer::ticks();
        let should_poll = poll_tick != last_poll_tick;
        let mut clock_changed = false;
        let mut net_changed = false;
        let mut tray_changed = false;
        let mut sig_changed = false;
        let mut sess_changed = false;
        if should_poll {
            last_poll_tick = poll_tick;
            clock_changed = explorer.poll_clock();
            net_changed = network::poll(clock_changed.then(|| explorer.clock()));
            tray_changed = explorer.poll_net_tray();
            sig_changed = remote::signaling::poll();
            sess_changed = remote::session::poll(poll_tick);

            // Poll sự kiện từ I2C-HID (touchpad Intel LPSS I2C, v.v.), tối đa 1 lần/tick PIT (10 ms).
            if let Some(event) = i2c_hid::poll(ps2.mouse_x, ps2.mouse_y) {
                had_event = true;
                let (mx, my) = match event {
                    InputEvent::MouseMove(m, n)
                    | InputEvent::MouseLeftClick(m, n)
                    | InputEvent::MouseLeftUp(m, n)
                    | InputEvent::MouseRightClick(m, n)
                    | InputEvent::MouseWheel(m, n, _) => (m, n),
                    _ => (usize::MAX, usize::MAX),
                };
                if mx != usize::MAX {
                    ps2.mouse_x = mx;
                    ps2.mouse_y = my;
                }
                let remote_mouse_hit = remote::desktop::is_initialized()
                    && (remote::desktop::is_dragging()
                        || (remote::desktop::is_visible()
                            && !remote::desktop::is_minimized()
                            && remote::desktop::frame_rect().contains(mx, my)));
                if remote_mouse_hit {
                    if matches!(event, InputEvent::MouseLeftClick(_, _)) {
                        crate::log_info!(
                            "[WM-GATE] x={} y={} g=remote drag={}",
                            mx,
                            my,
                            remote::desktop::is_dragging()
                        );
                    }
                }
                if !remote_mouse_hit {
                    explorer.handle_event(
                        event,
                        fs,
                        &mut need_window_redraw,
                        &mut need_input_only_redraw,
                        &mut need_cursor_redraw,
                    );
                }
                if matches!(event, InputEvent::MouseMove(_, _)) {
                    need_cursor_redraw = true;
                }
                if remote::desktop::is_initialized() {
                    let before_ui = remote::desktop::ui_snapshot();
                    let before_overlay = remote::desktop::has_overlay();
                    if remote::desktop::handle_event(event, screen_w, screen_h) {
                        let after_ui = remote::desktop::ui_snapshot();
                        let after_overlay = remote::desktop::has_overlay();
                        if after_ui.frame != before_ui.frame
                            || after_ui.visible != before_ui.visible
                            || after_ui.minimized != before_ui.minimized
                            || before_overlay || after_overlay
                        {
                            need_window_redraw = true;
                        } else {
                            need_remote_redraw = true;
                        }
                    }
                }
            }
        }
        let bg_dirty = explorer.poll_background(ps2.mouse_x, ps2.mouse_y, fs);
        if bg_dirty || net_changed || sig_changed || sess_changed {
            // net_changed: trên Desktop trống chỉ cần cập nhật biểu tượng khay (tray_changed
            // bên dưới sẽ bật need_net_tray_redraw), không vẽ lại toàn màn hình.
            let net_needs_full = net_changed
                && explorer.has_visible_windows_or_dialogs();
            // sig_changed/sess_changed: chỉ vẽ lại toàn màn hình khi Remote Desktop đang hiển thị.
            let remote_needs_full = (sig_changed || sess_changed)
                && remote::desktop::is_visible()
                && !remote::desktop::is_minimized();
            if bg_dirty || net_needs_full || remote_needs_full {
                need_window_redraw = true;
            }
        }
        // Rút sự kiện điều khiển phím/chuột từ Viewer (qua kênh phiên Relay hoặc Signaling).
        while let Some(event) = remote::session::poll_input().or_else(remote::signaling::poll_input) {
            had_event = true;
            let (mx, my) = match event {
                crate::ps2::InputEvent::MouseMove(m, n)
                | crate::ps2::InputEvent::MouseLeftClick(m, n)
                | crate::ps2::InputEvent::MouseRightClick(m, n)
                | crate::ps2::InputEvent::MouseLeftUp(m, n)
                | crate::ps2::InputEvent::MouseWheel(m, n, _) => {
                    if ps2.mouse_x != m || ps2.mouse_y != n {
                        ps2.mouse_x = m;
                        ps2.mouse_y = n;
                        need_cursor_redraw = true;
                    }
                    (m, n)
                }
                _ => (usize::MAX, usize::MAX),
            };
            let remote_mouse_hit = remote::desktop::is_initialized()
                && (remote::desktop::is_dragging()
                    || (remote::desktop::is_visible()
                        && !remote::desktop::is_minimized()
                        && remote::desktop::frame_rect().contains(mx, my)));
            if remote_mouse_hit {
                if matches!(event, InputEvent::MouseLeftClick(_, _)) {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=remote drag={}",
                        mx,
                        my,
                        remote::desktop::is_dragging()
                    );
                }
            }
            if !remote_mouse_hit {
                explorer.handle_event(
                    event,
                    fs,
                    &mut need_window_redraw,
                    &mut need_input_only_redraw,
                    &mut need_cursor_redraw,
                );
            }
            // Luôn đặt need_cursor_redraw khi di chuot, ngay khi remote_mouse_hit
            // bo qua explorer.handle_event (con tro khong bi dung im tren cua so Remote).
            if matches!(event, InputEvent::MouseMove(_, _)) {
                need_cursor_redraw = true;
            }
            if remote::desktop::is_initialized() {
                let before_ui = remote::desktop::ui_snapshot();
                let before_overlay = remote::desktop::has_overlay();
                if remote::desktop::handle_event(event, screen_w, screen_h) {
                    let after_ui = remote::desktop::ui_snapshot();
                    let after_overlay = remote::desktop::has_overlay();
                    if after_ui.frame != before_ui.frame
                        || after_ui.visible != before_ui.visible
                        || after_ui.minimized != before_ui.minimized
                        || before_overlay || after_overlay
                    {
                        // Cửa sổ di chuyển (drag), mở/đóng, thu nhỏ/khôi phục, hoặc
                        // có popup/dialog nổi → cần vẽ lại toàn màn hình để không
                        // để lại vệt chồng lấp ở vị trí cũ khi kéo.
                        need_window_redraw = true;
                    } else {
                        // Chỉ hover nút / nhấn sao chép trong cùng khung cố định:
                        // chỉ vẽ lại panel Remote, không full repaint.
                        need_remote_redraw = true;
                    }
                }
            }
            if let Some((width, height)) = explorer.take_display_request() {
                canvas.restore_cursor_bg();
                let result = display::set_mode(&mut canvas, width, height);
                let persisted = if result.is_ok() {
                    display::save_mode(width, height)
                } else {
                    false
                };
                explorer.finish_display_change(result, width, height, persisted);
                screen_w = canvas.info.width;
                screen_h = canvas.info.height;
                ps2.set_screen_size(screen_w, screen_h);
                hid_set_screen_size(screen_w, screen_h);
                let fb_is_bgr = !matches!(
                    canvas.info.pixel_format,
                    bootloader_api::info::PixelFormat::Rgb
                );
                remote::signaling::set_screen_info(
                    canvas.info.width,
                    canvas.info.height,
                    canvas.info.stride,
                    canvas.info.bytes_per_pixel,
                );
                remote::session::set_framebuffer_info(
                    back_buf_ptr,
                    canvas.info.width,
                    canvas.info.height,
                    canvas.info.stride,
                    canvas.info.bytes_per_pixel,
                    fb_is_bgr,
                );
                need_window_redraw = true;
            }
        }
        if clock_changed {
            if explorer.needs_full_repaint() {
                need_window_redraw = true;
            } else {
                need_clock_redraw = true;
            }
        }
        if tray_changed {
            if explorer.needs_full_repaint() {
                need_window_redraw = true;
            } else {
                need_net_tray_redraw = true;
            }
        }

        // Neu khong co su kiens va khong can ve lai gi, ngu CPU cho den ngat tiep theo.
        // PHAI bat ngat (STI) truoc hlt: neu IF = 0, timer IRQ (va tat ca ngat mat canh khac)
        // khong the mo CPU tu trang thai halt, vong lap GUI se bi dung lan vinh vien
        // => chuot/ban phim khong bao gi duoc doc lai.
        if !had_event
            && !need_window_redraw
            && !need_input_only_redraw
            && !need_clock_redraw
            && !need_net_tray_redraw
            && !need_cursor_redraw
            && !need_remote_redraw
        {
            unsafe { x86_64::instructions::interrupts::enable(); }
            x86_64::instructions::hlt();
            continue;
        }

        // 2. Thuc hien Render thong minh theo tung muc do (Dirty-Rect)
        // Ve vao back_buf (RAM) voi ngat bat: timer IRQ sau stop_boot_loading khong
        // duoc canvas, chi can dong ngatt trong vong gat khong khi present_rect
        // dong bo vao VRAM.
        if need_window_redraw {
            let old_cur = canvas.restore_cursor_bg();
            let (dx, dy, dw, dh) = explorer.render_scene(&mut canvas, fs);
            let full_scene = (dx, dy, dw, dh) == (0, 0, screen_w, screen_h);

            // Cửa sổ "Hỗ trợ từ xa" (Easy Remote Desktop — Giai đoạn 2/3)
            // vẽ trên cùng mọi cửa sổ khác, khi cửa sổ đang hiển thị.
            if remote::desktop::is_initialized() {
                // Căn giữa màn hình lần đầu cửa sổ được hiển thị.
                remote::desktop::place_centered(screen_w, screen_h);
                let session = remote::desktop::snapshot(); // chụp giá trị, thả lock trước khi vẽ
                let sig_state = remote::signaling::state();
                let ui = remote::desktop::ui_snapshot();
                if ui.visible && !ui.minimized {
                    remote::desktop::render_panel(
                        &mut canvas,
                        ui.frame,
                        &session,
                        sig_state,
                        ui.chrome,
                    );
                }
            }
            let clock_rect = (need_clock_redraw && !full_scene)
                .then(|| explorer.render_clock_only(&mut canvas));
            let tray_rect = (need_net_tray_redraw && !full_scene)
                .then(|| explorer.render_net_tray_only(&mut canvas));
            canvas.draw_cursor(ps2.mouse_x, ps2.mouse_y);

            // Dong bo voi timer interrupt chi trong vong gat phan nho khi copy
            // back_buf sang VRAM.
            x86_64::instructions::interrupts::without_interrupts(|| {
                // Present the scene's dirty rectangle; a mode change repaints it all.
                canvas.present_rect(dx, dy, dw, dh);
                if let Some((cx, cy, cw, ch)) = clock_rect {
                    canvas.present_rect(cx, cy, cw, ch);
                }
                if let Some((nx, ny, nw, nh)) = tray_rect {
                    canvas.present_rect(nx, ny, nw, nh);
                }
                if !full_scene {
                    // Full-scene present đã phủ mọi vùng dưới đây (con trỏ nằm trong
                    // cảnh vừa copy) — present thêm chỉ là copy + flush trùng lặp.
                    if let Some((ox, oy)) = old_cur {
                        canvas.present_rect(ox, oy, CURSOR_W, CURSOR_H);
                    }
                    canvas.present_rect(ps2.mouse_x, ps2.mouse_y, CURSOR_W, CURSOR_H);
                }
            });
            need_window_redraw = false;
            need_input_only_redraw = false;
            need_clock_redraw = false;
            need_net_tray_redraw = false;
            need_cursor_redraw = false;
            need_remote_redraw = false;
        } else if need_input_only_redraw {
            // CHI ve lai dung o nhap chu hoac khung van ban khi dang go phim!
            x86_64::instructions::interrupts::without_interrupts(|| {
                let old_cur = canvas.restore_cursor_bg();
                let (bx, by, bw, bh) = explorer.render_dialog_input_only(&mut canvas, fs);
                let clock_rect = need_clock_redraw.then(|| explorer.render_clock_only(&mut canvas));
                let tray_rect = need_net_tray_redraw.then(|| explorer.render_net_tray_only(&mut canvas));
                canvas.draw_cursor(ps2.mouse_x, ps2.mouse_y);

                canvas.present_rect(bx, by, bw, bh);
                if let Some((cx, cy, cw, ch)) = clock_rect {
                    canvas.present_rect(cx, cy, cw, ch);
                }
                if let Some((nx, ny, nw, nh)) = tray_rect {
                    canvas.present_rect(nx, ny, nw, nh);
                }
                if let Some((ox, oy)) = old_cur {
                    canvas.present_rect(ox, oy, CURSOR_W, CURSOR_H);
                }
                canvas.present_rect(ps2.mouse_x, ps2.mouse_y, CURSOR_W, CURSOR_H);
            });
            need_input_only_redraw = false;
            need_clock_redraw = false;
            need_net_tray_redraw = false;
            need_cursor_redraw = false;
        } else if need_clock_redraw || need_net_tray_redraw {
            x86_64::instructions::interrupts::without_interrupts(|| {
                let old_cur = canvas.restore_cursor_bg();
                let clock_rect = need_clock_redraw.then(|| explorer.render_clock_only(&mut canvas));
                let tray_rect = need_net_tray_redraw.then(|| explorer.render_net_tray_only(&mut canvas));
                canvas.draw_cursor(ps2.mouse_x, ps2.mouse_y);
                if let Some((cx, cy, cw, ch)) = clock_rect {
                    canvas.present_rect(cx, cy, cw, ch);
                }
                if let Some((nx, ny, nw, nh)) = tray_rect {
                    canvas.present_rect(nx, ny, nw, nh);
                }
                if let Some((ox, oy)) = old_cur {
                    canvas.present_rect(ox, oy, CURSOR_W, CURSOR_H);
                }
                canvas.present_rect(ps2.mouse_x, ps2.mouse_y, CURSOR_W, CURSOR_H);
            });
            need_clock_redraw = false;
            need_net_tray_redraw = false;
            need_cursor_redraw = false;
        } else if need_remote_redraw {
            // Chi ve lai panel cua so Remote (khong full repaint 1920x1080).
            x86_64::instructions::interrupts::without_interrupts(|| {
                let old_cur = canvas.restore_cursor_bg();
                if remote::desktop::is_initialized() {
                    let session = remote::desktop::snapshot();
                    let sig_state = remote::signaling::state();
                    let ui = remote::desktop::ui_snapshot();
                    if ui.visible && !ui.minimized {
                        remote::desktop::render_panel(
                            &mut canvas,
                            ui.frame,
                            &session,
                            sig_state,
                            ui.chrome,
                        );
                        canvas.present_rect(ui.frame.x, ui.frame.y, ui.frame.w, ui.frame.h);
                    }
                }
                canvas.draw_cursor(ps2.mouse_x, ps2.mouse_y);
                if let Some((ox, oy)) = old_cur {
                    canvas.present_rect(ox, oy, CURSOR_W, CURSOR_H);
                }
                canvas.present_rect(ps2.mouse_x, ps2.mouse_y, CURSOR_W, CURSOR_H);
            });
            need_remote_redraw = false;
            need_cursor_redraw = false;
        } else if need_cursor_redraw {
            // CHI copy dung 2 mienh 12x19 pixel khi di chuot!
            x86_64::instructions::interrupts::without_interrupts(|| {
                let old_cur = canvas.restore_cursor_bg();
                canvas.draw_cursor(ps2.mouse_x, ps2.mouse_y);
                if let Some((ox, oy)) = old_cur {
                    canvas.present_rect(ox, oy, CURSOR_W, CURSOR_H);
                }
                canvas.present_rect(ps2.mouse_x, ps2.mouse_y, CURSOR_W, CURSOR_H);
            });
            need_cursor_redraw = false;
        }
        // Chẩn đoán tràn stack GUI: cảnh báo MỘT LẦN ở khung hình đầu tiên
        // canary đáy stack syscall bị đè, kèm vị trí chuột để định vị thao tác
        // gây tràn — thay vì chỉ phát hiện muộn tại yêu cầu tắt/khởi động lại.
        static STACK_WARNED: core::sync::atomic::AtomicBool =
            core::sync::atomic::AtomicBool::new(false);
        if !STACK_WARNED.load(core::sync::atomic::Ordering::Relaxed)
            && !syscall::gui_stack_intact()
        {
            STACK_WARNED.store(true, core::sync::atomic::Ordering::Relaxed);
            crate::log_warn!("[GUI] stack guard broken x={} y={}", ps2.mouse_x, ps2.mouse_y);
        }
        if let Some(action) = explorer.take_power_request() {
            assert!(syscall::gui_stack_intact(), "GUI stack overflow before power request");
            if let Err(message) = power::execute(action) {
                explorer.power_failed(message);
                need_window_redraw = true;
            }
        }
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

            serial_println!("[TEST D] Chuyển quyền xuống Ring 3 để truy cập địa chỉ chưa ánh xạ: 0x00000000DEADC000...");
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
    serial_println!("[TASK 03B] Bắt đầu kiểm thử IA-32e Compatibility Mode (Ring 3 32-bit)...");

    let mut allocator = memory::FRAME_ALLOCATOR.lock();

    // 1. Cấp phát trang nhớ cho User Code 32-bit tại 0x20000000 (512 MiB, < 4 GiB)
    let code_virt = x86_64::VirtAddr::new(0x0000_0000_2000_0000);
    let code_page = Page::<Size4KiB>::containing_address(code_virt);
    let code_frame = allocator
        .allocate_frame()
        .expect("Không đủ RAM cấp phát trang code 32-bit!");

    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;

    unsafe {
        mapper
            .map_to(code_page, code_frame, flags, &mut *allocator)
            .expect("Lỗi map code page 32-bit")
            .flush();
        memory::ensure_user_accessible_hierarchy(phys_offset_virt, code_page);
    }

    // 2. Cấp phát trang nhớ cho User Stack 32-bit tại 0x30000000 (768 MiB, < 4 GiB)
    let stack_virt = x86_64::VirtAddr::new(0x0000_0000_3000_0000);
    let stack_page = Page::<Size4KiB>::containing_address(stack_virt);
    let stack_frame = allocator
        .allocate_frame()
        .expect("Không đủ RAM cấp phát trang stack 32-bit!");

    unsafe {
        mapper
            .map_to(stack_page, stack_frame, flags, &mut *allocator)
            .expect("Lỗi map stack page 32-bit")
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
        "[TASK 03B] Chuyển CPU sang Compatibility Mode: EIP=0x{:08X}, ESP=0x{:08X}, CS=0x{:04X}, SS=0x{:04X}...",
        user_eip, user_esp, user_cs, user_ss
    );

    context::jump_to_compat_user_mode(user_eip, user_esp, user_cs, user_ss);

    serial_println!("[TASK 03B] Kiểm thử thành công! Đã trở về 64-bit Kernel an toàn!");
    serial_println!("====================================================");
}
