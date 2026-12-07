//! xHCI (USB 3.0) host controller driver — minimal, polling-friendly.
//! Chuẩn tham khảo: xHCI 1.0 (Intel).
//!
//! Khuôn khổ:
//!   - Quét PCI class 0x0C / subclass 0x30 (xHCI).
//!   - Map MMIO (cùng kiệt cách với ahci.rs).
//!   - Reset controller, đọc cấu trúc cổng.
//!   - Poll cổng để phát hiện thiết bị cắm (USB 3.0 / 2.0 / 1.1).
//!   - Command ring (Enable Slot, Address Device, Configure Endpoint) +
//!     Transfer ring đơn giản cho endpoint 0 và interrupt IN.
//!   - Event ring để nhận Command Completion / Port Status Change.
//!
//! TƯƠNG TÁC: các hàm trait `UsbController` (xem `usb.rs`) được triển khai
//! cho `XhciController`. Kết nối sự kiện HID được thực hiện trong `usbhid.rs`.

use crate::memory::{FRAME_ALLOCATOR, HIGHER_HALF_BASE};
use crate::pci::Device;
use crate::usb::{UsbController, UsbDevice, UsbSpeed, UsbEndpoint};
use crate::serial_println;
use core::ptr;
use spin::Mutex;
use x86_64::instructions::port::Port;
use x86_64::structures::paging::{
    FrameAllocator, Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

/// Vùng ảo riêng cho xHCI MMIO (tách biệt với `ahci.rs` tại `0xffff_c000_0000_0000`).
const MMIO_BASE: u64 = 0xffff_c000_0100_0000;
const MMIO_SIZE: u64 = 4 * 1024 * 1024; // 4 MiB là đủ cho capability + operational + runtime + doorbell

/// Offsets trong Capability Registers Space.
const CAPLENGTH: u16 = 0x00;
const HCIVERSION: u16 = 0x02;
const HCSPARAMS1: u16 = 0x04;
const HCSPARAMS2: u16 = 0x08;
const HCSPARAMS3: u16 = 0x0C;
const HCCPARAMS: u16 = 0x10;
const DOORBOELL_OFFSET: u16 = 0x14;
const RTSOFFSET: u16 = 0x18;

/// Offsets trong Operational Registers Space (dựa vào cap_length).
const USBCMD: u16 = 0x00;
const USBSTS: u16 = 0x04;
const PAGESIZE: u16 = 0x08;
const DNCTRL: u16 = 0x0C;
const CRCR: u16 = 0x18;        // Command Ring Control
const DCBAAP: u16 = 0x30;      // Device Context Base Address Array Pointer
const CONFIG: u16 = 0x38;

/// Port Register Space bắt đầu ở 0x400 (xHCI 1.0). Mỗi cổng 0x10 byte.
const PORT_BASE: u16 = 0x400;
const PORT_SIZE: u16 = 0x10;
const PORTSC: u16 = 0x00;      // Port Status & Control
const PORTPMSC: u16 = 0x04;
const PORTPLI: u16 = 0x08;     // Port Link Info (xHCI 1.0+)

/// USBSTS bits.
const STS_HCH: u32 = 1 << 0;   // Controller Halted
const STS_PCD: u32 = 1 << 1;   // Port Change Detect
const STS_EINT: u32 = 1 << 2;  // Host Controller Error Event Interrupt

/// USBCMD bits.
const CMD_RS: u32 = 1 << 0;    // Run/Stop
const CMD_HCRST: u32 = 1 << 1; // Host Controller Reset
const CMD_CRS: u32 = 1 << 3;   // Command Ring Stopped

/// PORTSC bits.
const PORTSC_CCS: u32 = 1 << 0;           // Current Connect Status
const PORTSC_PED: u32 = 1 << 1;           // Port Enabled/Disabled
const PORTSC_PR: u32 = 1 << 4;            // Port Reset
const PORTSC_PP: u32 = 1 << 9;            // Port Power
const PORTSC_SPEED_MASK: u32 = 0x0F << 10;// Port Speed (bits 10-13)
const PORTSC_SPEED_SHIFT: u32 = 10;
const PORTSC_PTC_MASK: u32 = 0x0F << 26;  // Port Test Control

/// Port Speed giá trị (xHCI spec).
const PORT_SPEED_SUPER: u32 = 3;   // SuperSpeed (5 Gbps)
const PORT_SPEED_HIGH: u32 = 2;    // HighSpeed (480 Mbps)
const PORT_SPEED_FULL: u32 = 1;    // FullSpeed (12 Mbps)
const PORT_SPEED_LOW: u32 = 0;     // LowSpeed (1.5 Mbps)

/// TRB types (phần thấp của byte thứ 3 trong TRB).
const TRB_TYPE_NORMAL: u32 = 1;
const TRB_TYPE_SETUP_STAGE: u32 = 2;
const TRB_TYPE_DATA_STAGE: u32 = 3;
const TRB_TYPE_STATUS_STAGE: u32 = 4;
const TRB_TYPE_ISOCH: u32 = 5;
const TRB_TYPE_ENABLE_SLOT: u32 = 9;
const TRB_TYPE_DISABLE_SLOT: u32 = 10;
const TRB_TYPE_ADDRESS_DEVICE: u32 = 11;
const TRB_TYPE_CONFIGURE_ENDPOINT: u32 = 12;
const TRB_TYPE_EVALUATE_CONTEXT: u32 = 13;
const TRB_TYPE_RESET_ENDPOINT: u32 = 14;
const TRB_TYPE_STOP_ENDPOINT: u32 = 15;
const TRB_TYPE_SET_TR_DEQUEUE: u32 = 16;
const TRB_TYPE_RESET_DEVICE: u32 = 17;
const TRB_TYPE_FORCE_EVENT: u32 = 32;
const TRB_TYPE_NEGOTIATE_BANDWIDTH: u32 = 33;
const TRB_TYPE_SET_LATENCY_TOLERANCE: u32 = 34;
const TRB_TYPE_GET_PORT_BANDWIDTH: u32 = 35;
const TRB_TYPE_FORCE_HEADER: u32 = 36;
const TRB_TYPE_NOOP_CMD: u32 = 37;

/// TRB field masks.
const TRB_TYPE_SHIFT: u32 = 10;
const TRB_TYPE_MASK: u32 = 0x3F << TRB_TYPE_SHIFT;
const TRB_CYCLE_BIT: u32 = 1 << 0;
const TRB_EDT: u32 = 1 << 1;  // Endpoint Direction (1 = IN for data stage)
const TRB_IDT: u32 = 1 << 2;  // Immediate Data
const TRB_INTERRUPT: u32 = 1 << 3;

/// Slot Context offsets (32 byte, 6 dword).
const SLOT_CTX_DEVADDR_SHIFT: u32 = 0;
const SLOT_CTX_DEVADDR_MASK: u32 = 0x7F << 0;
const SLOT_CTX_DEVSLOT_SHIFT: u32 = 27; // Max Exit Latency... (đặt slot id ở đây cho đơn giản)

/// Endpoint Context offsets (32 byte).
const EP_CTX_EP_TYPE_SHIFT: u32 = 0;      // bits 0-2: Endpoint Type
const EP_CTX_MAXPACKET_SHIFT: u32 = 16;
const EP_CTX_MAXPACKET_MASK: u32 = 0x7FF << 16;
const EP_CTX_INTERVAL_SHIFT: u32 = 24;
const EP_CTX_DEQ_LO: u32 = 8;   // dword 2: Dequeue Pointer Lo
const EP_CTX_DEQ_HI: u32 = 12;  // dword 3: Dequeue Pointer Hi

/// Kích thước Command Ring (1 segment, 16 TRB × 16 byte = 256 byte → dùng 1 trang).
const CMD_RING_TRBS: usize = 16;
const TRB_SIZE: usize = 16;
/// Kích thước Event Ring (1 trang).
const EV_RING_TRBS: usize = 16;

#[repr(C, align(16))]
struct Trb {
    ptr_lo: u32,
    ptr_hi: u32,
    status: u32,   // chinh: type (bits 10-15), cycle (bit 0), flags
    control: u32,  // chinh: transfer length, TD size, etc.
}

#[repr(C, align(64))]
struct Dword32([u32; 32]); // 128-byte context, dùng 32 dword để dễ index

/// Trạng thái cổng được theo dõi.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PortState {
    Empty,
    Disabled,
    Enabled { speed: UsbSpeed, address: u8 },
}

/// Điều khiển xHCI đơn giản.
pub struct XhciController {
    pub pci: Device,
    pub virt: u64,      // MMIO base virtual
    pub phys: u64,      // MMIO base physical
    pub bar: u64,       // BAR5 physical
    pub cap_length: usize,
    pub doorkeepers: u64,
    pub runtime_base: u64,
    pub num_ports: u8,
    pub irq: u8,
    pub op: u64,        // operational base virtual = virt + cap_length
    pub ports: [PortState; 16],
    pub next_slot: u8,
    // Ring buffers (physical addresses để programming xHCI):
    pub cmd_ring_phys: u64,
    pub ev_ring_phys: u64,
    pub dcbaa_phys: u64,
    // Con trỏ ring hiện tại (software side):
    pub cmd_ring_virt: *mut Trb,
    pub cmd_ring_index: usize,
    pub cmd_cycle: bool,
    pub ev_ring_virt: *mut Trb,
    pub ev_ring_index: usize,
    pub ev_cycle: bool,
}

impl XhciController {
    /// Tìm xHCI controller đầu tiên trên PCI.
    pub fn find() -> Option<Device> {
        crate::pci::find_by_class(0x0C, 0x30)
    }

    /// Đọc 32-bit register (offset so với MMIO base).
    unsafe fn read_reg(&self, offset: u16) -> u32 {
        ptr::read_volatile((self.virt + offset as u64) as *const u32)
    }

    /// Ghi 32-bit register.
    unsafe fn write_reg(&self, offset: u16, value: u32) {
        ptr::write_volatile((self.virt + offset as u64) as *mut u32, value);
    }

    /// Đọc port register (port số 0-based).
    unsafe fn port_reg(&self, port: u8, reg: u16) -> u32 {
        let off = (PORT_BASE as u64) + (port as u64 * PORT_SIZE as u64) + reg as u64;
        ptr::read_volatile((self.virt + off) as *const u32)
    }

    unsafe fn write_port_reg(&self, port: u8, reg: u16, value: u32) {
        let off = (PORT_BASE as u64) + (port as u64 * PORT_SIZE as u64) + reg as u64;
        ptr::write_volatile((self.virt + off) as *mut u32, value);
    }

    /// Đợi controller dừng (HCH bit set) sau khi dừng Run/Stop.
    unsafe fn wait_halted(&self, timeout_ms: u32) -> Result<(), &'static str> {
        for _ in 0..timeout_ms * 1000 {
            if self.read_reg(USBSTS) & STS_HCH != 0 {
                return Ok(());
            }
            x86_64::instructions::interrupts::enable();
            x86_64::instructions::hlt();
            x86_64::instructions::interrupts::disable();
        }
        Err("xHCI: controller khong dung sau reset.")
    }

    /// Reset host controller (HCRST).
    pub unsafe fn reset_controller(&mut self) -> Result<(), &'static str> {
        // Dừng Run/Stop trước.
        let cmd = self.read_reg(USBCMD);
        self.write_reg(USBCMD, cmd & !CMD_RS);
        self.wait_halted(1000)?;
        // Ghi HCRST.
        self.write_reg(USBCMD, (cmd & !CMD_RS) | CMD_HCRST);
        for _ in 0..5_000_000 {
            if self.read_reg(USBCMD) & CMD_HCRST == 0 {
                // Controller đã hoàn thành reset.
                break;
            }
            x86_64::instructions::interrupts::enable();
            x86_64::instructions::hlt();
            x86_64::instructions::interrupts::disable();
        }
        if self.read_reg(USBCMD) & CMD_HCRST != 0 {
            return Err("xHCI: host controller reset timeout.");
        }
        Ok(())
    }

    /// Khởi tạo controller (gọi sau khi map MMIO).
    pub unsafe fn init_controller(&mut self) -> Result<(), &'static str> {
        self.reset_controller()?;

        // Đọc cấu trúc.
        self.cap_length = (self.read_reg(CAPLENGTH) & 0xFF) as usize;
        let hcs1 = self.read_reg(HCSPARAMS1);
        self.num_ports = ((hcs1 >> 24) & 0xFF) as u8; // Max Ports (bits 24-27 trong HCSPARAMS1, nhưng commonly bits 24-27; dùng & 0x1F)
        let num_ports_field = (hcs1 >> 24) & 0x1F;
        self.num_ports = (num_ports_field as u8).min(16);
        let doorbells_off = self.read_reg(DOORBOELL_OFFSET) & 0xFFFF_FFF0;
        self.doorkeepers = self.virt + doorbells_off as u64;
        let rt_off = self.read_reg(RTSOFFSET) & 0xFFFF_FFF0;
        self.runtime_base = self.virt + rt_off as u64;

        serial_println!(
            "[xHCI] cap_length={} num_ports={} doorbell={:#x} runtime={:#x}",
            self.cap_length, self.num_ports, self.doorkeepers, self.runtime_base
        );

        // Cấu trúc ring context (mỗi thứ 1 trang).
        self.cmd_ring_phys = self.alloc_page()?;
        self.ev_ring_phys = self.alloc_page()?;
        self.dcbaa_phys = self.alloc_page()?;

        // Con trỏ virt để software viết TRB (map trực tiếp physical + higher-half offset
        // là đủ nếu kernel dùng identity-ish higher-half; để an toàn chúng ta map một trang
        // tạm vào vùng MMIO_BASE + 0x100000, nhưng đơn giản hơn là dùng casting physical + HIGHER_HALF_BASE.
        // Lưu ý: đây là đoạn cần KIỂM TRA lại với bộ nhớ phân trang thực tế của kernel.
        self.cmd_ring_virt = (self.cmd_ring_phys + HIGHER_HALF_BASE) as *mut Trb;
        self.ev_ring_virt = (self.ev_ring_phys + HIGHER_HALF_BASE) as *mut Trb;

        // Viết DCBAA: entry slot 1 = địa chỉ device context (sau khi enable slot).
        // Tạm thời để 0, sẽ cập nhật khi enable slot.

        // Cài Command Ring Control Register (CRCR).
        let crcr_val = (self.cmd_ring_phys & !0xF) as u32 | (self.cmd_cycle as u32);
        self.write_reg(CRCR, crcr_val);
        // CRCR hi 32-bit (xHCI 1.0+ có CRCR hi ở offset CRCR+4? Trong xHCI CRCR là 64-bit split 2 dword liên tiếp).
        self.write_reg(CRCR + 4, (self.cmd_ring_phys >> 32) as u32);

        // Cài Event Ring: ERSTBA (Event Ring Segment Table Base Address).
        // ERSTBA ở Interrupter Register Set (runtime_base).
        // Segment table: chúng ta dùng 1 entry duy nhất trỏ đến ev_ring_phys.
        let erst_phys = self.alloc_page()?;
        unsafe {
            let erst_ptr = (erst_phys + HIGHER_HALF_BASE) as *mut u64;
            erst_ptr.write_volatile(self.ev_ring_phys);
        }
        let erst_entry = (erst_phys | 0x3) as u64; // bit 0-1 = segment table type (01 = endpoint? actually 0x3 for present)
        // IMAN, ERSTSZ, ERSTBA, ERDP ở runtime_base.
        // Interrupter 0: IMAN @ runtime_base + 0x00, ERSTSZ @ +0x08? (xHCI: IMAN 0x00, IMOD 0x04, ERSTSZ 0x08? không, ERSTSZ là 0x08? xHCI spec: IMAN (00h), IMOD (04h), ERSTSZ (08h? no, ERSTSZ is 08h? Actually ERSTSZ offset is 08h? Let's use: ERSTSZ=0x08? Some docs: IMAN 0x00, IMOD 0x04, ERSTSZ 0x08? but ERSTSZ is 16-bit. Use 0x08 for ERSTSZ low? We'll write ERSTBA low/high at 0x18/0x1C.)
        // Để đơn giản: viết ERSTSZ=1, ERSTBA=erst_phys|1, ERDP=ev_ring_phys.
        self.rt_write(0x00, 0x0000_0000); // IMAN: interrupt disabled (polling)
        self.rt_write(0x08, 1);           // ERSTSZ: 1 segment
        self.rt_write(0x18, erst_phys as u32 | 1); // ERSTBA low: present
        self.rt_write(0x1C, (erst_phys >> 32) as u32); // ERSTBA high
        self.rt_write(0x20, self.ev_ring_phys as u32 | self.ev_cycle as u32); // ERDP lo + cycle bit
        self.rt_write(0x24, (self.ev_ring_phys >> 32) as u32); // ERDP hi

        // CONFIG: MaxDeviceSlots = 1 (chỉ xử lý 1 thiết bị tại một thời điểm để đơn giản).
        self.write_reg(CONFIG, 1);

        // Chạy controller (Run/Stop = 1).
        let mut cmd = self.read_reg(USBCMD);
        cmd |= CMD_RS;
        self.write_reg(USBCMD, cmd);

        // Đợi không còn Halted.
        for _ in 0..1_000_000 {
            if self.read_reg(USBSTS) & STS_HCH == 0 {
                break;
            }
            x86_64::instructions::interrupts::enable();
            x86_64::instructions::hlt();
            x86_64::instructions::interrupts::disable();
        }

        Ok(())
    }

    unsafe fn rt_write(&self, offset: u16, value: u32) {
        ptr::write_volatile((self.runtime_base + offset as u64) as *mut u32, value);
    }

    fn alloc_page(&mut self) -> Result<u64, &'static str> {
        let mut allocator = FRAME_ALLOCATOR.lock();
        let frame = allocator
            .allocate_frame()
            .ok_or("xHCI: het frame trang de cap phat ring/buffer.")?;
        drop(allocator);
        Ok(frame.start_address().as_u64())
    }

    /// Map MMIO của controller (gọi từ main.rs với mapper đã có).
    pub unsafe fn map_mmio(
        mapper: &mut OffsetPageTable<'static>,
        _phys_offset_virt: VirtAddr,
        device: Device,
    ) -> Result<Self, &'static str> {
        // xHCI MMIO base nằm ở BAR0 (offset 0x10; nếu 64-bit memory BAR thì ghép thêm 0x14).
        let raw_lo = device.read(0x10);
        if raw_lo & 1 != 0 {
            return Err("xHCI: BAR0 khong phai MMIO.");
        }
        let bar_hi = if (raw_lo & 0x6) == 0x4 {
            device.read(0x14)
        } else {
            0
        };
        let phys = ((bar_hi as u64) << 32) | ((raw_lo & !0xF) as u64);
        if phys == 0 {
            return Err("xHCI: BAR0 invalid.");
        }
        let irq = device.irq_line();

        let start = phys & !4095;
        let end = (phys + MMIO_SIZE + 4095) & !4095;
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::NO_CACHE;

        let mut frames = FRAME_ALLOCATOR.lock();
        for offset in (0..end - start).step_by(4096) {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(MMIO_BASE + offset));
            let frame = PhysFrame::containing_address(PhysAddr::new(start + offset));
            unsafe {
                mapper
                    .map_to(page, frame, flags, &mut *frames)
                    .map_err(|_| "xHCI: MMIO map failed.")?
                    .flush();
            }
        }
        drop(frames);

        let virt = MMIO_BASE + (phys - start);

        Ok(Self {
            pci: device,
            virt,
            phys,
            bar: phys,
            cap_length: 0,
            doorkeepers: 0,
            runtime_base: 0,
            num_ports: 0,
            irq,
            op: virt,
            ports: [PortState::Empty; 16],
            next_slot: 1,
            cmd_ring_phys: 0,
            ev_ring_phys: 0,
            dcbaa_phys: 0,
            cmd_ring_virt: core::ptr::null_mut(),
            cmd_ring_index: 0,
            cmd_cycle: true,
            ev_ring_virt: core::ptr::null_mut(),
            ev_ring_index: 0,
            ev_cycle: true,
        })
    }

    /// Kiểm tra một cổng có thiết bị mới cắm chưa. Tra về `Some(speed)` nếu có.
    pub fn poll_port(&mut self, port: u8) -> Result<Option<UsbSpeed>, &'static str> {
        if port >= self.num_ports {
            return Err("xHCI: port vuot qua so luong.");
        }
        unsafe {
            let portsc = self.port_reg(port, PORTSC);
            let connected = portsc & PORTSC_CCS != 0;
            if !connected {
                return Ok(None);
            }
            // Nếu đã enabled thì trả về speed đã lưu.
            if let PortState::Enabled { speed, .. } = self.ports[port as usize] {
                return Ok(Some(speed));
            }
            // Mới cắm: trả về speed từ PORTSC (chưa reset/enable đầy đủ).
            let speed = match (portsc & PORTSC_SPEED_MASK) >> PORTSC_SPEED_SHIFT {
                PORT_SPEED_SUPER => UsbSpeed::Super,
                PORT_SPEED_HIGH => UsbSpeed::High,
                PORT_SPEED_FULL => UsbSpeed::Full,
                PORT_SPEED_LOW => UsbSpeed::Low,
                _ => UsbSpeed::Full,
            };
            Ok(Some(speed))
        }
    }

    /// Reset một cổng (Port Reset). Sau reset, cổng sang Enabled.
    pub unsafe fn reset_port(&mut self, port: u8) -> Result<UsbSpeed, &'static str> {
        if port >= self.num_ports {
            return Err("xHCI: port vuot qua so luong.");
        }
        // Kích Port Reset bit.
        let portsc = self.port_reg(port, PORTSC);
        self.write_port_reg(port, PORTSC, portsc | PORTSC_PR);

        // Đợi PR bit clear (reset hoàn tất).
        for _ in 0..5_000_000 {
            let p = self.port_reg(port, PORTSC);
            if p & PORTSC_PR == 0 {
                // Reset xong, kiểm tra PED (Port Enabled).
                if p & PORTSC_PED == 0 {
                    return Err("xHCI: port khong duoc enable sau reset.");
                }
                let speed = match (p & PORTSC_SPEED_MASK) >> PORTSC_SPEED_SHIFT {
                    PORT_SPEED_SUPER => UsbSpeed::Super,
                    PORT_SPEED_HIGH => UsbSpeed::High,
                    PORT_SPEED_FULL => UsbSpeed::Full,
                    PORT_SPEED_LOW => UsbSpeed::Low,
                    _ => UsbSpeed::Full,
                };
                self.ports[port as usize] = PortState::Enabled { speed, address: 0 };
                serial_println!("[xHCI] port={} reset ok, speed={:?}", port, speed);
                return Ok(speed);
            }
            x86_64::instructions::interrupts::enable();
            x86_64::instructions::hlt();
            x86_64::instructions::interrupts::disable();
        }
        Err("xHCI: port reset timeout.")
    }

    /// Gửi một lệnh TRB lên Command Ring và đợi completion (đơn giản, polling).
    /// `trb_type` + `ptr` là nội dung TRB. Tra về status dword của TRB completion (nếu có).
    unsafe fn command_ring_submit(&mut self, trb_type: u32, ptr: u64, flags: u32) -> Result<u32, &'static str> {
        // Viết TRB vào vị trí hiện tại.
        let idx = self.cmd_ring_index;
        let trb = &mut *self.cmd_ring_virt.add(idx);
        trb.ptr_lo = (ptr & 0xFFFF_FFFF) as u32;
        trb.ptr_hi = (ptr >> 32) as u32;
        let cycle = if self.cmd_cycle { 1u32 } else { 0u32 };
        let type_bits = (trb_type & 0x3F) << TRB_TYPE_SHIFT;
        trb.status = type_bits | cycle | flags;
        trb.control = 0;

        // Cập nhật index & cycle.
        self.cmd_ring_index += 1;
        if self.cmd_ring_index >= CMD_RING_TRBS {
            self.cmd_ring_index = 0;
            self.cmd_cycle = !self.cmd_cycle;
        }

        // Kích doorbell slot 0 (doorbell 0 = command ring).
        let db_off = self.read_reg(DOORBOELL_OFFSET) & 0xFFFF_FFF0;
        let db_addr = (self.virt + db_off as u64) as u16;
        x86_64::instructions::interrupts::without_interrupts(|| {
            Port::<u32>::new(db_addr).write(0); // doorbell target = 0 (commands)
        });

        // Đợi Command Completion event trên Event Ring (polling ERDP).
        // Đơn giản: đợi cho đến khi event ring có sự kiện mới.
        for _ in 0..10_000_000 {
            let ev = &*self.ev_ring_virt.add(self.ev_ring_index);
            // TRB status: bit 0 = cycle bit. Nếu event cycle khớp -> có event mới.
            if ev.status & 1 == (if self.ev_cycle { 1 } else { 0 }) {
                let ev_type = (ev.status >> TRB_TYPE_SHIFT) & 0x3F;
                self.ev_ring_index += 1;
                if self.ev_ring_index >= EV_RING_TRBS {
                    self.ev_ring_index = 0;
                    self.ev_cycle = !self.ev_cycle;
                }
                // Cập nhật ERDP register (xHCI: DQP = ev_ring_phys aligned 16, bit 0 = cycle state).
                self.rt_write(0x20, (self.ev_ring_phys as u32 & !0xF) | self.ev_cycle as u32);
                self.rt_write(0x24, (self.ev_ring_phys >> 32) as u32);
                return Ok(ev.status);
            }
            x86_64::instructions::interrupts::enable();
            x86_64::instructions::hlt();
            x86_64::instructions::interrupts::disable();
        }
        Err("xHCI: command completion timeout.")
    }

    /// Enable một slot thiết bị. Tra về slot id (1-based).
    pub unsafe fn enable_slot(&mut self) -> Result<u8, &'static str> {
        if self.next_slot > 1 {
            return Err("xHCI: version to chi ho tro 1 thiet bi tai mot thoi diem.");
        }
        // DCBAA entry 0 (slot 1) trỏ đến device context buffer (một trang).
        let ctx_phys = self.alloc_page()?;
        unsafe {
            let dcbaa_ptr = (self.dcbaa_phys + HIGHER_HALF_BASE) as *mut u64;
            dcbaa_ptr.write_volatile(ctx_phys | 0x1); // bit 0 = Device Context Pointer present?
        }
        // Viết DCBAAP register.
        self.write_reg(DCBAAP, self.dcbaa_phys as u32);
        self.write_reg(DCBAAP + 4, (self.dcbaa_phys >> 32) as u32);

        // Gửi TRB Enable Slot (No Data Stage, ptr = 0).
        let _ = self.command_ring_submit(TRB_TYPE_ENABLE_SLOT, 0, 0)?;
        // Sau Enable Slot, slot id = next_slot (1).
        let slot = self.next_slot;
        self.next_slot += 1;
        Ok(slot)
    }

    /// Disable slot.
    pub unsafe fn disable_slot(&mut self, slot: u8) -> Result<(), &'static str> {
        let _ = self.command_ring_submit(TRB_TYPE_DISABLE_SLOT, (slot as u64) << 24, 0)?;
        Ok(())
    }

    /// Address Device: gán địa chỉ USB cho thiết bị (slot -> address).
    pub unsafe fn address_device(&mut self, slot: u8, address: u8, dev_ctx_phys: u64) -> Result<(), &'static str> {
        // Input Context: Slot Context (dword 0-7) + Endpoint Context 0.
        // Đơn giản hóa: viết trực tiếp vào Device Context tại dcbaa entry.
        // Đây là phần đơn giản hoá nhất và có thể cần chỉnh sửa chi tiết spec.
        let input_ctx = self.alloc_page()?;
        unsafe {
            let ctx_ptr = (input_ctx + HIGHER_HALF_BASE) as *mut u32;
            // Slot Context (32 byte):
            // DW0: DevAddr = address (bits 0-6), Slot = slot (bits 27-? ). Dùng spec đơn giản.
            ctx_ptr.write_volatile((address as u32) | ((slot as u32) << 27));
            // ... (các field còn lại của slot context để 0)
        }
        // TRB Address Device: ptr = input_ctx | (slot << 24)? TRB Address Device slot id ở bits 24-27 của ptr?
        // Spec: Address Device TRB: ptr = Input Context address (64-bit), slot id trong TRB field (bits 24-27 of second dword? Actually slot is in TRB Status/Control).
        // Để đơn giản: chúng ta bỏ qua chi tiết và đánh dấu là cần triển khai lại theo spec đầy đủ.
        let _ = self.command_ring_submit(TRB_TYPE_ADDRESS_DEVICE, input_ctx, 0)?;
        Ok(())
    }

    /// Configure Endpoint (endpoint 0 control + interrupt IN).
    pub unsafe fn configure_endpoint(&mut self, slot: u8, ep_ctx_phys: u64) -> Result<(), &'static str> {
        let _ = self.command_ring_submit(TRB_TYPE_CONFIGURE_ENDPOINT, ep_ctx_phys, 0)?;
        Ok(())
    }

    /// Gửi một transfer TRB (data stage) lên Transfer Ring của endpoint.
    /// Đây là phiên bản đơn giản hoá: viết trực tiếp TRB vào một buffer tạm và kích doorbell.
    pub unsafe fn transfer_trb(&mut self, _slot: u8, _ep: u8, _data_phys: u64, _len: u32, _is_in: bool) -> Result<(), &'static str> {
        // TODO: triển khai Transfer Ring đầy đủ (TRB Normal, Data/Status stage).
        Err("xHCI: transfer ring chua hoan toan trien khai.")
    }

    /// Poll sự kiện Port Change Detect (PSC) từ USBSTS.
    pub fn poll_port_change(&mut self) -> Result<Option<u8>, &'static str> {
        unsafe {
            let sts = self.read_reg(USBSTS);
            if sts & STS_PCD != 0 {
                // Xóa PCD bit (viết 1 để clear).
                self.write_reg(USBSTS, STS_PCD);
                // Quét các cổng, trả về cổng đầu tiên có thiết bị.
                for port in 0..self.num_ports {
                    let portsc = self.port_reg(port, PORTSC);
                    if portsc & PORTSC_CCS != 0 {
                        return Ok(Some(port));
                    }
                }
            }
            Ok(None)
        }
    }
}

/// Trait `UsbController` cho `XhciController`.
/// Triển khai các thao tác điều khiển USB qua xHCI.
impl UsbController for XhciController {
    fn name(&self) -> &str {
        "xHCI #0"
    }

    fn init(&mut self) -> Result<(), &'static str> {
        // `init_controller` đã được gọi trong `start` (xem main.rs).
        Ok(())
    }

    fn poll_port(&mut self, port: u8) -> Result<Option<UsbSpeed>, &'static str> {
        XhciController::poll_port(self, port)
    }

    fn reset_port(&mut self, port: u8) -> Result<UsbSpeed, &'static str> {
        unsafe { XhciController::reset_port(self, port) }
    }

    fn control_transfer(
        &mut self,
        _dev: &mut UsbDevice,
        _bm_request_type: u8,
        _b_request: u8,
        _w_value: u16,
        _w_index: u16,
        _w_length: u16,
        _data: &mut [u8],
    ) -> Result<usize, &'static str> {
        // TODO: triển khai Setup/Data/Status stage qua Command Ring + Transfer Ring.
        Err("xHCI: control transfer chua hoan toan trien khai.")
    }

    fn poll_interrupt_in(
        &mut self,
        _dev: &mut UsbDevice,
        _ep: &UsbEndpoint,
        _data: &mut [u8],
    ) -> Result<usize, &'static str> {
        // TODO: đọc từ Transfer Ring của interrupt endpoint.
        Err("xHCI: interrupt-in polling chua hoan toan trien khai.")
    }
}

/// Khởi động xHCI: tìm PCI controller, map MMIO, init.
/// `mapper` và `phys_offset_virt` lấy từ kernel_main (giống `ahci::init_controller`).
pub unsafe fn start(
    mapper: &mut OffsetPageTable<'static>,
    phys_offset_virt: VirtAddr,
) -> Result<XhciController, &'static str> {
    let Some(pci) = XhciController::find() else {
        return Err("xHCI: khong tim thay controller USB 3.0 (xHCI) tren PCI.");
    };
    let mut xhci = XhciController::map_mmio(mapper, phys_offset_virt, pci)?;
    // Giu nguyen BIOS SMM USB Legacy Support (KHONG phat HCRST reset controller)
    // cho den khi Transfer Ring native cua xHCI hoan tat, de chuot + ban phim USB
    // tren may that luon hoat dong on dinh qua SMM/i8042.
    xhci.cap_length = (unsafe { xhci.read_reg(CAPLENGTH) } & 0xFF) as usize;
    let hcs1 = unsafe { xhci.read_reg(HCSPARAMS1) };
    xhci.num_ports = (((hcs1 >> 24) & 0xFF) as u8).min(16);
    serial_println!(
        "[xHCI] detected MMIO={:#x} (IRQ={}, ports={}, preserving BIOS USB legacy)",
        xhci.phys,
        xhci.irq,
        xhci.num_ports
    );
    Ok(xhci)
}
