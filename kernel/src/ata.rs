//! Bounded, polling ATA PIO on legacy IDE. ATAPI and non-512-byte disks are excluded.
use crate::block::{BlockDevice, Sector};
use x86_64::instructions::port::Port;

#[derive(Clone, Copy, PartialEq)]
pub struct Disk {
    pub index: u8,
    pub sectors: u64,
    pub model: [u8; 40],
    pub serial: [u8; 20],
}

impl Disk {
    fn base(self) -> u16 { if self.index < 2 { 0x1f0 } else { 0x170 } }
    fn control(self) -> u16 { if self.index < 2 { 0x3f6 } else { 0x376 } }
    pub fn model_text(&self) -> &str { core::str::from_utf8(&self.model).unwrap_or("ATA disk").trim() }
    pub fn serial_text(&self) -> &str { core::str::from_utf8(&self.serial).unwrap_or("unknown").trim() }
    fn delay(self) { for _ in 0..4 { unsafe { let _ = Port::<u8>::new(self.control()).read(); } } }
    fn wait(self, data: bool) -> Result<(), &'static str> {
        for _ in 0..1_000_000 {
            let status = unsafe { Port::<u8>::new(self.base() + 7).read() };
            if status == 0 || status == 0xff { return Err("O dia khong phan hoi."); }
            if status & 0x80 == 0 {
                if status & 0x21 != 0 { return Err("ATA bao loi doc/ghi."); }
                if !data || status & 8 != 0 { return Ok(()); }
            }
            core::hint::spin_loop();
        }
        Err("Qua thoi gian cho ATA.")
    }
    fn command(self, lba: u64, command: u8) -> Result<(), &'static str> {
        if lba >= self.sectors || lba >= 0x1000_0000 { return Err("LBA vuot gioi han o dia."); }
        unsafe {
            Port::<u8>::new(self.control()).write(2); // Polling: disable disk IRQs, not CPU interrupts.
            Port::<u8>::new(self.base() + 6).write(0xe0 | ((self.index & 1) << 4) | ((lba >> 24) as u8 & 15));
        }
        self.delay();
        // A previous failed command may leave ERR set; a new command clears it.
        for _ in 0..1_000_000 {
            if unsafe { Port::<u8>::new(self.base() + 7).read() } & 0x80 == 0 {
                unsafe {
                    Port::<u8>::new(self.base() + 2).write(1);
                    Port::<u8>::new(self.base() + 3).write(lba as u8);
                    Port::<u8>::new(self.base() + 4).write((lba >> 8) as u8);
                    Port::<u8>::new(self.base() + 5).write((lba >> 16) as u8);
                    Port::<u8>::new(self.base() + 7).write(command);
                }
                self.delay();
                return self.wait(true);
            }
            core::hint::spin_loop();
        }
        Err("ATA dang ban qua lau.")
    }
}

pub fn identify(index: u8) -> Option<Disk> {
    let mut disk = Disk { index, sectors: 0, model: [b' '; 40], serial: [b' '; 20] };
    let base = disk.base();
    unsafe {
        Port::<u8>::new(disk.control()).write(2);
        Port::<u8>::new(base + 6).write(0xa0 | ((index & 1) << 4));
    }
    disk.delay();
    unsafe {
        for offset in 2..=5 { Port::<u8>::new(base + offset).write(0); }
        Port::<u8>::new(base + 7).write(0xec);
    }
    disk.delay();
    if disk.wait(true).is_err() { return None; } // Includes ATAPI identify abort.
    let mut words = [0u16; 256];
    for word in &mut words { *word = unsafe { Port::<u16>::new(base).read() }; }
    if words[49] & (1 << 9) == 0 { return None; }
    if words[106] & 0xc000 == 0x4000 && words[106] & (1 << 12) != 0
        && (words[117] != 256 || words[118] != 0) { return None; }
    disk.sectors = words[60] as u64 | ((words[61] as u64) << 16);
    if words[83] & (1 << 10) != 0 {
        let sectors = (0..4).fold(0u64, |n, i| n | ((words[100 + i] as u64) << (16 * i)));
        if sectors != 0 { disk.sectors = sectors; }
    }
    for (i, byte) in disk.model.iter_mut().enumerate() {
        *byte = ((words[27 + i / 2] >> (if i % 2 == 0 { 8 } else { 0 })) & 255) as u8;
        if !byte.is_ascii_graphic() { *byte = b' '; }
    }
    for (i, byte) in disk.serial.iter_mut().enumerate() {
        *byte = ((words[10 + i / 2] >> (if i % 2 == 0 { 8 } else { 0 })) & 255) as u8;
        if !byte.is_ascii_graphic() { *byte = b' '; }
    }
    (disk.sectors != 0).then_some(disk)
}

pub fn scan() -> [Option<Disk>; 4] { core::array::from_fn(|i| identify(i as u8)) }

impl BlockDevice for Disk {
    fn sectors(&self) -> u64 { self.sectors }
    fn read(&mut self, lba: u64, buffer: &mut Sector) -> Result<(), &'static str> {
        self.command(lba, 0x20)?;
        for bytes in buffer.chunks_exact_mut(2) {
            bytes.copy_from_slice(&unsafe { Port::<u16>::new(self.base()).read() }.to_le_bytes());
        }
        self.delay(); self.wait(false)
    }
    fn write(&mut self, lba: u64, buffer: &Sector) -> Result<(), &'static str> {
        self.command(lba, 0x30)?;
        for bytes in buffer.chunks_exact(2) {
            unsafe { Port::<u16>::new(self.base()).write(u16::from_le_bytes([bytes[0], bytes[1]])); }
        }
        self.delay(); self.wait(false)
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        unsafe {
            Port::<u8>::new(self.base() + 6).write(0xe0 | ((self.index & 1) << 4));
        }
        self.delay();
        unsafe { Port::<u8>::new(self.base() + 7).write(0xe7); }
        self.delay(); self.wait(false)
    }
}
