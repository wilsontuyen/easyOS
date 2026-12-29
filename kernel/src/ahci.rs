//! Polling AHCI. Register and memory layouts follow Intel AHCI 1.3.1 sections 3/4/10.
use crate::{
    ata,
    block::{BlockDevice, Sector},
    nvme, pci, usb_msd,
};
use alloc::vec::Vec;
use core::{
    ptr,
    sync::atomic::{fence, AtomicU32, Ordering},
};
use x86_64::{
    structures::paging::{
        Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB, Translate,
    },
    PhysAddr, VirtAddr,
};
const CMD: u64 = 0x18;
const TFD: u64 = 0x20;
const SERR: u64 = 0x30;
const CI: u64 = 0x38;
const ST: u32 = 1;
const FRE: u32 = 1 << 4;
const ERRORS: u32 = 0x7900_0000;
const TABLE: u64 = 1280;
const DATA: u64 = 1536;
const MMIO: u64 = 0xffff_c000_0000_0000;
// Each workspace fits within one physical page. CLB: 0..1024, FB: 1024..1280,
// command table: 1280..1536 (128-byte aligned), sector buffer: 1536..2048.
#[repr(C, align(4096))]
struct Workspace([u8; 4096]);
static mut WORK: [Workspace; 32] = [const { Workspace([0; 4096]) }; 32];
static mut DISKS: [Option<AhciDisk>; 4] = [None; 4];
static IO: spin::Mutex<()> = spin::Mutex::new(());
static FAILED: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, PartialEq)]
pub struct AhciDisk {
    pub port: u8,
    pub sector_count: u64,
    pub model: [u8; 40],
    pub serial: [u8; 20],
    abar: u64,
    virt: u64,
    phys: u64,
}
impl AhciDisk {
    // IDE IDs are 0..3; SATA keys must not alias them in the VFS or GUI.
    pub fn index(&self) -> u8 {
        4 + self.port
    }
    pub fn model_text(&self) -> &str {
        core::str::from_utf8(&self.model)
            .unwrap_or("SATA disk")
            .trim()
    }
    pub fn serial_text(&self) -> &str {
        core::str::from_utf8(&self.serial)
            .unwrap_or("unknown")
            .trim()
    }
    fn reg(self, offset: u64) -> u64 {
        self.abar + 0x100 + self.port as u64 * 0x80 + offset
    }
    fn read_reg(self, offset: u64) -> u32 {
        unsafe { read(self.reg(offset)) }
    }
    fn write_reg(self, offset: u64, value: u32) {
        unsafe { write(self.reg(offset), value) }
    }
    fn wait(self, offset: u64, mask: u32, value: u32, timeout_ticks: u64) -> Result<(), &'static str> {
        wait(|| self.read_reg(offset) & mask == value, timeout_ticks)
    }
    fn stop(self) -> Result<(), &'static str> {
        // Phần cứng đời mới không có ổ SATA: PxTFD đọc 0xFF (bus lơ) hoặc 0x00,
        // không có engine để dừng → bỏ qua ngay, không chờ BSY/CR/FR.
        let tfd = self.read_reg(TFD);
        if tfd == 0xFF || tfd == 0x00 {
            return Ok(());
        }
        self.write_reg(CMD, self.read_reg(CMD) & !ST);
        self.wait(CMD, 1 << 15, 0, 100)?; // CR, not ST: wait for the engine to actually stop (~1s).
        self.write_reg(CMD, self.read_reg(CMD) & !FRE);
        self.wait(CMD, 1 << 14, 0, 100) // FR must clear before changing FB (~1s).
    }
    fn execute(self, command: u8, lba: u64, data: bool, writing: bool) -> Result<(), &'static str> {
        if FAILED.load(Ordering::Relaxed) & (1 << self.port) != 0 {
            return Err("AHCI: ổ đĩa bị vô hiệu hóa sau lỗi I/O; cần khởi động lại.");
        }
        if self.read_reg(CMD) & (ST | FRE) != (ST | FRE) {
            return Err("AHCI: cổng đã dừng sau lỗi I/O; cần khởi động lại.");
        }
        if self.read_reg(CI) != 0 || self.read_reg(0x34) != 0 {
            return Err("AHCI: lệnh vẫn đang chạy.");
        }
        // Không có ổ trên cổng: PxTFD = 0xFF (bus lơ), BSY không bao giờ xóa.
        if self.read_reg(TFD) == 0xFF {
            return Err("AHCI: không có thiết bị trên cổng (floating bus).");
        }
        self.wait(TFD, 0x88, 0, 100)?; // Wait for device not busy (~1s).
        unsafe {
            ptr::write_bytes((self.virt + TABLE) as *mut u8, 0, 256);
            ptr::write_bytes(self.virt as *mut u8, 0, 32);
            let header = self.virt as *mut u32;
            let prdt_len: u32 = if data { 1 } else { 0 };
            // Intel AHCI 1.3.1 Command Header DW0:
            //   [4:0]  = FIS length (5 DWORDS for H2D)
            //   [6]    = Write (1 = host→device)
            //   [31:16]= PRDTL (số entry PRDT, KHÔNG phải số byte)
            // Bỏ prdt_len << 13 (ghi nhầm PMP bits [15:12]) và prdt_bytes << 16
            // (khai báo 512 entry, tràn workspace 4 KiB).
            ptr::write_volatile(
                header,
                5 | ((writing as u32) << 6) | (prdt_len << 16),
            );
            ptr::write_volatile(header.add(2), (self.phys + TABLE) as u32);
            ptr::write_volatile(header.add(3), ((self.phys + TABLE) >> 32) as u32);
            let fis = (self.virt + TABLE) as *mut u8;
            ptr::write_volatile(fis, 0x27);
            ptr::write_volatile(fis.add(1), 0x80);
            ptr::write_volatile(fis.add(2), command);
            if command != 0xec {
                ptr::write_volatile(fis.add(7), 0x40);
                for (i, offset) in [4, 5, 6, 8, 9, 10].into_iter().enumerate() {
                    ptr::write_volatile(fis.add(offset), (lba >> (i * 8)) as u8);
                }
                if data {
                    ptr::write_volatile(fis.add(12), 1);
                }
            }
            if data {
                let prdt = fis.add(128) as *mut u32;
                ptr::write_volatile(prdt, (self.phys + DATA) as u32);
                ptr::write_volatile(prdt.add(1), ((self.phys + DATA) >> 32) as u32);
                ptr::write_volatile(prdt.add(3), 511); // DBC = bytes - 1.
            }
        }
        self.write_reg(SERR, u32::MAX);
        self.write_reg(0x10, u32::MAX);
        fence(Ordering::SeqCst);
        self.write_reg(CI, 1);
        // Timer PIT = 100 Hz → 1 tick = 10 ms. FLUSH CACHE EXT (0xEA) flush write
        // cache của ổ về đĩa, có thể mất hàng giây; các lệnh đọc/ghi/identify
        // chỉ cần vài giây. Timeout cũ (1 giây) bị FLUSH chạm ngưỡng gây lỗi #58.
        let cmd_timeout_ticks = match command {
            0xea => 3000, // ~30 giây cho FLUSH CACHE EXT
            _ => 1000,    // ~10 giây cho đọc/ghi/identify
        };
        let result = wait(
            || self.read_reg(CI) & 1 == 0 || self.read_reg(0x10) & ERRORS != 0,
            cmd_timeout_ticks,
        );
        fence(Ordering::SeqCst);
        // Errors must be checked even if CI cleared in the same completion.
        let is = self.read_reg(0x10);
        let tfd = self.read_reg(TFD);
        let serr = self.read_reg(0x30);
        if result.is_err() || is & ERRORS != 0 || tfd & 0x21 != 0 {
            FAILED.fetch_or(1 << self.port, Ordering::Relaxed);
            let is_timeout = result.is_err();
            let reason = if is_timeout {
                "lệnh hết thời gian chờ"
            } else {
                "lỗi thanh ghi AHCI (IS/TFD)"
            };
            // Ghi vào Nhật ký hệ thống (RAM), KHÔNG xuất serial. Lock thứ tự IO→LOGGER
            // là an toàn vì LOGGER không bao giờ nhờ IO; push_entry chỉ dùng RTC + ring buffer.
            crate::log_error!(
                "[AHCI] I/O error port={} cmd={:#x} lba={} reason={} SERR={:#x} IS={:#x} TFD={:#x}",
                self.port,
                command,
                lba,
                reason,
                serr,
                is,
                tfd
            );
            let err = if is_timeout {
                "AHCI: lệnh hết thời gian chờ; cần khởi động lại."
            } else {
                "AHCI: lỗi thanh ghi AHCI; cần khởi động lại."
            };
            let _ = self.stop();
            return Err(err);
        }
        if data && unsafe { ptr::read_volatile((self.virt + 4) as *const u32) } != 512 {
            FAILED.fetch_or(1 << self.port, Ordering::Relaxed);
            let _ = self.stop();
            return Err("AHCI: truyền sector chưa hoàn tất; cần khởi động lại.");
        }
        Ok(())
    }
    fn identify(mut self) -> Result<Self, &'static str> {
        self.execute(0xec, 0, true, false)?;
        let mut bytes = [0u8; 512];
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = unsafe { ptr::read_volatile((self.virt + DATA + i as u64) as *const u8) };
        }
        let id = crate::ahci_identify::decode(&bytes)?;
        self.sector_count = id.sectors;
        self.model = id.model;
        self.serial = id.serial;
        Ok(self)
    }
}
impl BlockDevice for AhciDisk {
    fn sectors(&self) -> u64 {
        self.sector_count
    }
    fn read(&mut self, lba: u64, b: &mut Sector) -> Result<(), &'static str> {
        if lba >= self.sector_count {
            return Err("AHCI: LBA vượt giới hạn ổ đĩa.");
        }
        let _guard = IO.try_lock().ok_or("AHCI: disk in use.")?;
        self.execute(0x25, lba, true, false)?;
        for (i, byte) in b.iter_mut().enumerate() {
            *byte = unsafe { ptr::read_volatile((self.virt + DATA + i as u64) as *const u8) };
        }
        Ok(())
    }
    fn write(&mut self, lba: u64, b: &Sector) -> Result<(), &'static str> {
        if lba >= self.sector_count {
            return Err("AHCI: LBA vượt giới hạn ổ đĩa.");
        }
        let _guard = IO.try_lock().ok_or("AHCI: disk in use.")?;
        if FAILED.load(Ordering::Relaxed) & (1 << self.port) != 0 {
            return Err("AHCI: ổ đĩa bị vô hiệu hóa sau lỗi I/O.");
        }
        if self.read_reg(CI) != 0 || self.read_reg(0x34) != 0 {
            return Err("AHCI: ổ đĩa đang bận.");
        }
        for (i, byte) in b.iter().enumerate() {
            unsafe {
                ptr::write_volatile((self.virt + DATA + i as u64) as *mut u8, *byte);
            }
        }
        self.execute(0x35, lba, true, true)
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        let _guard = IO.try_lock().ok_or("AHCI: disk in use.")?;
        self.execute(0xea, 0, false, false)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum DiskSource {
    Ata(ata::Disk),
    Ahci(AhciDisk),
    Usb(usb_msd::UsbMsdDisk),
    Nvme(nvme::NvmeDisk),
}
impl From<ata::Disk> for DiskSource {
    fn from(disk: ata::Disk) -> Self {
        Self::Ata(disk)
    }
}
impl DiskSource {
    pub fn index(&self) -> u8 {
        match self {
            Self::Ata(d) => d.index,
            Self::Ahci(d) => d.index(),
            Self::Usb(d) => 0x80u8.saturating_add(d.hw_slot()), // USB disks: index rieng, khong trung ATA/AHCI
            Self::Nvme(d) => d.index(), // NVMe: 0x40..0x7F (khong trung ATA 0..3, AHCI 4..35, USB 0x80..)
        }
    }
    pub fn model_text(&self) -> &str {
        match self {
            Self::Ata(d) => d.model_text(),
            Self::Ahci(d) => d.model_text(),
            Self::Usb(_) => "USB Mass Storage",
            Self::Nvme(d) => d.model_text(),
        }
    }
    pub fn serial_text(&self) -> &str {
        match self {
            Self::Ata(d) => d.serial_text(),
            Self::Ahci(d) => d.serial_text(),
            Self::Usb(_) => "",
            Self::Nvme(d) => d.serial_text(),
        }
    }
}
impl BlockDevice for DiskSource {
    fn sectors(&self) -> u64 {
        match self {
            Self::Ata(d) => d.sectors(),
            Self::Ahci(d) => d.sectors(),
            Self::Usb(d) => d.sectors(),
            Self::Nvme(d) => d.sectors(),
        }
    }
    fn read(&mut self, lba: u64, b: &mut Sector) -> Result<(), &'static str> {
        match self {
            Self::Ata(d) => d.read(lba, b),
            Self::Ahci(d) => d.read(lba, b),
            Self::Usb(d) => d.read(lba, b),
            Self::Nvme(d) => d.read(lba, b),
        }
    }
    fn write(&mut self, lba: u64, b: &Sector) -> Result<(), &'static str> {
        match self {
            Self::Ata(d) => d.write(lba, b),
            Self::Ahci(d) => d.write(lba, b),
            Self::Usb(d) => d.write(lba, b),
            Self::Nvme(d) => d.write(lba, b),
        }
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        match self {
            Self::Ata(d) => d.flush(),
            Self::Ahci(d) => d.flush(),
            Self::Usb(d) => d.flush(),
            Self::Nvme(d) => d.flush(),
        }
    }
}
unsafe fn read(addr: u64) -> u32 {
    ptr::read_volatile(addr as *const u32)
}
unsafe fn write(addr: u64, value: u32) {
    ptr::write_volatile(addr as *mut u32, value);
}
/// Chờ điều kiện phần cứng AHCI. `timeout_ticks` là số tick PIT (1 tick = 10 ms,
/// 100 Hz, xem `crate::timer::TIMER_FREQUENCY_HZ`). Trả về `Err(...)` nếu quá hạn.
/// Vòng lặp có giới hạn an toàn để không treo vĩnh viễn nếu `ticks()` không tiến
/// về phía trước (ví dụ trước khi bật ngắt timer).
fn wait(mut ready: impl FnMut() -> bool, timeout_ticks: u64) -> Result<(), &'static str> {
    let start = crate::timer::ticks();
    for _ in 0..100_000_000 {
        if ready() {
            return Ok(());
        }
        if crate::timer::ticks().wrapping_sub(start) >= timeout_ticks {
            break;
        }
        core::hint::spin_loop();
    }
    Err("AHCI: hardware timeout.")
}
pub fn ahci_disks() -> [Option<AhciDisk>; 4] {
    unsafe { DISKS }
}
/// Trả về toàn bộ ổ vật lý (ATA + AHCI + NVMe) không giới hạn 4 đĩa:
/// gom `ata::scan()`, `ahci_disks()` và `nvme::nvme_disks()` vào một `Vec`.
pub fn scan_disks() -> Vec<DiskSource> {
    ata::scan()
        .into_iter()
        .flatten()
        .map(DiskSource::Ata)
        .chain(ahci_disks().into_iter().flatten().map(DiskSource::Ahci))
        .chain(nvme::nvme_disks().into_iter().map(DiskSource::Nvme))
        .collect()
}
pub fn init(mapper: &mut OffsetPageTable<'static>) {
    if let Err(e) = init_controller(mapper) {
        crate::log_error!("[AHCI] init failed: {}", e);
    }
}
fn init_controller(mapper: &mut OffsetPageTable<'static>) -> Result<(), &'static str> {
    let Some(device) = find_controller() else {
        return Ok(());
    };
    // BAR5 is a 32-bit memory BAR. PCI offset 0x28 is NOT its high dword.
    let bar = device.read(0x24);
    if bar & 7 != 0 || bar & !15 == 0 {
        return Err("AHCI: BAR5 không hợp lệ.");
    }
    let phys = (bar & !15) as u64;
    let start = phys & !4095;
    let end = (phys + 0x1100 + 4095) & !4095; // include port 31, plus any BAR page offset
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::WRITE_THROUGH
        | PageTableFlags::NO_EXECUTE;
    {
        let mut frames = crate::memory::FRAME_ALLOCATOR.lock();
        for offset in (0..end - start).step_by(4096) {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(MMIO + offset));
            let frame = PhysFrame::containing_address(PhysAddr::new(start + offset));
            unsafe {
                mapper
                    .map_to(page, frame, flags, &mut *frames)
                    .map_err(|_| "AHCI: MMIO mapping failed.")?
                    .flush();
            }
        }
    }
    device.command((device.read(4) as u16 | 0x402) & !4);
    let abar = MMIO + phys - start;
    unsafe {
        if read(abar + 0x24) & 1 != 0 {
            write(abar + 0x28, (read(abar + 0x28) & !8) | 2);
            wait(|| read(abar + 0x28) & 0x11 == 0, 100)?; // BIOS ownership + BIOS busy (~1s).
        }
        write(abar + 4, (read(abar + 4) | 1 << 31) & !2); // GHC.AE, interrupts off
    }
    let cap = unsafe { read(abar) };
    let ports = unsafe { read(abar + 0x0c) };
    crate::log_info!("[AHCI] ABAR={:#x} CAP={:#x} PI={:#x}", phys, cap, ports);
    let mut found = 0;
    for port in 0..32u8 {
        if ports & (1 << port) == 0 {
            continue;
        }
        let virt = unsafe {
            ptr::addr_of_mut!(WORK)
                .cast::<Workspace>()
                .add(port as usize)
        } as u64;
        let dma_phys = mapper
            .translate_addr(VirtAddr::new(virt))
            .ok_or("AHCI: DMA memory unmapped.")?
            .as_u64();
        if dma_phys & 4095 != 0 || (cap & (1 << 31) == 0 && dma_phys + 4095 > u32::MAX as u64) {
            return Err("AHCI: địa chỉ DMA không được hỗ trợ.");
        }
        // Bỏ qua cổng không có thiết bị hiện diện (PxSSTS.DET != 3 hoặc IPM != 1)
        // trước khi gọi stop() / execute() tránh chờ BSY trên bus lơ.
        let port_base = abar + 0x100 + port as u64 * 0x80;
        let ssts = unsafe { read(port_base + 0x28) };
        let det = ssts & 0xf;
        let ipm = (ssts >> 8) & 0xf;
        if det != 3 || ipm != 1 {
            crate::log_info!(
                "[AHCI] port={} skipped (no device, PxSSTS={:#x})",
                port,
                ssts
            );
            continue;
        }

        let disk = AhciDisk {
            port,
            sector_count: 0,
            model: [0; 40],
            serial: [0; 20],
            abar,
            virt,
            phys: dma_phys,
        };
        disk.stop()?;
        disk.write_reg(0x14, 0); // PxIE: polling only
        unsafe {
            ptr::write_bytes(virt as *mut u8, 0, 4096);
        }
        disk.write_reg(0, dma_phys as u32);
        disk.write_reg(4, (dma_phys >> 32) as u32);
        disk.write_reg(8, (dma_phys + 1024) as u32);
        disk.write_reg(12, ((dma_phys + 1024) >> 32) as u32);
        disk.write_reg(SERR, u32::MAX);
        disk.write_reg(0x10, u32::MAX);
        let mut cmd = disk.read_reg(CMD) | FRE | (1 << 1); // receive FIS + spin up
        if cmd & (1 << 20) != 0 {
            cmd |= 1 << 2;
        } // power on for cold presence detection
        disk.write_reg(CMD, (cmd & !(15 << 28)) | (1 << 28)); // active interface
        if disk.read_reg(0x28) & 15 == 0 {
            continue;
        }
        if disk.wait(0x28, 0xf0f, 0x103, 100).is_err() {
            continue;
        }
        device.command(device.read(4) as u16 | 0x406);
        fence(Ordering::SeqCst);
        disk.write_reg(CMD, disk.read_reg(CMD) | ST);
        if disk.wait(TFD, 0x88, 0, 100).is_err() {
            let _ = disk.stop();
            continue;
        }
        if disk.read_reg(0x24) != 0x0000_0101 {
            crate::log_warn!(
                "[AHCI] port={} skipped non-ATA signature={:#x}",
                port,
                disk.read_reg(0x24)
            );
            let _ = disk.stop();
            continue;
        }
        match disk.identify() {
            Ok(disk) if found < 4 => {
                crate::log_info!(
                    "[AHCI] disk={} port={} model={} sectors={} sector_size=512",
                    disk.index(),
                    port,
                    disk.model_text(),
                    disk.sector_count
                );
                unsafe {
                    DISKS[found] = Some(disk);
                }
                found += 1;
            }
            Ok(_) => {
                let _ = disk.stop();
            }
            Err(e) => {
                crate::log_warn!("[AHCI] port={} rejected: {}", port, e);
                let _ = disk.stop();
            }
        }
    }
    unsafe {
        write(abar + 8, u32::MAX);
    }
    crate::log_info!("[AHCI] {} SATA disk(s) detected", found);
    Ok(())
}
fn find_controller() -> Option<pci::Device> {
    for bus in 0..=255 {
        for slot in 0..32 {
            let first = pci::Device {
                bus,
                slot,
                function: 0,
            };
            if first.read(0) as u16 == 0xffff {
                continue;
            }
            let functions = if first.read(12) & 0x0080_0000 != 0 {
                8
            } else {
                1
            };
            for function in 0..functions {
                let device = pci::Device {
                    bus,
                    slot,
                    function,
                };
                if device.read(8) >> 8 == 0x010601 {
                    return Some(device);
                }
            }
        }
    }
    None
}
