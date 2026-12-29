//! Thám sát Mạng (Network Prober) — module kiểm thử phần cứng mạng độc lập.
//! `#![no_std]`, không dùng `alloc`. Mọi buffer lớn nằm trong `static` (`spin::Mutex`),
//! KHÔNG được đặt lên stack (tránh tràn stack 16 KiB của GUI/syscall).
//! Ghi log độc lập ra `net_probe_test.log`, KHÔNG ghi lẫn vào Nhật ký hệ thống.

#![allow(dead_code)]

use core::fmt::Write;
use core::ptr::{read_volatile, write_bytes, write_volatile};
use spin::Mutex;
use x86_64::{
    instructions::interrupts::without_interrupts,
    structures::paging::{
        FrameAllocator, Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB,
        Translate,
    },
    PhysAddr, VirtAddr,
};

use crate::{
    memory::{init_offset_page_table, PHYS_MEMORY_OFFSET},
    net::{
        device::delay_ms,
        wifi::{
            bundled_fw::{lookup_bundled_firmware, lookup_bundled_pnvm},
            firmware::IntelSiliconFamily,
            iwl_tlv::{parse_iwl_ucode, ParsedIwlFirmware},
            iwlwifi_gen3::{
                CSR_CTXT_INFO_ADDR, CSR_CTXT_INFO_ADDR_HIGH,
                CSR_CTXT_INFO_BOOT_CTRL,
                CSR_INT, CSR_INT_BIT_ALIVE, CSR_INT_BIT_HW_ERR, CSR_INT_BIT_SW_ERR, CSR_INT_MASK,
                CSR_IML_DATA_ADDR, CSR_IML_SIZE_ADDR,
                CSR_MAC_SHADOW_REG_CTRL,
                LMAC1_CURRENT_PC, MVM_CMD_ALIVE, RFH_Q0_FRBDCB_WIDX_TRG,
                CSR_FH_INT_STATUS, UREG_CHICK, UREG_CHICK_MSI_ENABLE, UREG_CHICK_MSIX_ENABLE,
                UREG_UCODE_LOAD_STATUS, RFH_RX_BUF_COUNT, UMAC_CURRENT_PC, IWL_ALIVE_STATUS_OK,
            },
        },
    },
    pci, usb_net,
};
use crate::usb_net::UsbNicOps;

/// Địa chỉ ảo cố định dùng để ánh xạ tạm trang MMIO vật lý khi đọc thanh ghi phần cứng LAN.
/// Mỗi lần đọc, ta unmap (nếu có) rồi map trang chứa `(bar_phys + offset)` vào địa chỉ này.
const PROBE_MMIO_VIRT: u64 = 0xffff_c002_0F00_0000;

/// Cờ mapping cho trang MMIO tạm: có mặt,Writable, không cache, write-through, không thực thi.
const PROBE_MMIO_FLAGS_BITS: u64 =
    PageTableFlags::PRESENT.bits() | PageTableFlags::WRITABLE.bits() | PageTableFlags::NO_CACHE.bits() | PageTableFlags::WRITE_THROUGH.bits() | PageTableFlags::NO_EXECUTE.bits();

// ============================================================================
// Bộ đệm log độc lập (~64 KiB, static, không dùng alloc)
// ============================================================================

const PROBE_LOG_SIZE: usize = 64 * 1024;

struct ProbeLogBuf {
    data: [u8; PROBE_LOG_SIZE],
    len: usize,
}

static PROBE_LOG: Mutex<ProbeLogBuf> = Mutex::new(ProbeLogBuf {
    data: [0; PROBE_LOG_SIZE],
    len: 0,
});

/// Snapshot static (không alloc) để probe_log_snapshot có thể trả về &'static [u8].
static mut PROBE_SNAPSHOT: [u8; PROBE_LOG_SIZE] = [0; PROBE_LOG_SIZE];
static mut PROBE_SNAPSHOT_LEN: usize = 0;

/// `ParsedIwlFirmware` được phân tích 1 lần và lưu trong static (không để trên stack 16 KiB).
static PARSED_FW: Mutex<Option<ParsedIwlFirmware>> = Mutex::new(None);

/// Buffer văn bản tĩnh nhỏ để format chuỗi (không dùng `format!` cần alloc).
struct FmtBuf([u8; 128], usize);
impl FmtBuf {
    fn new() -> Self { Self([0; 128], 0) }
    fn text(&self) -> &str { core::str::from_utf8(&self.0[..self.1]).unwrap_or("") }
}
impl core::fmt::Write for FmtBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.0.len().saturating_sub(self.1));
        self.0[self.1..self.1 + n].copy_from_slice(s.as_bytes());
        self.1 += n;
        Ok(())
    }
}

/// Xóa toàn bộ nội dung bộ đệm log probe.
pub fn probe_log_clear() {
    let mut log = PROBE_LOG.lock();
    log.len = 0;
    unsafe {
        write_bytes(log.data.as_mut_ptr(), 0, log.data.len());
    }
}

/// Thêm một chuỗi vào bộ đệm log (bị cắt nếu buffer đầy).
/// Khi dữ liệu bị cắt, ghi dấu `[TRUNCATED]` vào cuối buffer để biết log bị cắt.
fn probe_log_append_str_inner(log: &mut ProbeLogBuf, s: &str) {
    let bytes = s.as_bytes();
    let space = log.data.len().saturating_sub(log.len);
    let n = bytes.len().min(space);
    if n > 0 {
        log.data[log.len..log.len + n].copy_from_slice(&bytes[..n]);
        log.len += n;
    }
    // Đánh dấu truncation nếu có dữ liệu bị cắt.
    if bytes.len() > n {
        let mark = b"[TRUNCATED]";
        let m = mark.len().min(log.data.len());
        let start = log.data.len().saturating_sub(m);
        log.data[start..start + m].copy_from_slice(&mark[..m]);
    }
}

/// Thêm một chuỗi định dạng vào bộ đệm log (không dùng `alloc`).
pub fn probe_log_fmt(args: core::fmt::Arguments) {
    let mut log = PROBE_LOG.lock();
    let _ = write!(&mut ProbeLogWriter(&mut log), "{}", args);
}

struct ProbeLogWriter<'a>(&'a mut ProbeLogBuf);

impl Write for ProbeLogWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        probe_log_append_str_inner(self.0, s);
        Ok(())
    }
}

/// Trả về nội dung log hiện tại (dùng để hiển thị GUI và xuất file).
/// Sao chép vào static snapshot để tránh trả về tham chiếu đến MutexGuard cục bộ.
pub fn probe_log_snapshot() -> &'static [u8] {
    let log = PROBE_LOG.lock();
    unsafe {
        let n = log.len.min(PROBE_LOG_SIZE);
        PROBE_SNAPSHOT[..n].copy_from_slice(&log.data[..n]);
        PROBE_SNAPSHOT_LEN = n;
        &PROBE_SNAPSHOT[..n]
    }
}

/// Trả độ dài log hiện tại.
pub fn probe_log_len() -> usize {
    PROBE_LOG.lock().len
}

/// Mặc định KHÔNG tự chạy lúc boot (tránh làm chậm boot).
pub const AUTO_RUN_ON_BOOT: bool = false;

// ============================================================================
// Helper: đọc PMCSR từ PCI config space (quét danh sách khả năng)
// ============================================================================

fn read_pmcsr(dev: pci::Device) -> u32 {
    let mut cap = (dev.read(0x34) & 0xFC) as u8;
    for _ in 0..16 {
        if cap < 0x40 {
            break;
        }
        let header = dev.read(cap);
        if (header & 0xFF) as u8 == 0x01 {
            return dev.read(cap + 4);
        }
        cap = ((header >> 8) & 0xFC) as u8;
    }
    0xFFFF_FFFF
}

/// Ghi tên khả năng PCI (PM, MSI, MSI-X, PCIe...) vào log.
fn log_pci_caps(dev: pci::Device) {
    let mut cap = (dev.read(0x34) & 0xFC) as u8;
    let mut idx: usize = 0;
    for _ in 0..16 {
        if cap < 0x40 {
            break;
        }
        let header = dev.read(cap);
        let cap_id = (header & 0xFF) as u8;
        let cap_name = match cap_id {
            0x01 => "PCI_PM",
            0x05 => "PCI_MSI",
            0x10 => "PCI_EXPRESS",
            0x11 => "PCI_MSIX",
            _ => "OTHER",
        };
        probe_log_fmt(format_args!(
            "  cap[{}] id=0x{:02X} ({}) offset=0x{:02X}\n",
            idx, cap_id, cap_name, cap
        ));
        cap = ((header >> 8) & 0xFC) as u8;
        idx += 1;
    }
}

/// Giải mã thanh ghi PCI Command: bit 0 = I/O Space, bit 1 = Memory Space, bit 2 = Bus Master.
fn pci_command_str(cmd: u16) -> &'static str {
    let io = (cmd & 1) != 0;
    let mem = (cmd >> 1) & 1 != 0;
    let bm = (cmd >> 2) & 1 != 0;
    if io && mem && bm {
        "IO+MEM+BM"
    } else if mem && bm {
        "MEM+BM"
    } else if bm {
        "BM"
    } else if mem {
        "MEM"
    } else {
        "NONE"
    }
}

// ============================================================================
// Chức năng 1 — Quét tổng hợp thiết bị mạng (PCI class 0x02 + USB-NET)
// ============================================================================

/// Duyệt toàn bộ thiết bị PCI class 0x02 (tất cả subclass) và USB-NET hiện có.
/// Ghi BDF, vid:did, subclass, IRQ, BAR0/BAR1, PCI Command, PMCSR, tên driver.
pub fn probe_scan_all_net_devices() {
    probe_log_clear();
    probe_log_fmt(format_args!("[NET-PROBE] Quét thiết bị mạng PCI + USB\n"));

    // --- PCI class 0x02 (mọi subclass) ---
    let mut pci_devs = [pci::Device {
        bus: 0,
        slot: 0,
        function: 0,
    }; 32];
    let mut pci_count = 0usize;
    let mut pci_skipped = 0usize;
    pci::for_each_class(0x02, None, |dev| {
        if pci_count < pci_devs.len() {
            pci_devs[pci_count] = dev;
            pci_count += 1;
        } else {
            pci_skipped += 1;
        }
    });

    for i in 0..pci_count {
        let dev = pci_devs[i];
        let id = dev.read(0);
        let vendor_id = id as u16;
        let device_id = (id >> 16) as u16;
        let class_code = dev.class_code();
        let subclass = dev.subclass_code();
        let prog_if = dev.prog_if();
        let revision = (dev.read(0x08) & 0xFF) as u8;
        let irq = dev.irq_line();
        let bar0 = dev.read_bar(0x10);
        let bar1 = dev.read_bar(0x14);
        let cmd_raw = dev.read(0x04) as u16;
        let subsys_raw = dev.read(0x2C);
        let subsys_vid = subsys_raw as u16;
        let subsys_did = (subsys_raw >> 16) as u16;
        let pmcsr = read_pmcsr(dev);

        let driver = match vendor_id {
            0x8086 => match subclass {
                0x80 => "Intel Wi-Fi (iwlwifi)",
                0x00 => "Intel Ethernet",
                _ => "Intel Network",
            },
            0x10EC => "Realtek Network",
            0x14E4 => "Broadcom Network",
            0x168C => "Qualcomm Atheros Network",
            _ => "Unsupported",
        };

        probe_log_fmt(format_args!(
            "PCI [{}:{}.{}] vid={:04X} did={:04X} class=0x{:02X} subclass=0x{:02X} prog_if=0x{:02X} rev={} irq={} bar0={:08X} bar1={:08X} cmd=0x{:04X} ({}) subsys={:04X}:{:04X} pmcsr=0x{:08X} driver={}\n",
            dev.bus, dev.slot, dev.function,
            vendor_id, device_id, class_code, subclass, prog_if, revision, irq,
            bar0, bar1, cmd_raw, pci_command_str(cmd_raw),
            subsys_vid, subsys_did, pmcsr, driver
        ));
        log_pci_caps(dev);
    }

    // --- Card Wi-Fi PCI/PCIe (dump chi tiết, chỉ đọc) ---
    probe_scan_all_wifi_controllers();

    // --- USB-NET ---
    let usb_count = usb_net::device_count();
    probe_log_fmt(format_args!("USB-NET thiết bị: {}\n", usb_count));
    for i in 0..usb_count {
        if let Some(dev) = usb_net::device_at_mut(i) {
            let mac = dev.mac;
            probe_log_fmt(format_args!(
                "USB-NET [{}] driver={} mac={:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X} link={} rx={} tx={}\n",
                i,
                dev.drv.name(),
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5],
                dev.link, dev.packets_rx, dev.packets_tx
            ));
        }
    }

    probe_log_fmt(format_args!(
        "[NET-PROBE] Quét thiết bị mạng kết thúc ({} PCI + {} USB-NET; {} PCI bị bỏ qua)\n",
        pci_count, usb_count, pci_skipped
    ));
}

// ============================================================================
// Chức năng 2 — Thám sát LAN (PCI Ethernet + USB-LAN)
// ============================================================================

/// Phân loại loại BAR từ giá trị raw.
#[derive(Clone, Copy, PartialEq, Eq)]
enum BarType {
    Mmio32,
    Mmio64,
    Io,
    Invalid,
}

/// Đo kích thước và phân loại BAR tại `bar_offset` (0x10, 0x14, ...).
/// Tạm tắt MEM/IO decode trong PCI Command, ghi 0xFFFF_FFFF đọc mask,
/// sau đó khôi phục nguyên trạng. Chạy trong `without_interrupts`.
fn bar_size_and_type(dev: pci::Device, bar_offset: u8) -> (BarType, u64) {
    let raw = dev.read(bar_offset);
    if raw == 0 || raw == 0xFFFF_FFFF {
        return (BarType::Invalid, 0);
    }

    let is_io = (raw & 1) != 0;
    if is_io {
        return (BarType::Io, (raw & 0xFFFC) as u64);
    }

    // MMIO: bits 1-2 = loại (00=32-bit, 10=64-bit)
    let mmio_type = (raw >> 1) & 3;
    let is_64bit = mmio_type == 2;
    let base = raw & 0xFFFFFFF0;

    // Đo kích thước: tắt decode, ghi mask, đọc lại, khôi phục.
    // Toàn bộ thao tác phải được bảo vệ bởi without_interrupts để tránh race condition.
    let (mask, cmd) = without_interrupts(|| {
        let cmd = dev.read(0x04) as u16;
        dev.command(cmd & !(1 << 1) & !(1 << 0)); // tắt MEM + IO decode
        dev.write32(bar_offset, 0xFFFF_FFFF);
        let mask = dev.read(bar_offset);
        dev.write32(bar_offset, base); // khôi phục BAR
        dev.command(cmd); // khôi phục PCI Command
        (mask, cmd)
    });

    let size = (!(mask & 0xFFFF_FFF0)).wrapping_add(1) as u64;
    if is_64bit {
        (BarType::Mmio64, size)
    } else {
        (BarType::Mmio32, size)
    }
}

/// Đọc khả năng PCIe (cap_id == 0x10) và giải mã Link Speed / Width.
fn pcie_link_info(dev: pci::Device) -> Option<(&'static str, &'static str)> {
    let mut cap = (dev.read(0x34) & 0xFC) as u8;
    for _ in 0..16 {
        if cap < 0x40 {
            break;
        }
        let header = dev.read(cap);
        if (header & 0xFF) as u8 == 0x10 {
            // PCIe capability found at `cap`.
            // Link Control/Status tại cap + 0x10; Link Status là 16 bit cao.
            let link_ctrl_stat = dev.read(cap + 0x10);
            let link_stat = (link_ctrl_stat >> 16) as u16;
            let link_caps = dev.read(cap + 0x0C);
            let max_speed = (link_caps & 0xF) as u32;
            let cur_speed = (link_stat & 0xF) as u32;
            let max_width = ((link_caps >> 4) & 0x3F) as u32;
            let cur_width = ((link_stat >> 4) & 0x3F) as u32;

            let speed_str = match cur_speed {
                1 => "Gen1 2.5GT/s",
                2 => "Gen2 5GT/s",
                3 => "Gen3 8GT/s",
                _ => "Unknown speed",
            };
            let width_str = match cur_width {
                1 => "x1",
                2 => "x2",
                4 => "x4",
                8 => "x8",
                12 => "x12",
                16 => "x16",
                32 => "x32",
                _ => "Unknown width",
            };
            let _ = (max_speed, max_width);
            return Some((speed_str, width_str));
        }
        cap = ((header >> 8) & 0xFC) as u8;
    }
    None
}

/// Chọn BAR MMIO đầu tiên của `dev`: quét BAR 0x10..=0x24, bỏ qua nửa cao
/// của BAR 64-bit (nửa cao là BAR kế tiếp, không quét riêng).
/// Trả về địa chỉ MMIO vật lý, hoặc 0 nếu không tìm thấy BAR MMIO nào.
/// Dùng chung cho `probe_lan_controllers()` và dump card Wi-Fi.
fn first_mmio_bar(dev: pci::Device) -> u64 {
    let mut bar_idx = 0;
    while bar_idx < 6 {
        let bar_offset = 0x10 + bar_idx * 4;
        let raw = dev.read_bar(bar_offset);
        if raw == 0 || raw == 0xFFFF_FFFF || (raw & 1) != 0 {
            bar_idx += 1;
            continue;
        }
        let is_64 = ((raw >> 1) & 3) == 2;
        let base = raw & 0xFFFFFFF0;
        let phys = if is_64 {
            // BAR 64-bit cần nửa cao ở BAR kế tiếp (bar_idx+1 < 6).
            if bar_idx < 5 {
                let hi = dev.read_bar(bar_offset + 4);
                ((hi as u64) << 32) | base as u64
            } else {
                0
            }
        } else {
            base as u64
        };
        if phys != 0 {
            return phys;
        }
        // BAR này rỗng hoặc không dùng được: nếu là 64-bit, bỏ qua nửa cao.
        bar_idx += if is_64 { 2 } else { 1 };
    }
    0
}

/// Đọc u32 từ MMIO qua ánh xạ tạm trang vật lý vào PROBE_MMIO_VIRT.
/// Kiểm tra `offset % 4 == 0` để tránh lỗi unaligned read_volatile.
/// Chỉ đọc, không ghi. Trả về None nếu không thể map.
fn mmio_read32(bar_phys: u64, offset: usize) -> Option<u32> {
    if offset % 4 != 0 {
        return None;
    }
    let phys_offset = unsafe { PHYS_MEMORY_OFFSET };
    if phys_offset == 0 {
        return None;
    }
    let target_phys = bar_phys + offset as u64;
    let page_addr = PhysAddr::new(target_phys & !0xFFF);
    let page_frame: PhysFrame<Size4KiB> = PhysFrame::from_start_address(page_addr).ok()?;
    let page = Page::from_start_address(VirtAddr::new(PROBE_MMIO_VIRT)).ok()?;

    let mut mapper = unsafe { init_offset_page_table(VirtAddr::new(phys_offset)) };
    let mut allocator = crate::memory::FRAME_ALLOCATOR.lock();

    // Nếu trang ảo đã được map sang frame khác, unmap trước.
    if mapper.translate_addr(VirtAddr::new(PROBE_MMIO_VIRT)).is_some() {
        let (_frame, flush) = mapper.unmap(page).ok()?;
        flush.flush();
    }

    let flags = PageTableFlags::from_bits_truncate(PROBE_MMIO_FLAGS_BITS);
    let flush = unsafe { mapper.map_to(page, page_frame, flags, &mut *allocator).ok()? };
    flush.flush();

    let virt_ptr = (PROBE_MMIO_VIRT + (target_phys & 0xFFF)) as *const u32;
    let val = unsafe { read_volatile(virt_ptr) };

    // Unmap sau khi đọc để tránh giữ mapping dài hạn.
    if let Ok((_frame, flush)) = mapper.unmap(page) {
        flush.flush();
    }

    Some(val)
}

/// Đọc u8 từ MMIO qua ánh xạ tạm trang vật lý vào PROBE_MMIO_VIRT.
/// Dùng cho các trường hợp không căn 4 byte (ví dụ MAC0..5 của Realtek 0x10EC).
/// Chỉ đọc, không ghi. Trả về None nếu không thể map.
fn mmio_read8(bar_phys: u64, offset: usize) -> Option<u8> {
    let phys_offset = unsafe { PHYS_MEMORY_OFFSET };
    if phys_offset == 0 {
        return None;
    }
    let target_phys = bar_phys + offset as u64;
    let page_addr = PhysAddr::new(target_phys & !0xFFF);
    let page_frame: PhysFrame<Size4KiB> = PhysFrame::from_start_address(page_addr).ok()?;
    let page = Page::from_start_address(VirtAddr::new(PROBE_MMIO_VIRT)).ok()?;

    let mut mapper = unsafe { init_offset_page_table(VirtAddr::new(phys_offset)) };
    let mut allocator = crate::memory::FRAME_ALLOCATOR.lock();

    if mapper.translate_addr(VirtAddr::new(PROBE_MMIO_VIRT)).is_some() {
        let (_frame, flush) = mapper.unmap(page).ok()?;
        flush.flush();
    }

    let flags = PageTableFlags::from_bits_truncate(PROBE_MMIO_FLAGS_BITS);
    let flush = unsafe { mapper.map_to(page, page_frame, flags, &mut *allocator).ok()? };
    flush.flush();

    let virt_ptr = (PROBE_MMIO_VIRT + (target_phys & 0xFFF)) as *const u8;
    let val = unsafe { read_volatile(virt_ptr) };

    if let Ok((_frame, flush)) = mapper.unmap(page) {
        flush.flush();
    }

    Some(val)
}

/// Giải mã Intel Ethernet CTRL/STATUS bits.
fn intel_eth_link_up(status: u32) -> bool {
    (status & (1 << 1)) != 0 // bit 1 = Link Up
}

/// Giải mã Realtek PHYstatus (0x6C).
fn realtek_phy_status(phy: u32) -> (&'static str, &'static str) {
    let link = (phy & (1 << 2)) != 0; // bit 2 = Link Up
    let speed = if (phy & (1 << 3)) != 0 { "1000M" } else if (phy & (1 << 4)) != 0 { "100M" } else { "10M" };
    (if link { "UP" } else { "DOWN" }, speed)
}

/// Trích xuất MAC từ RAL0/RAH0 (Intel) hoặc MAC0..5 (Realtek).
fn eth_mac_from_mmio(vendor_id: u16, bar_phys: u64) -> Option<[u8; 6]> {
    match vendor_id {
        0x8086 => {
            let ral0 = mmio_read32(bar_phys, 0x5400)?;
            let rah0 = mmio_read32(bar_phys, 0x5404)?;
            Some([
                ral0 as u8, (ral0 >> 8) as u8, (ral0 >> 16) as u8, (ral0 >> 24) as u8,
                rah0 as u8, (rah0 >> 8) as u8,
            ])
        }
        0x10EC => {
            let mut mac = [0u8; 6];
            for i in 0..6 {
                mac[i] = mmio_read8(bar_phys, i)?;
            }
            Some(mac)
        }
        _ => None,
    }
}

/// Thám sát mọi card PCI Ethernet (subclass 0x00) và USB-LAN.
/// Đọc đầy đủ PCI config (tất cả BAR, PCIe Link, PMCSR, Command, MSI/MSI-X),
/// đọc MMIO cơ bản (Intel/Realtek), và thông số runtime từ `crate::network`.
pub fn probe_lan_controllers() {
    probe_log_fmt(format_args!("[NET-PROBE] Thám sát LAN (PCI Ethernet + USB-LAN)\n"));

    // --- PCI Ethernet (subclass 0x00) ---
    let mut eth_devs = [pci::Device {
        bus: 0,
        slot: 0,
        function: 0,
    }; 16];
    let mut eth_count = 0usize;
    pci::for_each_class(0x02, Some(0x00), |dev| {
        if eth_count < eth_devs.len() {
            eth_devs[eth_count] = dev;
            eth_count += 1;
        }
    });

    for i in 0..eth_count {
        let dev = eth_devs[i];
        let id = dev.read(0);
        let vendor_id = id as u16;
        let device_id = (id >> 16) as u16;
        let revision = (dev.read(0x08) & 0xFF) as u8;
        let irq = dev.irq_line();
        let subsys_raw = dev.read(0x2C);
        let subsys_vid = subsys_raw as u16;
        let subsys_did = (subsys_raw >> 16) as u16;
        let cmd_raw = dev.read(0x04) as u16;
        let pmcsr = read_pmcsr(dev);

        probe_log_fmt(format_args!(
            "LAN PCI [{}:{}.{}] vid={:04X} did={:04X} rev={} irq={} subsys={:04X}:{:04X} cmd=0x{:04X} ({}) pmcsr=0x{:08X}\n",
            dev.bus, dev.slot, dev.function,
            vendor_id, device_id, revision, irq,
            subsys_vid, subsys_did,
            cmd_raw, pci_command_str(cmd_raw), pmcsr
        ));
        log_pci_caps(dev);

        // --- BAR0..BAR5 ---
        let mut bar_idx = 0;
        while bar_idx < 6 {
            let bar_offset = 0x10 + bar_idx * 4;
            let raw = dev.read_bar(bar_offset);
            let (btype, size) = bar_size_and_type(dev, bar_offset);
            let btype_str = match btype {
                BarType::Mmio32 => "MMIO32",
                BarType::Mmio64 => "MMIO64",
                BarType::Io => "IO",
                BarType::Invalid => "INVALID",
            };
            probe_log_fmt(format_args!(
                "  BAR{} raw={:08X} type={} size={} bytes\n",
                bar_idx, raw, btype_str, size
            ));
            // Nếu BAR này là 64-bit, thanh ghi kế tiếp là nửa cao (skip nó).
            if matches!(btype, BarType::Mmio64) {
                bar_idx += 2;
            } else {
                bar_idx += 1;
            }
        }

        // --- PCIe Link Capabilities ---
        if let Some((speed, width)) = pcie_link_info(dev) {
            probe_log_fmt(format_args!(
                "  PCIe Link: speed={} width={}\n", speed, width
            ));
        }

        // Vendor name
        let vendor_name = match vendor_id {
            0x8086 => "Intel",
            0x10EC => "Realtek",
            0x14E4 => "Broadcom",
            0x1AF4 => "Red Hat VirtIO",
            _ => "Không xác định",
        };
        probe_log_fmt(format_args!("  vendor={}\n", vendor_name));

        // --- MMIO reads (chỉ đọc, an toàn) ---
        let bar0_phys = first_mmio_bar(dev);

        if bar0_phys != 0 {
            match vendor_id {
                0x8086 => {
                    // Intel Ethernet: CTRL(0x0000), STATUS(0x0008)
                    let ctrl = mmio_read32(bar0_phys, 0x0000).unwrap_or(0xFFFF_FFFF);
                    let status = mmio_read32(bar0_phys, 0x0008).unwrap_or(0xFFFF_FFFF);
                    if ctrl == 0xFFFF_FFFF || status == 0xFFFF_FFFF {
                        probe_log_fmt(format_args!("  MMIO: UNAVAILABLE\n"));
                    } else {
                        let link = if intel_eth_link_up(status) { "UP" } else { "DOWN" };
                        let mac = eth_mac_from_mmio(vendor_id, bar0_phys);
                        let mut mac_buf = FmtBuf::new();
                        if let Some(m) = mac {
                            let _ = core::write!(
                                mac_buf,
                                "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                                m[0], m[1], m[2], m[3], m[4], m[5]
                            );
                        } else {
                            let _ = mac_buf.write_str("??");
                        }
                        let mac_str = mac_buf.text();
                        probe_log_fmt(format_args!(
                            "  MMIO: CTRL=0x{:08X} STATUS=0x{:08X} link={} mac={}\n",
                            ctrl, status, link, mac_str
                        ));
                        // Bổ sung chẩn đoán cho Intel PCH e1000e (I219-LM): con troyer hàng đợi,
                        // cấu hình DMA và bộ đếm MIB (clear-on-read, đọc 1 lần để chẩn đoán).
                        let rctl = mmio_read32(bar0_phys, 0x0100).unwrap_or(0);
                        let tctl = mmio_read32(bar0_phys, 0x0400).unwrap_or(0);
                        let rdh = mmio_read32(bar0_phys, 0x2810).unwrap_or(0);
                        let rdt = mmio_read32(bar0_phys, 0x2818).unwrap_or(0);
                        let tdh = mmio_read32(bar0_phys, 0x3810).unwrap_or(0);
                        let tdt = mmio_read32(bar0_phys, 0x3818).unwrap_or(0);
                        probe_log_fmt(format_args!(
                            "  MMIO-Q: RCTL=0x{:08X} TCTL=0x{:08X} RDH={} RDT={} TDH={} TDT={}\n",
                            rctl, tctl, rdh, rdt, tdh, tdt
                        ));
                        let ctrl_ext = mmio_read32(bar0_phys, 0x0018).unwrap_or(0);
                        let rx_csum = mmio_read32(bar0_phys, 0x5000).unwrap_or(0);
                        let rfctl = mmio_read32(bar0_phys, 0x5008).unwrap_or(0);
                        let tarc0 = mmio_read32(bar0_phys, 0x3840).unwrap_or(0);
                        let gcr = mmio_read32(bar0_phys, 0x5B00).unwrap_or(0);
                        let fwsm = mmio_read32(bar0_phys, 0x5B50).unwrap_or(0);
                        probe_log_fmt(format_args!(
                            "  MMIO-CFG: CTRL_EXT=0x{:08X} RXCSUM=0x{:08X} RFCTL=0x{:08X} TARC0=0x{:08X} GCR=0x{:08X} FWSM=0x{:08X}\n",
                            ctrl_ext, rx_csum, rfctl, tarc0, gcr, fwsm
                        ));
                        let gptc = mmio_read32(bar0_phys, 0x4080).unwrap_or(0);
                        let tpt = mmio_read32(bar0_phys, 0x40D4).unwrap_or(0);
                        let gprc = mmio_read32(bar0_phys, 0x4074).unwrap_or(0);
                        let tpr = mmio_read32(bar0_phys, 0x40D0).unwrap_or(0);
                        let mpc = mmio_read32(bar0_phys, 0x4010).unwrap_or(0);
                        let crcerrs = mmio_read32(bar0_phys, 0x4000).unwrap_or(0);
                        probe_log_fmt(format_args!(
                            "  MMIO-MIB: GPTC={} TPT={} GPRC={} TPR={} MPC={} CRCERRS={}\n",
                            gptc, tpt, gprc, tpr, mpc, crcerrs
                        ));
                    }
                }
                0x10EC => {
                    // Realtek Ethernet: MAC0..5(0x00..0x05), TxConfig(0x40), PHYstatus(0x6C)
                    let mac = eth_mac_from_mmio(vendor_id, bar0_phys);
                    let txcfg = mmio_read32(bar0_phys, 0x40).unwrap_or(0);
                    let phy = mmio_read32(bar0_phys, 0x6C).unwrap_or(0);
                    let mut mac_buf = FmtBuf::new();
                    if let Some(m) = mac {
                        let _ = core::write!(
                            mac_buf,
                            "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
                            m[0], m[1], m[2], m[3], m[4], m[5]
                        );
                    } else {
                        let _ = mac_buf.write_str("??");
                    }
                    let mac_str = mac_buf.text();
                    let (link, speed) = realtek_phy_status(phy);
                    let xid = (txcfg >> 24) & 0xFF;
                    probe_log_fmt(format_args!(
                        "  MMIO: mac={} link={} speed={} TxConfig_XID=0x{:02X} PHY=0x{:08X}\n",
                        mac_str, link, speed, xid, phy
                    ));
                }
                _ => {
                    probe_log_fmt(format_args!("  MMIO: vendor {:04X} chưa hỗ trợ đọc chi tiết\n", vendor_id));
                }
            }
        } else {
            probe_log_fmt(format_args!("  MMIO: không có BAR MMIO hợp lệ\n"));
        }
    }

    // --- Runtime network (PCI LAN & USB-LAN đang active) ---
    let diag = crate::network::diagnostics();
    if diag.has_adapter && diag.link_up {
        probe_log_fmt(format_args!(
            "Runtime LAN: driver={} mac={:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X} link=UP ",
            diag.driver,
            diag.mac[0], diag.mac[1], diag.mac[2], diag.mac[3], diag.mac[4], diag.mac[5]
        ));
        if let Some(ip) = diag.ip {
            probe_log_fmt(format_args!("ip={}.{}.{}.{} ", ip[0], ip[1], ip[2], ip[3]));
        }
        if let Some(mask) = diag.mask {
            probe_log_fmt(format_args!("mask={}.{}.{}.{} ", mask[0], mask[1], mask[2], mask[3]));
        }
        if let Some(gw) = diag.gateway {
            probe_log_fmt(format_args!("gw={}.{}.{}.{} ", gw[0], gw[1], gw[2], gw[3]));
        }
        if let Some(dhcp) = diag.dhcp_server {
            probe_log_fmt(format_args!("dhcp={}.{}.{}.{} ", dhcp[0], dhcp[1], dhcp[2], dhcp[3]));
        }
        probe_log_fmt(format_args!(
            "lease={}s rx={} tx={}\n",
            diag.lease_secs, diag.rx_packets, diag.tx_packets
        ));
    } else {
        probe_log_fmt(format_args!("Runtime LAN: không có adapter đang active\n"));
    }

    // --- USB-LAN ---
    let usb_count = usb_net::device_count();
    probe_log_fmt(format_args!("USB-LAN thiết bị: {}\n", usb_count));
    for i in 0..usb_count {
        if let Some(dev) = usb_net::device_at_mut(i) {
            let mac = dev.mac;
            probe_log_fmt(format_args!(
                "LAN USB [{}] driver={} mac={:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X} link={} rx={} tx={}\n",
                i,
                dev.drv.name(),
                mac[0], mac[1], mac[2], mac[3], mac[4], mac[5],
                dev.link, dev.packets_rx, dev.packets_tx
            ));
        }
    }

    probe_log_fmt(format_args!("[NET-PROBE] Thám sát LAN kết thúc ({} PCI + {} USB-LAN)\n", eth_count, usb_count));
}

// ============================================================================
// Chức năng 3 — Thám sát Wi-Fi (Ma trận test Gen 3 / AX210+)
// ============================================================================

/// Một trường hợp boot Gen 3 (AX210/AX211+) để thử nghiệm.
pub struct Gen3BootCase {
    pub name: &'static str,
    /// `version` của `IwlContextInfoGen3` (0 hoặc 1).
    pub ctxt_version: u16,
    /// `size` của `IwlContextInfoGen3` (104 hoặc 26).
    pub ctxt_size: u16,
    /// `version.size` của `IwxPrphScratchVersion` (415 hoặc 19).
    pub prph_ver_size: u16,
    /// `prph_scratch_size` của `IwlContextInfoGen3` (1660 hoặc 415).
    pub ctxt_scratch_size: u16,
    /// `mtr_size` của context_info_gen3 (256 hoặc 5).
    pub mtr_size: u16,
    /// `mcr_size` của context_info_gen3 (256 hoặc 8).
    pub mcr_size: u16,
    /// Bits boot_control của CSR_CTXT_INFO_BOOT_CTRL (BIT1 / BIT1|BIT7 / 0).
    pub boot_ctrl_bits: u32,
    /// `control_flags` của `IwxPrphScratchControl`.
    pub prph_ctrl_flags: u32,
    /// Có gọi `kick_cpu_gen3` (UREG_CPU_INIT_RUN) hay không.
    pub kick_ureg_run: bool,
    /// `version` của `IwxPrphScratchVersion` (0 hoặc 1).
    pub scratch_version: u16,
    /// `config` của `IwlContextInfoGen3` (0 hoặc cấu hình khác).
    pub ctxt_config: u32,
    /// Kích thước mảng CR idx (16, 31, 32).
    pub cr_arr_size: u16,
    /// Kích thước mảng TR idx (512, 256, 1024).
    pub tr_arr_size: u16,
    /// Ghi 0x800F_FFFF vào CSR_MAC_SHADOW_REG_CTRL (0x00A8) trước khi kick CPU.
    pub enable_mac_shadow: bool,
    /// Nếu true và tìm thấy PNVM bundled, copy vào card.pnvm_virt trước khi kick CPU.
    pub use_pnvm: bool,
    /// Chế độ UREG_CHICK: 0 = giữ nguyên, 1 = bật MSI_ENABLE/tắt MSIX_ENABLE, 2 = bật MSIX_ENABLE/tắt MSI_ENABLE.
    pub chick_mode: u8,
    /// Nếu true, ack/unmask thêm cụm MSI-X legacy 0x0800/0x0804/0x0808/0x080C bên cạnh 0x2800..0x280C.
    pub unmask_legacy_msix: bool,
}

const BIT1: u32 = 1 << 1;
const BIT7: u32 = 1 << 7;

/// Trả về bảng các trường hợp boot cho họ silicon Gen 3 (AX210/AX211+).
/// Mọi card Wi-Fi mới sau này chỉ cần thêm bảng `const` vào `match`.
pub fn cases_for_family(family: IntelSiliconFamily) -> &'static [Gen3BootCase] {
    match family {
        IntelSiliconFamily::IwlAx210Ty | IntelSiliconFamily::IwlAx211So => &[
            // 3 case chẩn đoán boot Gen 3 theo ref/iwx/ctxt-info-gen3.c:
            //   - #0/#1: autoboot qua CSR_CTXT_INFO_BOOT_CTRL (bit 1 = AUTO_FUNC_BOOT_ENA), KHÔNG gọi UREG_CPU_INIT_RUN.
            //   - #2: kick_real qua UREG_CPU_INIT_RUN để đối chứng.
            // Tất cả case đều Linux 1:1 (ctxt_v=0, ctxt_sz=0, prph_ver_sz=415, ctxt_sc_sz=1660, mtr=5, mcr=8, cr=0, tr=0, shadow=true).
            Gen3BootCase {
                name: "linux_1to1_autoboot_real",
                ctxt_version: 0, ctxt_size: 0, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 5, mcr_size: 8, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: false, scratch_version: 0, ctxt_config: 0, cr_arr_size: 0, tr_arr_size: 0,
                enable_mac_shadow: true, use_pnvm: false, chick_mode: 0, unmask_legacy_msix: false,
            },
            Gen3BootCase {
                name: "linux_1to1_autoboot_pnvm",
                ctxt_version: 0, ctxt_size: 0, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 5, mcr_size: 8, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: false, scratch_version: 0, ctxt_config: 0, cr_arr_size: 0, tr_arr_size: 0,
                enable_mac_shadow: true, use_pnvm: true, chick_mode: 0, unmask_legacy_msix: false,
            },
            Gen3BootCase {
                name: "linux_1to1_kick_real",
                ctxt_version: 0, ctxt_size: 0, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 5, mcr_size: 8, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: true, scratch_version: 0, ctxt_config: 0, cr_arr_size: 0, tr_arr_size: 0,
                enable_mac_shadow: true, use_pnvm: false, chick_mode: 0, unmask_legacy_msix: false,
            },
            // Các case chẩn đoán bổ sung (giữ nguyên từ phiên trước).
            Gen3BootCase {
                name: "l1_chick_msi",
                ctxt_version: 0, ctxt_size: 0, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 5, mcr_size: 8, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: true, scratch_version: 0, ctxt_config: 0, cr_arr_size: 0, tr_arr_size: 0,
                enable_mac_shadow: true, use_pnvm: false, chick_mode: 1, unmask_legacy_msix: false,
            },
            Gen3BootCase {
                name: "l1_chick_msix",
                ctxt_version: 0, ctxt_size: 0, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 5, mcr_size: 8, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: true, scratch_version: 0, ctxt_config: 0, cr_arr_size: 0, tr_arr_size: 0,
                enable_mac_shadow: true, use_pnvm: false, chick_mode: 2, unmask_legacy_msix: true,
            },
            Gen3BootCase {
                name: "l1_chick_msi_pnvm",
                ctxt_version: 0, ctxt_size: 0, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 5, mcr_size: 8, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: true, scratch_version: 0, ctxt_config: 0, cr_arr_size: 0, tr_arr_size: 0,
                enable_mac_shadow: true, use_pnvm: true, chick_mode: 1, unmask_legacy_msix: false,
            },
            Gen3BootCase {
                name: "l1_chick_msix_pnvm",
                ctxt_version: 0, ctxt_size: 0, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 5, mcr_size: 8, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: true, scratch_version: 0, ctxt_config: 0, cr_arr_size: 0, tr_arr_size: 0,
                enable_mac_shadow: true, use_pnvm: true, chick_mode: 2, unmask_legacy_msix: true,
            },
            Gen3BootCase {
                name: "l1_bit1_bit7_msix",
                ctxt_version: 0, ctxt_size: 0, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 5, mcr_size: 8, boot_ctrl_bits: BIT1 | BIT7, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: true, scratch_version: 0, ctxt_config: 0, cr_arr_size: 0, tr_arr_size: 0,
                enable_mac_shadow: true, use_pnvm: false, chick_mode: 2, unmask_legacy_msix: true,
            },
            Gen3BootCase {
                name: "raw256_chick_msi",
                ctxt_version: 0, ctxt_size: 104, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 256, mcr_size: 256, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: true, scratch_version: 0, ctxt_config: 0, cr_arr_size: 16, tr_arr_size: 512,
                enable_mac_shadow: true, use_pnvm: false, chick_mode: 1, unmask_legacy_msix: false,
            },
            Gen3BootCase {
                name: "raw256_chick_msix",
                ctxt_version: 0, ctxt_size: 104, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 256, mcr_size: 256, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: true, scratch_version: 0, ctxt_config: 0, cr_arr_size: 16, tr_arr_size: 512,
                enable_mac_shadow: true, use_pnvm: false, chick_mode: 2, unmask_legacy_msix: true,
            },
            Gen3BootCase {
                name: "l1_noshadow_msix",
                ctxt_version: 0, ctxt_size: 0, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 5, mcr_size: 8, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x000F_0000,
                kick_ureg_run: true, scratch_version: 0, ctxt_config: 0, cr_arr_size: 0, tr_arr_size: 0,
                enable_mac_shadow: false, use_pnvm: false, chick_mode: 2, unmask_legacy_msix: true,
            },
            Gen3BootCase {
                name: "l1_ctrl_00010000_msix",
                ctxt_version: 0, ctxt_size: 0, prph_ver_size: 415, ctxt_scratch_size: 1660,
                mtr_size: 5, mcr_size: 8, boot_ctrl_bits: BIT1, prph_ctrl_flags: 0x0001_0000,
                kick_ureg_run: true, scratch_version: 0, ctxt_config: 0, cr_arr_size: 0, tr_arr_size: 0,
                enable_mac_shadow: true, use_pnvm: false, chick_mode: 2, unmask_legacy_msix: true,
            },
        ],
        _ => &[],
    }
}

/// Chạy ma trận test boot Gen 3 (AX210/AX211+).
/// Tái sử dụng instance `IwlWifiGen3Card` đã khởi tạo lúc boot (qua `network::with_gen3_card`),
/// KHÔNG gọi `probe_fuzzy()` tạo mới trên stack. `ParsedIwlFirmware` nằm trong static `PARSED_FW`.
/// Với mỗi case: stop_master_and_reset() → apm_init() → prefill_rfh_free_bd() →
/// zero prph_info/rx_status → ghi tr_tail → ghi prph_scratch & ctxt_info_gen3 theo case →
/// ghi CSR Gen 3 → clear/set boot_ctrl_bits → bật CSR_INT_MASK → ack ngắt → kick CPU →
/// chờ ALIVE 120 ms (vòng đợi nội bộ, KHÔNG gọi wait_for_alive ghi log hệ thống).
pub fn run_wifi_probe_matrix() {
    probe_log_clear();

    // Lấy card Gen 3 đã khởi tạo lúc boot (không tạo mới trên stack, không rò rỉ DMA).
    let mut ran_gen3 = false;
    crate::network::with_gen3_card(|card| {
        if !matches!(
            card.family,
            IntelSiliconFamily::IwlAx210Ty | IntelSiliconFamily::IwlAx211So
        ) {
            return;
        }

        ran_gen3 = true;
        probe_log_fmt(format_args!("[NET-PROBE] Bắt đầu ma trận test Wi-Fi Gen 3 (AX210/AX211+)\n"));
        probe_log_fmt(format_args!(
            "Card Gen 3 {} hw_rev=0x{:08X} ctx=0x{:08X} iml=0x{:08X}\n",
            IntelSiliconFamily::label(card.family),
            card.hw_rev,
            card.ctx_info_phys,
            card.iml_phys
        ));

        // Nạp firmware bundled (có sẵn trong nhị phân kernel, không đọc VFS).
        let candidates = card.family.firmware_candidates();
        let Some((fw_name, fw_blob)) = lookup_bundled_firmware(candidates) else {
            probe_log_fmt(format_args!(
                "  [Không có bundled firmware cho {}]\n",
                IntelSiliconFamily::label(card.family)
            ));
            return;
        };

        probe_log_fmt(format_args!("  Firmware: {} ({} bytes)\n", fw_name, fw_blob.len()));

        // Parse firmware vào static (không để trên stack 16 KiB).
        let Ok(parsed) = parse_iwl_ucode(fw_blob) else {
            probe_log_fmt(format_args!("  [Parse firmware thất bại]\n"));
            return;
        };
        {
            let mut parsed_fw = PARSED_FW.lock();
            *parsed_fw = Some(parsed);
        }

        // Stage fw_dram + IML 1 lần duy nhất trước vòng lặp.
        if let Err(e) = card.build_context_info_gen3(&parsed, fw_blob) {
            probe_log_fmt(format_args!(
                "  [build_context_info_gen3 thất bại: {}]\n", e
            ));
            return;
        }

        // Log chẩn đoán staging fw_dram.
        probe_log_fmt(format_args!(
            "  Stage: iml_len={} staged={}B/{}B trunc={} lmac={} umac={} paging={}\n",
            card.iml_len,
            card.staged_bytes,
            card.fw_dram_len,
            card.staged_truncated,
            card.staged_lmac,
            card.staged_umac,
            card.staged_paging,
        ));

        let cases = cases_for_family(card.family);
        probe_log_fmt(format_args!("  {} trường hợp test\n", cases.len()));

        // Chạy toàn bộ 10 case chẩn đoán (tự dừng sớm khi đạt ALIVE).
        for (idx, case) in cases.iter().enumerate() {
            // stop_master_and_reset() → apm_init()
            card.stop_master_and_reset();
            if let Err(e) = card.apm_init() {
                probe_log_fmt(format_args!(
                    "  #{} {} apm_init_err={}\n", idx, case.name, e
                ));
                continue;
            }

            // prefill_rfh_free_bd()
            card.prefill_rfh_free_bd();
            card.w32(RFH_Q0_FRBDCB_WIDX_TRG, (RFH_RX_BUF_COUNT & !7) as u32);

            // Zero prph_info & rx_status, reset RX state
            if card.prph_info_virt != 0 {
                unsafe {
                    write_bytes(card.prph_info_virt as *mut u8, 0, 4096);
                }
            }
            if card.rx_status_virt != 0 {
                unsafe {
                    write_bytes(card.rx_status_virt as *mut u8, 0, 4096);
                }
            }
            card.rx_read_idx = 0;
            card.rx_buf_offset = 0;
            if card.rfh_used_bd_virt != 0 {
                unsafe {
                    write_bytes(card.rfh_used_bd_virt as *mut u8, 0, 8192);
                }
            }
            // Zero 64 byte đầu của rx_buf_base_virt (tránh dữ liệu cũ từ case trước).
            if card.rx_buf_base_virt != 0 {
                unsafe {
                    write_bytes(card.rx_buf_base_virt as *mut u8, 0, 64);
                }
            }

            // Ghi tr_tail tại prph_info + 2048
            if card.prph_info_virt != 0 {
                unsafe {
                    write_volatile(
                        (card.prph_info_virt + 2048) as *mut u16,
                        (RFH_RX_BUF_COUNT & !7) as u16,
                    );
                }
            }

            // Xử lý use_pnvm: nạp PNVM bundled vào DMA trước khi kick CPU.
            let (pnvm_phys, pnvm_len) = if case.use_pnvm {
                let pnvm_name = match card.family {
                    IntelSiliconFamily::IwlAx210Ty => "iwlwifi-ty-a0-gf-a0.pnvm",
                    IntelSiliconFamily::IwlAx211So => "iwlwifi-so-a0-gf-a0.pnvm",
                    _ => "",
                };
                if !pnvm_name.is_empty() {
                    if let Some((_name, pnvm_blob)) = lookup_bundled_pnvm(pnvm_name) {
                        if pnvm_blob.len() <= card.pnvm_len {
                            unsafe {
                                core::ptr::copy(
                                    pnvm_blob.as_ptr(),
                                    card.pnvm_virt as *mut u8,
                                    pnvm_blob.len(),
                                );
                            }
                            card.pnvm_data_len = pnvm_blob.len();
                            (card.pnvm_phys, pnvm_blob.len() as u32)
                        } else {
                            (0, 0)
                        }
                    } else {
                        (0, 0)
                    }
                } else {
                    (0, 0)
                }
            } else {
                (0, 0)
            };

            // Ghi prph_scratch & ctxt_info_gen3 theo case (truyền thêm scratch_version, pnvm_addr/size,
            // ctxt_config, cr_arr_size, tr_arr_size).
            card.write_gen3_prph_scratch(
                case.prph_ver_size,
                case.scratch_version,
                pnvm_phys,
                pnvm_len,
                case.prph_ctrl_flags,
            );
            card.write_gen3_ctxt_info(
                case.ctxt_version,
                case.ctxt_size,
                case.mtr_size,
                case.mcr_size,
                case.ctxt_scratch_size as u32,
                case.ctxt_config,
                case.cr_arr_size,
                case.tr_arr_size,
            );

            // Ghi CSR Gen 3 (lại sau khi apm_init đã xóa CSR_INT_MASK)
            card.w32(
                CSR_CTXT_INFO_ADDR,
                (card.ctx_info_phys & 0xFFFF_FFFF) as u32,
            );
            card.w32(
                CSR_CTXT_INFO_ADDR_HIGH,
                (card.ctx_info_phys >> 32) as u32,
            );
            card.w32(
                CSR_IML_DATA_ADDR,
                (card.iml_phys & 0xFFFF_FFFF) as u32,
            );
            card.w32(CSR_IML_DATA_ADDR + 4, (card.iml_phys >> 32) as u32);
            card.w32(CSR_IML_SIZE_ADDR, card.iml_len as u32);

            // Boot control bits: xóa bit cũ trước, sau đó set bit mới.
            card.clear_bit(CSR_CTXT_INFO_BOOT_CTRL, BIT1 | BIT7);
            if case.boot_ctrl_bits != 0 {
                card.set_bit(CSR_CTXT_INFO_BOOT_CTRL, case.boot_ctrl_bits);
            }

            // Bật lại CSR_INT_MASK (apm_init đã xóa), ack ngắt, fence.
            card.w32(
                CSR_INT_MASK,
                CSR_INT_BIT_ALIVE | CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR | (1 << 31),
            );
            card.w32(0x2800, u32::MAX); // ack FH causes cũ
            card.w32(0x2808, u32::MAX); // ack HW causes cũ
            card.w32(CSR_INT, u32::MAX);
            core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);

            // Unmask MSIX cho AX210+
            card.w32(0x2804, 0);
            card.w32(0x280C, 0);

            // Nếu case yêu cầu: ack/unmask thêm cụm MSI-X legacy 0x0800..0x080C.
            if case.unmask_legacy_msix {
                card.w32(0x0800, u32::MAX);
                card.w32(0x0808, u32::MAX);
                card.w32(0x0804, 0);
                card.w32(0x080C, 0);
            }

            // Xử lý enable_mac_shadow: ghi CSR_MAC_SHADOW_REG_CTRL (0x00A8).
            card.w32(CSR_MAC_SHADOW_REG_CTRL, if case.enable_mac_shadow { 0x800F_FFFF } else { 0 });

            // Kick CPU (nếu case yêu cầu) — áp dụng chick_mode vào UREG_CHICK trước khi kick.
            if case.kick_ureg_run {
                if case.chick_mode != 0 {
                    if card.grab_nic_access() {
                        let cur_chick = card.read_umac_prph_no_grab(UREG_CHICK);
                        let new_chick = match case.chick_mode {
                            1 => (cur_chick | UREG_CHICK_MSI_ENABLE) & !UREG_CHICK_MSIX_ENABLE,
                            2 => (cur_chick | UREG_CHICK_MSIX_ENABLE) & !UREG_CHICK_MSI_ENABLE,
                            _ => cur_chick,
                        };
                        card.write_umac_prph_no_grab(UREG_CHICK, new_chick);
                        card.release_nic_access();
                    }
                }
                if let Err(e) = card.kick_cpu_gen3() {
                    probe_log_fmt(format_args!(
                        "  #{} {} kick_err={}\n", idx, case.name, e
                    ));
                    continue;
                }
                // Ghi lại doorbell RX sau khi kick CPU.
                card.w32(RFH_Q0_FRBDCB_WIDX_TRG, (RFH_RX_BUF_COUNT & !7) as u32);
            }

            // ---- Vòng đợi ALIVE 400 ms (chẩn đoán AX210) ----
            let mut waited_ms: u32 = 0;
            let mut alive_ok = false;
            let mut sw_err_hw_err = false;
            let mut pc20: u32 = 0;   // UMAC PC tại ms=20
            let mut pc150: u32 = 0;  // UMAC PC tại ms=150
            let mut alive_int_handled = false;
            let mut seen_csr_int: u32 = 0;
            while waited_ms < 400 {
                // Chỉ grab_nic_access tại các mốc 20/150 ms để đọc PRPH an toàn.
                if waited_ms == 20 || waited_ms == 150 {
                    if card.grab_nic_access() {
                        match waited_ms {
                            20 => pc20 = card.read_umac_prph_no_grab(UMAC_CURRENT_PC),
                            150 => pc150 = card.read_umac_prph_no_grab(UMAC_CURRENT_PC),
                            _ => {}
                        }
                        card.release_nic_access();
                    }
                }

                // Kiểm tra gói ALIVE trên vòng RFH RX Used ring.
                if let Some((buf_virt, total_bytes)) = card.pop_next_rx_packet() {
                    if total_bytes >= 12 {
                        let pkt = unsafe { core::slice::from_raw_parts(buf_virt as *const u8, total_bytes) };
                        let cmd_id = pkt[4];
                        let group_id = pkt[5];
                        if cmd_id == MVM_CMD_ALIVE && group_id == 0 && total_bytes >= 12 {
                            let status = u16::from_le_bytes([pkt[8], pkt[9]]);
                            if status == IWL_ALIVE_STATUS_OK {
                                alive_ok = true;
                                break;
                            }
                        }
                    }
                }

                // Kiểm tra SW_ERR/HW_ERR qua CSR_INT và MSIX HW causes (0x2808).
                let csr_int = card.r32(CSR_INT);
                seen_csr_int |= csr_int;
                let msix_hw = card.r32(0x2808);
                if (csr_int & CSR_INT_BIT_ALIVE) != 0 && !alive_int_handled {
                    // Ack ngắt ALIVE và rung doorbell RX theo iwx_intr() trong if_iwx.c:9545-9552.
                    card.w32(CSR_INT, csr_int);
                    card.w32(RFH_Q0_FRBDCB_WIDX_TRG, 8);
                    alive_int_handled = true;
                }
                if (csr_int & (1u32 << 31)) != 0 {
                    card.w32(CSR_INT, 1u32 << 31);
                    card.w32(CSR_FH_INT_STATUS, u32::MAX);
                }
                if (csr_int | msix_hw) & (CSR_INT_BIT_SW_ERR | CSR_INT_BIT_HW_ERR) != 0 {
                    sw_err_hw_err = true;
                    break;
                }

                delay_ms(2);
                waited_ms += 2;
            }
            // Đọc umac_pc tại kết thúc vòng đợi (ms=400 hoặc khi break).
            let mut pc_end: u32 = 0;
            if card.grab_nic_access() {
                pc_end = card.read_umac_prph_no_grab(UMAC_CURRENT_PC);
                card.release_nic_access();
            }

            // Đọc chỉ số chẩn đoán sau khi kết thúc (ALIVE / SW_ERR / hết timeout).
            let (umac_pc, lmac_pc, boot_stage, cr_tail, iml_resp, final_csr_int, final_msix_hw) =
                if card.grab_nic_access() {
                    let umac_pc = card.read_umac_prph_no_grab(UMAC_CURRENT_PC);
                    let lmac_pc = card.read_umac_prph_no_grab(LMAC1_CURRENT_PC);
                    card.release_nic_access();
                    (umac_pc, lmac_pc, 0, 0, 0, 0, 0)
                } else {
                    (0, 0, 0, 0, 0, 0, 0)
                };

            // Đọc boot_stage, cr_tail từ prph_info DMA.
            let (boot_stage, cr_tail) = if card.prph_info_virt != 0 {
                let prph_info = card.prph_info_virt as *const u32;
                let bs = unsafe { read_volatile(prph_info) };
                let cr_tail_ptr = card.prph_info_virt as *const u8;
                let b0 = unsafe { read_volatile(cr_tail_ptr.add(3072)) };
                let b1 = unsafe { read_volatile(cr_tail_ptr.add(3073)) };
                let ct = u16::from_le_bytes([b0, b1]);
                (bs, ct as u32)
            } else {
                (0, 0)
            };

            // Đọc iml_resp (CSR 0x12C).
            let iml_resp = card.r32(0x012C);
            // Dùng seen_csr_int (đã ghi nhận trước khi ack) thay vì đọc lại CSR_INT (sẽ về 0 sau ack).
            let final_csr_int = seen_csr_int;
            let final_msix_hw = card.r32(0x2808);
            let final_msix_fh = card.r32(0x2800);
            // Đọc số frame RX đã dùng từ rx_status (offset 0).
            let rx_stts = if card.rx_status_virt != 0 {
                unsafe { read_volatile(card.rx_status_virt as *const u16) }
            } else {
                0
            };

            // Đọc thêm chẩn đoán sau mỗi case (trong grab_nic_access).
            let (load_st, chick, fh_int, fh08, hw08, pi0, pi1, ub0, ub1, rb0, rb1, rb2, rb3) =
                if card.grab_nic_access() {
                    let load_st = card.read_umac_prph_no_grab(UREG_UCODE_LOAD_STATUS);
                    let chick = card.read_umac_prph_no_grab(UREG_CHICK);
                    card.release_nic_access();
                    let fh_int = card.r32(CSR_FH_INT_STATUS);
                    let fh08 = card.r32(0x0800);
                    let hw08 = card.r32(0x0808);
                    // Đọc DMA RAM qua read_volatile.
                    let (pi0, pi1) = if card.prph_info_virt != 0 {
                        let prph_info = card.prph_info_virt as *const u32;
                        (unsafe { read_volatile(prph_info) }, unsafe { read_volatile(prph_info.add(1)) })
                    } else {
                        (0, 0)
                    };
                    let (ub0, ub1) = if card.rfh_used_bd_virt != 0 {
                        let rfh_used = card.rfh_used_bd_virt as *const u32;
                        (unsafe { read_volatile(rfh_used) }, unsafe { read_volatile(rfh_used.add(1)) })
                    } else {
                        (0, 0)
                    };
                    let (rb0, rb1, rb2, rb3) = if card.rx_buf_base_virt != 0 {
                        let rx_buf = card.rx_buf_base_virt as *const u32;
                        (
                            unsafe { read_volatile(rx_buf) },
                            unsafe { read_volatile(rx_buf.add(1)) },
                            unsafe { read_volatile(rx_buf.add(2)) },
                            unsafe { read_volatile(rx_buf.add(3)) },
                        )
                    } else {
                        (0, 0, 0, 0)
                    };
                    (load_st, chick, fh_int, fh08, hw08, pi0, pi1, ub0, ub1, rb0, rb1, rb2, rb3)
                } else {
                    (0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)
                };

            let ok_val: u8 = if alive_ok { 1 } else { 0 };
            let err_tag = if sw_err_hw_err { "SW_ERR/HW_ERR" } else if alive_ok { "" } else { "TIMEOUT" };

            // Dòng 1: kết quả chính.
            probe_log_fmt(format_args!(
                "  #{} {} ok={} pc=[0x{:08X},0x{:08X},0x{:08X}] lmac=0x{:08X} resp=0x{:X} int=0x{:08X} fh_int=0x{:08X} stts=0x{:04X} cr={} {}\n",
                idx, case.name, ok_val, pc20, pc150, pc_end, lmac_pc, iml_resp, final_csr_int, fh_int, rx_stts, cr_tail, err_tag
            ));

            // Dòng 2: DIAG chi tiết.
            probe_log_fmt(format_args!(
                "    DIAG: load=0x{:08X} chick=0x{:08X} msix28=[0x{:X},0x{:X}] msix08=[0x{:X},0x{:X}] pi=[0x{:X},0x{:X}] ub=[0x{:X},0x{:X}] rb=[0x{:X},0x{:X},0x{:X},0x{:X}]\n",
                load_st, chick, final_msix_fh, final_msix_hw, fh08, hw08, pi0, pi1, ub0, ub1, rb0, rb1, rb2, rb3
            ));

            if alive_ok {
                probe_log_fmt(format_args!("  MATCH #{} {}\n", idx, case.name));
                break; // Dừng sớm khi đạt ALIVE
            }

            // Nghỉ ngắn giữa các case để ổn định.
            delay_ms(5);
        }

        probe_log_fmt(format_args!("[NET-PROBE] Ma trận test Wi-Fi Gen 3 kết thúc\n"));
    });

    // Fallback đa card khi không có Intel Gen 3 (AX210/AX211).
    if !ran_gen3 {
        probe_scan_all_net_devices();
    }
}

// ============================================================================
// Chức năng 4 — Quét card Wi-Fi PCI/PCIe (tất cả lớp, chỉ đọc)
// ============================================================================

/// VID của hãng sản xuất card Wi-Fi PCI/PCIe phổ biến (dùng để dò bổ sung
/// những thiết bị bị gán sai lớp PCI / lớp khác lớp mạng).
const WIFI_VENDORS: [u16; 6] = [0x8086, 0x10EC, 0x14C3, 0x14E4, 0x168C, 0x17CB];

/// Số slot tối đa lưu trữ khi quét Wi-Fi; thiết bị vượt quá sẽ bị bỏ qua.
const WIFI_PROBE_MAX: usize = 32;

/// Số byte MMIO tối đa dump cho mỗi card Wi-Fi (đọc u32 căn 4, chỉ đọc).
const MMIO_DUMP_MAX: usize = 256;

/// Dump `len_bytes` (cắt xuống tối đa MMIO_DUMP_MAX, bội số của 4) từ MMIO
/// BAR vật lý `bar_phys`, đọc u32 qua ánh xạ tạm `PROBE_MMIO_VIRT` và unmap
/// sau mỗi trang. Chỉ đọc, không ghi. Ghi ra log dưới dạng hex.
fn mmio_dump_words(bar_phys: u64, len_bytes: usize) {
    let mut offset = 0usize;
    let mut remaining = len_bytes.min(MMIO_DUMP_MAX);
    while remaining >= 4 {
        let val = mmio_read32(bar_phys, offset).unwrap_or(0xFFFF_FFFF);
        if offset % 16 == 0 {
            probe_log_fmt(format_args!("  {:016X}:", bar_phys + offset as u64));
        }
        probe_log_fmt(format_args!(" {:08X}", val));
        offset += 4;
        remaining -= 4;
        if offset % 16 == 0 {
            probe_log_fmt(format_args!("\n"));
        }
    }
    if offset % 16 != 0 {
        probe_log_fmt(format_args!("\n"));
    }
}

/// Quét và dump (chỉ đọc) mọi card Wi-Fi PCI/PCIe:
///   - lớp 0x02 (Network controller, mọi subclass, bao gồm 0x80 Wireless),
///   - lớp 0x0D (Wireless controller),
///   - dò bổ sung theo VID nhóm Wi-Fi phổ biến bất kể lớp PCI.
/// In BDF, vid:did, subsys, class/subclass/prog_if, rev, irq, cmd, pmcsr,
/// PCIe link speed/width, danh sách khả năng và dump MMIO đầu tiên của mỗi card.
/// KHÔNG reset card, KHÔNG nạp firmware, KHÔNG thay trạng thái phần cứng.
pub fn probe_scan_all_wifi_controllers() {
    probe_log_fmt(format_args!("[NET-PROBE] Quét card Wi-Fi PCI/PCIe (tất cả lớp)\n"));

    let mut devs = [pci::Device {
        bus: 0,
        slot: 0,
        function: 0,
    }; WIFI_PROBE_MAX];
    let mut collected = [(0u8, 0u8, 0u8); WIFI_PROBE_MAX];
    let mut count = 0usize;
    let mut collected_len = 0usize;
    let mut skipped = 0usize;

    let mut push = |dev: pci::Device| {
        // Bỏ qua Ethernet LAN (class 0x02, subclass 0x00) để không in lặp
        // và không gắn nhãn "Wi-Fi PCI" cho card mạng dây.
        if dev.class_code() == 0x02 && dev.subclass_code() == 0x00 {
            return;
        }
        if collected[..collected_len]
            .iter()
            .any(|&(b, s, f)| b == dev.bus && s == dev.slot && f == dev.function)
        {
            return;
        }
        if count < devs.len() {
            devs[count] = dev;
            count += 1;
            collected[collected_len] = (dev.bus, dev.slot, dev.function);
            collected_len += 1;
        } else {
            skipped += 1;
        }
    };

    // Lớp 0x02 (mọi subclass) và lớp 0x0D (Wireless controller).
    pci::for_each_class(0x02, None, &mut push);
    pci::for_each_class(0x0D, None, &mut push);

    // Dò bổ sung theo VID phổ biến của hãng Wi-Fi (bất kể lớp PCI).
    // Chỉ nhận thiết bị có lớp vendor-specific/unassigned (0xFF / 0x00)
    // vì lớp 0x02 (Network) và 0x0D (Wireless) đã được quét ở trên rồi.
    pci::for_each_device(|dev| {
        let vid = dev.read(0) as u16;
        let class_code = dev.class_code();
        if WIFI_VENDORS.iter().any(|&v| v == vid)
            && (class_code == 0xFF || class_code == 0x00)
        {
            push(dev);
        }
    });

    for i in 0..count {
        let dev = devs[i];
        let id = dev.read(0);
        let vendor_id = id as u16;
        let device_id = (id >> 16) as u16;
        let class_code = dev.class_code();
        let subclass = dev.subclass_code();
        let prog_if = dev.prog_if();
        let revision = (dev.read(0x08) & 0xFF) as u8;
        let irq = dev.irq_line();
        let cmd_raw = dev.read(0x04) as u16;
        let subsys_raw = dev.read(0x2C);
        let subsys_vid = subsys_raw as u16;
        let subsys_did = (subsys_raw >> 16) as u16;
        let pmcsr = read_pmcsr(dev);

        let vendor_name = match vendor_id {
            0x8086 => "Intel",
            0x10EC => "Realtek",
            0x14C3 => "MediaTek",
            0x14E4 => "Broadcom",
            0x168C => "Qualcomm Atheros",
            0x17CB => "Qualcomm Atheros",
            _ => "Không xác định",
        };

        probe_log_fmt(format_args!(
            "Wi-Fi PCI [{}:{}.{}] vid={:04X} did={:04X} class=0x{:02X} subclass=0x{:02X} prog_if=0x{:02X} rev={} irq={} cmd=0x{:04X} ({}) subsys={:04X}:{:04X} pmcsr=0x{:08X} vendor={}\n",
            dev.bus, dev.slot, dev.function,
            vendor_id, device_id, class_code, subclass, prog_if, revision, irq,
            cmd_raw, pci_command_str(cmd_raw),
            subsys_vid, subsys_did, pmcsr, vendor_name
        ));
        log_pci_caps(dev);
        if let Some((speed, width)) = pcie_link_info(dev) {
            probe_log_fmt(format_args!(
                "  PCIe Link: speed={} width={}\n", speed, width
            ));
        }

        // --- BAR0..BAR5 (skip nửa cao khi gặp MMIO64) ---
        let mut bar_idx = 0;
        while bar_idx < 6 {
            let bar_offset = 0x10 + bar_idx * 4;
            let raw = dev.read_bar(bar_offset);
            let (btype, size) = bar_size_and_type(dev, bar_offset);
            let btype_str = match btype {
                BarType::Mmio32 => "MMIO32",
                BarType::Mmio64 => "MMIO64",
                BarType::Io => "IO",
                BarType::Invalid => "INVALID",
            };
            probe_log_fmt(format_args!(
                "  BAR{} raw={:08X} type={} size={} bytes\n",
                bar_idx, raw, btype_str, size
            ));
            if matches!(btype, BarType::Mmio64) {
                bar_idx += 2;
            } else {
                bar_idx += 1;
            }
        }

        let bar_phys = first_mmio_bar(dev);
        let mem_en = (cmd_raw & 0x02) != 0;
        let in_d0 = pmcsr == 0xFFFF_FFFF || (pmcsr & 3) == 0;
        if bar_phys != 0 && mem_en && in_d0 {
            probe_log_fmt(format_args!(
                "  MMIO BAR: phys={:016X} dump {} byte\n", bar_phys, MMIO_DUMP_MAX
            ));
            mmio_dump_words(bar_phys, MMIO_DUMP_MAX);
        } else if bar_phys != 0 {
            probe_log_fmt(format_args!("  MMIO: bỏ qua (MEM tắt hoặc đang ở D3)\n"));
        } else {
            probe_log_fmt(format_args!("  MMIO: không có BAR MMIO hợp lệ\n"));
        }
    }

    probe_log_fmt(format_args!(
        "[NET-PROBE] Quét Wi-Fi kết thúc: {} card tìm thấy; {} bị bỏ qua (vượt {})\n",
        count, skipped, WIFI_PROBE_MAX
    ));

    // --- Khối Runtime Wi-Fi: chỉ đọc từ lớp mạng, không reset/nạp firmware ---
    log_runtime_wifi();
}

/// Trạng thái runtime Wi-Fi (chỉ đọc từ `crate::network`, không reset/nạp firmware).
fn log_runtime_wifi() {
    let s = crate::network::wifi_status_snapshot();
    probe_log_fmt(format_args!(
        "Runtime Wi-Fi: present={} model={} stage={:?} state={:?} ssid={} channel={} scanned={} security={} ipv4={:?}\n",
        s.present,
        s.model,
        s.stage,
        s.state,
        s.current_ssid.as_str(),
        s.current_channel,
        s.scanned_count,
        s.current_security.short_label(),
        s.ipv4,
    ));
}
