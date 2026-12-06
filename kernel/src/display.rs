//! Bochs DISPI modes on QEMU standard VGA and VirtualBox VBoxVGA.
//! Extends the bootloader's supervisor framebuffer mapping inside the VGA BAR.
use crate::canvas::GuiCanvas;
use bootloader_api::info::PixelFormat;
use core::sync::atomic::{AtomicUsize, Ordering};
use x86_64::instructions::port::Port;
use x86_64::structures::paging::{Mapper, Page, PageTableFlags, PhysFrame, Size4KiB, Translate};
use x86_64::{PhysAddr, VirtAddr};

static MAPPED_LEN: AtomicUsize = AtomicUsize::new(0);

/// Called before process page tables are cloned, using the existing kernel mapper.
pub fn init(
    boot: &mut bootloader_api::BootInfo,
    mapper: &mut x86_64::structures::paging::OffsetPageTable<'_>,
) {
    let Some(fb) = boot.framebuffer.as_mut() else {
        return;
    };
    if !available() {
        return;
    }
    let Some(device) =
        crate::pci::find(0x1234, 0x1111).or_else(|| crate::pci::find(0x80ee, 0xbeef))
    else {
        return;
    };
    let bar = device.read(0x10);
    if bar & 1 != 0 || bar & 6 != 0 {
        return;
    } // Current supported devices have a 32-bit memory BAR.
    let physical = (bar & !15) as u64;
    let virtual_start = VirtAddr::from_ptr(fb.buffer());
    if mapper.translate_addr(virtual_start) != Some(PhysAddr::new(physical)) {
        return;
    }
    // QEMU register 0xA is VIDEO_MEMORY_64K. On VBoxVGA that same 16-bit
    // register reports the monitor count (usually 1), NOT video memory.
    let is_vbox = device.read(0) == 0xbeef_80ee;
    let video_bytes = if is_vbox { vbox_video_bytes() } else { read(10) as usize * 65536 };
    let len = video_bytes.min(crate::canvas::MAX_BUFFER_SIZE);
    crate::serial_println!("[DISPLAY] adapter={} id={:04X} vram={} boot={}x{} mapped={}",
        if is_vbox {"VBoxVGA"} else {"QEMU VGA"}, read(0), video_bytes,
        fb.info().width, fb.info().height, fb.info().byte_len);
    if len <= fb.buffer().len() { return; }
    let first = Page::<Size4KiB>::containing_address(virtual_start);
    let last = Page::containing_address(virtual_start + len as u64 - 1);
    let mut allocator = crate::memory::FRAME_ALLOCATOR.lock();
    for page in Page::range_inclusive(first, last) {
        let offset = page.start_address().as_u64() - first.start_address().as_u64();
        let addr = PhysAddr::new(physical + offset);
        if let Some(mapped) = mapper.translate_addr(page.start_address()) {
            if mapped != addr {
                return;
            }
        } else {
            let flags =
                PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
            match unsafe {
                mapper.map_to(
                    page,
                    PhysFrame::containing_address(addr),
                    flags,
                    &mut *allocator,
                )
            } {
                Ok(flush) => flush.flush(),
                Err(_) => return,
            }
        }
    }
    MAPPED_LEN.store(len, Ordering::Release);
    crate::serial_println!(
        "[DISPLAY] framebuffer mapped bytes={} id={:x}",
        len,
        read(0)
    );
}

pub fn mapped_len(original: usize) -> usize {
    original.max(MAPPED_LEN.load(Ordering::Acquire))
}

fn read(index: u16) -> u16 {
    unsafe {
        Port::<u16>::new(0x1ce).write(index);
        Port::<u16>::new(0x1cf).read()
    }
}
fn write(index: u16, value: u16) {
    unsafe {
        Port::<u16>::new(0x1ce).write(index);
        Port::<u16>::new(0x1cf).write(value);
    }
}
fn available() -> bool {
    (crate::pci::find(0x1234, 0x1111).is_some() || crate::pci::find(0x80ee, 0xbeef).is_some())
        && matches!(read(0), 0xb0c0..=0xb0c5 | 0xbe00..=0xbe03)
}

/// VBox's 32-bit read returns bytes (legacy interface); CFG returns a selected
/// configuration value instead. Restore both selectors after querying VRAM.
fn vbox_video_bytes() -> usize {
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        if read(0) == 0xbe03 {
            let selection = read(12);
            write(12, 1); // VBE_DISPI_CFG_ID_VRAM_SIZE
            Port::<u16>::new(0x1ce).write(12);
            let bytes = Port::<u32>::new(0x1cf).read() as usize;
            write(12, selection);
            bytes
        } else {
            Port::<u32>::new(0x1cf).read() as usize
        }
    })
}

pub fn set_mode(canvas: &mut GuiCanvas, width: usize, height: usize) -> Result<(), &'static str> {
    let len = width
        .checked_mul(height)
        .and_then(|v| v.checked_mul(4))
        .ok_or("Do phan giai vuot gioi han bo dem.")?;
    if len > canvas.vram.len() || len > canvas.back_buf.len() || width % 8 != 0 {
        crate::serial_println!("[DISPLAY] capacity rejected {}x{} needed={} mapped={} buffer={}",
            width,height,len,canvas.vram.len(),canvas.back_buf.len());
        return Err("Che do nay vuot kha nang framebuffer da anh xa.");
    }
    if !available() {
        return Err("Card man hinh chua ho tro doi do phan giai.");
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let old = [
            read(1),
            read(2),
            read(3),
            read(4),
            read(6),
            read(8),
            read(9),
        ];
        write(4, 0);
        write(1, width as u16);
        write(2, height as u16);
        write(3, 32);
        write(6, width as u16);
        write(8, 0);
        write(9, 0);
        write(4, 0x41); // ENABLED | LFB_ENABLED
        if read(1) != width as u16
            || read(2) != height as u16
            || read(3) != 32
            || read(6) != width as u16
            || read(4) & 1 == 0
        {
            write(4, 0);
            for (index, value) in [1, 2, 3, 6, 8, 9]
                .into_iter()
                .zip([old[0], old[1], old[2], old[4], old[5], old[6]])
            {
                write(index, value);
            }
            write(4, old[3]);
            return Err("Card man hinh tu choi do phan giai da chon.");
        }
        canvas.saved_pos = None;
        canvas.info.width = width;
        canvas.info.height = height;
        canvas.info.stride = width;
        canvas.info.bytes_per_pixel = 4;
        canvas.info.pixel_format = PixelFormat::Bgr;
        canvas.info.byte_len = len;
        canvas.active_len = len;
        Ok(())
    })
}
