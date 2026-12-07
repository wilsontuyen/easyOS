//! AMD PCnet FAST III, PCI 1022:2000. WIO registers, SWSTYLE=2, bounded polling.
use crate::{
    net::device::{NetDevice, NetError, PciNetInfo},
    pci,
};
use core::{
    ptr::{addr_of, addr_of_mut, read_volatile, write_volatile},
    sync::atomic::{fence, AtomicU64, Ordering},
};

static LAST_TX_TICK: AtomicU64 = AtomicU64::new(u64::MAX);
static LAST_RX_TICK: AtomicU64 = AtomicU64::new(u64::MAX);

pub fn note_tx() {
    LAST_TX_TICK.store(crate::timer::ticks(), Ordering::Relaxed);
}

pub fn note_rx() {
    LAST_RX_TICK.store(crate::timer::ticks(), Ordering::Relaxed);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ActivityLed {
    Idle,
    TxGreen,
    RxBlue,
}

pub fn activity_led() -> ActivityLed {
    let now = crate::timer::ticks();
    let last_tx = LAST_TX_TICK.load(Ordering::Relaxed);
    let last_rx = LAST_RX_TICK.load(Ordering::Relaxed);
    let tx_recent = last_tx != u64::MAX && now.saturating_sub(last_tx) < 24;
    let rx_recent = last_rx != u64::MAX && now.saturating_sub(last_rx) < 24;
    match (tx_recent, rx_recent) {
        (false, false) => ActivityLed::Idle,
        (true, true) => {
            if (now / 6) % 2 == 0 {
                ActivityLed::TxGreen
            } else {
                ActivityLed::RxBlue
            }
        }
        (true, false) => {
            if (now / 6) % 3 != 2 {
                ActivityLed::TxGreen
            } else {
                ActivityLed::Idle
            }
        }
        (false, true) => {
            if (now / 6) % 3 != 2 {
                ActivityLed::RxBlue
            } else {
                ActivityLed::Idle
            }
        }
    }
}
use x86_64::{
    instructions::port::Port,
    structures::paging::{OffsetPageTable, Translate},
    VirtAddr,
};
const N: usize = 8;
const SIZE: usize = 2048;
const OWN: u16 = 0x8000;
#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Descriptor {
    address: u32,
    count: u16,
    flags: u16,
    message: u32,
    reserved: u32,
}
const DESC: Descriptor = Descriptor {
    address: 0,
    count: 0,
    flags: 0,
    message: 0,
    reserved: 0,
};
#[repr(C, align(4096))]
struct Ring([Descriptor; N]);
#[repr(C, align(4096))]
struct Buffer([u8; SIZE]);
#[repr(C, align(4096))]
struct Init([u8; 28]);
static mut RX: Ring = Ring([DESC; N]);
static mut TX: Ring = Ring([DESC; N]);
static mut RX_DATA: [Buffer; N] = [const { Buffer([0; SIZE]) }; N];
static mut TX_DATA: [Buffer; N] = [const { Buffer([0; SIZE]) }; N];
static mut INIT: Init = Init([0; 28]);

pub struct Card {
    port: u16,
    pub mac: [u8; 6],
    rx: usize,
    tx: usize,
    pub received: u64,
    pub sent: u64,
    pub dropped: u64,
}
impl Card {
    fn csr(&self, index: u16) -> u16 {
        unsafe {
            Port::<u16>::new(self.port + 0x12).write(index);
            Port::<u16>::new(self.port + 0x10).read()
        }
    }
    fn set_csr(&self, index: u16, value: u16) {
        unsafe {
            Port::<u16>::new(self.port + 0x12).write(index);
            Port::<u16>::new(self.port + 0x10).write(value);
        }
    }
    fn bcr(&self, index: u16) -> u16 {
        unsafe {
            Port::<u16>::new(self.port + 0x12).write(index);
            Port::<u16>::new(self.port + 0x16).read()
        }
    }
    fn set_bcr(&self, index: u16, value: u16) {
        unsafe {
            Port::<u16>::new(self.port + 0x12).write(index);
            Port::<u16>::new(self.port + 0x16).write(value);
        }
    }
    pub fn probe_fuzzy(
        info: &PciNetInfo,
        mapper: &OffsetPageTable<'_>,
    ) -> Result<Option<Self>, &'static str> {
        if !info.is_ethernet() || info.vendor_id != 0x1022 {
            return Ok(None);
        }
        Self::init_device(info.dev, mapper).map(Some)
    }

    #[allow(dead_code)]
    pub fn init(mapper: &OffsetPageTable<'_>) -> Result<Option<Self>, &'static str> {
        let Some(device) = pci::find(0x1022, 0x2000) else {
            return Ok(None);
        };
        Self::init_device(device, mapper).map(Some)
    }

    fn init_device(device: pci::Device, mapper: &OffsetPageTable<'_>) -> Result<Self, &'static str> {
        let bar = device.read(16);
        if bar & 1 == 0 || bar & !3 > 0xffe0 || bar & !3 == 0 {
            return Err("PCnet: invalid I/O BAR");
        }
        let command = device.read(4) as u16;
        device.command((command | 0x401) & !4); // I/O, INTx disabled; bus master enabled only after buffers ready.
        let mut card = Self {
            port: (bar & !3) as u16,
            mac: [0; 6],
            rx: 0,
            tx: 0,
            received: 0,
            sent: 0,
            dropped: 0,
        };
        unsafe {
            let _ = Port::<u32>::new(card.port + 0x18).read();
            let _ = Port::<u16>::new(card.port + 0x14).read();
            for _ in 0..100 {
                let _ = Port::<u8>::new(0x80).read();
            }
        }
        card.set_csr(0, 4);
        card.set_bcr(20, 2);
        if card.bcr(20) & 0xff != 2 {
            return Err("PCnet: SWSTYLE=2 unsupported");
        }
        card.set_bcr(2, card.bcr(2) | 2);
        for i in 0..6 {
            card.mac[i] = unsafe { Port::<u8>::new(card.port + i as u16).read() };
        }
        if card.mac == [0; 6] || card.mac[0] & 1 != 0 {
            return Err("PCnet: invalid MAC address");
        }
        // Every object fits in one page. Verify physical contiguity and 32-bit DMA
        // reachability using existing mappings; do not alter page tables.
        let physical = |pointer: *const u8, len: usize| -> Result<u32, &'static str> {
            let first = mapper
                .translate_addr(VirtAddr::from_ptr(pointer))
                .ok_or("PCnet: unmapped DMA")?
                .as_u64();
            let last = mapper
                .translate_addr(VirtAddr::from_ptr(unsafe { pointer.add(len - 1) }))
                .ok_or("PCnet: unmapped DMA")?
                .as_u64();
            if first + len as u64 - 1 != last || last > u32::MAX as u64 {
                return Err("PCnet: noncontiguous or high DMA");
            }
            Ok(first as u32)
        };
        unsafe {
            let rx = physical(addr_of!(RX).cast(), N * 16)?;
            let tx = physical(addr_of!(TX).cast(), N * 16)?;
            let init = physical(addr_of!(INIT).cast(), 28)?;
            for i in 0..N {
                let rb = physical(addr_of!(RX_DATA[i]).cast(), SIZE)?;
                let tb = physical(addr_of!(TX_DATA[i]).cast(), SIZE)?;
                write_volatile(
                    addr_of_mut!(RX.0[i]),
                    Descriptor {
                        address: rb,
                        count: 0xf800,
                        flags: OWN,
                        message: 0,
                        reserved: 0,
                    },
                );
                write_volatile(
                    addr_of_mut!(TX.0[i]),
                    Descriptor {
                        address: tb,
                        ..DESC
                    },
                );
            }
            let b = &mut *addr_of_mut!(INIT.0);
            b.fill(0);
            b[2] = 3 << 4;
            b[3] = 3 << 4;
            b[4..10].copy_from_slice(&card.mac);
            b[20..24].copy_from_slice(&rx.to_le_bytes());
            b[24..28].copy_from_slice(&tx.to_le_bytes());
            fence(Ordering::SeqCst);
            card.set_csr(1, init as u16);
            card.set_csr(2, (init >> 16) as u16);
        }
        device.command(command | 0x405);
        card.set_csr(0, 1); // INIT, without IENA.
        let mut initialized = false;
        for _ in 0..100_000 {
            if card.csr(0) & 0x100 != 0 {
                initialized = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !initialized {
            card.set_csr(0, 4);
            device.command((command | 0x400) & !4);
            return Err("PCnet: initialization timeout");
        }
        card.set_csr(0, 0x102); // acknowledge IDON, START.
        crate::serial_println!(
            "[NET] PCnet ready PCI {}:{}:{} MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            device.bus,
            device.slot,
            device.function,
            card.mac[0],
            card.mac[1],
            card.mac[2],
            card.mac[3],
            card.mac[4],
            card.mac[5]
        );
        Ok(card)
    }
    pub fn send(&mut self, frame: &[u8]) -> Result<(), &'static str> {
        if !(14..=1514).contains(&frame.len()) {
            return Err("PCnet: invalid Ethernet frame size");
        }
        unsafe {
            let desc = addr_of_mut!(TX.0[self.tx]);
            if read_volatile(addr_of!((*desc).flags)) & OWN != 0 {
                return Err("PCnet: TX ring full");
            }
            let size = frame.len().max(60);
            let buffer = addr_of_mut!(TX_DATA[self.tx].0).cast::<u8>();
            for i in 0..size {
                write_volatile(buffer.add(i), frame.get(i).copied().unwrap_or(0));
            }
            write_volatile(addr_of_mut!((*desc).count), (-(size as i16)) as u16);
            write_volatile(addr_of_mut!((*desc).message), 0);
            fence(Ordering::Release);
            write_volatile(addr_of_mut!((*desc).flags), OWN | 0x300);
        }
        self.tx = (self.tx + 1) % N;
        self.sent += 1;
        note_tx();
        self.set_csr(0, 0x8);
        Ok(())
    }
    pub fn receive(&mut self, output: &mut [u8]) -> Option<usize> {
        unsafe {
            let desc = addr_of_mut!(RX.0[self.rx]);
            let status = read_volatile(addr_of!((*desc).flags));
            if status & OWN != 0 {
                return None;
            }
            fence(Ordering::Acquire);
            let size = (read_volatile(addr_of!((*desc).message)) & 0xfff) as usize;
            let good =
                status & 0x4300 == 0x300 && (18..=1518).contains(&size) && size - 4 <= output.len();
            if good {
                let pointer = addr_of!(RX_DATA[self.rx].0).cast::<u8>();
                for (i, b) in output[..size - 4].iter_mut().enumerate() {
                    *b = read_volatile(pointer.add(i));
                }
                self.received += 1;
                note_rx();
            } else {
                self.dropped += 1;
            }
            write_volatile(addr_of_mut!((*desc).message), 0);
            write_volatile(addr_of_mut!((*desc).count), 0xf800);
            fence(Ordering::Release);
            write_volatile(addr_of_mut!((*desc).flags), OWN);
            self.rx = (self.rx + 1) % N;
            // Acknowledge pending causes; IENA stays clear.
            self.set_csr(0, self.csr(0) & 0x7f00);
            Some(if good { size - 4 } else { 0 })
        }
    }
}

impl NetDevice for Card {
    fn driver_name(&self) -> &'static str {
        "PCnet"
    }

    fn mac_address(&self) -> [u8; 6] {
        self.mac
    }

    fn is_link_up(&self) -> bool {
        // BCR4 (Link Status LED) bit 15 == LEDOUT on AMD Am79C973 (1 = Link Up)
        (self.bcr(4) & 0x8000) != 0
    }

    fn stop(&mut self, dev: pci::Device) {
        self.set_csr(0, 0x0004); // STOP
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
        self.send(frame).map_err(|_| NetError::TxBusy)
    }

    fn receive(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        match Card::receive(self, buf) {
            Some(n) => Ok(n),
            None => Err(NetError::WouldBlock),
        }
    }
}
