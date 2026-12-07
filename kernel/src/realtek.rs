//! Realtek PCI / PCIe Ethernet driver (polling, `#![no_std]`).
//! Supports:
//! - Realtek RTL8111 / RTL8168 / RTL8169 / RTL8101E / RTL8136 PCIe & PCI GbE/FE (C+ descriptor ring)
//! - Realtek RTL8125 / RTL8126 PCIe 2.5GbE / 5GbE (descriptor ring + 0x90 TxPoll)
//! - Realtek RTL8139 PCI 10/100 Fast Ethernet (4-slot TX + ring RX, including QEMU `-device rtl8139`)

use crate::{
    net::device::{wake_pci_d0, NetDevice, NetError, PciNetInfo},
    pci, pcnet,
};
use core::{
    ptr::{addr_of, addr_of_mut, read_volatile, write_volatile},
    sync::atomic::{fence, Ordering},
};
use x86_64::{
    instructions::port::Port,
    structures::paging::{Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB, Translate},
    PhysAddr, VirtAddr,
};

const MMIO_BASE: u64 = 0xffff_c000_0200_0000;
const RING_LEN: usize = 16;
const BUF_SIZE: usize = 2048;
const RX8139_RING_BYTES: usize = 8192;
const RX8139_ALLOC_BYTES: usize = 16384; // 8K + 16 + >2K wrap slack (4 contiguous pages)

const DESC_OWN: u32 = 1 << 31;
const DESC_EOR: u32 = 1 << 30;
const DESC_FS: u32 = 1 << 29;
const DESC_LS: u32 = 1 << 28;
const DESC_RX_RES: u32 = 1 << 21;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct RtlDesc {
    opts1: u32,
    opts2: u32,
    addr: u64,
}

const ZERO_DESC: RtlDesc = RtlDesc {
    opts1: 0,
    opts2: 0,
    addr: 0,
};

#[repr(C, align(4096))]
struct DescRing([RtlDesc; RING_LEN]);

#[repr(C, align(2048))]
#[derive(Clone, Copy)]
struct PacketBuf([u8; BUF_SIZE]);

#[repr(C, align(4096))]
struct Rx8139Buf([u8; RX8139_ALLOC_BYTES]);

static mut RX_RING: DescRing = DescRing([ZERO_DESC; RING_LEN]);
static mut TX_RING: DescRing = DescRing([ZERO_DESC; RING_LEN]);
static mut RX_BUFS: [PacketBuf; RING_LEN] = [PacketBuf([0; BUF_SIZE]); RING_LEN];
static mut TX_BUFS: [PacketBuf; RING_LEN] = [PacketBuf([0; BUF_SIZE]); RING_LEN];
static mut RX_8139: Rx8139Buf = Rx8139Buf([0; RX8139_ALLOC_BYTES]);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ChipKind {
    Rtl8139,
    Rtl8168,
    Rtl8125,
}

impl ChipKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rtl8139 => "RTL8139",
            Self::Rtl8168 => "RTL8168/8169",
            Self::Rtl8125 => "RTL8125",
        }
    }
}

#[derive(Clone, Copy)]
enum RegSpace {
    Io(u16),
    Mmio(u64),
}

impl RegSpace {
    #[inline]
    fn r8(self, offset: usize) -> u8 {
        unsafe {
            match self {
                Self::Io(base) => Port::<u8>::new(base + offset as u16).read(),
                Self::Mmio(base) => read_volatile((base + offset as u64) as *const u8),
            }
        }
    }

    #[inline]
    fn w8(self, offset: usize, val: u8) {
        unsafe {
            match self {
                Self::Io(base) => Port::<u8>::new(base + offset as u16).write(val),
                Self::Mmio(base) => write_volatile((base + offset as u64) as *mut u8, val),
            }
        }
    }

    #[inline]
    fn r16(self, offset: usize) -> u16 {
        unsafe {
            match self {
                Self::Io(base) => Port::<u16>::new(base + offset as u16).read(),
                Self::Mmio(base) => read_volatile((base + offset as u64) as *const u16),
            }
        }
    }

    #[inline]
    fn w16(self, offset: usize, val: u16) {
        unsafe {
            match self {
                Self::Io(base) => Port::<u16>::new(base + offset as u16).write(val),
                Self::Mmio(base) => write_volatile((base + offset as u64) as *mut u16, val),
            }
        }
    }

    #[inline]
    fn r32(self, offset: usize) -> u32 {
        unsafe {
            match self {
                Self::Io(base) => Port::<u32>::new(base + offset as u16).read(),
                Self::Mmio(base) => read_volatile((base + offset as u64) as *const u32),
            }
        }
    }

    #[inline]
    fn w32(self, offset: usize, val: u32) {
        unsafe {
            match self {
                Self::Io(base) => Port::<u32>::new(base + offset as u16).write(val),
                Self::Mmio(base) => write_volatile((base + offset as u64) as *mut u32, val),
            }
        }
    }
}

pub struct RealtekCard {
    regs: RegSpace,
    pub kind: ChipKind,
    pub product_id: u16,
    pub mac: [u8; 6],
    rx_idx: usize,
    tx_idx: usize,
    rx_buf_phys: [u64; RING_LEN],
    tx_buf_phys: [u64; RING_LEN],
    rx8139_phys: u32,
    pub received: u64,
    pub sent: u64,
    pub dropped: u64,
}

pub fn classify_pci_id(vendor: u16, product: u16, class: u8, subclass: u8) -> Option<ChipKind> {
    if class != 0x02 || subclass != 0x00 {
        return None;
    }
    match (vendor, product) {
        (0x10EC, 0x8139 | 0x8138) | (0x1186, 0x1300) => Some(ChipKind::Rtl8139),
        (0x10EC, 0x8125 | 0x8126 | 0x3000 | 0x5000) => Some(ChipKind::Rtl8125),
        (0x10EC, _) | (0x1186, 0x4300) => Some(ChipKind::Rtl8168),
        _ => None,
    }
}

fn find_realtek_nic() -> Option<(pci::Device, ChipKind, u16, u16)> {
    for bus in 0..=255 {
        for slot in 0..32 {
            let first = pci::Device { bus, slot, function: 0 };
            if first.read(0) as u16 == 0xffff {
                continue;
            }
            let functions = if first.read(12) & 0x0080_0000 != 0 { 8 } else { 1 };
            for function in 0..functions {
                let dev = pci::Device { bus, slot, function };
                let id = dev.read(0);
                let vendor = id as u16;
                let product = (id >> 16) as u16;
                if vendor == 0xffff {
                    continue;
                }
                if let Some(kind) = classify_pci_id(vendor, product, dev.class_code(), dev.subclass_code()) {
                    return Some((dev, kind, vendor, product));
                }
            }
        }
    }
    None
}

fn io_delay(loops: usize) {
    for _ in 0..loops {
        unsafe {
            let _ = Port::<u8>::new(0x80).read();
        }
    }
}

fn find_io_bar(dev: pci::Device) -> Option<u16> {
    let mut offset = 0x10u8;
    while offset <= 0x24 {
        let bar = dev.read(offset);
        if bar & 1 != 0 {
            let port = bar & !0x3;
            if (0x100..=0xFF00).contains(&port) {
                return Some(port as u16);
            }
            offset += 4;
        } else {
            let is_64 = (bar & 0x6) == 0x4;
            offset += if is_64 { 8 } else { 4 };
        }
    }
    None
}

fn find_mmio_bar(dev: pci::Device) -> Option<u64> {
    let mut offset = 0x10u8;
    while offset <= 0x24 {
        let bar = dev.read(offset);
        if bar & 1 != 0 {
            offset += 4;
            continue;
        }
        let is_64 = (bar & 0x6) == 0x4;
        let low = (bar & !0xF) as u64;
        let high = if is_64 && offset <= 0x20 {
            dev.read(offset + 4) as u64
        } else {
            0
        };
        let phys = (high << 32) | low;
        if phys != 0 {
            return Some(phys);
        }
        offset += if is_64 { 8 } else { 4 };
    }
    None
}

fn map_mmio(mapper: &mut OffsetPageTable<'_>, phys: u64, size: u64) -> Result<u64, &'static str> {
    let start = phys & !4095;
    let end = (phys + size + 4095) & !4095;
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::WRITE_THROUGH
        | PageTableFlags::NO_EXECUTE;
    let mut frames = crate::memory::FRAME_ALLOCATOR.lock();
    for offset in (0..end - start).step_by(4096) {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(MMIO_BASE + offset));
        let frame = PhysFrame::containing_address(PhysAddr::new(start + offset));
        if let Some(existing) = mapper.translate_addr(page.start_address()) {
            if existing != frame.start_address() {
                return Err("Realtek: MMIO virtual region already mapped elsewhere");
            }
            continue;
        }
        unsafe {
            mapper
                .map_to(page, frame, flags, &mut *frames)
                .map_err(|_| "Realtek: MMIO page mapping failed")?
                .flush();
        }
    }
    Ok(MMIO_BASE + (phys - start))
}

fn dma_phys_contiguous(
    mapper: &OffsetPageTable<'_>,
    ptr: *const u8,
    len: usize,
    require_32bit: bool,
) -> Result<u64, &'static str> {
    let base_virt = VirtAddr::from_ptr(ptr);
    let first = mapper
        .translate_addr(base_virt)
        .ok_or("Realtek: unmapped DMA buffer")?
        .as_u64();
    let mut checked = ((first + 4096) & !4095) - first;
    while checked < len as u64 {
        let p = mapper
            .translate_addr(base_virt + checked)
            .ok_or("Realtek: unmapped DMA page")?
            .as_u64();
        if p != first + checked {
            return Err("Realtek: non-contiguous DMA buffer");
        }
        checked += 4096;
    }
    let last = mapper
        .translate_addr(base_virt + (len as u64 - 1))
        .ok_or("Realtek: unmapped DMA tail")?
        .as_u64();
    if last != first + len as u64 - 1 {
        return Err("Realtek: fragmented DMA range");
    }
    if require_32bit && last > u32::MAX as u64 {
        return Err("Realtek: 32-bit DMA address out of range");
    }
    Ok(first)
}

/// Wake Ethernet PHY from IEEE 802.3 BMCR power-down if BIOS left it powered off.
/// Leaves PHY untouched if already awake so an active link does not renegotiate.
fn wake_phy_8168(regs: RegSpace) {
    regs.w32(0x60, 0); // Read MDIO reg 0 (BMCR)
    for _ in 0..20_000 {
        let val = regs.r32(0x60);
        if val & 0x8000_0000 != 0 {
            let bmcr = (val & 0xFFFF) as u16;
            if bmcr != 0xFFFF && (bmcr & 0x0800) != 0 {
                let awake = (bmcr & !0x0800) | 0x1200; // Clear PowerDown, AutoNeg + Restart AN
                regs.w32(0x60, 0x8000_0000 | (awake as u32));
                for _ in 0..20_000 {
                    if regs.r32(0x60) & 0x8000_0000 == 0 {
                        break;
                    }
                    core::hint::spin_loop();
                }
            }
            break;
        }
        core::hint::spin_loop();
    }
}

impl RealtekCard {
    pub fn probe_fuzzy(
        info: &PciNetInfo,
        mapper: &mut OffsetPageTable<'_>,
    ) -> Result<Option<Self>, &'static str> {
        let Some(kind) = classify_pci_id(info.vendor_id, info.device_id, info.class_code, info.subclass) else {
            return Ok(None);
        };
        Self::init_device(info.dev, kind, info.vendor_id, info.device_id, mapper).map(Some)
    }

    #[allow(dead_code)]
    pub fn init(mapper: &mut OffsetPageTable<'_>) -> Result<Option<Self>, &'static str> {
        let Some((device, kind, vendor, product)) = find_realtek_nic() else {
            return Ok(None);
        };
        Self::init_device(device, kind, vendor, product, mapper).map(Some)
    }

    fn init_device(
        device: pci::Device,
        kind: ChipKind,
        vendor: u16,
        product: u16,
        mapper: &mut OffsetPageTable<'_>,
    ) -> Result<Self, &'static str> {
        wake_pci_d0(device);

        let cmd = device.read(4) as u16;
        // Enable I/O + Memory space, disable INTx; enable Bus Master after rings/buffers are ready.
        device.command((cmd | 0x0403) & !0x0004);

        let regs = match kind {
            ChipKind::Rtl8139 => {
                if let Some(port) = find_io_bar(device) {
                    RegSpace::Io(port)
                } else if let Some(phys) = find_mmio_bar(device) {
                    RegSpace::Mmio(map_mmio(mapper, phys, 0x100)?)
                } else {
                    return Err("RTL8139: no valid PCI BAR");
                }
            }
            ChipKind::Rtl8168 | ChipKind::Rtl8125 => {
                let span = if kind == ChipKind::Rtl8125 { 0x8000 } else { 0x1000 };
                if let Some(phys) = find_mmio_bar(device) {
                    RegSpace::Mmio(map_mmio(mapper, phys, span)?)
                } else if kind != ChipKind::Rtl8125 {
                    if let Some(port) = find_io_bar(device) {
                        RegSpace::Io(port)
                    } else {
                        return Err("Realtek: no valid PCI MMIO/IO BAR");
                    }
                } else {
                    return Err("RTL8125: no valid 64-bit MMIO BAR");
                }
            }
        };

        let mut card = Self {
            regs,
            kind,
            product_id: product,
            mac: [0; 6],
            rx_idx: 0,
            tx_idx: 0,
            rx_buf_phys: [0; RING_LEN],
            tx_buf_phys: [0; RING_LEN],
            rx8139_phys: 0,
            received: 0,
            sent: 0,
            dropped: 0,
        };

        match kind {
            ChipKind::Rtl8139 => card.init_8139(mapper, device, cmd)?,
            ChipKind::Rtl8168 | ChipKind::Rtl8125 => card.init_gbe(mapper, device, cmd)?,
        }

        crate::serial_println!(
            "[NET] Realtek {} ({:04x}:{:04x}) ready PCI {}:{}:{} MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} link={}",
            kind.label(),
            vendor,
            product,
            device.bus,
            device.slot,
            device.function,
            card.mac[0],
            card.mac[1],
            card.mac[2],
            card.mac[3],
            card.mac[4],
            card.mac[5],
            card.is_link_up()
        );
        Ok(card)
    }

    fn soft_reset(&self) -> Result<(), &'static str> {
        self.regs.w8(0x37, 0x10); // CR = RST
        for _ in 0..1_000_000 {
            if self.regs.r8(0x37) & 0x10 == 0 {
                io_delay(1_000);
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err("Realtek: software reset timeout")
    }

    fn read_mac(&mut self) -> Result<(), &'static str> {
        // Read via two 32-bit reads first (some PCIe revisions require dword reads on MMIO IDR),
        // falling back to byte reads if needed.
        let low = self.regs.r32(0x00).to_le_bytes();
        let high = self.regs.r32(0x04).to_le_bytes();
        self.mac = [low[0], low[1], low[2], low[3], high[0], high[1]];
        if self.mac == [0; 6] || self.mac == [0xFF; 6] {
            for i in 0..6 {
                self.mac[i] = self.regs.r8(i);
            }
        }
        if (self.mac == [0; 6] || self.mac == [0xFF; 6]) && self.kind == ChipKind::Rtl8125 {
            let bkp_lo = self.regs.r32(0x19E0).to_le_bytes();
            let bkp_hi = self.regs.r16(0x19E4).to_le_bytes();
            self.mac = [bkp_lo[0], bkp_lo[1], bkp_lo[2], bkp_lo[3], bkp_hi[0], bkp_hi[1]];
        }
        if self.mac == [0; 6] || self.mac == [0xFF; 6] || (self.mac[0] & 1) != 0 {
            return Err("Realtek: invalid MAC address");
        }
        Ok(())
    }

    fn init_8139(
        &mut self,
        mapper: &OffsetPageTable<'_>,
        device: pci::Device,
        cmd: u16,
    ) -> Result<(), &'static str> {
        self.regs.w8(0x52, 0x00); // CONFIG1 = power on
        self.soft_reset()?;
        self.read_mac()?;

        let rx_phys = unsafe {
            dma_phys_contiguous(mapper, addr_of!(RX_8139.0).cast(), RX8139_ALLOC_BYTES, true)?
        } as u32;
        self.rx8139_phys = rx_phys;
        for i in 0..4 {
            self.tx_buf_phys[i] = unsafe {
                dma_phys_contiguous(mapper, addr_of!(TX_BUFS[i].0).cast(), BUF_SIZE, true)?
            };
        }
        unsafe {
            (*addr_of_mut!(RX_8139.0)).fill(0);
        }
        fence(Ordering::SeqCst);

        self.regs.w8(0x50, 0xC0); // Unlock config
        self.regs.w32(0x08, u32::MAX); // MAR0..3
        self.regs.w32(0x0C, u32::MAX); // MAR4..7
        self.regs.w8(0x50, 0x00); // Lock config

        self.regs.w16(0x3C, 0x0000); // IMR = polling only
        self.regs.w16(0x3E, 0xFFFF); // Clear ISR
        self.regs.w32(0x30, rx_phys); // RBSTART
        self.regs.w16(0x38, 0xFFF0); // CAPR = -16

        device.command(cmd | 0x0407); // Enable Bus Master + Memory + I/O, keep INTx off
        self.regs.w8(0x37, 0x0C); // Enable RE | TE BEFORE writing TCR/RCR
        self.regs.w32(0x40, 0x0300_0700); // TCR: standard IFG, 1024B DMA burst
        self.regs.w32(0x44, 0x0000_E70E); // RCR: no early threshold, 8K ring (WRAP=0), AB|AM|APM
        Ok(())
    }

    fn init_gbe(
        &mut self,
        mapper: &OffsetPageTable<'_>,
        device: pci::Device,
        cmd: u16,
    ) -> Result<(), &'static str> {
        let is_8125 = self.kind == ChipKind::Rtl8125;
        let is_legacy_8169 = matches!(self.product_id, 0x8169 | 0x8167 | 0x8129 | 0x4300);

        // Wake PLL/PM & exit OOB (Out-Of-Band WoL MCU) BEFORE reset so MAC/PHY hand control to OS!
        self.regs.w8(0x50, 0xC0);
        let pmch = self.regs.r8(0x6F);
        self.regs.w8(0x6F, pmch | 0xC0);
        self.regs.w8(0x50, 0x00);
        if !is_legacy_8169 {
            let mcu = self.regs.r8(0xD3);
            self.regs.w8(0xD3, mcu & !(1 << 7)); // Clear NOW_IS_OOB
        }

        self.soft_reset()?;
        if !is_legacy_8169 {
            let mcu = self.regs.r8(0xD3);
            self.regs.w8(0xD3, mcu & !(1 << 7)); // Ensure NOW_IS_OOB stays clear post-reset
            let misc = self.regs.r32(0xF0);
            self.regs.w32(0xF0, misc & !(1 << 19)); // Clear RXDV_GATED_EN
        }
        if !is_8125 {
            wake_phy_8168(self.regs);
        }
        self.read_mac()?;

        if is_8125 {
            self.regs.w8(0x34, 0x00); // INT_CFG0_8125 = 0
            self.regs.w32(0x38, 0); // IntrMask_8125 = 0
            self.regs.w32(0x3C, u32::MAX); // IntrStatus_8125 clear
            self.regs.w32(0x4500, 0); // RSS_CTRL_8125 = 0 (route all frames to queue 0)
            self.regs.w16(0x4800, 0); // Q_NUM_CTRL_8125 = 0 (single queue)
        } else {
            self.regs.w16(0x3C, 0x0000); // IMR = 0
            self.regs.w16(0x3E, 0xFFFF); // ISR clear
        }

        let rx_ring_phys = unsafe {
            dma_phys_contiguous(
                mapper,
                addr_of!(RX_RING.0).cast(),
                RING_LEN * core::mem::size_of::<RtlDesc>(),
                false,
            )?
        };
        let tx_ring_phys = unsafe {
            dma_phys_contiguous(
                mapper,
                addr_of!(TX_RING.0).cast(),
                RING_LEN * core::mem::size_of::<RtlDesc>(),
                false,
            )?
        };
        if (rx_ring_phys & 0xFF) != 0 || (tx_ring_phys & 0xFF) != 0 {
            return Err("Realtek: descriptor ring not 256-byte aligned");
        }

        let mut high_dma = (rx_ring_phys >> 32) != 0 || (tx_ring_phys >> 32) != 0;
        unsafe {
            for i in 0..RING_LEN {
                let rb = dma_phys_contiguous(mapper, addr_of!(RX_BUFS[i].0).cast(), BUF_SIZE, false)?;
                let tb = dma_phys_contiguous(mapper, addr_of!(TX_BUFS[i].0).cast(), BUF_SIZE, false)?;
                high_dma |= (rb >> 32) != 0 || (tb >> 32) != 0;
                self.rx_buf_phys[i] = rb;
                self.tx_buf_phys[i] = tb;
                let eor = if i == RING_LEN - 1 { DESC_EOR } else { 0 };
                write_volatile(
                    addr_of_mut!(RX_RING.0[i]),
                    RtlDesc {
                        opts1: DESC_OWN | eor | (BUF_SIZE as u32),
                        opts2: 0,
                        addr: rb,
                    },
                );
                write_volatile(
                    addr_of_mut!(TX_RING.0[i]),
                    RtlDesc {
                        opts1: eor,
                        opts2: 0,
                        addr: tb,
                    },
                );
            }
        }
        fence(Ordering::SeqCst);

        self.regs.w8(0x50, 0xC0); // Unlock config registers
        self.regs.w32(0x08, u32::MAX); // MAR0..3: accept multicast/broadcast (WSD/NetBIOS/ARP)
        self.regs.w32(0x0C, u32::MAX); // MAR4..7
        self.regs.w16(0xDA, BUF_SIZE as u16); // RxMaxSize = 2048
        self.regs.w8(0xEC, 0x3B); // MaxTxPacketSize / EarlyTx threshold

        let cp = self.regs.r16(0xE0);
        let mut cp_new = cp & !0x0060; // Disable RxChkSum (bit 5) & RxVLAN strip (bit 6)
        if !is_8125 {
            cp_new |= 0x0008; // PCIMulRW
            if high_dma {
                cp_new |= 0x0010; // DAC (64-bit PCI addressing)
            }
        }
        self.regs.w16(0xE0, cp_new);

        // Write High 32 bits before Low 32 bits (per Realtek / Linux r8169 hardware requirement).
        self.regs.w32(0x24, (tx_ring_phys >> 32) as u32);
        self.regs.w32(0x20, tx_ring_phys as u32);
        self.regs.w32(0x2C, 0);
        self.regs.w32(0x28, 0);
        self.regs.w32(0xE8, (rx_ring_phys >> 32) as u32);
        self.regs.w32(0xE4, rx_ring_phys as u32);
        self.regs.w8(0x50, 0x00); // Lock config registers

        device.command(cmd | 0x0407); // Enable Bus Master + Memory + I/O, keep INTx off

        // Enable RE | TE BEFORE programming TCR and RCR (required by RTL8168/8169 silicon).
        self.regs.w8(0x37, 0x0C);
        self.regs.w32(0x40, 0x0300_0700); // TCR: standard IFG, 1024B max DMA burst
        if is_legacy_8169 {
            self.regs.w32(0x44, 0x0000_E70E);
            self.regs.w16(0x3C, 0);
        } else {
            // Preserve RTL8168 / RTL8136 / RTL8125 upper hardware bits (RX128_INT_EN / fetch tuning)
            // instead of overwriting with RTL8169's 0xE000 FIFO threshold!
            let rcr = self.regs.r32(0x44);
            self.regs.w32(0x44, (rcr & !0x0000_003F) | 0x0000_070E);
            if is_8125 {
                self.regs.w32(0x38, 0);
            } else {
                self.regs.w16(0x3C, 0);
            }
            // Ungate RXDV_GATED_EN (MISC 0xF0 bit 19) & NOW_IS_OOB (MCU 0xD3 bit 7) AFTER RE|TE
            // (matches Linux r8169 `rtl_disable_rxdvgate` — without this, RTL8168E..H & RTL8125 drop 100% of RX!).
            let mcu = self.regs.r8(0xD3);
            self.regs.w8(0xD3, mcu & !(1 << 7));
            let misc = self.regs.r32(0xF0);
            self.regs.w32(0xF0, misc & !(1 << 19));
            io_delay(2_000);
        }
        Ok(())
    }

    pub fn send(&mut self, frame: &[u8]) -> Result<(), &'static str> {
        if !(14..=1514).contains(&frame.len()) {
            return Err("Realtek: invalid Ethernet frame size");
        }
        match self.kind {
            ChipKind::Rtl8139 => self.send_8139(frame),
            ChipKind::Rtl8168 | ChipKind::Rtl8125 => self.send_gbe(frame),
        }
    }

    fn send_8139(&mut self, frame: &[u8]) -> Result<(), &'static str> {
        let slot = self.tx_idx % 4;
        let tsd_off = 0x10 + slot * 4;
        let tsad_off = 0x20 + slot * 4;
        // Bit 13 (OWN) == 1 means host owns the descriptor (DMA of previous packet completed).
        if self.regs.r32(tsd_off) & 0x2000 == 0 {
            return Err("RTL8139: TX slot busy");
        }
        let size = frame.len().max(60);
        unsafe {
            let dst = addr_of_mut!(TX_BUFS[slot].0).cast::<u8>();
            for i in 0..size {
                write_volatile(dst.add(i), frame.get(i).copied().unwrap_or(0));
            }
        }
        fence(Ordering::Release);
        self.regs.w32(tsad_off, self.tx_buf_phys[slot] as u32);
        self.regs.w32(tsd_off, (size as u32) & 0x1FFF); // Clears bit 13 (OWN) -> triggers DMA TX
        self.tx_idx = (slot + 1) % 4;
        self.sent += 1;
        pcnet::note_tx();
        Ok(())
    }

    fn send_gbe(&mut self, frame: &[u8]) -> Result<(), &'static str> {
        let slot = self.tx_idx;
        unsafe {
            let desc = addr_of_mut!(TX_RING.0[slot]);
            if read_volatile(addr_of!((*desc).opts1)) & DESC_OWN != 0 {
                return Err("Realtek: TX ring full");
            }
            let size = frame.len().max(60);
            let dst = addr_of_mut!(TX_BUFS[slot].0).cast::<u8>();
            for i in 0..size {
                write_volatile(dst.add(i), frame.get(i).copied().unwrap_or(0));
            }
            let eor = if slot == RING_LEN - 1 { DESC_EOR } else { 0 };
            write_volatile(addr_of_mut!((*desc).addr), self.tx_buf_phys[slot]);
            write_volatile(addr_of_mut!((*desc).opts2), 0);
            fence(Ordering::Release);
            write_volatile(
                addr_of_mut!((*desc).opts1),
                DESC_OWN | eor | DESC_FS | DESC_LS | (size as u32),
            );
        }
        fence(Ordering::SeqCst);
        if self.kind == ChipKind::Rtl8125 {
            self.regs.w16(0x90, 0x0001); // TxPoll_8125: queue 0
        } else {
            self.regs.w8(0x38, 0x40); // TPPoll: NPQ
        }
        self.tx_idx = (slot + 1) % RING_LEN;
        self.sent += 1;
        pcnet::note_tx();
        Ok(())
    }

    pub fn receive(&mut self, output: &mut [u8]) -> Option<usize> {
        match self.kind {
            ChipKind::Rtl8139 => self.receive_8139(output),
            ChipKind::Rtl8168 | ChipKind::Rtl8125 => self.receive_gbe(output),
        }
    }

    fn receive_8139(&mut self, output: &mut [u8]) -> Option<usize> {
        // CR bit 0 (BUFE) == 1 when RX ring is empty.
        if self.regs.r8(0x37) & 0x01 != 0 {
            return None;
        }
        fence(Ordering::Acquire);
        let off = self.rx_idx;
        let (status, pkt_len) = unsafe {
            let ring = addr_of!(RX_8139.0).cast::<u8>();
            let s0 = read_volatile(ring.add(off)) as u16;
            let s1 = read_volatile(ring.add((off + 1) % RX8139_RING_BYTES)) as u16;
            let l0 = read_volatile(ring.add((off + 2) % RX8139_RING_BYTES)) as u16;
            let l1 = read_volatile(ring.add((off + 3) % RX8139_RING_BYTES)) as u16;
            (s0 | (s1 << 8), l0 | (l1 << 8))
        };
        if status == 0xFFF0 {
            // Early RX DMA still in flight.
            return None;
        }
        let bad_ring = (status & 0x001E) != 0 || pkt_len > 2048 || pkt_len < 8;
        if bad_ring {
            // Recover RX ring pointer cleanly on framing/overflow error.
            self.dropped += 1;
            self.rx_idx = 0;
            self.regs.w8(0x37, 0x04); // Keep TE, reset RE
            self.regs.w32(0x30, self.rx8139_phys);
            self.regs.w16(0x38, 0xFFF0);
            self.regs.w8(0x37, 0x0C);
            self.regs.w32(0x44, 0x0000_E70E);
            self.regs.w16(0x3E, 0x0015);
            return Some(0);
        }
        let len = pkt_len as usize;
        let good = (status & 0x0001) != 0 && (18..=1522).contains(&len) && len - 4 <= output.len();
        if good {
            unsafe {
                let ring = addr_of!(RX_8139.0).cast::<u8>();
                for (i, b) in output[..len - 4].iter_mut().enumerate() {
                    *b = read_volatile(ring.add((off + 4 + i) % RX8139_RING_BYTES));
                }
            }
            self.received += 1;
            pcnet::note_rx();
        } else {
            self.dropped += 1;
        }
        self.rx_idx = ((off + len + 4 + 3) & !3) % RX8139_RING_BYTES;
        self.regs.w16(0x38, (self.rx_idx as u16).wrapping_sub(16));
        self.regs.w16(0x3E, 0x0015);
        Some(if good { len - 4 } else { 0 })
    }

    fn receive_gbe(&mut self, output: &mut [u8]) -> Option<usize> {
        let slot = self.rx_idx;
        unsafe {
            let desc = addr_of_mut!(RX_RING.0[slot]);
            let opts1 = read_volatile(addr_of!((*desc).opts1));
            if opts1 & DESC_OWN != 0 {
                return None;
            }
            fence(Ordering::Acquire);
            let size = (opts1 & 0x3FFF) as usize;
            let whole = (opts1 & (DESC_FS | DESC_LS)) == (DESC_FS | DESC_LS);
            let good = whole
                && (opts1 & DESC_RX_RES) == 0
                && (18..=1522).contains(&size)
                && size - 4 <= output.len();
            if good {
                let src = addr_of!(RX_BUFS[slot].0).cast::<u8>();
                for (i, b) in output[..size - 4].iter_mut().enumerate() {
                    *b = read_volatile(src.add(i));
                }
                self.received += 1;
                pcnet::note_rx();
            } else {
                self.dropped += 1;
            }
            let eor = if slot == RING_LEN - 1 { DESC_EOR } else { 0 };
            write_volatile(addr_of_mut!((*desc).addr), self.rx_buf_phys[slot]);
            write_volatile(addr_of_mut!((*desc).opts2), 0);
            fence(Ordering::Release);
            write_volatile(addr_of_mut!((*desc).opts1), DESC_OWN | eor | (BUF_SIZE as u32));
            self.rx_idx = (slot + 1) % RING_LEN;
            if self.kind == ChipKind::Rtl8125 {
                self.regs.w32(0x3C, 0x0000_0015);
            } else {
                self.regs.w16(0x3E, 0x0015);
            }
            Some(if good { size - 4 } else { 0 })
        }
    }
}

impl NetDevice for RealtekCard {
    fn driver_name(&self) -> &'static str {
        self.kind.label()
    }

    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    fn is_link_up(&self) -> bool {
        match self.kind {
            // RTL8139 MSR (0x58) bit 2 = inverse LinkB (0 = Link Up, 1 = Link Down)
            ChipKind::Rtl8139 => (self.regs.r8(0x58) & 0x04) == 0,
            // RTL8168 / RTL8169 / RTL8125 PHYstatus (0x6C) bit 1 = LinkStatus (1 = Link Up)
            ChipKind::Rtl8168 | ChipKind::Rtl8125 => (self.regs.r8(0x6C) & 0x02) != 0,
        }
    }

    fn rx_packets(&self) -> u64 {
        self.received
    }

    fn tx_packets(&self) -> u64 {
        self.sent
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError> {
        if !(14..=1514).contains(&frame.len()) {
            return Err(NetError::InvalidFrame);
        }
        self.send(frame).map_err(|_| NetError::TxBusy)
    }

    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        match RealtekCard::receive(self, buf) {
            Some(n) => Ok(n),
            None => Err(NetError::WouldBlock),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_realtek_ethernet_ids_and_ignores_wifi_or_audio() {
        assert_eq!(classify_pci_id(0x10EC, 0x8168, 0x02, 0x00), Some(ChipKind::Rtl8168));
        assert_eq!(classify_pci_id(0x10EC, 0x8169, 0x02, 0x00), Some(ChipKind::Rtl8168));
        assert_eq!(classify_pci_id(0x10EC, 0x8136, 0x02, 0x00), Some(ChipKind::Rtl8168));
        assert_eq!(classify_pci_id(0x10EC, 0x8125, 0x02, 0x00), Some(ChipKind::Rtl8125));
        assert_eq!(classify_pci_id(0x10EC, 0x8139, 0x02, 0x00), Some(ChipKind::Rtl8139));
        // Realtek Wi-Fi (subclass 0x80) and Realtek HD Audio (class 0x04) must NOT be claimed!
        assert_eq!(classify_pci_id(0x10EC, 0xC821, 0x02, 0x80), None);
        assert_eq!(classify_pci_id(0x10EC, 0x0887, 0x04, 0x03), None);
    }
}
