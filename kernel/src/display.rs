//! Bochs DISPI modes on QEMU standard VGA and VirtualBox VBoxVGA.
//! Extends the bootloader's supervisor framebuffer mapping inside the VGA BAR.
use crate::block::{BlockDevice, Sector};
use crate::canvas::GuiCanvas;
use crate::install_disk::{crc32, FatLayout};
use crate::partitions::Partition;
use bootloader_api::info::{FrameBufferInfo, PixelFormat};
use core::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use spin::Mutex;
use x86_64::instructions::port::Port;
use x86_64::structures::paging::{Mapper, Page, PageTableFlags, PhysFrame, Size4KiB, Translate};
use x86_64::{PhysAddr, VirtAddr};

static MAPPED_LEN: AtomicUsize = AtomicUsize::new(0);
static PENDING_MODE: AtomicU32 = AtomicU32::new(0);
static BOOT_FB: Mutex<Option<FrameBufferInfo>> = Mutex::new(None);

const CFG_MAGIC: &[u8; 8] = b"EASYCFG1";
const CFG_BASE_OFFSET: u64 = 8; // Reserved sectors 8..10 inside Easy OS FAT32 volumes

pub fn encode_config(b: &mut Sector, seq: u64, width: u16, height: u16) {
    b.fill(0);
    b[..8].copy_from_slice(CFG_MAGIC);
    b[8] = 1;
    b[16..24].copy_from_slice(&seq.to_le_bytes());
    b[24..26].copy_from_slice(&width.to_le_bytes());
    b[26..28].copy_from_slice(&height.to_le_bytes());
    let crc = crc32(&b[..508]);
    b[508..512].copy_from_slice(&crc.to_le_bytes());
}

pub fn decode_config(b: &Sector) -> Option<(u64, usize, usize)> {
    if &b[..8] != CFG_MAGIC || b[8] != 1 {
        return None;
    }
    let crc = u32::from_le_bytes(b[508..512].try_into().ok()?);
    if crc32(&b[..508]) != crc {
        return None;
    }
    let seq = u64::from_le_bytes(b[16..24].try_into().ok()?);
    let w = u16::from_le_bytes([b[24], b[25]]) as usize;
    let h = u16::from_le_bytes([b[26], b[27]]) as usize;
    if !(640..=1920).contains(&w) || !(480..=1200).contains(&h) || w % 8 != 0 {
        return None;
    }
    Some((seq, w, h))
}

fn eligible_easyos_volume(d: &mut impl BlockDevice, p: Partition, buf: &mut Sector) -> bool {
    if !matches!(p.kind, 0x0b | 0x0c) {
        return false;
    }
    let Ok(layout) = FatLayout::new(p.start, p.sectors) else {
        return false;
    };
    if d.read(p.start as u64, buf).is_err() {
        return false;
    }
    let Ok(label) = buf[71..82].try_into() else {
        return false;
    };
    let id = u32::from_le_bytes([buf[67], buf[68], buf[69], buf[70]]);
    if *buf != layout.boot(&label, id) {
        return false;
    }
    for slot in 0..2u64 {
        if d.read(p.start as u64 + CFG_BASE_OFFSET + slot, buf).is_err() {
            return false;
        }
        if buf.iter().any(|&c| c != 0) && (&buf[..8] != CFG_MAGIC || buf[8] != 1) {
            return false;
        }
    }
    true
}

/// Read-only scan across IDE/SATA Easy OS FAT32 volumes for the newest saved screen resolution.
pub fn load_saved_mode() -> Option<(usize, usize)> {
    let mut best: Option<(u64, usize, usize)> = None;
    let mut buf = [0u8; 512];
    for mut disk in crate::ahci::scan_disks().into_iter().flatten() {
        let _ = crate::partitions::visit(&mut disk, |d, p| {
            if eligible_easyos_volume(d, p, &mut buf) {
                for slot in 0..2u64 {
                    if d.read(p.start as u64 + CFG_BASE_OFFSET + slot, &mut buf).is_ok() {
                        if let Some((seq, w, h)) = decode_config(&buf) {
                            if best.is_none_or(|(old_seq, _, _)| seq > old_seq) {
                                best = Some((seq, w, h));
                            }
                        }
                    }
                }
            }
            Ok(())
        });
    }
    best.map(|(_, w, h)| (w, h))
}

/// Persist the chosen screen resolution into alternating CRC-protected reserved sectors
/// on the first eligible Easy OS FAT32 volume.
pub fn save_mode(width: usize, height: usize) -> bool {
    if !(640..=1920).contains(&width) || !(480..=1200).contains(&height) || width % 8 != 0 {
        return false;
    }
    PENDING_MODE.store(((width as u32) << 16) | (height as u32), Ordering::Release);
    write_mode_to_disk(width as u16, height as u16)
}

pub fn flush_pending_mode() {
    let packed = PENDING_MODE.load(Ordering::Acquire);
    if packed == 0 {
        return;
    }
    let w = (packed >> 16) as u16;
    let h = (packed & 0xffff) as u16;
    let _ = write_mode_to_disk(w, h);
}

fn write_mode_to_disk(width: u16, height: u16) -> bool {
    let mut buf = [0u8; 512];
    let mut max_seq = 0u64;
    let mut target: Option<(crate::ahci::DiskSource, Partition, u64)> = None;

    for mut disk in crate::ahci::scan_disks().into_iter().flatten() {
        let _ = crate::partitions::visit(&mut disk, |d, p| {
            if eligible_easyos_volume(d, p, &mut buf) {
                let mut slot_seqs = [None, None];
                for slot in 0..2usize {
                    if d.read(p.start as u64 + CFG_BASE_OFFSET + slot as u64, &mut buf).is_ok() {
                        if let Some((seq, _, _)) = decode_config(&buf) {
                            slot_seqs[slot] = Some(seq);
                            if seq > max_seq {
                                max_seq = seq;
                            }
                        }
                    }
                }
                if target.is_none() {
                    let write_slot = match (slot_seqs[0], slot_seqs[1]) {
                        (None, _) => 0,
                        (_, None) => 1,
                        (Some(s0), Some(s1)) => if s0 <= s1 { 0 } else { 1 },
                    };
                    target = Some((*d, p, write_slot));
                }
            }
            Ok(())
        });
    }

    let Some((mut disk, part, slot)) = target else {
        return false;
    };
    let next_seq = max_seq.saturating_add(1);
    encode_config(&mut buf, next_seq, width, height);
    if disk
        .write(part.start as u64 + CFG_BASE_OFFSET + slot, &buf)
        .is_ok()
        && disk.flush().is_ok()
    {
        PENDING_MODE.store(0, Ordering::Release);
        crate::serial_println!(
            "[DISPLAY] saved mode {}x{} seq={} disk {} LBA {}",
            width,
            height,
            next_seq,
            disk.index(),
            part.start as u64 + CFG_BASE_OFFSET + slot
        );
        true
    } else {
        false
    }
}

/// Called before process page tables are cloned, using the existing kernel mapper.
pub fn init(
    boot: &mut bootloader_api::BootInfo,
    mapper: &mut x86_64::structures::paging::OffsetPageTable<'_>,
) {
    let Some(fb) = boot.framebuffer.as_mut() else {
        return;
    };
    *BOOT_FB.lock() = Some(fb.info());
    if !available() {
        crate::serial_println!(
            "[DISPLAY] native VBE/GOP framebuffer={}x{} stride={} bpp={} byte_len={}",
            fb.info().width,
            fb.info().height,
            fb.info().stride,
            fb.info().bytes_per_pixel,
            fb.info().byte_len
        );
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
    if width % 8 != 0 {
        return Err("Chiều rộng phải chia hết cho 8.");
    }
    if !available() {
        // Real PC GPU (Intel/AMD/NVIDIA VBE/GOP without Bochs DISPI ports):
        // allow switching to any preset viewport fitting inside the native boot framebuffer
        // (supports both 24bpp and 32bpp VBE/GOP modes as well as hardware stride padding).
        let Some(boot_fb) = *BOOT_FB.lock() else {
            return Err("Card màn hình chưa hỗ trợ đổi độ phân giải.");
        };
        if width > boot_fb.width || height > boot_fb.height {
            return Err("Chế độ này lớn hơn khung hình VBE gốc của máy thật.");
        }
        let hw_len = canvas
            .vram
            .len()
            .min(canvas.back_buf.len())
            .min(boot_fb.byte_len);
        let needed = height
            .saturating_sub(1)
            .saturating_mul(boot_fb.stride)
            .saturating_add(width)
            .saturating_mul(boot_fb.bytes_per_pixel);
        if needed > hw_len {
            return Err("Chế độ này vượt khả năng framebuffer đã ánh xạ.");
        }
        canvas.saved_pos = None;
        canvas.back_buf[..hw_len].fill(0);
        canvas.vram[..hw_len].fill(0);
        canvas.info = boot_fb;
        canvas.info.width = width;
        canvas.info.height = height;
        canvas.active_len = hw_len;
        return Ok(());
    }
    let len = width
        .checked_mul(height)
        .and_then(|v| v.checked_mul(4))
        .ok_or("Độ phân giải vượt giới hạn bộ đệm.")?;
    if len > canvas.vram.len() || len > canvas.back_buf.len() {
        crate::serial_println!("[DISPLAY] capacity rejected {}x{} needed={} mapped={} buffer={}",
            width,height,len,canvas.vram.len(),canvas.back_buf.len());
        return Err("Chế độ này vượt khả năng framebuffer đã ánh xạ.");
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
            return Err("Card màn hình từ chối độ phân giải đã chọn.");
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
