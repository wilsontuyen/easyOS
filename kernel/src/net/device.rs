//! Lớp trừu tượng phần cứng mạng (`crate::net::device`) cho Easy OS (`#![no_std]`, không dùng `alloc`).
//! Thực hiện Bước 1:
//! - Định nghĩa trait `NetDevice` tối giản gửi/nhận raw Ethernet frame (`&[u8]`) non-blocking.
//! - Quét toàn bộ PCI bus (`0xCF8`/`0xCFC`) tìm mọi thiết bị `Class = 0x02` (Network Controller)
//!   để nhận diện "mờ" (fuzzy) theo họ kiến trúc thay vì phụ thuộc danh sách model cứng.

use crate::pci;
use x86_64::instructions::port::Port;

pub const MAX_PCI_NET_DEVICES: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NetError {
    /// Không có gói tin mới trong hàng đợi RX (non-blocking).
    WouldBlock,
    /// Vòng đệm TX đang đầy, thử lại ở chu kỳ poll kế tiếp.
    TxBusy,
    /// Cáp mạng chưa cắm hoặc PHY chưa link-up.
    #[allow(dead_code)]
    LinkDown,
    /// Độ dài khung Ethernet không hợp lệ (< 14 hoặc > 1514 byte).
    InvalidFrame,
    /// Lỗi phần cứng / DMA.
    #[allow(dead_code)]
    Hardware(&'static str),
}

/// Giao diện phần cứng mạng tối giản: chỉ gửi và nhận raw Ethernet frame (`&[u8]`).
pub trait NetDevice {
    fn driver_name(&self) -> &'static str;
    fn mac_address(&self) -> [u8; 6];
    fn is_link_up(&self) -> bool;
    /// Tắt RE/TE và dừng Bus Master DMA khi chuyển sang dò tiếp card mạng PCI kế tiếp.
    fn stop(&mut self, dev: pci::Device);
    fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError>;
    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, NetError>;
    fn rx_packets(&self) -> u64;
    fn tx_packets(&self) -> u64;
}

/// Đọc giá trị đếm hiện tại của PIT Channel 0 (tần số chuẩn 1.193182 MHz, chạy độc lập cả khi CLI).
fn read_pit_count() -> u16 {
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        Port::<u8>::new(0x43).write(0x00); // Latch counter 0
        let lo = Port::<u8>::new(0x40).read() as u16;
        let hi = Port::<u8>::new(0x40).read() as u16;
        (hi << 8) | lo
    })
}

/// Trễ chính xác ~`ms` mili-giây dựa trên bộ đếm phần cứng PIT 1.193 MHz (kèm giới hạn vòng lặp an toàn).
pub fn delay_ms(ms: u32) {
    const PIT_TICKS_PER_MS: u32 = 1193;
    const PIT_MODULO: u16 = 11931; // 100 Hz reload value
    for _ in 0..ms {
        let mut prev = read_pit_count();
        let mut accum = 0u32;
        for _ in 0..200_000 {
            let cur = read_pit_count();
            let delta = if cur <= prev {
                (prev - cur) as u32
            } else {
                (prev as u32 + PIT_MODULO as u32).saturating_sub(cur as u32)
            };
            prev = cur;
            // Nếu PIT không đổi trên phần cứng lạ, fallback sang ~1us mỗi lần đọc cổng 0x80.
            accum += if delta == 0 { 1 } else { delta.min(600) };
            if accum >= PIT_TICKS_PER_MS {
                break;
            }
            unsafe {
                let _ = Port::<u8>::new(0x80).read();
            }
        }
    }
}

/// Chờ tối đa `max_ms` mili-giây để PHY ổn định link; trả về `true` ngay lập tức nếu `is_link_up()` đã bật.
pub fn wait_link_up_ms(dev: &dyn NetDevice, max_ms: u32) -> bool {
    if dev.is_link_up() {
        return true;
    }
    let step = 10u32;
    let mut waited = 0u32;
    while waited < max_ms {
        let chunk = step.min(max_ms - waited);
        delay_ms(chunk);
        waited += chunk;
        if dev.is_link_up() {
            return true;
        }
    }
    dev.is_link_up()
}

/// Phân loại mờ (fuzzy) họ hãng sản xuất chip Wi-Fi PCIe trên laptop theo PCI Vendor ID.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WifiVendorFamily {
    /// Intel Wireless (`0x8086` — họ `iwlwifi`: AC 7260/7265/8265/9260/9560, Wi-Fi 6/6E AX200/AX201/AX210/AX211).
    Intel,
    /// Realtek Wireless (`0x10EC` — họ `rtw88` / `rtw89`: RTL8821CE, RTL8822CE, RTL8852AE/BE/CE).
    Realtek,
    /// MediaTek / Ralink (`0x14C3`, `0x1814` — họ `mt76`: MT7921, MT7922, MT7630E).
    MediaTek,
    /// Qualcomm Atheros (`0x168C`, `0x17CB` — họ `ath9k` / `ath10k` / `ath11k`: QCA9377, QCA6174, QCNFA765).
    QualcommAtheros,
    /// Broadcom Wireless (`0x14E4` — họ `brcmfmac` / `wl`: BCM4352, BCM4360).
    Broadcom,
    /// Hãng Wi-Fi PCIe khác.
    Other(u16),
}

impl WifiVendorFamily {
    pub const fn from_vendor(vendor_id: u16) -> Self {
        match vendor_id {
            0x8086 => Self::Intel,
            0x10EC => Self::Realtek,
            0x14C3 | 0x1814 => Self::MediaTek,
            0x168C | 0x17CB => Self::QualcommAtheros,
            0x14E4 => Self::Broadcom,
            other => Self::Other(other),
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Intel => "Intel Wireless (iwlwifi)",
            Self::Realtek => "Realtek Wireless (rtw88/89)",
            Self::MediaTek => "MediaTek Wireless (mt76)",
            Self::QualcommAtheros => "Qualcomm Atheros Wireless",
            Self::Broadcom => "Broadcom Wireless",
            Self::Other(_) => "Generic PCIe Wireless",
        }
    }
}

/// Thông tin một thiết bị PCI thuộc lớp mạng (`Class = 0x02` hoặc Wireless `0x0D`).
#[derive(Clone, Copy, Debug)]
pub struct PciNetInfo {
    pub dev: pci::Device,
    pub vendor_id: u16,
    pub device_id: u16,
    pub class_code: u8,
    pub subclass: u8,
    pub prog_if: u8,
    pub revision: u8,
    pub bar0: u32,
    pub mmio_base: Option<u64>,
    pub io_base: Option<u16>,
    pub irq: u8,
}

impl PciNetInfo {
    pub const fn empty() -> Self {
        Self {
            dev: pci::Device {
                bus: 0,
                slot: 0,
                function: 0,
            },
            vendor_id: 0,
            device_id: 0,
            class_code: 0,
            subclass: 0,
            prog_if: 0,
            revision: 0,
            bar0: 0,
            mmio_base: None,
            io_base: None,
            irq: 0xFF,
        }
    }

    pub fn is_ethernet(&self) -> bool {
        self.class_code == 0x02 && self.subclass == 0x00
    }

    /// Kiểm tra thiết bị có phải bộ điều khiển mạng không dây (Wi-Fi / 802.11) hay không:
    /// - `Class = 0x02, Subclass = 0x80` (chuẩn PCIe WLAN trên Intel `iwlwifi`, Realtek `rtw88/89`, MediaTek, Atheros, Broadcom)
    /// - `Class = 0x0D, Subclass = 0x20 | 0x21 | 0x80` (PCI Wireless Controller 802.11a/b/other)
    pub fn is_wifi(&self) -> bool {
        (self.class_code == 0x02 && self.subclass == 0x80)
            || (self.class_code == 0x0D && matches!(self.subclass, 0x20 | 0x21 | 0x80))
    }

    /// Trả về họ phần cứng Wi-Fi (nếu thiết bị là bộ điều khiển Wi-Fi).
    pub fn wifi_vendor_family(&self) -> Option<WifiVendorFamily> {
        self.is_wifi()
            .then(|| WifiVendorFamily::from_vendor(self.vendor_id))
    }
}

fn decode_bars(dev: pci::Device) -> (Option<u64>, Option<u16>) {
    let mut mmio = None;
    let mut io = None;
    let mut offset = 0x10u8;
    while offset <= 0x24 {
        let bar = dev.read(offset);
        if bar & 1 != 0 {
            let port = bar & !0x3;
            if io.is_none() && (0x100..=0xFF00).contains(&port) {
                io = Some(port as u16);
            }
            offset += 4;
        } else {
            let is_64 = (bar & 0x6) == 0x4;
            let low = (bar & !0xF) as u64;
            let high = if is_64 && offset <= 0x20 {
                dev.read(offset + 4) as u64
            } else {
                0
            };
            let phys = (high << 32) | low;
            if mmio.is_none() && phys != 0 {
                mmio = Some(phys);
            }
            offset += if is_64 { 8 } else { 4 };
        }
    }
    (mmio, io)
}

/// Đánh thức thiết bị PCI từ trạng thái tiết kiệm điện D1/D2/D3hot về D0 qua PCI PM Capability.
pub fn wake_pci_d0(dev: pci::Device) {
    let status = (dev.read(0x04) >> 16) as u16;
    if status & 0x0010 == 0 {
        return;
    }
    let mut cap = (dev.read(0x34) & 0xFC) as u8;
    for _ in 0..16 {
        if cap < 0x40 {
            break;
        }
        let header = dev.read(cap);
        if (header & 0xFF) as u8 == 0x01 {
            let pmcsr = dev.read(cap + 4);
            if pmcsr & 0x03 != 0 {
                let d0 = (pmcsr & !0x03) | 0x8000;
                x86_64::instructions::interrupts::without_interrupts(|| unsafe {
                    let addr = 0x8000_0000u32
                        | (dev.bus as u32) << 16
                        | (dev.slot as u32) << 11
                        | (dev.function as u32) << 8
                        | ((cap + 4) as u32 & 0xFC);
                    Port::<u32>::new(0xCF8).write(addr);
                    Port::<u32>::new(0xCFC).write(d0);
                });
                for _ in 0..15_000 {
                    unsafe {
                        let _ = Port::<u8>::new(0x80).read();
                    }
                }
            }
            break;
        }
        cap = ((header >> 8) & 0xFC) as u8;
    }
}

/// Quét toàn bộ PCI bus (`0xCF8`/`0xCFC`) tìm mọi thiết bị có `Class = 0x02` (Network Controller).
/// Trả về số lượng thiết bị tìm thấy (tối đa `out.len()`).
pub fn pci_scan_network(out: &mut [PciNetInfo]) -> usize {
    let mut count = 0;
    for bus in 0..=255u8 {
        for slot in 0..32u8 {
            let first = pci::Device {
                bus,
                slot,
                function: 0,
            };
            let first_id = first.read(0);
            if (first_id as u16) == 0xFFFF {
                continue;
            }
            let functions = if first.read(0x0C) & 0x0080_0000 != 0 {
                8
            } else {
                1
            };
            for function in 0..functions {
                let dev = pci::Device {
                    bus,
                    slot,
                    function,
                };
                let id = dev.read(0);
                let vendor_id = id as u16;
                let device_id = (id >> 16) as u16;
                if vendor_id == 0xFFFF {
                    continue;
                }
                let class_reg = dev.read(0x08);
                let class_code = (class_reg >> 24) as u8;
                let subclass = (class_reg >> 16) as u8;
                let is_net_class = class_code == 0x02;
                let is_wlan_class =
                    class_code == 0x0D && matches!(subclass, 0x20 | 0x21 | 0x80);
                if !is_net_class && !is_wlan_class {
                    continue;
                }
                let prog_if = (class_reg >> 8) as u8;
                let revision = (class_reg & 0xFF) as u8;
                let bar0 = dev.read(0x10);
                let (mmio_base, io_base) = decode_bars(dev);
                let irq = dev.irq_line();
                if count < out.len() {
                    out[count] = PciNetInfo {
                        dev,
                        vendor_id,
                        device_id,
                        class_code,
                        subclass,
                        prog_if,
                        revision,
                        bar0,
                        mmio_base,
                        io_base,
                        irq,
                    };
                    count += 1;
                }
            }
        }
    }
    count
}
