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

/// Thông tin một thiết bị PCI thuộc lớp mạng (`Class = 0x02`).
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
                if class_code != 0x02 {
                    continue;
                }
                let subclass = (class_reg >> 16) as u8;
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
