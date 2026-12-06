//! PCI configuration mechanism 1. No BAR probing/reassignment or MMIO mapping.
use x86_64::instructions::port::Port;
#[derive(Clone, Copy)]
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
