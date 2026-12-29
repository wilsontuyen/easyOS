#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]

extern crate alloc;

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
mod nvme;
mod install_disk;
mod installer_lang;
mod installer_gui;
mod remote;
pub mod memory;
mod allocator;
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
use x86_64::structures::paging::{FrameAllocator, Mapper};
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
use crate::usbhid::{poll_hid, set_screen_size as hid_set_screen_size};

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

/// Co dieu khien ve vach mau chuan doan boot. Dat `true` de bat lai cac vach
/// mau khi can debug may moi; dat `false` de man hinh khoi dong sach sẽ.
const ENABLE_BOOT_DEBUG_BARS: bool = false;

/// Ve 1 vach mau `400 x 30` pixel len `boot_info.framebuffer` de chuan doan
/// buoc khoi dong kernel bi treo/crash. Chi cham den slice framebuffer, khong
/// phu thuoc `memory` hay `serial`. 4 vach duoc dat o hang 0 (do), 30 (vang),
/// 60 (xanh la), 90 (xanh duong) trong `kernel_main`; neu boot thanh cong
/// `draw_boot_logo(fb)` to lai man hinh den (BOOT_BG) va cac vach nay mat ngay,
/// con neu may van dung truoc logo thi vach mau cuoi cung hien thi chinh xac
/// buoc bi treo.
fn debug_bar(boot_info: &mut BootInfo, row_start: usize, b: u8, g: u8, r: u8) {
    if !ENABLE_BOOT_DEBUG_BARS {
        return;
    }
    let Some(fb) = boot_info.framebuffer.as_mut() else { return };
    let info = fb.info();
    let stride = info.stride;
    let height = info.height;
    let width = info.width;
    let bpp = info.bytes_per_pixel;
    if bpp < 3 {
        return;
    }
    let buffer = fb.buffer_mut();

    // Chia mang mau theo kieu pixel cua bootloader: Bgr = byte 0 la Blue,
    // con lai (Rgb va cac kieu khac) = byte 0 la Red.
    let (r_idx, g_idx, b_idx) = if matches!(
        info.pixel_format,
        bootloader_api::info::PixelFormat::Bgr
    ) {
        (2, 1, 0)
    } else {
        (0, 1, 2)
    };

    let first_row = row_start.min(height);
    let last_row = (row_start + 30).min(height);
    for y in first_row..last_row {
        let row_base = y * stride * bpp;
        let max_x = 400usize.min(width);
        for x in 0..max_x {
            let base = row_base + x * bpp;
            let Some(end) = base.checked_add(3) else { continue };
            if end <= buffer.len() {
                buffer[base + r_idx] = r;
                buffer[base + g_idx] = g;
                buffer[base + b_idx] = b;
                if bpp == 4 {
                    buffer[base + 3] = 0;
                }
            }
        }
    }
}

fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    // Tat tat ca ngat ngay dau tien de tranh ngat sot tu UEFI ban ra trong
    // luc khoi tao GDT/PIC/IDT.
    x86_64::instructions::interrupts::disable();

    // Moc 1 (Do): bootloader da nhay vao kernel, chua khoi tao serial.
    debug_bar(boot_info, 0, 0, 0, 255);

    // Kich hoat ngay man hinh khach cap cuu de tat ca #GP, #PF, #DF hoac panic!
    // truoc draw_boot_logo() deu in chu len man hinh thay vi dung im lang.
    if let Some(fb) = boot_info.framebuffer.as_ref() {
        display::arm_emergency_screen(fb.buffer().as_ptr(), fb.info());
    }

    // Su dung stack cua bootloader (RSP da duoc bootloader thiet lap hop luc nhay den kernel_main).
    // Vung nay da duoc bootloader anh xa, nen su dung duoc toan bo thoi gian chay kernel.
    // Khong chuyen RSP sau memory::init() vi do lam sai cac con tro den bien o stack cu
    // (vi du: &mut mapper duoc toan bo tai vi tri cu, sau mov rsp thi dia chi sai).
    // Stack duoc map trong memory::init() duoc TSS su dung (RSP0) khi co ngat / SYSRET.

    serial::init();
    serial_println!("[OK] Khởi động Kernel x86_64 MyRustOS...");
    // Moc 2 (Cam): serial da khoi tao xong.
    debug_bar(boot_info, 30, 0, 128, 255);
    crate::log_info!("Kernel x86_64 MyRustOS bat dau khoi dong");
    // Moc 3 (Tim): log_info dau tien da chay.
    debug_bar(boot_info, 60, 255, 0, 255);

    // 1. Khởi tạo GDT & TSS (Ring 0 & Ring 3 segments, Double Fault IST)
    gdt::init();
    serial_println!("[DEBUG] GDT init xong");
    crate::log_info!("GDT & TSS đã khởi tạo");
    // Moc 4 (Trang): GDT da khoi tao xong.
    debug_bar(boot_info, 90, 255, 255, 255);

    // 1b. Khởi tạo PIC + PIT timer (trước khi load IDT)
    timer::init();
    serial_println!("[DEBUG] Timer init xong");
    crate::log_info!("PIC + PIT timer đã khởi tạo (100 Hz)");
    // Moc 5 (Luc lam): timer da khoi tao xong.
    debug_bar(boot_info, 120, 255, 255, 0);

    // 2. Khởi tạo IDT và đăng ký Exception Handlers (#BP, #DF, #GP, #PF) + int 0x80
    interrupts::init();

    #[cfg(debug_assertions)]
    timer::verify_irq_registers();

    // Timer IRQ handler (IDT 0x20) da duoc dang ky trong interrupts::configure_idt()
    // truoc khi IDT duoc load bo CPU, nen khong can goi them set_handler() o day.
    serial_println!("[DEBUG] IDT init xong (bộ ngoại lệ + int 0x80 + timer IRQ 0x20)");
    crate::log_info!("IDT đã khởi tạo (exception + int 0x80 + timer IRQ 0x20)");
    // Moc 6 (Vang): IDT da khoi tao xong.
    debug_bar(boot_info, 150, 0, 255, 255);

    // 3. Thiết lập MSR cho cơ chế System Call (IA32_LSTAR, STAR, FMASK, EFER)
    syscall::init();
    serial_println!("[DEBUG] Syscall init xong");
    crate::log_info!("MSR System Call (IA32_EFER/STAR/LSTAR/FMASK) đã thiết lập");
    // Moc 7 (Xanh la): syscall da khoi tao xong.
    debug_bar(boot_info, 180, 0, 255, 0);

    // 4. memory::init + display::init + draw_boot_logo (pre-STI, đo bằng rdtsc cycles)
    let boot_t_mem_display_start = rdtsc();
    let phys_mem_offset = boot_info.physical_memory_offset.into_option();
    let mut mapper = memory::init(&boot_info.memory_regions, phys_mem_offset);
    // Moc 8 (Xanh duong): bo nho khoi tao xong.
    debug_bar(boot_info, 210, 255, 0, 0);
    display::init(boot_info, &mut mapper, phys_mem_offset);
    // Moc 9 (Xam sang): display da khoi tao xong, ngay truoc ve logo.
    debug_bar(boot_info, 240, 180, 180, 180);
    serial_println!("[DEBUG] Memory init xong");
    crate::log_info!("Hệ thống bộ nhớ ảo + Frame Allocator đã khởi tạo");

    // Hiển thị logo Easy OS khi boot
    if let Some(fb) = boot_info.framebuffer.as_mut() {
        display::draw_boot_logo(fb);
        // Đường khẩn sớm: dùng thông số đã cập nhật sau display::init (vd: VMware SVGA II).
        let boot_fb_info = display::current_boot_info(fb.info());
        display::arm_emergency_screen(fb.buffer().as_ptr(), boot_fb_info);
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
    unsafe { memory::PHYS_MEMORY_OFFSET = phys_offset_virt.as_u64(); }

    // nvme::init (sau phys_offset_virt đã có sẵn).
    let boot_t_nvme_start = crate::timer::ticks() * 10;
    match unsafe { nvme::init(&mut mapper, phys_offset_virt) } {
        Ok(()) => {}
        Err(e) => crate::log_warn!("[NVMe] init thất bại: {}", e),
    }
    let _ = boot_perf_ms("nvme::init", boot_t_nvme_start);
    display::advance_boot_loading_step();

    // 4b. Khoi tao USB xHCI (USB 3.0 / 2.0 / 1.1) cho ban phim + chuot USB.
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
                let count = if let Some(xhci) = crate::xhci::xhci_mut() {
                    crate::xhci::enumerate_usb_devices(xhci)
                } else {
                    0
                };
                let boot_t_enum_end = crate::timer::ticks() * 10;
                serial_println!(
                    "[BOOT-PERF] xhci::enumerate: {} ms",
                    boot_t_enum_end - boot_t_enum_start
                );
                crate::log_info!(
                    "[BOOT-PERF] xhci::enumerate: {} ms",
                    boot_t_enum_end - boot_t_enum_start
                );
                serial_println!("[xHCI] enumerated {} USB device(s)", count);
                crate::log_info!("[xHCI] OK: {} ctrl, {} USB dev", ctrl_count, crate::usb::device_count());
                serial_println!("[xHCI] USB stack đã khởi tạo.");

                // Quet va khoi tao (neu co) the mang USB LAN: ASIX AX88772 / CDC-ECM (Realtek).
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
                display::advance_boot_loading_step();
                crate::log_warn!("[xHCI] Khởi tạo thất bại: {}", e);
            }
        }
    }

    // Chẩn đoán phần cứng touchpad laptop Asus Vivobook A510U (nghi dùng Intel
    // I2C-HID qua LPSS I2C class 0x0C/0x80, hoặc Intel Serial IO class 0x11).
    pci::for_each_class(0x0C, Some(0x80), probe_i2c_device);
    pci::for_each_class(0x11, None, probe_i2c_device);

    // Khởi tạo driver I2C-HID polling (touchpad Intel LPSS I2C, v.v.).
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

    // Ánh xạ 4 trang stack user mode (16 KiB) tại USER_STACK_VIRT_ADDR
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

    // Tao thread 1 de kiem tra round-robin preemptive scheduling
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

    // Map stack cho thread 1 (4 trang tai 0x7000_0000)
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

    // PE TEST: Map file PE vao bo nho va tao thread 2 chay EntryPoint qua scheduler
    trace::TRACE_RECORDER.lock().enable();
    match pe_loader::load_pe_binary(pe_loader::SAMPLE_WINDOWS_EXE, &mut mapper, phys_offset_virt) {
        Ok(loaded) => {
            serial_println!(
                "[PE TEST] Đã sẵn sàng thực thi PE EntryPoint: 0x{:016X}",
                loaded.entry_point.as_u64()
            );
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

    let ctx_ptr = {
        let sched = scheduler::SCHEDULER.lock();
        if let Some(t) = sched.thread_by_id(0) {
            &t.context as *const CpuContext
        } else {
            core::ptr::null()
        }
    };

    if !ctx_ptr.is_null() {
        scheduler::set_current(0);
        unsafe { SAVED_BOOT_INFO = Some(boot_info); }
        unsafe { x86_64::instructions::interrupts::enable(); }
        serial_println!("[DEBUG] CPU interrupts enabled (STI)");
        crate::log_info!("CPU ngắt được bật (STI), timer có thể ngắt tiến trình");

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
        unsafe {
            context::switch_to_user(ctx_ptr);
        }
    } else {
        serial_println!("[THREAD LỖI] Không thể lấy context thread 0");
        crate::log_error!("Không thể lấy context thread 0 để switch_to_user");
    }

    unreachable!();
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    crash_log::capture(format_args!("PANIC: {}", info));
    emergency_println!("\n[KERNEL PANIC]: {}", info);

    // Máy thật không nối serial: tách rõ nội dung lỗi và file:dòng lên màn hình khẩn.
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

    let mut msg_buf = PanicBuf([0; 88], 0);
    let _ = core::fmt::Write::write_fmt(&mut msg_buf, format_args!("{}", info.message()));
    let message = core::str::from_utf8(&msg_buf.0[..msg_buf.1]).unwrap_or("(thông báo lỗi)");

    let mut loc_buf = PanicBuf([0; 88], 0);
    if let Some(loc) = info.location() {
        let _ = core::fmt::Write::write_fmt(
            &mut loc_buf,
            format_args!("Tại: {}:{}", loc.file(), loc.line()),
        );
    }
    let location = core::str::from_utf8(&loc_buf.0[..loc_buf.1]).unwrap_or("Không rõ vị trí");

    display::emergency_screen([
        "KERNEL PANIC (Hệ thống dừng lại)",
        message,
        location,
        "HLT - Cần khởi động lại",
    ]);
    loop {
        x86_64::instructions::hlt();
    }
}

/// Cấp phát back buffer cho `GuiCanvas` với kích thước đầy đủ `MAX_BUFFER_SIZE`.
fn allocate_back_buffer(phys_offset: u64) -> &'static mut [u8] {
    use x86_64::structures::paging::{mapper, Mapper, Page, PageTableFlags};
    use x86_64::VirtAddr;

    let len = crate::canvas::MAX_BUFFER_SIZE;
    let num_frames = len / 4096;
    assert!(num_frames > 0, "back buffer quá nhỏ");

    const BACK_BUFFER_VA_BASE: u64 = 0xFFFF_8040_0000_0000;
    let va_base = VirtAddr::new(BACK_BUFFER_VA_BASE);

    let phys_offset_virt = VirtAddr::new(phys_offset);
    let mut mapper = unsafe { crate::memory::init_offset_page_table(phys_offset_virt) };
    let flags =
        PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;

    {
        let mut allocator = crate::memory::FRAME_ALLOCATOR.lock();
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

/// Vung VA cap cho buffer ke cua so (khong trung BACK_BUFFER_VA_BASE).
const DRAG_BG_VA_BASE: u64 = 0xFFFF_8080_0000_0000;
const DRAG_WIN_VA_BASE: u64 = 0xFFFF_80A0_0000_0000;
/// Vung VA cap cho bo nho dem hinh nen tĩnh (khong trung cac VA da su dung o tren).
const WALLPAPER_VA_BASE: u64 = 0xFFFF_80C0_0000_0000;

/// Cap phat mot buffer ke cua so (khong panic neu het RAM: tra None va GUI
/// fallback ve ve lai binh thuong). `va_base` phai khac BACK_BUFFER_VA_BASE
/// va khong trung vung da su dung.
fn allocate_drag_buffer(phys_offset: u64, va_base: u64) -> Option<&'static mut [u8]> {
    use x86_64::structures::paging::{Mapper, Page, PageTableFlags};
    use x86_64::VirtAddr;

    let len = crate::canvas::MAX_BUFFER_SIZE;
    let num_frames = len / 4096;
    if num_frames == 0 {
        return None;
    }

    let va_base = VirtAddr::new(va_base);
    let phys_offset_virt = VirtAddr::new(phys_offset);
    let mut mapper = unsafe { crate::memory::init_offset_page_table(phys_offset_virt) };
    let flags =
        PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;

    {
        let mut allocator = crate::memory::FRAME_ALLOCATOR.lock();
        for i in 0..num_frames {
            let frame = match allocator.allocate_frame() {
                Some(f) => f,
                None => return None,
            };
            let page = Page::containing_address(va_base + (i as u64) * 4096u64);
            match unsafe { mapper.map_to(page, frame, flags, &mut *allocator) } {
                Ok(flush) => flush.flush(),
                Err(_) => return None,
            }
        }
    }

    let slice: &'static mut [u8] =
        unsafe { core::slice::from_raw_parts_mut(va_base.as_mut_ptr(), len) };
    slice.fill(0);
    Some(slice)
}

/// Áp dụng yêu cầu đổi độ phân giải từ GUI và đồng bộ đồng nhất tất cả nguồn nhập liệu
/// (PS/2, USB HID, I2C-HID) lẫn Remote Desktop.
fn handle_display_request(
    explorer: &mut WindowManager,
    canvas: &mut GuiCanvas,
    ps2: &mut Ps2Controller,
    back_buf_ptr: *const u8,
    screen_w: &mut usize,
    screen_h: &mut usize,
    need_window_redraw: &mut bool,
) {
    if let Some((width, height)) = explorer.take_display_request() {
        canvas.restore_cursor_bg();
        let result = display::set_mode(canvas, width, height);
        let persisted = if result.is_ok() {
            display::save_mode(width, height)
        } else {
            false
        };
        explorer.finish_display_change(result, width, height, persisted);
        *screen_w = canvas.info.width;
        *screen_h = canvas.info.height;
        ps2.set_screen_size(*screen_w, *screen_h);
        hid_set_screen_size(*screen_w, *screen_h);
        i2c_hid::set_screen_size(*screen_w, *screen_h);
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
        // HiDPI 2×: back_buf chứa dữ liệu ở độ phân giải vật lý, remote viewer cần
        // kích thước vật lý để diễn giải chính xác framebuffer.
        let (fb_w, fb_h, fb_stride) = if canvas.direct_phys {
            (canvas.phys_w, canvas.phys_h, canvas.phys_stride)
        } else {
            (canvas.info.width, canvas.info.height, canvas.info.stride)
        };
        remote::session::set_framebuffer_info(
            back_buf_ptr,
            fb_w,
            fb_h,
            fb_stride,
            canvas.info.bytes_per_pixel,
            fb_is_bgr,
        );
        *need_window_redraw = true;
    }
}

/// Chạy Easy Explorer GUI sau khi hết thread (Hướng 2).
/// Hàm này không bao giờ trả về (vòng lặp PS/2 vô hạn).
pub fn run_gui(boot_info: &'static mut BootInfo) -> ! {
    unsafe { x86_64::instructions::interrupts::enable(); }

    let mut gui_ticks = crate::timer::ticks() * 10;

    let gui_t_init_vfs_start = gui_ticks;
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
    let fb_len = fb.buffer().len();
    let fb_ptr = fb.buffer_mut().as_mut_ptr();
    let vram = display::canvas_vram(fb_ptr, fb_len);
    let vram_ptr = vram.as_ptr();

    let phys_offset = boot_info
        .physical_memory_offset
        .into_option()
        .expect("Bootloader chưa ánh xạ bộ nhớ vật lý");
    let gui_t_alloc_start = gui_ticks;
    let back_buf = allocate_back_buffer(phys_offset);
    gui_ticks = boot_perf_ms("run_gui::allocate_back_buffer", gui_t_alloc_start);
    let back_buf_ptr = back_buf.as_ptr();

    // 3 buffer bo dem: nen tinh, bitmap cua so ke + cache hinh nen tĩnh (co the None neu het RAM).
    // Chi cap bo nho cho drag_win_buf neu drag_bg_buf duoc cap thanh cong (tranh cap thua).
    let drag_bg_buf = allocate_drag_buffer(phys_offset, DRAG_BG_VA_BASE);
    let drag_win_buf = if drag_bg_buf.is_some() {
        allocate_drag_buffer(phys_offset, DRAG_WIN_VA_BASE)
    } else {
        None
    };
    let wallpaper_buf = allocate_drag_buffer(phys_offset, WALLPAPER_VA_BASE);
    if drag_bg_buf.is_none() || drag_win_buf.is_none() || wallpaper_buf.is_none() {
        crate::log_warn!("[GUI] het RAM cap buffer ve man hinh, fallback ve lai binh thuong");
    }
    let mut canvas = GuiCanvas::new(
        vram,
        back_buf,
        info,
        false,
        drag_bg_buf,
        drag_win_buf,
        wallpaper_buf,
    );
    display::arm_emergency_screen(vram_ptr, info);

    let fs = vfs();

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

    let mut screen_w = canvas.info.width;
    let mut screen_h = canvas.info.height;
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
    // HiDPI 2×: back_buf chứa dữ liệu ở độ phân giải vật lý, remote viewer cần
    // kích thước vật lý để diễn giải chính xác framebuffer.
    let (fb_w, fb_h, fb_stride) = if canvas.direct_phys {
        (canvas.phys_w, canvas.phys_h, canvas.phys_stride)
    } else {
        (canvas.info.width, canvas.info.height, canvas.info.stride)
    };
    remote::session::set_framebuffer_info(
        back_buf_ptr,
        fb_w,
        fb_h,
        fb_stride,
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

    let gui_t_render_start = gui_ticks;
    explorer.render_scene(&mut canvas, fs);
    canvas.present_full();
    gui_ticks = boot_perf_ms("run_gui::render_scene+present_full", gui_t_render_start);

    serial_println!(
        "[BOOT-PERF] TONG KET: gui_setup={} ms",
        gui_ticks.saturating_sub(gui_t_init_vfs_start)
    );
    crate::log_info!(
        "[BOOT-PERF] TONG KET: gui_setup={} ms",
        gui_ticks.saturating_sub(gui_t_init_vfs_start)
    );

    let mut ps2 = Ps2Controller::new(screen_w, screen_h);

    let mut need_window_redraw = false;
    let mut need_input_only_redraw = false;
    let mut need_clock_redraw = false;
    let mut need_net_tray_redraw = false;
    let mut need_cursor_redraw = false;
    let mut need_remote_redraw = false;
    let mut last_poll_tick = timer::ticks();

    loop {
        // 1. PS/2
        let mut had_event = false;
        while let Some(event) = ps2.poll() {
            had_event = true;
            let (mx, my) = match event {
                crate::ps2::InputEvent::MouseMove(m, n)
                | crate::ps2::InputEvent::MouseLeftClick(m, n)
                | crate::ps2::InputEvent::MouseLeftUp(m, n)
                | crate::ps2::InputEvent::MouseRightClick(m, n)
                | crate::ps2::InputEvent::MouseWheel(m, n, _) => (m, n),
                _ => (usize::MAX, usize::MAX),
            };
            let remote_mouse_hit = remote::desktop::is_initialized()
                && !explorer.menu_or_context_visible()
                && (remote::desktop::is_dragging()
                    || (remote::desktop::is_visible()
                        && !remote::desktop::is_minimized()
                        && remote::desktop::frame_rect().contains(mx, my)));
            if remote_mouse_hit && matches!(event, InputEvent::MouseLeftClick(_, _)) {
                crate::log_info!(
                    "[WM-GATE] x={} y={} g=remote drag={}",
                    mx,
                    my,
                    remote::desktop::is_dragging()
                );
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
            if remote::desktop::is_initialized() && !explorer.menu_or_context_visible() {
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
                        explorer.request_full_repaint();
                        need_window_redraw = true;
                    } else {
                        need_remote_redraw = true;
                    }
                }
            }
            handle_display_request(
                explorer,
                &mut canvas,
                &mut ps2,
                back_buf_ptr,
                &mut screen_w,
                &mut screen_h,
                &mut need_window_redraw,
            );
        }

        // 2. USB HID
        if let Some(xhci) = crate::xhci::xhci_mut() {
            let mut hid_count = 0usize;
            while hid_count < 32 {
                let event = unsafe { poll_hid(xhci) };
                let Some(event) = event else { break };
                hid_count += 1;
                had_event = true;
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
                let remote_mouse_hit = remote::desktop::is_initialized()
                    && !explorer.menu_or_context_visible()
                    && (remote::desktop::is_dragging()
                        || (remote::desktop::is_visible()
                            && !remote::desktop::is_minimized()
                            && remote::desktop::frame_rect().contains(mx, my)));
                if remote_mouse_hit && matches!(event, InputEvent::MouseLeftClick(_, _)) {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=remote drag={}",
                        mx,
                        my,
                        remote::desktop::is_dragging()
                    );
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
                if remote::desktop::is_initialized() && !explorer.menu_or_context_visible() {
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
                            explorer.request_full_repaint();
                            need_window_redraw = true;
                        } else {
                            need_remote_redraw = true;
                        }
                    }
                }
                handle_display_request(
                    explorer,
                    &mut canvas,
                    &mut ps2,
                    back_buf_ptr,
                    &mut screen_w,
                    &mut screen_h,
                    &mut need_window_redraw,
                );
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
                    && !explorer.menu_or_context_visible()
                    && (remote::desktop::is_dragging()
                        || (remote::desktop::is_visible()
                            && !remote::desktop::is_minimized()
                            && remote::desktop::frame_rect().contains(mx, my)));
                if remote_mouse_hit && matches!(event, InputEvent::MouseLeftClick(_, _)) {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=remote drag={}",
                        mx,
                        my,
                        remote::desktop::is_dragging()
                    );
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
                if remote::desktop::is_initialized() && !explorer.menu_or_context_visible() {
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
                            explorer.request_full_repaint();
                            need_window_redraw = true;
                        } else {
                            need_remote_redraw = true;
                        }
                    }
                }
                handle_display_request(
                    explorer,
                    &mut canvas,
                    &mut ps2,
                    back_buf_ptr,
                    &mut screen_w,
                    &mut screen_h,
                    &mut need_window_redraw,
                );
            }
        }
        // Khi dang keo cua so: bo qua quet nen (64 cua so) trong khung nay.
        let bg_dirty = if explorer.is_dragging() {
            false
        } else {
            explorer.poll_background(ps2.mouse_x, ps2.mouse_y, fs)
        };
        let menus_open = explorer.menu_or_context_visible();
        if bg_dirty || net_changed || sig_changed || sess_changed {
            let net_needs_full = net_changed
                && !menus_open
                && explorer.has_visible_windows_or_dialogs();
            if bg_dirty || net_needs_full {
                need_window_redraw = true;
            }
            // Chi co sig_changed/sess_changed (khong co su khac): cap nhat thanh trang
            // thai cua "Hỗ trợ từ xa" can than ma khong can ve lai toan man hinh (luon
            // hoat dong ngay lap tuc ngay lap tuc ngay khi cua so khac dang focus).
            if (sig_changed || sess_changed)
                && !menus_open
                && remote::desktop::is_visible()
                && !remote::desktop::is_minimized()
            {
                need_remote_redraw = true;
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
                && !explorer.menu_or_context_visible()
                && (remote::desktop::is_dragging()
                    || (remote::desktop::is_visible()
                        && !remote::desktop::is_minimized()
                        && remote::desktop::frame_rect().contains(mx, my)));
            if remote_mouse_hit && matches!(event, InputEvent::MouseLeftClick(_, _)) {
                crate::log_info!(
                    "[WM-GATE] x={} y={} g=remote drag={}",
                    mx,
                    my,
                    remote::desktop::is_dragging()
                );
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
            if remote::desktop::is_initialized() && !explorer.menu_or_context_visible() {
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
                        explorer.request_full_repaint();
                        need_window_redraw = true;
                    } else {
                        need_remote_redraw = true;
                    }
                }
            }
            handle_display_request(
                explorer,
                &mut canvas,
                &mut ps2,
                back_buf_ptr,
                &mut screen_w,
                &mut screen_h,
                &mut need_window_redraw,
            );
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

        // Render theo từng mức độ (Dirty-Rect)
        if need_window_redraw {
            let old_cur = canvas.restore_cursor_bg();
            let (dx, dy, dw, dh) = explorer.render_scene(&mut canvas, fs);
            let full_scene = (dx, dy, dw, dh) == (0, 0, screen_w, screen_h);
            let mut remote_rect: Option<(usize, usize, usize, usize)> = None;

            if remote::desktop::is_initialized() {
                remote::desktop::place_centered(screen_w, screen_h);
                let session = remote::desktop::snapshot();
                let sig_state = remote::signaling::state();
                let ui = remote::desktop::ui_snapshot();
                if ui.visible && !ui.minimized {
                    // Khi khung khong full nhung vung thay doi (hoac co overlay) giao
                    // voi khung "Hỗ trợ từ xa", ve lai panel de cua so phia duoi
                    // (vi du "May tinh" khi hover) khong ve de len tren panel.
                    let overlaps = full_scene
                        || need_remote_redraw
                        || remote::desktop::has_overlay()
                        || (dw > 0
                            && dh > 0
                            && dx < ui.frame.x + ui.frame.w
                            && dx + dw > ui.frame.x
                            && dy < ui.frame.y + ui.frame.h
                            && dy + dh > ui.frame.y);
                    if overlaps {
                        remote::desktop::render_panel(
                            &mut canvas,
                            ui.frame,
                            &session,
                            sig_state,
                            ui.chrome,
                        );
                        if !full_scene {
                            remote_rect = Some((ui.frame.x, ui.frame.y, ui.frame.w, ui.frame.h));
                        }
                    }
                }
            }
            let clock_rect = (need_clock_redraw && !full_scene)
                .then(|| explorer.render_clock_only(&mut canvas));
            let tray_rect = (need_net_tray_redraw && !full_scene)
                .then(|| explorer.render_net_tray_only(&mut canvas));
            canvas.draw_cursor(ps2.mouse_x, ps2.mouse_y);

            // Vung cua so thay doi (keo cache co the tra ve (0,0,0,0) neu khong di chuyen):
            // chi present khi co vung, tranh copy rong. KHONG giu khoa ngat khi copy
            // vung lon vao VRAM: de ngat CPU (chuot PS/2, PIT timer) hoat binh thuong
            // trong luc flush, tranh roi goi chuot va khung PIT timer khi keo cua so.
            if dw > 0 && dh > 0 {
                canvas.present_rect(dx, dy, dw, dh);
            }
            if let Some((rx, ry, rw, rh)) = remote_rect {
                canvas.present_rect(rx, ry, rw, rh);
            }
            // Dong ho / khay mang vung nho, hien thi neu can (khi cua so khong di chuyen).
            if let Some((cx, cy, cw, ch)) = clock_rect {
                canvas.present_rect(cx, cy, cw, ch);
            }
            if let Some((nx, ny, nw, nh)) = tray_rect {
                canvas.present_rect(nx, ny, nw, nh);
            }
            if !full_scene {
                if let Some((ox, oy)) = old_cur {
                    canvas.present_rect(ox, oy, CURSOR_W, CURSOR_H);
                }
                canvas.present_rect(ps2.mouse_x, ps2.mouse_y, CURSOR_W, CURSOR_H);
            }
            need_window_redraw = false;
            need_input_only_redraw = false;
            need_clock_redraw = false;
            need_net_tray_redraw = false;
            need_cursor_redraw = false;
            need_remote_redraw = false;
        } else if need_input_only_redraw {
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

        // Chẩn đoán tràn stack GUI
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
#[allow(dead_code)]
fn run_task_03b_compat_test(
    mapper: &mut x86_64::structures::paging::OffsetPageTable<'static>,
    phys_offset_virt: x86_64::VirtAddr,
) {
    use x86_64::structures::paging::{Page, PageTableFlags, Size4KiB};

    serial_println!("====================================================");
    serial_println!("[TASK 03B] Bắt đầu kiểm thử IA-32e Compatibility Mode (Ring 3 32-bit)...");

    let mut allocator = memory::FRAME_ALLOCATOR.lock();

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

    #[rustfmt::skip]
    let payload_32: [u8; 24] = [
        0xB8, 0x01, 0x00, 0x00, 0x00,
        0xBB, 0x78, 0x56, 0x34, 0x12,
        0xCD, 0x80,
        0x43,
        0xB8, 0x02, 0x00, 0x00, 0x00,
        0xCD, 0x80,
        0xF3, 0x90, 0xEB, 0xFD,
    ];

    let code_dst = (phys_offset_virt + code_frame.start_address().as_u64()).as_mut_ptr::<u8>();
    unsafe {
        core::ptr::copy_nonoverlapping(payload_32.as_ptr(), code_dst, payload_32.len());
    }

    let user_eip: u32 = 0x2000_0000;
    let user_esp: u32 = 0x3000_0FF0;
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