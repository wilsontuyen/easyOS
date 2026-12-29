//! ACPI S5 / reset with an 8042 reset fallback. No general AML execution.
//! The firmware sequence runs with interrupts disabled and stays quiet for a
//! bounded window after the S5 write, so a slow S5 transition on real hardware
//! is not disturbed; if the firmware refuses, the GUI dialog reports E00x.
use crate::acpi_power::{self, Controls};
use crate::log::LogLevel;
use bootloader_api::BootInfo;
use spin::Mutex;
use x86_64::instructions::port::Port;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Action {
    Shutdown,
    Restart,
}

static CONTROLS: Mutex<Option<Controls>> = Mutex::new(None);

struct Tables<'a> {
    boot: &'a BootInfo,
    offset: u64,
}
impl Tables<'_> {
    fn bytes(&self, address: u64, len: usize) -> Option<&'static [u8]> {
        let end = address.checked_add(len as u64)?;
        // BIOS RSDP ROM is sometimes omitted from E820 (VirtualBox does this).
        // The bootloader's physical map still covers this standard ROM window.
        let bios_rom = address >= 0xe0000 && end <= 0x100000;
        if address == 0 || (!bios_rom && !self.region_chain_covers(address, end)) {
            return None;
        }
        let virtual_address = self.offset.checked_add(address)?;
        Some(unsafe { core::slice::from_raw_parts(virtual_address as *const u8, len) })
    }

    /// `[address, end)` duoc bao boi mot chuoi cac vung E820 lien ke: duyet lien tiep
    /// con tro `cursor` tu `address` den `end` (toi da so luong vung), tai moi buoc
    /// phai co vung chua `cursor` va nhan `cursor = r.end`. Neu moi buoc deu co vung
    /// va `cursor >= end` thi hop le.
    /// Tro giu doc bang ACPI (FACP/DSDT...) nam vatch qua nhieu vung E820 lien ke
    /// tren may tram dual-CPU khong bi tu choi.
    fn region_chain_covers(&self, address: u64, end: u64) -> bool {
        let mut cursor = address;
        for _ in 0..self.boot.memory_regions.len() {
            if cursor >= end {
                return true;
            }
            let Some(r) = self
                .boot
                .memory_regions
                .iter()
                .find(|r| cursor >= r.start && cursor < r.end)
            else {
                return false;
            };
            cursor = r.end;
        }
        cursor >= end
    }
    fn table(&self, address: u64, signature: &[u8; 4]) -> Option<&'static [u8]> {
        let header = self.bytes(address, 36)?;
        if header.get(..4)? != signature {
            return None;
        }
        let len = acpi_power::u32_at(header, 4)? as usize;
        if !(36..=4 * 1024 * 1024).contains(&len) {
            return None;
        }
        let table = self.bytes(address, len)?;
        acpi_power::checksum(table).then_some(table)
    }
    fn root(&self, address: u64) -> Option<(&'static [u8], usize)> {
        let rsdp = self.bytes(address, 20)?;
        if &rsdp[..8] != b"RSD PTR " || !acpi_power::checksum(rsdp) {
            return None;
        }
        if rsdp[15] >= 2 {
            if let Some(extended) = self.bytes(address, 36) {
                let len = acpi_power::u32_at(extended, 20)? as usize;
                if (36..=4096).contains(&len) && acpi_power::checksum(self.bytes(address, len)?) {
                    if let Some(xsdt) = self.table(acpi_power::u64_at(extended, 24)?, b"XSDT") {
                        return Some((xsdt, 8));
                    }
                }
            }
        }
        Some((
            self.table(acpi_power::u32_at(rsdp, 16)? as u64, b"RSDT")?,
            4,
        ))
    }
    fn discover(&self) -> Option<Controls> {
        let mut root = self
            .boot
            .rsdp_addr
            .into_option()
            .and_then(|address| self.root(address));
        if root.is_none() {
            let ebda = self
                .bytes(0x40e, 2)
                .map(|b| u16::from_le_bytes([b[0], b[1]]) as u64 * 16)
                .unwrap_or(0);
            if (0x80000..0xa0000).contains(&ebda) {
                root = (ebda..ebda + 1024)
                    .step_by(16)
                    .find_map(|address| self.root(address));
            }
        }
        let (root, stride) = root.or_else(|| {
            (0xe0000..0x100000)
                .step_by(16)
                .find_map(|address| self.root(address))
        })?;
        for entry in root[36..].chunks_exact(stride) {
            let address = if stride == 8 {
                acpi_power::u64_at(entry, 0)?
            } else {
                acpi_power::u32_at(entry, 0)? as u64
            };
            let Some(table) = self.table(address, b"FACP") else {
                continue;
            };
            let (mut controls, dsdt_address) = acpi_power::fadt(table)?;

            // Dem so bang SSDT co the doc de chuan doan neu _S5_ bi bo qua.
            let mut ssdt_scanned = 0usize;
            for entry in root[36..].chunks_exact(stride) {
                let address = if stride == 8 {
                    acpi_power::u64_at(entry, 0).unwrap_or(0)
                } else {
                    acpi_power::u32_at(entry, 0).unwrap_or(0) as u64
                };
                if self.table(address, b"SSDT").is_some() {
                    ssdt_scanned += 1;
                }
            }

            let sleep = self
                .table(dsdt_address, b"DSDT")
                .and_then(acpi_power::sleep_types)
                .or_else(|| {
                    // Some firmware keeps _S5_ in an SSDT instead of the DSDT.
                    root[36..].chunks_exact(stride).find_map(|entry| {
                        let address = if stride == 8 {
                            acpi_power::u64_at(entry, 0)?
                        } else {
                            acpi_power::u32_at(entry, 0)? as u64
                        };
                        let ssdt = self.table(address, b"SSDT")?;
                        acpi_power::aml_sleep_types(ssdt.get(36..)?)
                    })
                });
            if let Some((a, b)) = sleep {
                controls.sleep_a = a;
                controls.sleep_b = b;
            } else {
                // FACP co nhung khong tim duoc _S5_ (pm1a bi xoa ve 0): ghi chuan
                // doan de khoanh vung ngay neu BIOS (vi Dell 7920) luu ACPI o
                // dinh dang khac voi DSDT thuong.
                let pm1a_before = controls.pm1a;
                let dsdt = self.table(dsdt_address, b"DSDT");
                let (dsdt_read, dsdt_len) = match dsdt {
                    Some(t) => (1u64, acpi_power::u32_at(t, 4).unwrap_or(0) as u64),
                    None => (0, 0),
                };
                controls.pm1a = 0;
                controls.pm1b = 0;
                crate::log_warn!(
                    "[POWER] FACP co nhung khong tim duoc _S5_: fadt_pm1a={} dsdt_addr={} dsdt_read={} dsdt_len={} ssdt_scanned={}",
                    pm1a_before,
                    dsdt_address,
                    dsdt_read,
                    dsdt_len,
                    ssdt_scanned,
                );
            }
            return Some(controls);
        }
        None
    }
}

pub fn init(boot: &BootInfo) {
    let config = boot
        .physical_memory_offset
        .into_option()
        .and_then(|offset| Tables { boot, offset }.discover());
    if let Some(c) = config {
        crate::serial_println!(
            "[POWER] ACPI pm1a={:#x} pm1b={:#x} S5=({:#x},{:#x}) reset={:#x}",
            c.pm1a,
            c.pm1b,
            c.sleep_a,
            c.sleep_b,
            c.reset_port
        );
        crate::log_info!(
            "[POWER] ACPI pm1a={} pm1b={} s5a={} s5b={} reset={}",
            c.pm1a,
            c.pm1b,
            c.sleep_a,
            c.sleep_b,
            c.reset_port
        );
    } else {
        crate::log_warn!("POWER E001: Bảng ACPI không có sẵn; tắt máy bị tắt");
    }
    *CONTROLS.lock() = config;
}

fn settle() {
    // Bounded I/O delay (~1 ms); never leave the GUI in an infinite loop if firmware refuses.
    for _ in 0..1_000 {
        unsafe {
            let _ = Port::<u8>::new(0x80).read();
        }
    }
}

fn wait_ms(millis: usize) {
    for _ in 0..millis {
        settle();
    }
}

pub fn execute(action: Action) -> Result<(), &'static str> {
    crate::serial_println!("[POWER] {:?} requested", action);
    crate::log::log_raw(LogLevel::Info, match action {
        Action::Shutdown => "Yêu cầu tắt hệ thống",
        Action::Restart => "Yêu cầu khởi động lại hệ thống",
    });
    crate::crash_log::checkpoint(format_args!("POWER {:?}: firmware operation pending", action));
    crate::serial_println!("[POWER] diagnostic saved; reading controls");
    let config = *CONTROLS.try_lock().ok_or("POWER E005: Bộ điều khiển nguồn đang bận.")?;
    crate::serial_println!("[POWER] controls acquired");
    match action {
        Action::Shutdown => {
            let Some(c) = config.filter(|c| c.pm1a != 0) else {
                return Err("POWER E001: Không có ACPI S5 hợp lệ trên máy này.");
            };
            // The whole firmware sequence runs with interrupts disabled: timer,
            // USB and NIC activity during the S5 transition can leave real
            // firmware half-switched (screen frozen, power still on).
            x86_64::instructions::interrupts::without_interrupts(|| unsafe {
                if Port::<u16>::new(c.pm1a).read() & 1 == 0 {
                    if c.smi_port == 0 || c.acpi_enable == 0 {
                        return Err("POWER E002: Firmware không bật được ACPI.");
                    }
                    crate::crash_log::checkpoint(format_args!(
                        "POWER Shutdown: ACPI enable via SMI {:#x}",
                        c.smi_port
                    ));
                    Port::<u8>::new(c.smi_port).write(c.acpi_enable);
                    // SMI latency on real boards is far above a bare spin loop;
                    // poll ~100 ms through the I/O delay instead.
                    let mut enabled = false;
                    for _ in 0..100 {
                        settle();
                        if Port::<u16>::new(c.pm1a).read() & 1 != 0 {
                            enabled = true;
                            break;
                        }
                    }
                    if !enabled {
                        return Err("POWER E002: Firmware không bật được ACPI.");
                    }
                    settle();
                }
                let preserved = Port::<u16>::new(c.pm1a).read() & !((7 << 10) | (1 << 13));
                crate::serial_println!(
                    "[POWER] S5 write pm1a={:#x} value={:#x}",
                    c.pm1a,
                    preserved | c.sleep_a | (1 << 13)
                );
                crate::crash_log::checkpoint(format_args!(
                    "POWER Shutdown: S5 write pm1a={:#x} typ={:#x}",
                    c.pm1a,
                    c.sleep_a >> 10
                ));
                Port::<u16>::new(c.pm1a).write(preserved | c.sleep_a | (1 << 13));
                if c.pm1b != 0 {
                    let preserved = Port::<u16>::new(c.pm1b).read() & !((7 << 10) | (1 << 13));
                    Port::<u16>::new(c.pm1b).write(preserved | c.sleep_b | (1 << 13));
                }
                // Stay quiet: firmware cuts power here, typically well under a
                // second. Only if it is still running after 3 s do we report E003.
                wait_ms(3_000);
                Err("POWER E003: Firmware không thực hiện tắt máy.")
            })
        }
        Action::Restart => {
            x86_64::instructions::interrupts::without_interrupts(|| {
                if let Some(c) = config.filter(|c| c.reset_port != 0) {
                    crate::serial_println!(
                        "[POWER] reset write port={:#x} value={:#x}",
                        c.reset_port,
                        c.reset_value
                    );
                    crate::crash_log::checkpoint(format_args!(
                        "POWER Restart: reset write port={:#x}",
                        c.reset_port
                    ));
                    unsafe {
                        Port::<u8>::new(c.reset_port).write(c.reset_value);
                    }
                    wait_ms(500);
                }
                crate::serial_println!("[POWER] 8042 reset: waiting for input buffer");
                crate::crash_log::checkpoint(format_args!("POWER Restart: 8042 reset"));
                for _ in 0..100_000 {
                    if unsafe { Port::<u8>::new(0x64).read() } & 2 == 0 {
                        unsafe {
                            crate::serial_println!("[POWER] 8042 reset write");
                            Port::<u8>::new(0x64).write(0xfe);
                        }
                        wait_ms(500);
                        break;
                    }
                }
            });
            Err("POWER E004: Firmware không thực hiện khởi động lại.")
        }
    }
}
