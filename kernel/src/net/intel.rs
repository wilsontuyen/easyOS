//! Fuzzy Intel PCI / PCIe Ethernet driver (`vendor = 0x8086`, `Class = 02:00`).
//! Dùng chung kiến trúc thanh ghi MAC/DMA chuẩn Intel GbE (`CTRL`, `STATUS`, `RAL0/RAH0`,
//! `RDBAL..RDT`, `TDBAL..TDT`), tự động tương thích trên:
//! - QEMU / VirtualBox: `e1000` (`82540EM` `8086:100E`), `82545EM`, `e1000e` (`82574L` `8086:10D3`)
//! - Mainboard máy thật Intel PCH LAN: `I217`, `I218`, `I219` (mọi biến thể V/LM), `82579`, `82577`.

use crate::{
    net::device::{wake_pci_d0, NetDevice, NetError, PciNetInfo},
    pcnet,
};
use core::{
    ptr::{addr_of, addr_of_mut, read_volatile, write_volatile},
    sync::atomic::{fence, Ordering},
};
use x86_64::{
    structures::paging::{Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB, Translate},
    PhysAddr, VirtAddr,
};

const MMIO_INTEL: u64 = 0xffff_c002_0000_0000;
const MMIO_SPAN: u64 = 0x20000; // 128 KiB (bao phủ tới vùng RAL0/RAH0 tại 0x5400)
const RING_LEN: usize = 16; // 16 * 16 = 256 bytes (bội số của 128 bytes chuẩn RDLEN/TDLEN)
const BUF_SIZE: usize = 2048;

const REG_CTRL: usize = 0x0000;
const REG_STATUS: usize = 0x0008;
const REG_EERD: usize = 0x0014;
const REG_ICR: usize = 0x00C0;
const REG_IMC: usize = 0x00D8;
const REG_RCTL: usize = 0x0100;
const REG_TCTL: usize = 0x0400;
const REG_TIPG: usize = 0x0410;
const REG_RDBAL: usize = 0x2800;
const REG_RDBAH: usize = 0x2804;
const REG_RDLEN: usize = 0x2808;
const REG_RDH: usize = 0x2810;
const REG_RDT: usize = 0x2818;
const REG_TDBAL: usize = 0x3800;
const REG_TDBAH: usize = 0x3804;
const REG_TDLEN: usize = 0x3808;
const REG_TDH: usize = 0x3810;
const REG_TDT: usize = 0x3818;
const REG_MTA: usize = 0x5200;
const REG_RAL0: usize = 0x5400;
const REG_RAH0: usize = 0x5404;

const CTRL_ASDE: u32 = 1 << 5;
const CTRL_SLU: u32 = 1 << 6;
const CTRL_LRST: u32 = 1 << 3;
const CTRL_VME: u32 = 1 << 30;
const CTRL_PHY_RST: u32 = 1 << 31;

const RCTL_EN: u32 = 1 << 1;
const RCTL_MPE: u32 = 1 << 4;
const RCTL_BAM: u32 = 1 << 15;
const RCTL_SECRC: u32 = 1 << 26;

const TCTL_EN: u32 = 1 << 1;
const TCTL_PSP: u32 = 1 << 3;

const RX_STAT_DD: u8 = 1 << 0;
const RX_STAT_EOP: u8 = 1 << 1;

const TX_CMD_EOP: u8 = 1 << 0;
const TX_CMD_IFCS: u8 = 1 << 1;
const TX_CMD_RS: u8 = 1 << 3;
const TX_STAT_DD: u8 = 1 << 0;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct RxDesc {
    addr: u64,
    length: u16,
    checksum: u16,
    status: u8,
    errors: u8,
    special: u16,
}

const ZERO_RX: RxDesc = RxDesc {
    addr: 0,
    length: 0,
    checksum: 0,
    status: 0,
    errors: 0,
    special: 0,
};

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct TxDesc {
    addr: u64,
    length: u16,
    cso: u8,
    cmd: u8,
    status: u8,
    css: u8,
    special: u16,
}

const ZERO_TX: TxDesc = TxDesc {
    addr: 0,
    length: 0,
    cso: 0,
    cmd: 0,
    status: TX_STAT_DD,
    css: 0,
    special: 0,
};

#[repr(C, align(4096))]
struct RxRing([RxDesc; RING_LEN]);

#[repr(C, align(4096))]
struct TxRing([TxDesc; RING_LEN]);

#[repr(C, align(2048))]
#[derive(Clone, Copy)]
struct PacketBuf([u8; BUF_SIZE]);

static mut INTEL_RX_RING: RxRing = RxRing([ZERO_RX; RING_LEN]);
static mut INTEL_TX_RING: TxRing = TxRing([ZERO_TX; RING_LEN]);
static mut INTEL_RX_BUFS: [PacketBuf; RING_LEN] = [PacketBuf([0; BUF_SIZE]); RING_LEN];
static mut INTEL_TX_BUFS: [PacketBuf; RING_LEN] = [PacketBuf([0; BUF_SIZE]); RING_LEN];

pub struct IntelCard {
    mmio: u64,
    pub mac: [u8; 6],
    rx_idx: usize,
    tx_idx: usize,
    rx_buf_phys: [u64; RING_LEN],
    tx_buf_phys: [u64; RING_LEN],
    pub received: u64,
    pub sent: u64,
}

fn map_mmio(
    mapper: &mut OffsetPageTable<'_>,
    dev: crate::pci::Device,
    phys: u64,
    size: u64,
) -> Result<u64, &'static str> {
    // Dịch địa chỉ ảo MMIO theo định danh PCI BDF duy nhất (bus/slot/function) để mọi cấu hình
    // đa cổng Intel (kể cả card 2 cổng chung slot khác function 03:00.0 + 03:00.1) không bao giờ đụng độ!
    let bdf = ((dev.bus as u64) << 8) | ((dev.slot as u64) << 3) | (dev.function as u64);
    let virt_base = MMIO_INTEL + bdf * MMIO_SPAN;
    let start = phys & !4095;
    let end = (phys + size + 4095) & !4095;
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::WRITE_THROUGH
        | PageTableFlags::NO_EXECUTE;
    let mut frames = crate::memory::FRAME_ALLOCATOR.lock();
    for offset in (0..end - start).step_by(4096) {
        let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + offset));
        let frame = PhysFrame::containing_address(PhysAddr::new(start + offset));
        if let Some(existing) = mapper.translate_addr(page.start_address()) {
            if existing != frame.start_address() {
                return Err("Intel GbE: MMIO region collision");
            }
            continue;
        }
        unsafe {
            mapper
                .map_to(page, frame, flags, &mut *frames)
                .map_err(|_| "Intel GbE: MMIO mapping failed")?
                .flush();
        }
    }
    Ok(virt_base + (phys - start))
}

fn virt_to_phys_contiguous(
    mapper: &OffsetPageTable<'_>,
    ptr: *const u8,
    len: usize,
) -> Result<u64, &'static str> {
    let base = VirtAddr::from_ptr(ptr);
    let first = mapper
        .translate_addr(base)
        .ok_or("Intel GbE: unmapped DMA buffer")?
        .as_u64();
    let last = mapper
        .translate_addr(base + (len as u64 - 1))
        .ok_or("Intel GbE: unmapped DMA tail")?
        .as_u64();
    if last != first + len as u64 - 1 {
        return Err("Intel GbE: non-contiguous DMA buffer");
    }
    Ok(first)
}

impl IntelCard {
    #[inline]
    fn r32(&self, offset: usize) -> u32 {
        unsafe { read_volatile((self.mmio + offset as u64) as *const u32) }
    }

    #[inline]
    fn w32(&self, offset: usize, val: u32) {
        unsafe { write_volatile((self.mmio + offset as u64) as *mut u32, val) }
    }

    fn read_eeprom_word(&self, word: u8) -> Option<u16> {
        // Thử định dạng 82540EM (addr << 8, done = bit 4) trước, sau đó thử 82574L/e1000e (addr << 2, done = bit 1).
        for (cmd, done_mask) in [((word as u32) << 8 | 1, 1u32 << 4), ((word as u32) << 2 | 1, 1u32 << 1)] {
            self.w32(REG_EERD, cmd);
            for _ in 0..20_000 {
                let v = self.r32(REG_EERD);
                if v & done_mask != 0 {
                    let data = (v >> 16) as u16;
                    if data != 0xFFFF {
                        return Some(data);
                    }
                    break;
                }
                core::hint::spin_loop();
            }
        }
        None
    }

    fn read_mac(&mut self) -> Result<(), &'static str> {
        // Hầu hết card Intel (e1000, e1000e, I217/I218/I219) đã nạp sẵn MAC từ NVM vào RAL0/RAH0 khi bật nguồn!
        let ral = self.r32(REG_RAL0);
        let rah = self.r32(REG_RAH0);
        if ral != 0 && ral != u32::MAX {
            let lo = ral.to_le_bytes();
            let hi = rah.to_le_bytes();
            let candidate = [lo[0], lo[1], lo[2], lo[3], hi[0], hi[1]];
            if candidate != [0; 6] && candidate != [0xFF; 6] && (candidate[0] & 1) == 0 {
                self.mac = candidate;
                return Ok(());
            }
        }
        // Dự phòng đọc từ EEPROM EERD cho các card 8254x chưa tự chép RAL0.
        if let (Some(w0), Some(w1), Some(w2)) = (
            self.read_eeprom_word(0),
            self.read_eeprom_word(1),
            self.read_eeprom_word(2),
        ) {
            let candidate = [
                (w0 & 0xFF) as u8,
                (w0 >> 8) as u8,
                (w1 & 0xFF) as u8,
                (w1 >> 8) as u8,
                (w2 & 0xFF) as u8,
                (w2 >> 8) as u8,
            ];
            if candidate != [0; 6] && candidate != [0xFF; 6] && (candidate[0] & 1) == 0 {
                self.mac = candidate;
                return Ok(());
            }
        }
        Err("Intel GbE: could not read valid MAC address")
    }

    /// Khởi tạo mờ (fuzzy) cho bất kỳ thiết bị PCI Ethernet nào của Intel (`vendor == 0x8086`, `Class = 02:00`).
    pub fn probe_fuzzy(
        info: &PciNetInfo,
        mapper: &mut OffsetPageTable<'_>,
    ) -> Result<Option<Self>, &'static str> {
        if !info.is_ethernet() || info.vendor_id != 0x8086 {
            return Ok(None);
        }
        // Bỏ qua họ 2.5GbE I225/I226 (igc) có sơ đồ thanh ghi hàng đợi khác để tránh ghi nhầm MMIO.
        if matches!(info.device_id, 0x15F2 | 0x15F3 | 0x125B | 0x125C | 0x5502) {
            return Ok(None);
        }
        let Some(mmio_phys) = info.mmio_base else {
            return Ok(None);
        };

        wake_pci_d0(info.dev);
        let cmd = info.dev.read(0x04) as u16;
        // Bật Memory Space (chưa bật Bus Master cho đến khi nạp xong ring buffer), tắt INTx.
        info.dev.command((cmd | 0x0402) & !0x0005);

        let mmio = map_mmio(mapper, info.dev, mmio_phys, MMIO_SPAN)?;
        let mut card = Self {
            mmio,
            mac: [0; 6],
            rx_idx: 0,
            tx_idx: 0,
            rx_buf_phys: [0; RING_LEN],
            tx_buf_phys: [0; RING_LEN],
            received: 0,
            sent: 0,
        };

        // Kiểm tra thanh ghi STATUS khác 0xFFFF_FFFF để chắc chắn BAR0 đang phản hồi.
        if card.r32(REG_STATUS) == u32::MAX {
            return Err("Intel GbE: MMIO BAR not responding");
        }

        // Tắt toàn bộ ngắt và tạm dừng RX/TX trước khi nạp lại vòng descriptor.
        card.w32(REG_IMC, u32::MAX);
        let _ = card.r32(REG_ICR);
        card.w32(REG_RCTL, 0);
        card.w32(REG_TCTL, 0);

        card.read_mac()?;

        // Bật Link-Up (SLU + ASDE), tắt VLAN mode / Link Reset mà không phá semaphore PCH PHY.
        let ctrl = card.r32(REG_CTRL);
        card.w32(
            REG_CTRL,
            (ctrl | CTRL_SLU | CTRL_ASDE) & !(CTRL_LRST | CTRL_VME | CTRL_PHY_RST),
        );

        // Ghi lại MAC vào RAL0/RAH0 kèm cờ AV (Address Valid = bit 31).
        let ral0 = u32::from_le_bytes([card.mac[0], card.mac[1], card.mac[2], card.mac[3]]);
        let rah0 = u16::from_le_bytes([card.mac[4], card.mac[5]]) as u32 | (1 << 31);
        card.w32(REG_RAL0, ral0);
        card.w32(REG_RAH0, rah0);

        for i in 0..128 {
            card.w32(REG_MTA + i * 4, 0);
        }

        let rx_ring_phys = unsafe {
            virt_to_phys_contiguous(
                mapper,
                addr_of!(INTEL_RX_RING.0).cast(),
                RING_LEN * core::mem::size_of::<RxDesc>(),
            )?
        };
        let tx_ring_phys = unsafe {
            virt_to_phys_contiguous(
                mapper,
                addr_of!(INTEL_TX_RING.0).cast(),
                RING_LEN * core::mem::size_of::<TxDesc>(),
            )?
        };

        unsafe {
            for i in 0..RING_LEN {
                let rb = virt_to_phys_contiguous(mapper, addr_of!(INTEL_RX_BUFS[i].0).cast(), BUF_SIZE)?;
                let tb = virt_to_phys_contiguous(mapper, addr_of!(INTEL_TX_BUFS[i].0).cast(), BUF_SIZE)?;
                card.rx_buf_phys[i] = rb;
                card.tx_buf_phys[i] = tb;
                write_volatile(
                    addr_of_mut!(INTEL_RX_RING.0[i]),
                    RxDesc {
                        addr: rb,
                        ..ZERO_RX
                    },
                );
                write_volatile(
                    addr_of_mut!(INTEL_TX_RING.0[i]),
                    TxDesc {
                        addr: tb,
                        status: TX_STAT_DD,
                        ..ZERO_TX
                    },
                );
            }
        }
        fence(Ordering::SeqCst);

        // Nạp xong descriptor rings mới bật PCI Bus Master để tránh DMA sớm.
        info.dev.command((cmd | 0x0406) & !0x0001);

        // Nạp vòng RX (2048-byte buffer, tự cắt CRC 4 byte, nhận cả Broadcast + Multicast).
        card.w32(REG_RDBAL, rx_ring_phys as u32);
        card.w32(REG_RDBAH, (rx_ring_phys >> 32) as u32);
        card.w32(REG_RDLEN, (RING_LEN * core::mem::size_of::<RxDesc>()) as u32);
        card.w32(REG_RDH, 0);
        card.w32(REG_RDT, (RING_LEN - 1) as u32);
        card.w32(REG_RCTL, RCTL_EN | RCTL_MPE | RCTL_BAM | RCTL_SECRC);

        // Nạp vòng TX (tự đệm gói ngắn < 60 byte + chèn FCS).
        card.w32(REG_TDBAL, tx_ring_phys as u32);
        card.w32(REG_TDBAH, (tx_ring_phys >> 32) as u32);
        card.w32(REG_TDLEN, (RING_LEN * core::mem::size_of::<TxDesc>()) as u32);
        card.w32(REG_TDH, 0);
        card.w32(REG_TDT, 0);
        card.w32(REG_TIPG, 0x0060_200A);
        card.w32(REG_TCTL, TCTL_EN | TCTL_PSP | (0x0F << 4) | (0x40 << 12));

        crate::serial_println!(
            "[NET] Intel GbE ({:04x}:{:04x}) ready PCI {:02x}:{:02x}.{} MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} link={}",
            info.vendor_id,
            info.device_id,
            info.dev.bus,
            info.dev.slot,
            info.dev.function,
            card.mac[0],
            card.mac[1],
            card.mac[2],
            card.mac[3],
            card.mac[4],
            card.mac[5],
            card.is_link_up()
        );
        Ok(Some(card))
    }

    /// Ngắt toàn bộ ngắt và dừng hẳn bộ máy RX/TX DMA của card Intel (kèm đọc xả posted-write PCIe)
    /// trước khi nhường `INTEL_RX_RING` / `INTEL_TX_RING` tĩnh cho cổng mạng kế tiếp.
    pub fn shutdown(&mut self) {
        self.w32(REG_IMC, u32::MAX);
        self.w32(REG_RCTL, 0);
        self.w32(REG_TCTL, 0);
        self.w32(REG_RDH, 0);
        self.w32(REG_RDT, 0);
        self.w32(REG_TDH, 0);
        self.w32(REG_TDT, 0);
        let _ = self.r32(REG_STATUS); // Flush PCIe posted MMIO writes to silicon
        fence(Ordering::SeqCst);
    }
}

impl NetDevice for IntelCard {
    fn driver_name(&self) -> &'static str {
        "Intel GbE"
    }

    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    fn is_link_up(&self) -> bool {
        (self.r32(REG_STATUS) & 0x02) != 0
    }

    fn stop(&mut self, dev: crate::pci::Device) {
        self.shutdown();
        let cmd = dev.read(0x04) as u16;
        dev.command((cmd | 0x0400) & !0x0004);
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
        let slot = self.tx_idx;
        unsafe {
            let desc = addr_of_mut!(INTEL_TX_RING.0[slot]);
            if read_volatile(addr_of!((*desc).status)) & TX_STAT_DD == 0 {
                return Err(NetError::TxBusy);
            }
            let size = frame.len().max(60);
            let dst = addr_of_mut!(INTEL_TX_BUFS[slot].0).cast::<u8>();
            for i in 0..size {
                write_volatile(dst.add(i), frame.get(i).copied().unwrap_or(0));
            }
            write_volatile(addr_of_mut!((*desc).addr), self.tx_buf_phys[slot]);
            write_volatile(addr_of_mut!((*desc).length), size as u16);
            write_volatile(addr_of_mut!((*desc).cso), 0);
            write_volatile(addr_of_mut!((*desc).css), 0);
            write_volatile(addr_of_mut!((*desc).special), 0);
            write_volatile(addr_of_mut!((*desc).status), 0);
            fence(Ordering::Release);
            write_volatile(
                addr_of_mut!((*desc).cmd),
                TX_CMD_EOP | TX_CMD_IFCS | TX_CMD_RS,
            );
        }
        fence(Ordering::SeqCst);
        self.tx_idx = (slot + 1) % RING_LEN;
        self.w32(REG_TDT, self.tx_idx as u32);
        self.sent += 1;
        pcnet::note_tx();
        Ok(())
    }

    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        let slot = self.rx_idx;
        unsafe {
            let desc = addr_of_mut!(INTEL_RX_RING.0[slot]);
            let status = read_volatile(addr_of!((*desc).status));
            if status & RX_STAT_DD == 0 {
                return Err(NetError::WouldBlock);
            }
            fence(Ordering::Acquire);
            let len = read_volatile(addr_of!((*desc).length)) as usize;
            let errors = read_volatile(addr_of!((*desc).errors));
            let good = (status & RX_STAT_EOP) != 0 && errors == 0 && (14..=1518).contains(&len) && len <= buf.len();
            if good {
                let src = addr_of!(INTEL_RX_BUFS[slot].0).cast::<u8>();
                for (i, b) in buf[..len].iter_mut().enumerate() {
                    *b = read_volatile(src.add(i));
                }
                self.received += 1;
                pcnet::note_rx();
            }
            write_volatile(addr_of_mut!((*desc).addr), self.rx_buf_phys[slot]);
            write_volatile(addr_of_mut!((*desc).length), 0);
            write_volatile(addr_of_mut!((*desc).status), 0);
            write_volatile(addr_of_mut!((*desc).errors), 0);
            fence(Ordering::Release);
            self.w32(REG_RDT, slot as u32);
            self.rx_idx = (slot + 1) % RING_LEN;
            let _ = self.r32(REG_ICR);
            Ok(if good { len } else { 0 })
        }
    }
}
