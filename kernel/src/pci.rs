//! PCI configuration mechanism 1.
use x86_64::instructions::port::Port;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Device {
    pub bus: u8,
    pub slot: u8,
    pub function: u8,
}

impl Device {
    fn address(self, offset: u8) -> u32 {
        0x8000_0000
            | (self.bus as u32) << 16
            | (self.slot as u32) << 11
            | (self.function as u32) << 8
            | (offset as u32 & 0xfc)
    }

    pub fn read(self, offset: u8) -> u32 {
        x86_64::instructions::interrupts::without_interrupts(|| unsafe {
            Port::<u32>::new(0xcf8).write(self.address(offset));
            Port::<u32>::new(0xcfc).read()
        })
    }

    pub fn command(self, value: u16) {
        x86_64::instructions::interrupts::without_interrupts(|| unsafe {
            Port::<u32>::new(0xcf8).write(self.address(4));
            // A 16-bit write must not accidentally acknowledge PCI status bits.
            Port::<u16>::new(0xcfc).write(value);
        });
    }

    /// Bat Memory Space (bit 1) va Bus Master (bit 2) trong thanh ghi PCI Command.
    pub fn enable_mmio_bus_master(self) {
        let cmd = (self.read(0x04) & 0xFFFF) as u16;
        let updated = cmd | (1 << 1) | (1 << 2);
        if updated != cmd {
            self.command(updated);
        }
    }

    /// Base Address Register (BAR) o vi tri `offset` (phai la 0x10, 0x14, ...).
    pub fn read_bar(self, offset: u8) -> u32 {
        self.read(offset)
    }

    /// Lop thiet bi (class code) tu byte cao cua cau hinh offset 0x0B.
    pub fn class_code(self) -> u8 {
        (self.read(0x0B) >> 24) as u8
    }

    /// Sub-class code.
    pub fn subclass_code(self) -> u8 {
        (self.read(0x0B) >> 16) as u8
    }

    /// Programming interface.
    pub fn prog_if(self) -> u8 {
        (self.read(0x0B) >> 8) as u8
    }

    /// Dong IRQ (offset 0x3C, byte thap).
    pub fn irq_line(self) -> u8 {
        (self.read(0x3C) & 0xFF) as u8
    }
}

pub fn find(vendor: u16, product: u16) -> Option<Device> {
    for bus in 0..=255 {
        for slot in 0..32 {
            let first = Device {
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
                let device = Device {
                    bus,
                    slot,
                    function,
                };
                if device.read(0) == (product as u32) << 16 | vendor as u32 {
                    return Some(device);
                }
            }
        }
    }
    None
}

/// Tim thiet bi PCI dau tien co lop va subclass cho truoc.
/// USB controller: class = 0x0C (Serial Bus), subclass = 0x03 (USB), prog_if:
///   0x00 UHCI, 0x10 OHCI, 0x20 EHCI, 0x30 xHCI.
pub fn find_by_class(class: u8, subclass: u8) -> Option<Device> {
    for bus in 0..=255 {
        for slot in 0..32 {
            let first = Device {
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
                let device = Device {
                    bus,
                    slot,
                    function,
                };
                if device.class_code() == class && device.subclass_code() == subclass {
                    return Some(device);
                }
            }
        }
    }
    None
}

/// Tim thiet bi PCI dau tien khop ca `class`, `subclass` va `prog_if`.
pub fn find_by_class_prog_if(class: u8, subclass: u8, prog_if: u8) -> Option<Device> {
    let mut found = [Device {
        bus: 0,
        slot: 0,
        function: 0,
    }; 1];
    if find_all_by_class_prog_if(class, subclass, prog_if, &mut found) > 0 {
        Some(found[0])
    } else {
        None
    }
}

/// Quet toan bo thiet bi PCI khop `class`, `subclass`, `prog_if` vao `out`.
pub fn find_all_by_class_prog_if(
    class: u8,
    subclass: u8,
    prog_if: u8,
    out: &mut [Device],
) -> usize {
    if out.is_empty() {
        return 0;
    }
    let mut count = 0;
    for bus in 0..=255 {
        for slot in 0..32 {
            let first = Device {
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
                let device = Device {
                    bus,
                    slot,
                    function,
                };
                if device.class_code() == class
                    && device.subclass_code() == subclass
                    && device.prog_if() == prog_if
                {
                    out[count] = device;
                    count += 1;
                    if count >= out.len() {
                        return count;
                    }
                }
            }
        }
    }
    count
}
