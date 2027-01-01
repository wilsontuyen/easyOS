//! xHCI (USB 3.0 / 2.0 / 1.1) host controller driver — polling-friendly, multi-controller,
//! supports UEFI Ownership Handoff, Intel 8/9-series PCH port routing, 32/64-byte contexts (CSZ),
//! Scratchpad Buffers, USB Hubs (up to 2 levels), hot-plug polling, and non-blocking Interrupt IN rings.

use crate::memory::FRAME_ALLOCATOR;
use crate::pci::{self, Device};
use crate::serial_println;
use crate::timer::ticks;
use crate::usb::{UsbController, UsbDevice, UsbEndpoint, UsbSpeed};
use core::ptr;
use core::sync::atomic::{fence, Ordering};
use x86_64::instructions::port::Port;
use x86_64::structures::paging::{
    FrameAllocator, Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

/// Vung ao rieng cho xHCI MMIO (tach biet voi `ahci.rs` tai `0xffff_c000_0000_0000`).
const MMIO_BASE: u64 = 0xffff_c000_0100_0000;
const MMIO_STRIDE: u64 = 0x40000; // 256 KiB moi controller
const MAX_CONTROLLERS: usize = 4;
const MAX_HW_SLOTS: usize = 16;
const MAX_TOTAL_SLOTS: usize = 64;
const MAX_INTR_EPS: usize = 4;

/// Capability Registers Offsets (tinh tu `cap_base`).
const CAPLENGTH: u64 = 0x00;
const HCSPARAMS1: u64 = 0x04;
const HCSPARAMS2: u64 = 0x08;
const HCCPARAMS1: u64 = 0x10;
const DBOFF: u64 = 0x14;
const RTSOFF: u64 = 0x18;

/// Extended Capabilities - USBLEGSUP.
const USBLEGSUP_CAP_ID: u32 = 0x01;
const USBLEGSUP_HC_BIOS_OWNED: u32 = 1 << 16;
const USBLEGSUP_HC_OS_OWNED: u32 = 1 << 24;

/// Operational Registers Offsets (tinh tu `op_base = cap_base + cap_length`).
const USBCMD: u64 = 0x00;
const USBSTS: u64 = 0x04;
const DNCTRL: u64 = 0x14;
const CRCR: u64 = 0x18;
const DCBAAP: u64 = 0x30;
const CONFIG: u64 = 0x38;

/// Port Register Set (tinh tu `op_base + 0x400 + port * 0x10`).
const PORT_BASE: u64 = 0x400;
const PORT_STRIDE: u64 = 0x10;
const PORTSC: u64 = 0x00;

/// USBCMD bits.
const CMD_RS: u32 = 1 << 0;
const CMD_HCRST: u32 = 1 << 1;

/// USBSTS bits.
const STS_HCH: u32 = 1 << 0;
const STS_PCD: u32 = 1 << 3;
const STS_CNR: u32 = 1 << 11;

/// PORTSC bits.
const PORTSC_CCS: u32 = 1 << 0;
const PORTSC_PED: u32 = 1 << 1;
const PORTSC_PR: u32 = 1 << 4;
const PORTSC_PP: u32 = 1 << 9;
const PORTSC_SPEED_MASK: u32 = 0x0F << 10;
const PORTSC_SPEED_SHIFT: u32 = 10;
const PORTSC_CHANGE_BITS: u32 = 0x00FE_0000; // CSC, PEC, WRC, OCC, PRC, PLC, CEC (RW1C)

/// xHCI Port Speed IDs (xHCI Spec Table 7-26).
const SPEED_FULL: u8 = 1;
const SPEED_LOW: u8 = 2;
const SPEED_HIGH: u8 = 3;
const SPEED_SUPER: u8 = 4;
const SPEED_SUPER_PLUS: u8 = 5;

/// TRB Types (bits [15:10] trong dword `control`).
const TRB_TYPE_NORMAL: u32 = 1;
const TRB_TYPE_SETUP_STAGE: u32 = 2;
const TRB_TYPE_DATA_STAGE: u32 = 3;
const TRB_TYPE_STATUS_STAGE: u32 = 4;
const TRB_TYPE_LINK: u32 = 6;
const TRB_TYPE_ENABLE_SLOT: u32 = 9;
const TRB_TYPE_DISABLE_SLOT: u32 = 10;
const TRB_TYPE_ADDRESS_DEVICE: u32 = 11;
const TRB_TYPE_CONFIGURE_ENDPOINT: u32 = 12;
const TRB_TYPE_EVALUATE_CONTEXT: u32 = 13;
const TRB_TYPE_RESET_ENDPOINT: u32 = 14;
const TRB_TYPE_STOP_ENDPOINT: u32 = 15;
const TRB_TYPE_SET_TR_DEQUEUE: u32 = 16;

/// Event TRB Types.
const TRB_EVENT_TRANSFER: u32 = 32;
const TRB_EVENT_CMD_COMPLETION: u32 = 33;
const TRB_EVENT_PORT_STATUS_CHANGE: u32 = 34;

/// TRB Control Flags.
const TRB_CYCLE: u32 = 1 << 0;
const TRB_TC: u32 = 1 << 1;  // Toggle Cycle (Link TRB)
const TRB_ISP: u32 = 1 << 2; // Interrupt on Short Packet
const TRB_IOC: u32 = 1 << 5; // Interrupt On Completion
const TRB_IDT: u32 = 1 << 6; // Immediate Data
const TRB_DIR_IN: u32 = 1 << 16;
const TRB_TYPE_SHIFT: u32 = 10;

/// Completion Codes.
const CC_SUCCESS: u8 = 1;
const CC_STALL_ERROR: u8 = 6;
const CC_SHORT_PACKET: u8 = 13;

/// Timeout (ticks, PIT = 100 Hz).
const CMD_TIMEOUT_TICKS: u64 = 200;  // ~2 giay cho command
const BULK_TIMEOUT_TICKS: u64 = 500; // ~5 giay cho bulk transfer

/// Ring sizes (64 TRBs * 16 bytes = 1024 bytes, nam gon trong 1 trang 4 KiB).
const RING_TRBS: usize = 64;
const EV_RING_TRBS: usize = 64;

#[repr(C, align(16))]
#[derive(Clone, Copy)]
struct Trb {
    param_lo: u32,
    param_hi: u32,
    status: u32,
    control: u32,
}

#[derive(Clone, Copy)]
struct TransferRing {
    phys: u64,
    virt: *mut Trb,
    index: usize,
    cycle: bool,
}

impl TransferRing {
    const fn empty() -> Self {
        Self {
            phys: 0,
            virt: ptr::null_mut(),
            index: 0,
            cycle: true,
        }
    }

    unsafe fn init(phys: u64, virt: *mut Trb) -> Self {
        let mut ring = Self {
            phys,
            virt,
            index: 0,
            cycle: true,
        };
        ring.write_link_trb(true);
        ring
    }

    unsafe fn write_link_trb(&mut self, cycle: bool) {
        let link = self.virt.add(RING_TRBS - 1);
        ptr::write_volatile(ptr::addr_of_mut!((*link).param_lo), (self.phys & 0xFFFF_FFFF) as u32);
        ptr::write_volatile(ptr::addr_of_mut!((*link).param_hi), (self.phys >> 32) as u32);
        ptr::write_volatile(ptr::addr_of_mut!((*link).status), 0);
        let c = if cycle { TRB_CYCLE } else { 0 };
        fence(Ordering::Release);
        ptr::write_volatile(
            ptr::addr_of_mut!((*link).control),
            (TRB_TYPE_LINK << TRB_TYPE_SHIFT) | TRB_TC | c,
        );
    }

    unsafe fn enqueue(&mut self, param_lo: u32, param_hi: u32, status: u32, control_flags: u32) -> u64 {
        let idx = self.index;
        let c = if self.cycle { TRB_CYCLE } else { 0 };
        let trb_phys = self.phys + (idx as u64) * 16;
        let trb = self.virt.add(idx);
        ptr::write_volatile(ptr::addr_of_mut!((*trb).param_lo), param_lo);
        ptr::write_volatile(ptr::addr_of_mut!((*trb).param_hi), param_hi);
        ptr::write_volatile(ptr::addr_of_mut!((*trb).status), status);
        fence(Ordering::Release);
        ptr::write_volatile(
            ptr::addr_of_mut!((*trb).control),
            (control_flags & !TRB_CYCLE) | c,
        );

        self.index += 1;
        if self.index >= RING_TRBS - 1 {
            self.write_link_trb(self.cycle);
            self.index = 0;
            self.cycle = !self.cycle;
        }
        trb_phys
    }

    fn dequeue_ptr_with_dcs(&self) -> u64 {
        (self.phys + (self.index as u64) * 16) | u64::from(self.cycle)
    }
}

#[derive(Clone, Copy)]
struct IntrEpState {
    dci: u8,
    max_packet: u16,
    ring: TransferRing,
    buf_phys: u64,
    buf_virt: *mut u8,
    pending_len: Option<usize>,
}

impl IntrEpState {
    const fn empty() -> Self {
        Self {
            dci: 0,
            max_packet: 0,
            ring: TransferRing::empty(),
            buf_phys: 0,
            buf_virt: ptr::null_mut(),
            pending_len: None,
        }
    }
}

/// Trang thai mot endpoint Bulk (dung cho USB Mass Storage BOT).
#[derive(Clone, Copy)]
struct BulkEpState {
    dci: u8,
    max_packet: u16,
    ring: TransferRing,
    buf_phys: u64,
    buf_virt: *mut u8,
}

impl BulkEpState {
    const fn empty() -> Self {
        Self {
            dci: 0,
            max_packet: 0,
            ring: TransferRing::empty(),
            buf_phys: 0,
            buf_virt: ptr::null_mut(),
        }
    }
}

#[derive(Clone, Copy)]
struct SlotState {
    active: bool,
    disconnected: bool,   // xHCI bao thiet bi da ngat ket noi / slot chet
    dev_ctx_phys: u64,
    dev_ctx_virt: *mut u8,
    ep0_ring: TransferRing,
    speed_id: u8,
    route_string: u32,
    root_port_1based: u8,
    parent_hub_slot: u8,
    parent_port_1based: u8,
    ep0_mps: u16,
    max_dci: u8,
    failed_dci_mask: u32,
    intr_eps: [Option<IntrEpState>; MAX_INTR_EPS],
    /// Endpoint Bulk (index 0 = IN, index 1 = OUT) cho USB Mass Storage BOT.
    bulk_eps: [Option<BulkEpState>; 2],
    /// Trang thai nhan Bulk IN khong block (dung cho card mang USB).
    bulk_rx_active: bool,
    bulk_rx_trb_phys: u64,
    bulk_rx_req_len: u16,
    bulk_rx_done: bool,
    bulk_rx_done_cc: u8,
    bulk_rx_done_residual: u32,
}

impl SlotState {
    const fn empty() -> Self {
        Self {
            active: false,
            disconnected: false,
            dev_ctx_phys: 0,
            dev_ctx_virt: ptr::null_mut(),
            ep0_ring: TransferRing::empty(),
            speed_id: SPEED_FULL,
            route_string: 0,
            root_port_1based: 0,
            parent_hub_slot: 0,
            parent_port_1based: 0,
            ep0_mps: 8,
            max_dci: 1,
            failed_dci_mask: 0,
            intr_eps: [None; MAX_INTR_EPS],
            bulk_eps: [None; 2],
            bulk_rx_active: false,
            bulk_rx_trb_phys: 0,
            bulk_rx_req_len: 0,
            bulk_rx_done: false,
            bulk_rx_done_cc: 0,
            bulk_rx_done_residual: 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PortState {
    Empty,
    Enabled { speed: UsbSpeed },
}

/// Tre khoang `us` micro-giay bang cong I/O 0x80 (khong bat/tat ngat CPU, an toan khi IF=0).
fn busy_wait_us(us: u32) {
    unsafe {
        let mut port = Port::<u8>::new(0x80);
        for _ in 0..us {
            port.write(0);
            core::hint::spin_loop();
        }
    }
}

fn speed_from_id(id: u8) -> UsbSpeed {
    match id {
        SPEED_SUPER | SPEED_SUPER_PLUS => UsbSpeed::Super,
        SPEED_HIGH => UsbSpeed::High,
        SPEED_LOW => UsbSpeed::Low,
        _ => UsbSpeed::Full,
    }
}

fn default_ep0_mps(speed_id: u8) -> u16 {
    match speed_id {
        SPEED_SUPER | SPEED_SUPER_PLUS => 512,
        SPEED_HIGH => 64,
        _ => 8,
    }
}

fn compute_xhci_interval(speed_id: u8, b_interval: u8) -> u8 {
    match speed_id {
        SPEED_HIGH | SPEED_SUPER | SPEED_SUPER_PLUS => b_interval.clamp(1, 16) - 1,
        _ => {
            let frames_125us = (b_interval.max(1) as u32) * 8;
            let mut exp = 3u8; // 2^3 * 125us = 1ms
            while exp < 10 && (1u32 << (exp + 1)) <= frames_125us {
                exp += 1;
            }
            exp
        }
    }
}

/// Bo dieu khien mot chip xHCI vat ly.
struct SingleXhci {
    pci: Device,
    cap_base: u64,
    op_base: u64,
    db_base: u64,
    rt_base: u64,
    phys_bar: u64,
    phys_offset: u64,
    ctx_size: usize, // 32 hoac 64 byte tuy theo HCCPARAMS1.CSZ
    max_slots: u8,
    num_ports: u8,
    irq: u8,
    routed_intel_pch: bool,
    enumerated_ports_mask: u32,
    ports: [PortState; 32],
    slots: [SlotState; MAX_HW_SLOTS + 1],
    dcbaa_phys: u64,
    dcbaa_virt: *mut u64,
    cmd_ring: TransferRing,
    ev_ring_phys: u64,
    ev_ring_virt: *mut Trb,
    ev_ring_index: usize,
    ev_cycle: bool,
}

impl SingleXhci {
    const fn empty() -> Self {
        Self {
            pci: Device { bus: 0, slot: 0, function: 0 },
            cap_base: 0,
            op_base: 0,
            db_base: 0,
            rt_base: 0,
            phys_bar: 0,
            phys_offset: 0,
            ctx_size: 0,
            max_slots: 0,
            num_ports: 0,
            irq: 0,
            routed_intel_pch: false,
            enumerated_ports_mask: 0,
            ports: [PortState::Empty; 32],
            slots: [SlotState::empty(); MAX_HW_SLOTS + 1],
            dcbaa_phys: 0,
            dcbaa_virt: ptr::null_mut(),
            cmd_ring: TransferRing::empty(),
            ev_ring_phys: 0,
            ev_ring_virt: ptr::null_mut(),
            ev_ring_index: 0,
            ev_cycle: true,
        }
    }

    unsafe fn read_cap32(&self, offset: u64) -> u32 {
        ptr::read_volatile((self.cap_base + offset) as *const u32)
    }

    unsafe fn write_cap32(&self, offset: u64, val: u32) {
        ptr::write_volatile((self.cap_base + offset) as *mut u32, val);
    }

    unsafe fn read_op32(&self, offset: u64) -> u32 {
        ptr::read_volatile((self.op_base + offset) as *const u32)
    }

    unsafe fn write_op32(&self, offset: u64, val: u32) {
        ptr::write_volatile((self.op_base + offset) as *mut u32, val);
    }

    unsafe fn write_op64(&self, offset: u64, val: u64) {
        self.write_op32(offset, (val & 0xFFFF_FFFF) as u32);
        self.write_op32(offset + 4, (val >> 32) as u32);
    }

    unsafe fn read_port32(&self, port: u8, reg: u64) -> u32 {
        let off = PORT_BASE + (port as u64) * PORT_STRIDE + reg;
        ptr::read_volatile((self.op_base + off) as *const u32)
    }

    unsafe fn write_port32(&self, port: u8, reg: u64, val: u32) {
        let off = PORT_BASE + (port as u64) * PORT_STRIDE + reg;
        ptr::write_volatile((self.op_base + off) as *mut u32, val);
    }

    unsafe fn write_rt32(&self, offset: u64, val: u32) {
        // Interrupter 0 bat dau tai rt_base + 0x20
        ptr::write_volatile((self.rt_base + 0x20 + offset) as *mut u32, val);
    }

    unsafe fn write_rt64(&self, offset: u64, val: u64) {
        self.write_rt32(offset, (val & 0xFFFF_FFFF) as u32);
        self.write_rt32(offset + 4, (val >> 32) as u32);
    }

    unsafe fn ring_doorbell(&self, slot: u8, target: u32) {
        let addr = (self.db_base + (slot as u64) * 4) as *mut u32;
        ptr::write_volatile(addr, target);
    }

    /// Kiem tra nhanh trang thai ket noi (PORTSC_CCS) cua root port ma `hw_slot` dang gan truc tiep.
    /// Tra ve true neu cong van co thiet bi, false neu da bi rut khoi cong (CCS == 0).
    /// Neu `hw_slot` khong phai gan truc tiep root port (parent_hub_slot != 0), coi nhu van ket noi.
    unsafe fn is_root_port_connected(&self, hw_slot: u8) -> bool {
        let s = &self.slots[hw_slot as usize];
        if s.parent_hub_slot != 0 {
            return true;
        }
        let port = s.root_port_1based.saturating_sub(1) as u8;
        if port >= self.num_ports {
            return true;
        }
        let psc = self.read_port32(port, PORTSC);
        (psc & PORTSC_CCS) != 0
    }

    fn alloc_zeroed_page(&self) -> Result<(u64, *mut u8), &'static str> {
        let mut allocator = FRAME_ALLOCATOR.lock();
        let frame = allocator
            .allocate_frame()
            .ok_or("xHCI: het frame trang DMA.")?;
        drop(allocator);
        let phys = frame.start_address().as_u64();
        let virt = (phys + self.phys_offset) as *mut u8;
        unsafe {
            ptr::write_bytes(virt, 0, 4096);
        }
        Ok((phys, virt))
    }

    unsafe fn init_mmio_in_place(
        &mut self,
        mapper: &mut OffsetPageTable<'static>,
        phys_offset: u64,
        device: Device,
        ctrl_idx: usize,
    ) -> Result<(), &'static str> {
        device.enable_mmio_bus_master();

        let raw_lo = device.read_bar(0x10);
        if raw_lo & 1 != 0 {
            return Err("xHCI: BAR0 không phải MMIO.");
        }
        let bar_hi = if (raw_lo & 0x6) == 0x4 {
            device.read_bar(0x14)
        } else {
            0
        };
        let phys = ((bar_hi as u64) << 32) | ((raw_lo & !0xF) as u64);
        if phys == 0 {
            return Err("xHCI: BAR0 == 0.");
        }

        let start = phys & !0xFFF;
        let page_offset = phys - start;
        let virt_base = MMIO_BASE + (ctrl_idx as u64) * MMIO_STRIDE;
        let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_CACHE;

        let map_pages = |mapper: &mut OffsetPageTable<'static>,
                         from_page: usize,
                         to_page: usize|
         -> Result<(), &'static str> {
            let mut frames = FRAME_ALLOCATOR.lock();
            for p in from_page..to_page {
                let offset = (p as u64) * 4096;
                let page = Page::<Size4KiB>::containing_address(VirtAddr::new(virt_base + offset));
                let frame = PhysFrame::containing_address(PhysAddr::new(start + offset));
                mapper
                    .map_to(page, frame, flags, &mut *frames)
                    .map_err(|_| "xHCI: map_to MMIO thất bại.")?
                    .flush();
            }
            Ok(())
        };

        // Map trang dau tien de doc CAPLENGTH / DBOFF / RTSOFF / HCCPARAMS1
        map_pages(mapper, 0, 1)?;
        let cap_base = virt_base + page_offset;
        let cap_len = (ptr::read_volatile((cap_base + CAPLENGTH) as *const u32) & 0xFF) as u64;
        let db_off = (ptr::read_volatile((cap_base + DBOFF) as *const u32) & !0x3) as u64;
        let rt_off = (ptr::read_volatile((cap_base + RTSOFF) as *const u32) & !0x1F) as u64;
        let hcc1 = ptr::read_volatile((cap_base + HCCPARAMS1) as *const u32);
        let xecp_off = ((hcc1 >> 16) & 0xFFFF) as u64 * 4;

        let max_needed = (cap_len + 0x800)
            .max(db_off + 0x800)
            .max(rt_off + 0x800)
            .max(xecp_off + 0x2000)
            .max(0x10000);
        let total_pages = ((page_offset + max_needed).div_ceil(4096) as usize)
            .min((MMIO_STRIDE / 4096) as usize);
        if total_pages > 1 {
            map_pages(mapper, 1, total_pages)?;
        }

        self.pci = device;
        self.cap_base = cap_base;
        self.op_base = cap_base + cap_len;
        self.db_base = cap_base + db_off;
        self.rt_base = cap_base + rt_off;
        self.phys_bar = phys;
        self.phys_offset = phys_offset;
        self.ctx_size = if (hcc1 & (1 << 2)) != 0 { 64 } else { 32 };
        self.max_slots = 0;
        self.num_ports = 0;
        self.irq = device.irq_line();
        self.routed_intel_pch = false;
        self.enumerated_ports_mask = 0;
        self.ports = [PortState::Empty; 32];
        self.slots = [SlotState::empty(); MAX_HW_SLOTS + 1];
        self.dcbaa_phys = 0;
        self.dcbaa_virt = ptr::null_mut();
        self.cmd_ring = TransferRing::empty();
        self.ev_ring_phys = 0;
        self.ev_ring_virt = ptr::null_mut();
        self.ev_ring_index = 0;
        self.ev_cycle = true;
        Ok(())
    }

    unsafe fn uefi_ownership_handoff(&mut self) {
        let hcc1 = self.read_cap32(HCCPARAMS1);
        let mut ext_off = ((hcc1 >> 16) & 0xFFFF) as u64 * 4;
        if ext_off == 0 {
            return;
        }
        for _ in 0..32 {
            if ext_off + 8 > MMIO_STRIDE {
                break;
            }
            let header = self.read_cap32(ext_off);
            let cap_id = header & 0xFF;
            let next_dwords = (header >> 8) & 0xFF;
            if cap_id == USBLEGSUP_CAP_ID {
                let bios_owned = (header & USBLEGSUP_HC_BIOS_OWNED) != 0;
                self.write_cap32(ext_off, header | USBLEGSUP_HC_OS_OWNED);
                if bios_owned {
                    let mut released = false;
                    for _ in 0..200 {
                        if (self.read_cap32(ext_off) & USBLEGSUP_HC_BIOS_OWNED) == 0 {
                            released = true;
                            break;
                        }
                        busy_wait_us(1000);
                    }
                    if !released {
                        let cur = self.read_cap32(ext_off);
                        self.write_cap32(
                            ext_off,
                            (cur & !USBLEGSUP_HC_BIOS_OWNED) | USBLEGSUP_HC_OS_OWNED,
                        );
                    }
                }
                let ctl = self.read_cap32(ext_off + 4);
                let cleared = (ctl & 0x000E_0000) | 0xE000_0000;
                self.write_cap32(ext_off + 4, cleared);
                serial_println!(
                    "[xHCI {:02x}:{:02x}.{}] UEFI handoff done (USBLEGSUP={:#010x})",
                    self.pci.bus,
                    self.pci.slot,
                    self.pci.function,
                    self.read_cap32(ext_off)
                );
                return;
            }
            if next_dwords == 0 {
                break;
            }
            ext_off += (next_dwords as u64) * 4;
        }
    }

    unsafe fn write_pci_config32(&self, offset: u8, value: u32) {
        let addr = 0x8000_0000u32
            | ((self.pci.bus as u32) << 16)
            | ((self.pci.slot as u32) << 11)
            | ((self.pci.function as u32) << 8)
            | ((offset as u32) & 0xFC);
        x86_64::instructions::interrupts::without_interrupts(|| {
            Port::<u32>::new(0xCF8).write(addr);
            Port::<u32>::new(0xCFC).write(value);
        });
    }

    unsafe fn enable_intel_pch_ports(&mut self) {
        let id = self.pci.read(0x00);
        let vendor = (id & 0xFFFF) as u16;
        let device = (id >> 16) as u16;
        if vendor != 0x8086 {
            return;
        }
        let is_intel_pch_xhci = matches!(
            device,
            0x1E31 | 0x8C31 | 0x8CB1 | 0x8D31 | 0x9C31 | 0x9CB1 | 0xA12F | 0xA2AF
        );
        if !is_intel_pch_xhci {
            return;
        }
        let usb3_mask = self.pci.read(0xDC);
        if usb3_mask != 0 {
            self.write_pci_config32(0xD8, usb3_mask);
            self.routed_intel_pch = true;
        }
        let usb2_mask = self.pci.read(0xD4);
        if usb2_mask != 0 {
            self.write_pci_config32(0xD0, usb2_mask);
            self.routed_intel_pch = true;
        }
        serial_println!(
            "[xHCI {:02x}:{:02x}.{}] Intel PCH ({:04X}) routed USB2={:#x} USB3={:#x}",
            self.pci.bus,
            self.pci.slot,
            self.pci.function,
            device,
            usb2_mask,
            usb3_mask
        );
    }

    unsafe fn init_controller(&mut self) -> Result<(), &'static str> {
        self.uefi_ownership_handoff();

        // 1. Dung controller (RS = 0) va cho HCH = 1
        let cmd = self.read_op32(USBCMD);
        self.write_op32(USBCMD, cmd & !CMD_RS);
        let mut halted = false;
        for _ in 0..500 {
            if (self.read_op32(USBSTS) & STS_HCH) != 0 {
                halted = true;
                break;
            }
            busy_wait_us(1000);
        }
        if !halted {
            return Err("xHCI: controller không dung (HCH timeout).");
        }

        // 2. Reset controller (HCRST) va cho HCRST == 0 && CNR == 0
        self.write_op32(USBCMD, CMD_HCRST);
        let mut reset_ok = false;
        for _ in 0..1000 {
            let c = self.read_op32(USBCMD);
            let s = self.read_op32(USBSTS);
            if (c & CMD_HCRST) == 0 && (s & STS_CNR) == 0 {
                reset_ok = true;
                break;
            }
            busy_wait_us(1000);
        }
        if !reset_ok {
            return Err("xHCI: reset timeout (HCRST/CNR).");
        }

        // Intel 7/8/9-series PCH (H81/H84/B85/H87/Z87): khoi phuc dinh tuyen cong sang xHCI
        self.enable_intel_pch_ports();

        // 3. Doc HCSPARAMS1 & HCSPARAMS2
        let hcs1 = self.read_cap32(HCSPARAMS1);
        let hw_max_slots = (hcs1 & 0xFF) as u8;
        self.max_slots = hw_max_slots.min(MAX_HW_SLOTS as u8);
        self.num_ports = (((hcs1 >> 24) & 0xFF) as u8).min(32);
        if self.max_slots == 0 || self.num_ports == 0 {
            return Err("xHCI: max_slots hoac num_ports == 0.");
        }

        self.write_op32(DNCTRL, 0);
        self.write_op32(CONFIG, self.max_slots as u32);

        // 4. Cap phat DCBAA + Scratchpad Buffer Array
        let (dcbaa_phys, dcbaa_raw) = self.alloc_zeroed_page()?;
        self.dcbaa_phys = dcbaa_phys;
        self.dcbaa_virt = dcbaa_raw as *mut u64;

        let hcs2 = self.read_cap32(HCSPARAMS2);
        let sp_hi = (hcs2 >> 21) & 0x1F;
        let sp_lo = (hcs2 >> 27) & 0x1F;
        let num_scratchpads = ((sp_hi << 5) | sp_lo) as usize;
        if num_scratchpads > 0 {
            let (sp_arr_phys, sp_arr_raw) = self.alloc_zeroed_page()?;
            let sp_arr = sp_arr_raw as *mut u64;
            for i in 0..num_scratchpads.min(512) {
                let (buf_phys, _) = self.alloc_zeroed_page()?;
                sp_arr.add(i).write_volatile(buf_phys);
            }
            self.dcbaa_virt.write_volatile(sp_arr_phys);
        }
        self.write_op64(DCBAAP, self.dcbaa_phys);

        // 5. Khoi tao Command Ring
        let (cmd_phys, cmd_raw) = self.alloc_zeroed_page()?;
        self.cmd_ring = TransferRing::init(cmd_phys, cmd_raw as *mut Trb);
        self.write_op64(CRCR, self.cmd_ring.phys | 1);

        // 6. Khoi tao Event Ring & Interrupter 0 (rt_base + 0x20)
        let (ev_phys, ev_raw) = self.alloc_zeroed_page()?;
        self.ev_ring_phys = ev_phys;
        self.ev_ring_virt = ev_raw as *mut Trb;
        self.ev_ring_index = 0;
        self.ev_cycle = true;

        let (erst_phys, erst_raw) = self.alloc_zeroed_page()?;
        let erst = erst_raw as *mut u32;
        erst.add(0).write_volatile((ev_phys & 0xFFFF_FFFF) as u32);
        erst.add(1).write_volatile((ev_phys >> 32) as u32);
        erst.add(2).write_volatile(EV_RING_TRBS as u32);
        erst.add(3).write_volatile(0);

        self.write_rt32(0x00, 1); // IMAN: xoa IP, tat interrupt (polling)
        self.write_rt32(0x04, 0); // IMOD
        self.write_rt32(0x08, 1); // ERSTSZ = 1
        self.write_rt64(0x10, erst_phys); // ERSTBA
        self.write_rt64(0x18, ev_phys | (1 << 3)); // ERDP + xoa EHB

        // 7. Chay controller (RS = 1)
        self.write_op32(USBCMD, CMD_RS);
        let mut running = false;
        for _ in 0..500 {
            if (self.read_op32(USBSTS) & STS_HCH) == 0 {
                running = true;
                break;
            }
            busy_wait_us(1000);
        }
        if !running {
            return Err("xHCI: controller không chuyển sang trạng thái Run.");
        }

        // Bat nguon cong (Port Power) neu can
        let mut powered_any = false;
        for port in 0..self.num_ports {
            let psc = self.read_port32(port, PORTSC);
            if (psc & PORTSC_PP) == 0 {
                self.write_port32(port, PORTSC, PORTSC_PP);
                powered_any = true;
            }
        }
        // Luon cho PHY xHCI o nang sau HCRST/Port Power, khong thuoc ve controller nao.
        busy_wait_us(150_000);

        serial_println!(
            "[xHCI {:02x}:{:02x}.{}] init ok: MMIO={:#x} ports={} slots={} ctx={}B scratchpads={}",
            self.pci.bus,
            self.pci.slot,
            self.pci.function,
            self.phys_bar,
            self.num_ports,
            self.max_slots,
            self.ctx_size,
            num_scratchpads
        );
        Ok(())
    }

    /// Rut cac su kien dang cho tren Event Ring; luu lai Interrupt IN event vao `slots`
    /// va tra ve event khac (Command Completion / EP0 Transfer Event) neu co.
    unsafe fn poll_event_ring(&mut self) -> Option<Trb> {
        loop {
            let ev_ptr = self.ev_ring_virt.add(self.ev_ring_index);
            let ctrl = ptr::read_volatile(ptr::addr_of!((*ev_ptr).control));
            let cycle_match = (ctrl & TRB_CYCLE) != 0;
            if cycle_match != self.ev_cycle {
                return None;
            }
            fence(Ordering::Acquire);
            let ev = Trb {
                param_lo: ptr::read_volatile(ptr::addr_of!((*ev_ptr).param_lo)),
                param_hi: ptr::read_volatile(ptr::addr_of!((*ev_ptr).param_hi)),
                status: ptr::read_volatile(ptr::addr_of!((*ev_ptr).status)),
                control: ctrl,
            };

            self.ev_ring_index += 1;
            if self.ev_ring_index >= EV_RING_TRBS {
                self.ev_ring_index = 0;
                self.ev_cycle = !self.ev_cycle;
            }
            let next_ev_phys = self.ev_ring_phys + (self.ev_ring_index as u64) * 16;
            self.write_rt64(0x18, next_ev_phys | (1 << 3));

            let ev_type = (ev.control >> TRB_TYPE_SHIFT) & 0x3F;
            let slot_id = ((ev.control >> 24) & 0xFF) as usize;
            let ep_id = ((ev.control >> 16) & 0x1F) as u8;
            let cc = ((ev.status >> 24) & 0xFF) as u8;
            let residual = (ev.status & 0x00FF_FFFF) as usize;

            if ev_type == TRB_EVENT_PORT_STATUS_CHANGE {
                continue;
            }

            // Neu la Transfer Event (ep_id >= 3)
            if ev_type == TRB_EVENT_TRANSFER
                && ep_id >= 3
                && slot_id >= 1
                && slot_id <= MAX_HW_SLOTS
            {
                let slot_state = &mut self.slots[slot_id];
                if slot_state.active {
                    // Chi luu vao pending_len neu la Interrupt IN endpoint
                    let mut found_intr = false;
                    for slot_ep in slot_state.intr_eps.iter_mut().flatten() {
                        if slot_ep.dci == ep_id {
                            found_intr = true;
                            if cc == CC_SUCCESS || cc == CC_SHORT_PACKET {
                                let got = (slot_ep.max_packet as usize).saturating_sub(residual);
                                slot_ep.pending_len = Some(got);
                            } else {
                                slot_ep.pending_len = Some(0);
                            }
                            break;
                        }
                    }
                    // Neu la Bulk IN endpoint dang cho hoan tat (card mang USB), luu ket qua va bo qua event
                    // de khong bi cac ham khac (control_transfer_hw, bulk_transfer_hw, poll_interrupt_in_nonblocking) nuot mat.
                    if slot_state.bulk_rx_active {
                        if let Some(ep) = &slot_state.bulk_eps[0] {
                            if ep.dci == ep_id {
                                let ev_trb_phys = (ev.param_lo as u64) | ((ev.param_hi as u64) << 32);
                                if ev_trb_phys == slot_state.bulk_rx_trb_phys {
                                    slot_state.bulk_rx_done = true;
                                    slot_state.bulk_rx_done_cc = cc;
                                    slot_state.bulk_rx_done_residual = residual as u32;
                                    continue;
                                }
                            }
                        }
                    }

                    // Neu khong phai Interrupt IN (vd: Bulk endpoint), tra ve event de bulk_transfer_hw xu ly
                    if !found_intr {
                        return Some(ev);
                    }
                }
                continue;
            }

            return Some(ev);
        }
    }

    unsafe fn submit_command(
        &mut self,
        param_lo: u32,
        param_hi: u32,
        status: u32,
        control_flags: u32,
    ) -> Result<Trb, &'static str> {
        let _trb_phys = self.cmd_ring.enqueue(param_lo, param_hi, status, control_flags);
        self.ring_doorbell(0, 0);

        let start_tick = ticks();
        let irq_on = x86_64::instructions::interrupts::are_enabled();
        let max_loops: u32 = if irq_on { 100_000_000 } else { 500_000 };
        for iter in 0..max_loops {
            if let Some(ev) = self.poll_event_ring() {
                let ev_type = (ev.control >> TRB_TYPE_SHIFT) & 0x3F;
                if ev_type == TRB_EVENT_CMD_COMPLETION {
                    let cc = ((ev.status >> 24) & 0xFF) as u8;
                    if cc == CC_SUCCESS {
                        return Ok(ev);
                    }
                    let cmd_type = (control_flags >> TRB_TYPE_SHIFT) & 0x3F;
                    let slot = (control_flags >> 24) & 0xFF;
                    crate::log_warn!(
                        "[xHCI] cmd type={} slot={} cc={}",
                        cmd_type,
                        slot,
                        cc
                    );
                    return Err("xHCI: command completion error.");
                }
            }
            if irq_on && ticks().wrapping_sub(start_tick) >= CMD_TIMEOUT_TICKS {
                break;
            }
            if !irq_on {
                busy_wait_us(10);
            } else if iter & 0x3F == 0 {
                busy_wait_us(10);
            } else {
                core::hint::spin_loop();
            }
        }
        Err("xHCI: command completion timeout.")
    }

    unsafe fn reset_port_internal(&mut self, port: u8, force_reset: bool) -> Result<(UsbSpeed, u8), &'static str> {
        if port >= self.num_ports {
            return Err("xHCI: port vuot qua so luong.");
        }
        let psc = self.read_port32(port, PORTSC);
        if (psc & PORTSC_CCS) == 0 {
            return Err("xHCI: cổng không có thiết bị.");
        }

        if !force_reset && (psc & PORTSC_PED) != 0 {
            let speed_id = ((psc & PORTSC_SPEED_MASK) >> PORTSC_SPEED_SHIFT) as u8;
            let speed = speed_from_id(speed_id);
            self.write_port32(port, PORTSC, PORTSC_PP | PORTSC_CHANGE_BITS);
            self.ports[port as usize] = PortState::Enabled { speed };
            return Ok((speed, speed_id));
        }

        // Force reset: luôn khai báo PORTSC_PR để đưa thiết bị về trạng thái Default.
        self.write_port32(port, PORTSC, PORTSC_PP | PORTSC_CHANGE_BITS | PORTSC_PR);

        for _ in 0..250_000 {
            let cur = self.read_port32(port, PORTSC);
            if (cur & PORTSC_PR) == 0 {
                self.write_port32(port, PORTSC, PORTSC_PP | PORTSC_CHANGE_BITS);
                busy_wait_us(50_000);
                let after = self.read_port32(port, PORTSC);
                if (after & PORTSC_PED) == 0 {
                    return Err("xHCI: port không enable sau reset.");
                }
                let speed_id = ((after & PORTSC_SPEED_MASK) >> PORTSC_SPEED_SHIFT) as u8;
                let speed = speed_from_id(speed_id);
                self.ports[port as usize] = PortState::Enabled { speed };
                return Ok((speed, speed_id));
            }
            busy_wait_us(1);
        }
        Err("xHCI: port reset timeout.")
    }

    unsafe fn enable_hw_slot(&mut self) -> Result<u8, &'static str> {
        let ev = self.submit_command(0, 0, 0, TRB_TYPE_ENABLE_SLOT << TRB_TYPE_SHIFT)?;
        let hw_slot = ((ev.control >> 24) & 0xFF) as u8;
        if hw_slot == 0 || hw_slot > self.max_slots {
            return Err("xHCI: slot ID không hợp lệ.");
        }
        let (dev_ctx_phys, dev_ctx_virt) = self.alloc_zeroed_page()?;
        self.dcbaa_virt
            .add(hw_slot as usize)
            .write_volatile(dev_ctx_phys);

        self.slots[hw_slot as usize] = SlotState::empty();
        self.slots[hw_slot as usize].active = true;
        self.slots[hw_slot as usize].dev_ctx_phys = dev_ctx_phys;
        self.slots[hw_slot as usize].dev_ctx_virt = dev_ctx_virt;
        Ok(hw_slot)
    }

    /// Gui lenh DISABLE_SLOT va giai phong slot. Bo qua neu slot chua bat.
    unsafe fn disable_hw_slot(&mut self, hw_slot: u8) {
        let _ = self.submit_command(
            0,
            0,
            0,
            ((hw_slot as u32) << 24) | (TRB_TYPE_DISABLE_SLOT << TRB_TYPE_SHIFT),
        );
        self.dcbaa_virt.add(hw_slot as usize).write_volatile(0);
        self.slots[hw_slot as usize].active = false;
    }

    unsafe fn address_hw_device(
        &mut self,
        hw_slot: u8,
        speed_id: u8,
        route_string: u32,
        root_port_1based: u8,
        parent_hub_slot: u8,
        parent_port_1based: u8,
    ) -> Result<(), &'static str> {
        let (ep0_phys, ep0_raw) = self.alloc_zeroed_page()?;
        let ep0_ring = TransferRing::init(ep0_phys, ep0_raw as *mut Trb);
        let ep0_mps = default_ep0_mps(speed_id);

        let (in_ctx_phys, in_ctx_raw) = self.alloc_zeroed_page()?;
        let ctx_sz = self.ctx_size;

        // 1. Input Control Context (index 0): Add Slot (bit 0) + Add EP0 (bit 1)
        let icc = in_ctx_raw as *mut u32;
        icc.add(1).write_volatile(0x3);

        // 2. Slot Context (index 1)
        let slot_ctx = in_ctx_raw.add(ctx_sz) as *mut u32;
        let dw0 = (route_string & 0x000F_FFFF) | ((speed_id as u32) << 20) | (1 << 27);
        let dw1 = (root_port_1based as u32) << 16;
        let needs_tt = parent_hub_slot != 0 && matches!(speed_id, SPEED_LOW | SPEED_FULL);
        let dw2 = if needs_tt {
            (parent_hub_slot as u32) | ((parent_port_1based as u32) << 8)
        } else {
            0
        };
        slot_ctx.add(0).write_volatile(dw0);
        slot_ctx.add(1).write_volatile(dw1);
        slot_ctx.add(2).write_volatile(dw2);

        // 3. EP0 Context (index 2, DCI = 1)
        let ep0_ctx = in_ctx_raw.add(ctx_sz * 2) as *mut u32;
        ep0_ctx
            .add(1)
            .write_volatile((3 << 1) | (4 << 3) | ((ep0_mps as u32) << 16));
        ep0_ctx
            .add(2)
            .write_volatile(((ep0_phys & 0xFFFF_FFF0) as u32) | 1);
        ep0_ctx.add(3).write_volatile((ep0_phys >> 32) as u32);
        ep0_ctx.add(4).write_volatile(8);

        let ctrl_flags = ((hw_slot as u32) << 24) | (TRB_TYPE_ADDRESS_DEVICE << TRB_TYPE_SHIFT);
        self.submit_command(
            (in_ctx_phys & 0xFFFF_FFFF) as u32,
            (in_ctx_phys >> 32) as u32,
            0,
            ctrl_flags,
        )?;

        let s = &mut self.slots[hw_slot as usize];
        s.ep0_ring = ep0_ring;
        s.speed_id = speed_id;
        s.route_string = route_string;
        s.root_port_1based = root_port_1based;
        s.parent_hub_slot = parent_hub_slot;
        s.parent_port_1based = parent_port_1based;
        s.ep0_mps = ep0_mps;
        s.max_dci = 1;
        Ok(())
    }

    unsafe fn update_ep0_mps(&mut self, hw_slot: u8, new_mps: u16) -> Result<(), &'static str> {
        if new_mps == 0 || self.slots[hw_slot as usize].ep0_mps == new_mps {
            return Ok(());
        }
        let (in_ctx_phys, in_ctx_raw) = self.alloc_zeroed_page()?;
        let ctx_sz = self.ctx_size;

        let icc = in_ctx_raw as *mut u32;
        icc.add(1).write_volatile(1 << 1);

        let ep0_ctx = in_ctx_raw.add(ctx_sz * 2) as *mut u32;
        ep0_ctx
            .add(1)
            .write_volatile((3 << 1) | (4 << 3) | ((new_mps as u32) << 16));
        ep0_ctx.add(4).write_volatile(8); // Average TRB Length

        let ctrl_flags = ((hw_slot as u32) << 24) | (TRB_TYPE_EVALUATE_CONTEXT << TRB_TYPE_SHIFT);
        self.submit_command(
            (in_ctx_phys & 0xFFFF_FFFF) as u32,
            (in_ctx_phys >> 32) as u32,
            0,
            ctrl_flags,
        )?;
        self.slots[hw_slot as usize].ep0_mps = new_mps;
        Ok(())
    }

    unsafe fn configure_hub_slot(&mut self, hw_slot: u8, num_ports: u8) -> Result<(), &'static str> {
        let s = self.slots[hw_slot as usize];
        let (in_ctx_phys, in_ctx_raw) = self.alloc_zeroed_page()?;
        let ctx_sz = self.ctx_size;

        let icc = in_ctx_raw as *mut u32;
        icc.add(1).write_volatile(1 << 0);

        let slot_ctx = in_ctx_raw.add(ctx_sz) as *mut u32;
        let dw0 = (s.route_string & 0x000F_FFFF)
            | ((s.speed_id as u32) << 20)
            | (1 << 26)
            | ((s.max_dci as u32) << 27);
        let dw1 = ((s.root_port_1based as u32) << 16) | ((num_ports as u32) << 24);
        let needs_tt = s.parent_hub_slot != 0
            && matches!(s.speed_id, SPEED_LOW | SPEED_FULL);
        let dw2 = if needs_tt {
            (s.parent_hub_slot as u32) | ((s.parent_port_1based as u32) << 8)
        } else {
            0
        };
        slot_ctx.add(0).write_volatile(dw0);
        slot_ctx.add(1).write_volatile(dw1);
        slot_ctx.add(2).write_volatile(dw2);

        let ctrl_flags = ((hw_slot as u32) << 24) | (TRB_TYPE_EVALUATE_CONTEXT << TRB_TYPE_SHIFT);
        self.submit_command(
            (in_ctx_phys & 0xFFFF_FFFF) as u32,
            (in_ctx_phys >> 32) as u32,
            0,
            ctrl_flags,
        )?;
        Ok(())
    }

    unsafe fn recover_ep0_stall(&mut self, hw_slot: u8) {
        let reset_flags = ((hw_slot as u32) << 24)
            | (1 << 16)
            | (TRB_TYPE_RESET_ENDPOINT << TRB_TYPE_SHIFT);
        let _ = self.submit_command(0, 0, 0, reset_flags);

        let deq = self.slots[hw_slot as usize].ep0_ring.dequeue_ptr_with_dcs();
        let set_deq_flags = ((hw_slot as u32) << 24)
            | (1 << 16)
            | (TRB_TYPE_SET_TR_DEQUEUE << TRB_TYPE_SHIFT);
        let _ = self.submit_command(
            (deq & 0xFFFF_FFFF) as u32,
            (deq >> 32) as u32,
            0,
            set_deq_flags,
        );
    }

    unsafe fn control_transfer_hw(
        &mut self,
        hw_slot: u8,
        bm_request_type: u8,
        b_request: u8,
        w_value: u16,
        w_index: u16,
        w_length: u16,
        data: &mut [u8],
    ) -> Result<usize, &'static str> {
        if hw_slot == 0 || (hw_slot as usize) > MAX_HW_SLOTS || !self.slots[hw_slot as usize].active
        {
            return Err("xHCI: slot không hoạt động.");
        }

        let is_in = (bm_request_type & 0x80) != 0;
        let has_data = w_length > 0;
        let (data_phys, data_virt) = if has_data {
            let (p, v) = self.alloc_zeroed_page()?;
            if !is_in && !data.is_empty() {
                let n = (w_length as usize).min(data.len()).min(4096);
                ptr::copy_nonoverlapping(data.as_ptr(), v, n);
            }
            (p, v)
        } else {
            (0, ptr::null_mut())
        };

        let setup = [
            bm_request_type,
            b_request,
            (w_value & 0xFF) as u8,
            (w_value >> 8) as u8,
            (w_index & 0xFF) as u8,
            (w_index >> 8) as u8,
            (w_length & 0xFF) as u8,
            (w_length >> 8) as u8,
        ];
        let param_lo = u32::from_le_bytes([setup[0], setup[1], setup[2], setup[3]]);
        let param_hi = u32::from_le_bytes([setup[4], setup[5], setup[6], setup[7]]);
        let trt: u32 = if !has_data {
            0
        } else if is_in {
            3
        } else {
            2
        };

        {
            let ring = &mut self.slots[hw_slot as usize].ep0_ring;
            ring.enqueue(
                param_lo,
                param_hi,
                8,
                (trt << 16) | (TRB_TYPE_SETUP_STAGE << TRB_TYPE_SHIFT) | TRB_IDT,
            );

            if has_data {
                let dir = if is_in { TRB_DIR_IN | TRB_ISP } else { 0 };
                ring.enqueue(
                    (data_phys & 0xFFFF_FFFF) as u32,
                    (data_phys >> 32) as u32,
                    w_length as u32,
                    dir | (TRB_TYPE_DATA_STAGE << TRB_TYPE_SHIFT),
                );
            }

            let status_dir = if has_data && is_in { 0 } else { TRB_DIR_IN };
            ring.enqueue(
                0,
                0,
                0,
                status_dir | (TRB_TYPE_STATUS_STAGE << TRB_TYPE_SHIFT) | TRB_IOC,
            );
        }

        self.ring_doorbell(hw_slot, 1);

        let start_tick = ticks();
        let irq_on = x86_64::instructions::interrupts::are_enabled();
        let max_loops: u32 = if irq_on { 100_000_000 } else { 500_000 };
        for iter in 0..max_loops {
            if let Some(ev) = self.poll_event_ring() {
                let ev_type = (ev.control >> TRB_TYPE_SHIFT) & 0x3F;
                let ev_slot = ((ev.control >> 24) & 0xFF) as u8;
                let ev_ep = ((ev.control >> 16) & 0x1F) as u8;
                if ev_type == TRB_EVENT_TRANSFER && ev_slot == hw_slot && ev_ep == 1 {
                    let cc = ((ev.status >> 24) & 0xFF) as u8;
                    if cc == CC_STALL_ERROR {
                        self.recover_ep0_stall(hw_slot);
                        return Err("xHCI: control transfer STALL.");
                    }
                    if cc != CC_SUCCESS && cc != CC_SHORT_PACKET {
                        crate::log_warn!(
                            "[xHCI] ep0 slot={} req={} len={} cc={}",
                            hw_slot,
                            b_request,
                            w_length,
                            cc
                        );
                        self.recover_ep0_stall(hw_slot);
                        return Err("xHCI: control transfer failed.");
                    }
                    if has_data && is_in && !data.is_empty() {
                        let residual = (ev.status & 0x00FF_FFFF) as usize;
                        let transferred = (w_length as usize)
                            .saturating_sub(residual)
                            .min(data.len())
                            .min(4096);
                        ptr::copy_nonoverlapping(data_virt, data.as_mut_ptr(), transferred);
                        return Ok(transferred);
                    }
                    return Ok(0);
                }
            }
            if irq_on && ticks().wrapping_sub(start_tick) >= CMD_TIMEOUT_TICKS {
                break;
            }
            if !irq_on {
                busy_wait_us(10);
            } else if iter & 0x3F == 0 {
                busy_wait_us(10);
            } else {
                core::hint::spin_loop();
            }
        }
        Err("xHCI: control transfer timeout.")
    }

    unsafe fn ensure_intr_in_endpoint(
        &mut self,
        hw_slot: u8,
        ep: &UsbEndpoint,
    ) -> Result<usize, &'static str> {
        let ep_num = ep.addr & 0x0F;
        if ep_num == 0 || ep_num > 15 {
            return Err("xHCI: endpoint number không hợp lệ.");
        }
        let dci = ep_num * 2 + 1;

        if (self.slots[hw_slot as usize].failed_dci_mask & (1u32 << dci)) != 0 {
            return Err("xHCI: endpoint đã lỗi trước đó (bỏ qua).");
        }

        for (idx, item) in self.slots[hw_slot as usize].intr_eps.iter().enumerate() {
            if let Some(existing) = item {
                if existing.dci == dci {
                    return Ok(idx);
                }
            }
        }

        let free_idx = self.slots[hw_slot as usize]
            .intr_eps
            .iter()
            .position(|x| x.is_none())
            .ok_or("xHCI: het slot Interrupt IN endpoint.")?;

        let (ring_phys, ring_raw) = self.alloc_zeroed_page()?;
        let mut ring = TransferRing::init(ring_phys, ring_raw as *mut Trb);
        let (buf_phys, buf_virt) = self.alloc_zeroed_page()?;

        let max_packet = ep.max_packet.clamp(1, 1024);
        let speed_id = self.slots[hw_slot as usize].speed_id;
        let interval = compute_xhci_interval(speed_id, ep.interval);
        let new_max_dci = self.slots[hw_slot as usize].max_dci.max(dci);

        let (in_ctx_phys, in_ctx_raw) = self.alloc_zeroed_page()?;
        let ctx_sz = self.ctx_size;
        let s = self.slots[hw_slot as usize];

        let icc = in_ctx_raw as *mut u32;
        icc.add(1).write_volatile((1 << 0) | (1u32 << dci));

        let slot_ctx = in_ctx_raw.add(ctx_sz) as *mut u32;
        let dw0 = (s.route_string & 0x000F_FFFF)
            | ((s.speed_id as u32) << 20)
            | ((new_max_dci as u32) << 27);
        let dw1 = (s.root_port_1based as u32) << 16;
        let needs_tt = s.parent_hub_slot != 0
            && matches!(s.speed_id, SPEED_LOW | SPEED_FULL);
        let dw2 = if needs_tt {
            (s.parent_hub_slot as u32) | ((s.parent_port_1based as u32) << 8)
        } else {
            0
        };
        slot_ctx.add(0).write_volatile(dw0);
        slot_ctx.add(1).write_volatile(dw1);
        slot_ctx.add(2).write_volatile(dw2);

        let ep_ctx = in_ctx_raw.add(ctx_sz * (dci as usize + 1)) as *mut u32;
        ep_ctx.add(0).write_volatile((interval as u32) << 16);
        ep_ctx
            .add(1)
            .write_volatile((3 << 1) | (7 << 3) | ((max_packet as u32) << 16));
        ep_ctx
            .add(2)
            .write_volatile(((ring_phys & 0xFFFF_FFF0) as u32) | 1);
        ep_ctx.add(3).write_volatile((ring_phys >> 32) as u32);
        ep_ctx
            .add(4)
            .write_volatile((max_packet as u32) | ((max_packet as u32) << 16));

        let ctrl_flags =
            ((hw_slot as u32) << 24) | (TRB_TYPE_CONFIGURE_ENDPOINT << TRB_TYPE_SHIFT);
        if let Err(e) = self.submit_command(
            (in_ctx_phys & 0xFFFF_FFFF) as u32,
            (in_ctx_phys >> 32) as u32,
            0,
            ctrl_flags,
        ) {
            crate::log_warn!(
                "[USB-MSD] ensure_intr_endpoint that bai: hw_slot={} ep_addr={:#04x} dci={} err={}",
                hw_slot,
                ep.addr,
                dci,
                e
            );
            self.slots[hw_slot as usize].failed_dci_mask |= 1u32 << dci;
            return Err(e);
        }

        ring.enqueue(
            (buf_phys & 0xFFFF_FFFF) as u32,
            (buf_phys >> 32) as u32,
            max_packet as u32,
            (TRB_TYPE_NORMAL << TRB_TYPE_SHIFT) | TRB_IOC | TRB_ISP,
        );

        self.slots[hw_slot as usize].max_dci = new_max_dci;
        self.slots[hw_slot as usize].intr_eps[free_idx] = Some(IntrEpState {
            dci,
            max_packet,
            ring,
            buf_phys,
            buf_virt,
            pending_len: None,
        });

        self.ring_doorbell(hw_slot, dci as u32);
        Ok(free_idx)
    }

    unsafe fn poll_interrupt_in_nonblocking(
        &mut self,
        hw_slot: u8,
        ep: &UsbEndpoint,
        data: &mut [u8],
    ) -> Result<usize, &'static str> {
        if hw_slot == 0 || (hw_slot as usize) > MAX_HW_SLOTS || !self.slots[hw_slot as usize].active
        {
            return Err("xHCI: slot không hoạt động.");
        }

        let ep_idx = self.ensure_intr_in_endpoint(hw_slot, ep)?;

        while let Some(_other_ev) = self.poll_event_ring() {}

        let (received, dci) = {
            let slot_state = &mut self.slots[hw_slot as usize];
            let intr_ep = slot_state.intr_eps[ep_idx]
                .as_mut()
                .ok_or("xHCI: endpoint missing.")?;
            let Some(len) = intr_ep.pending_len.take() else {
                return Err("xHCI: no pending interrupt report");
            };

            let copy_len = len.min(data.len()).min(intr_ep.max_packet as usize);
            if copy_len > 0 {
                ptr::copy_nonoverlapping(intr_ep.buf_virt, data.as_mut_ptr(), copy_len);
            }

            ptr::write_bytes(intr_ep.buf_virt, 0, intr_ep.max_packet as usize);
            intr_ep.ring.enqueue(
                (intr_ep.buf_phys & 0xFFFF_FFFF) as u32,
                (intr_ep.buf_phys >> 32) as u32,
                intr_ep.max_packet as u32,
                (TRB_TYPE_NORMAL << TRB_TYPE_SHIFT) | TRB_IOC | TRB_ISP,
            );
            (copy_len, intr_ep.dci)
        };

        self.ring_doorbell(hw_slot, dci as u32);
        Ok(received)
    }

    /// Đảm bảo endpoint Bulk (IN hoặc OUT) đã được cấu hình trong Device Context.
    /// Trả về chỉ số (0 = IN, 1 = OUT) trong `slots[hw_slot].bulk_eps`.
    unsafe fn ensure_bulk_endpoint(
        &mut self,
        hw_slot: u8,
        ep_addr: u8,
        max_packet: u16,
    ) -> Result<usize, &'static str> {
        if hw_slot == 0 || (hw_slot as usize) > MAX_HW_SLOTS || !self.slots[hw_slot as usize].active
        {
            return Err("xHCI: slot không hoạt động.");
        }

        let ep_num = ep_addr & 0x0F;
        if ep_num == 0 || ep_num > 15 {
            return Err("xHCI: endpoint number không hợp lệ.");
        }
        let is_in = (ep_addr & 0x80) != 0;
        let ep_idx = if is_in { 0 } else { 1 };
        let dci = ep_num * 2 + if is_in { 1 } else { 0 };

        if (self.slots[hw_slot as usize].failed_dci_mask & (1u32 << dci)) != 0 {
            return Err("xHCI: endpoint Bulk đã lỗi trước đó (bỏ qua).");
        }

        // Da cau hinh?
        if let Some(existing) = &self.slots[hw_slot as usize].bulk_eps[ep_idx] {
            if existing.dci == dci {
                return Ok(ep_idx);
            }
        }

        let (ring_phys, ring_raw) = self.alloc_zeroed_page()?;
        let mut ring = TransferRing::init(ring_phys, ring_raw as *mut Trb);
        let (buf_phys, buf_virt) = self.alloc_zeroed_page()?;

        let new_max_dci = self.slots[hw_slot as usize].max_dci.max(dci);
        let s = self.slots[hw_slot as usize];

        let ep_type: u8 = if is_in { 6 } else { 2 }; // 6 = Bulk IN, 2 = Bulk OUT

        let (in_ctx_phys, in_ctx_raw) = self.alloc_zeroed_page()?;
        let ctx_sz = self.ctx_size;

        let icc = in_ctx_raw as *mut u32;
        icc.add(1).write_volatile((1 << 0) | (1u32 << dci));

        let slot_ctx = in_ctx_raw.add(ctx_sz) as *mut u32;
        let dw0 = (s.route_string & 0x000F_FFFF)
            | ((s.speed_id as u32) << 20)
            | ((new_max_dci as u32) << 27); // Context Entries = MaxDCI
        let dw1 = (s.root_port_1based as u32) << 16;
        let needs_tt = s.parent_hub_slot != 0
            && matches!(s.speed_id, SPEED_LOW | SPEED_FULL);
        let dw2 = if needs_tt {
            (s.parent_hub_slot as u32) | ((s.parent_port_1based as u32) << 8)
        } else {
            0
        };
        slot_ctx.add(0).write_volatile(dw0);
        slot_ctx.add(1).write_volatile(dw1);
        slot_ctx.add(2).write_volatile(dw2);

        let ep_ctx = in_ctx_raw.add(ctx_sz * (dci as usize + 1)) as *mut u32;
        ep_ctx.add(0).write_volatile(0); // interval = 0 for bulk
        // DW1: CErr=3 (bits 1-2), EP Type [5:3], Max Packet Size [31:16]
        ep_ctx
            .add(1)
            .write_volatile((3 << 1) | ((ep_type as u32) << 3) | ((max_packet as u32) << 16));
        ep_ctx
            .add(2)
            .write_volatile(((ring_phys & 0xFFFF_FFF0) as u32) | 1);
        ep_ctx.add(3).write_volatile((ring_phys >> 32) as u32);
        // DW4: Average TRB Length
        ep_ctx.add(4).write_volatile(max_packet as u32);

        let ctrl_flags =
            ((hw_slot as u32) << 24) | (TRB_TYPE_CONFIGURE_ENDPOINT << TRB_TYPE_SHIFT);
        if let Err(e) = self.submit_command(
            (in_ctx_phys & 0xFFFF_FFFF) as u32,
            (in_ctx_phys >> 32) as u32,
            0,
            ctrl_flags,
        ) {
            crate::log_warn!(
                "[USB-MSD] ensure_bulk_endpoint that bai: hw_slot={} ep_addr={:#04x} dci={} err={}",
                hw_slot,
                ep_addr,
                dci,
                e
            );
            self.slots[hw_slot as usize].failed_dci_mask |= 1u32 << dci;
            return Err(e);
        }

        self.slots[hw_slot as usize].max_dci = new_max_dci;
        self.slots[hw_slot as usize].bulk_eps[ep_idx] = Some(BulkEpState {
            dci,
            max_packet,
            ring,
            buf_phys,
            buf_virt,
        });

        Ok(ep_idx)
    }

    /// Reset đúng một Bulk endpoint (dci) sau khi gặp STALL.
    unsafe fn reset_bulk_endpoint(&mut self, hw_slot: u8, dci: u8) -> Result<(), &'static str> {
        // Reset Endpoint command (dci ở bits 16-20)
        let reset_flags =
            ((hw_slot as u32) << 24) | ((dci as u32) << 16) | (TRB_TYPE_RESET_ENDPOINT << TRB_TYPE_SHIFT);
        self.submit_command(0, 0, 0, reset_flags)?;

        // Set TR Dequeue Pointer cho bulk endpoint ring (giữ DCS bit hiện tại)
        let ring_phys = self
            .slots[hw_slot as usize]
            .bulk_eps
            .iter()
            .flatten()
            .find(|ep| ep.dci == dci)
            .map(|ep| ep.ring.dequeue_ptr_with_dcs())
            .ok_or("xHCI: bulk endpoint ring not found.")?;
        let set_deq_flags =
            ((hw_slot as u32) << 24) | ((dci as u32) << 16) | (TRB_TYPE_SET_TR_DEQUEUE << TRB_TYPE_SHIFT);
        self.submit_command((ring_phys & 0xFFFF_FFFF) as u32, (ring_phys >> 32) as u32, 0, set_deq_flags)?;

        Ok(())
    }

    /// Stop Endpoint + Set TR Dequeue Pointer de dong bo bulk endpoint sau khi timeout.
    /// Neu cong da bi rut khoi cong, danh dau slot chet va tra loi ngay, khong gui lenh 15/14/16.
    /// Neu Stop Endpoint tra cc=19 (endpoint da Halted), chuyen sang reset_bulk_endpoint (type=14 -> type=16).
    unsafe fn stop_and_sync_bulk_endpoint(&mut self, hw_slot: u8, dci: u8) -> Result<(), &'static str> {
        // Neu cong da bi rut khoi cong, danh dau slot chet va tra loi ngay, khong gui lenh 15/14/16.
        let parent_hub = self.slots[hw_slot as usize].parent_hub_slot;
        let port_connected = self.is_root_port_connected(hw_slot);
        let s = &mut self.slots[hw_slot as usize];
        if parent_hub == 0 && !port_connected {
            s.disconnected = true;
            s.active = false;
            return Err(crate::i18n::tr("xHCI: thiết bị USB đã ngắt kết nối."));
        }

        // Stop Endpoint command
        let stop_flags =
            ((hw_slot as u32) << 24) | ((dci as u32) << 16) | (TRB_TYPE_STOP_ENDPOINT << TRB_TYPE_SHIFT);
        match self.submit_command(0, 0, 0, stop_flags) {
            Ok(ev) => {
                let cc = ((ev.status >> 24) & 0xFF) as u8;
                if cc == 19 {
                    // Endpoint da Halted -> reset (type=14 -> type=16)
                    return self.reset_bulk_endpoint(hw_slot, dci);
                }
            }
            Err(_) => {
                // Stop that bai -> reset
                return self.reset_bulk_endpoint(hw_slot, dci);
            }
        }

        // Set TR Dequeue Pointer cho bulk endpoint ring (giu DCS bit hien tai)
        let ring_phys = self
            .slots[hw_slot as usize]
            .bulk_eps
            .iter()
            .flatten()
            .find(|ep| ep.dci == dci)
            .map(|ep| ep.ring.dequeue_ptr_with_dcs())
            .ok_or("xHCI: bulk endpoint ring not found.")?;
        let set_deq_flags =
            ((hw_slot as u32) << 24) | ((dci as u32) << 16) | (TRB_TYPE_SET_TR_DEQUEUE << TRB_TYPE_SHIFT);
        self.submit_command((ring_phys & 0xFFFF_FFFF) as u32, (ring_phys >> 32) as u32, 0, set_deq_flags)?;

        Ok(())
    }

    /// Truyen du lieu qua endpoint Bulk (dung cho USB Mass Storage BOT).
    /// Tra ve so byte da truyen/nhan.
    unsafe fn bulk_transfer_hw(
        &mut self,
        hw_slot: u8,
        ep_addr: u8,
        data: &mut [u8],
        is_in: bool,
    ) -> Result<usize, &'static str> {
        if hw_slot == 0 || (hw_slot as usize) > MAX_HW_SLOTS || !self.slots[hw_slot as usize].active
        {
            return Err("xHCI: slot không hoạt động.");
        }
        let slot_state = &self.slots[hw_slot as usize];
        if slot_state.disconnected {
            return Err(crate::i18n::tr("xHCI: thiết bị USB đã ngắt kết nối."));
        }

        // Neu thiet bi gan truc tiep root port, kiem tra CCS truoc khi nap TRB.
        // Neu da bi rut khoi cong, danh dau slot chet va tra loi ngay, khong rung doorbell va khong cho 5 giay.
        if slot_state.parent_hub_slot == 0 && !self.is_root_port_connected(hw_slot) {
            let s = &mut self.slots[hw_slot as usize];
            s.disconnected = true;
            s.active = false;
            crate::log_warn!("{} (slot={}, port={})",
                crate::i18n::tr("xHCI: thiết bị USB đã ngắt kết nối."),
                hw_slot,
                s.root_port_1based);
            return Err(crate::i18n::tr("xHCI: thiết bị USB đã ngắt kết nối."));
        }

        let ep_num = ep_addr & 0x0F;
        if ep_num == 0 || ep_num > 15 {
            return Err("xHCI: endpoint number không hợp lệ.");
        }
        let ep_idx = if is_in { 0 } else { 1 };
        let (max_packet, buf_phys, buf_virt) = {
            let slot_state = &self.slots[hw_slot as usize];
            match slot_state.bulk_eps[ep_idx] {
                Some(ref ep) => (ep.max_packet, ep.buf_phys, ep.buf_virt),
                None => return Err("xHCI: endpoint Bulk chua duoc cau hinh."),
            }
        };

        // xHCI tu dong chia packet theo max_packet trong Endpoint Context;
        // chi can gioi han toi da 4096 byte (1 trang DMA) moi TRB.
        let len = data.len().min(4096);
        if !is_in && !data.is_empty() {
            let n = len.min(data.len());
            unsafe {
                ptr::copy_nonoverlapping(data.as_ptr(), buf_virt as *mut u8, n);
            }
        }

        // Normal TRB: khong can TRB_DIR_IN (huong duoc xac dinh bang endpoint type)
        let flags = (TRB_TYPE_NORMAL << TRB_TYPE_SHIFT) | TRB_IOC | if is_in { TRB_ISP } else { 0 };
        let trb_phys = {
            let ring = &mut self.slots[hw_slot as usize].bulk_eps[ep_idx]
                .as_mut()
                .ok_or("xHCI: endpoint Bulk missing.")?
                .ring;
            ring.enqueue(
                (buf_phys & 0xFFFF_FFFF) as u32,
                (buf_phys >> 32) as u32,
                len as u32,
                flags,
            )
        };

        let dci = ep_num * 2 + if is_in { 1 } else { 0 };
        self.ring_doorbell(hw_slot, dci as u32);

        let start_tick = ticks();
        let irq_on = x86_64::instructions::interrupts::are_enabled();
        let max_loops: u32 = if irq_on { 100_000_000 } else { 500_000 };
        for iter in 0..max_loops {
            if let Some(ev) = self.poll_event_ring() {
                let ev_type = (ev.control >> TRB_TYPE_SHIFT) & 0x3F;
                let ev_slot = ((ev.control >> 24) & 0xFF) as u8;
                let ev_ep = ((ev.control >> 16) & 0x1F) as u8;
                let ev_trb_phys = (ev.param_lo as u64) | ((ev.param_hi as u64) << 32);
                if ev_type == TRB_EVENT_TRANSFER
                    && ev_slot == hw_slot
                    && ev_ep == dci as u8
                    && ev_trb_phys == trb_phys
                {
                    let cc = ((ev.status >> 24) & 0xFF) as u8;
                    if cc == CC_STALL_ERROR {
                        let _ = self.reset_bulk_endpoint(hw_slot, dci);
                        return Err("xHCI: bulk transfer STALL.");
                    }
                    if cc != CC_SUCCESS && cc != CC_SHORT_PACKET {
                        crate::log_warn!(
                            "[xHCI] bulk err slot={} dci={} cc={}",
                            hw_slot,
                            dci,
                            cc
                        );
                        // Cong con ket noi: reset endpoint de thoat trang thai Halted.
                        let parent_hub = self.slots[hw_slot as usize].parent_hub_slot;
                        let port_connected = self.is_root_port_connected(hw_slot);
                        let s = &mut self.slots[hw_slot as usize];
                        if parent_hub == 0 && !port_connected {
                            s.disconnected = true;
                            s.active = false;
                            crate::log_warn!("{} (slot={})",
                                crate::i18n::tr("xHCI: thiết bị USB đã ngắt kết nối."),
                                hw_slot);
                        } else {
                            let _ = self.reset_bulk_endpoint(hw_slot, dci);
                        }
                        return Err("xHCI: bulk transfer failed.");
                    }
                    let residual = (ev.status & 0x00FF_FFFF) as usize;
                    let transferred = len.saturating_sub(residual).min(data.len());
                    if is_in && transferred > 0 {
                        unsafe {
                            ptr::copy_nonoverlapping(buf_virt as *const u8, data.as_mut_ptr(), transferred);
                        }
                    }
                    return Ok(transferred);
                }
                // Bo qua Transfer Event cu khong khop trb_phys (event tre len).
            }
            // Kiem tra rut khoi cong dinh ky (moi ~50ms) trong vong cho.
            if iter & 0x3FF == 0 {
                let s = &self.slots[hw_slot as usize];
                if s.parent_hub_slot == 0 && !self.is_root_port_connected(hw_slot) {
                    let s = &mut self.slots[hw_slot as usize];
                    s.disconnected = true;
                    s.active = false;
                    crate::log_warn!("{} (slot={})",
                        crate::i18n::tr("xHCI: thiết bị USB đã ngắt kết nối."),
                        hw_slot);
                    return Err(crate::i18n::tr("xHCI: thiết bị USB đã ngắt kết nối."));
                }
            }
            if irq_on && ticks().wrapping_sub(start_tick) >= BULK_TIMEOUT_TICKS {
                break;
            }
            if !irq_on {
                busy_wait_us(10);
            } else if iter & 0x3F == 0 {
                busy_wait_us(10);
            } else {
                core::hint::spin_loop();
            }
        }
        crate::log_warn!(
            "[xHCI] bulk timeout slot={} ep={:#04x} dci={} in={} len={}",
            hw_slot,
            ep_addr,
            dci,
            is_in,
            len
        );
        let _ = self.stop_and_sync_bulk_endpoint(hw_slot, dci);
        Err("xHCI: bulk transfer timeout.")
    }

    /// Poll nhan khong block qua endpoint Bulk IN (dung cho card mang USB).
    /// - Neu chua co TRB nao dang cho: nguat mot TRB nhan vao `buf`, tra Err("xHCI: ... (would block).").
    /// - Neu dang cho: quet event ring tim hoan tat khop TRB; neu co -> copy du lieu vao buf, tra Ok(len);
    ///   chua co -> Err("xHCI: ... (would block).").
    /// Chi mot transfer Bulk IN duoc cho tai mot thoi diem cho tung thiet bo.
    unsafe fn bulk_recv_poll(
        &mut self,
        hw_slot: u8,
        ep_addr: u8,
        buf: &mut [u8],
    ) -> Result<usize, &'static str> {
        if hw_slot == 0 || (hw_slot as usize) > MAX_HW_SLOTS || !self.slots[hw_slot as usize].active
        {
            return Err("xHCI: slot khong hoat dong.");
        }
        let ep_num = ep_addr & 0x0F;
        if ep_num == 0 || ep_num > 15 {
            return Err("xHCI: endpoint number khong hop le.");
        }
        let dci = ep_num * 2 + 1;
        let len = buf.len().min(4096);
        if len == 0 {
            return Err("xHCI: buffer trong.");
        }

        if !self.slots[hw_slot as usize].bulk_rx_active {
            let trb_phys = {
                let slot = &mut self.slots[hw_slot as usize];
                let Some(ep) = slot.bulk_eps[0].as_mut() else {
                    return Err("xHCI: endpoint Bulk IN chua duoc cau hinh.");
                };
                slot.bulk_rx_done = false;
                slot.bulk_rx_done_cc = 0;
                slot.bulk_rx_done_residual = 0;
                slot.bulk_rx_req_len = len as u16;
                ep.ring.enqueue(
                    (ep.buf_phys & 0xFFFF_FFFF) as u32,
                    (ep.buf_phys >> 32) as u32,
                    len as u32,
                    (TRB_TYPE_NORMAL << TRB_TYPE_SHIFT) | TRB_IOC | TRB_ISP,
                )
            };
            self.ring_doorbell(hw_slot, dci as u32);
            let slot = &mut self.slots[hw_slot as usize];
            slot.bulk_rx_active = true;
            slot.bulk_rx_trb_phys = trb_phys;
            return Err("xHCI: bulk rx dang cho goi (would block).");
        }

        // Dang cho hoan tat: lay con tro buffer (borrow ket thuc truoc khi goi poll_event_ring).
        let buf_virt = {
            let slot = &self.slots[hw_slot as usize];
            let ep = slot.bulk_eps[0].ok_or("xHCI: endpoint Bulk IN bi mat.")?;
            ep.buf_virt
        };

        // Quet vong su kien den khi co bulk_rx_done hoac het event.
        loop {
            if self.slots[hw_slot as usize].bulk_rx_done {
                break;
            }
            match self.poll_event_ring() {
                Some(_) => {}
                None => break,
            }
        }

        if !self.slots[hw_slot as usize].bulk_rx_done {
            return Err("xHCI: bulk rx chua den goi (would block).");
        }
        let cc = self.slots[hw_slot as usize].bulk_rx_done_cc;
        let residual = self.slots[hw_slot as usize].bulk_rx_done_residual as usize;

        self.slots[hw_slot as usize].bulk_rx_active = false;

        if cc == CC_STALL_ERROR {
            let _ = self.reset_bulk_endpoint(hw_slot, dci);
            return Err("xHCI: bulk rx STALL.");
        }
        if cc != CC_SUCCESS && cc != CC_SHORT_PACKET {
            return Err("xHCI: bulk rx khong thanh cong.");
        }
        let req_len = self.slots[hw_slot as usize].bulk_rx_req_len as usize;
        let transferred = req_len.saturating_sub(residual).min(buf.len());
        unsafe {
            ptr::copy_nonoverlapping(buf_virt as *const u8, buf.as_mut_ptr(), transferred);
        }
        Ok(transferred)
    }
}

/// Quan ly toan bo cac xHCI controller tren he thong (ho tro nhieu controller PCI).
pub struct XhciController {
    controllers: [Option<SingleXhci>; MAX_CONTROLLERS],
    controller_count: usize,
    slot_map: [Option<(u8, u8)>; MAX_TOTAL_SLOTS + 1],
    next_virt_slot: u8,
    hotplug_ctrl: usize,
    hotplug_port: u8,
}

impl XhciController {
    const fn empty() -> Self {
        Self {
            controllers: [None, None, None, None],
            controller_count: 0,
            slot_map: [None; MAX_TOTAL_SLOTS + 1],
            next_virt_slot: 1,
            hotplug_ctrl: 0,
            hotplug_port: 0,
        }
    }

    pub fn find() -> Option<Device> {
        pci::find_by_class_prog_if(0x0C, 0x03, 0x30)
    }

    fn alloc_virt_slot(&mut self, ctrl_idx: u8, hw_slot: u8) -> Result<u8, &'static str> {
        if (self.next_virt_slot as usize) > MAX_TOTAL_SLOTS {
            return Err("xHCI: đã đặt giới hạn 64 thiết bị USB.");
        }
        let virt_slot = self.next_virt_slot;
        self.next_virt_slot += 1;
        self.slot_map[virt_slot as usize] = Some((ctrl_idx, hw_slot));
        Ok(virt_slot)
    }

    /// Tra ve (ctrl_idx, hw_slot) tu virt slot cua thiet bi USB.
    pub fn hw_slot_for(&self, virt_slot: usize) -> Option<(u8, u8)> {
        self.slot_map.get(virt_slot).and_then(|&x| x)
    }

    /// Tra ve so luong xHCI controller da khoi tao.
    pub fn controller_count(&self) -> usize {
        self.controller_count
    }

    /// Tra ve tong so port cua tat ca controller da init.
    pub fn total_ports(&self) -> usize {
        let mut total = 0;
        for c in self.controllers.iter() {
            if let Some(ctrl) = c {
                total += ctrl.num_ports as usize;
            }
        }
        total
    }

    /// Ghi log trang thai tat ca cong USB dang ket noi (de chuan doen tren may thao).
    pub fn log_connected_ports(&self) {
        for (ctrl_idx, c) in self.controllers.iter().enumerate() {
            let Some(ctrl) = c else { continue };
            for port in 0..ctrl.num_ports {
                let psc = unsafe { ctrl.read_port32(port, PORTSC) };
                if (psc & PORTSC_CCS) != 0 {
                    let speed_id = ((psc & PORTSC_SPEED_MASK) >> PORTSC_SPEED_SHIFT) as u8;
                    let ped = (psc & PORTSC_PED) != 0;
                    crate::log_info!(
                        "[xHCI] c{} p{} psc={} spd={} ped={}",
                        ctrl_idx,
                        port + 1,
                        psc,
                        speed_id,
                        ped
                    );
                }
            }
        }
    }

    /// Giai phong mot hw_slot (DISABLE_SLOT) va xoa slot_map tuong ung.
    pub unsafe fn release_slot(&mut self, ctrl_idx: usize, hw_slot: u8, virt_slot: u8) {
        let Some(ctrl) = self.controllers.get_mut(ctrl_idx).and_then(|c| c.as_mut()) else {
            return;
        };
        ctrl.disable_hw_slot(hw_slot);
        self.slot_map[virt_slot as usize] = None;
    }

    /// Cau hinh endpoint Bulk (IN hoac OUT) trong Device Context (unsafe, goi tu usb_msd).
    /// `ctrl_idx` la chi so controller trong `self.controllers`.
    pub unsafe fn ensure_bulk_endpoint(
        &mut self,
        ctrl_idx: usize,
        hw_slot: u8,
        ep_addr: u8,
        max_packet: u16,
    ) -> Result<usize, &'static str> {
        let Some(ctrl) = self.controllers.get_mut(ctrl_idx).and_then(|c| c.as_mut()) else {
            return Err("xHCI: controller không tồn tại.");
        };
        ctrl.ensure_bulk_endpoint(hw_slot, ep_addr, max_packet)
    }

    /// Poll nhan khong block qua endpoint Bulk IN (xem `SingleXhci::bulk_recv_poll`).
    pub unsafe fn bulk_recv_poll(
        &mut self,
        ctrl_idx: usize,
        hw_slot: u8,
        ep_addr: u8,
        buf: &mut [u8],
    ) -> Result<usize, &'static str> {
        let Some(ctrl) = self.controllers.get_mut(ctrl_idx).and_then(|c| c.as_mut()) else {
            return Err("xHCI: controller không tồn tại.");
        };
        ctrl.bulk_recv_poll(hw_slot, ep_addr, buf)
    }
}

impl UsbController for XhciController {
    fn name(&self) -> &str {
        "xHCI"
    }

    fn init(&mut self) -> Result<(), &'static str> {
        Ok(())
    }

    fn poll_port(&mut self, port: u8) -> Result<Option<UsbSpeed>, &'static str> {
        let Some(ctrl) = self.controllers[0].as_mut() else {
            return Err("xHCI: không có controller.");
        };
        if port >= ctrl.num_ports {
            return Err("xHCI: port vuot qua so luong.");
        }
        unsafe {
            let psc = ctrl.read_port32(port, PORTSC);
            if (psc & PORTSC_CCS) == 0 {
                return Ok(None);
            }
            let speed_id = ((psc & PORTSC_SPEED_MASK) >> PORTSC_SPEED_SHIFT) as u8;
            Ok(Some(speed_from_id(speed_id)))
        }
    }

    fn reset_port(&mut self, port: u8) -> Result<UsbSpeed, &'static str> {
        let Some(ctrl) = self.controllers[0].as_mut() else {
            return Err("xHCI: không có controller.");
        };
        unsafe { ctrl.reset_port_internal(port, false).map(|(s, _)| s) }
    }

    fn control_transfer(
        &mut self,
        dev: &mut UsbDevice,
        bm_request_type: u8,
        b_request: u8,
        w_value: u16,
        w_index: u16,
        w_length: u16,
        data: &mut [u8],
    ) -> Result<usize, &'static str> {
        let idx = dev.slot as usize;
        let Some((ctrl_idx, hw_slot)) = self.slot_map.get(idx).and_then(|&x| x) else {
            return Err("xHCI: virtual slot không tồn tại.");
        };
        let Some(ctrl) = self.controllers[ctrl_idx as usize].as_mut() else {
            return Err("xHCI: controller không tồn tại.");
        };
        unsafe {
            ctrl.control_transfer_hw(
                hw_slot,
                bm_request_type,
                b_request,
                w_value,
                w_index,
                w_length,
                data,
            )
        }
    }

    fn poll_interrupt_in(
        &mut self,
        dev: &mut UsbDevice,
        ep: &UsbEndpoint,
        data: &mut [u8],
    ) -> Result<usize, &'static str> {
        let idx = dev.slot as usize;
        let Some((ctrl_idx, hw_slot)) = self.slot_map.get(idx).and_then(|&x| x) else {
            return Err("xHCI: virtual slot không tồn tại.");
        };
        let Some(ctrl) = self.controllers[ctrl_idx as usize].as_mut() else {
            return Err("xHCI: controller không tồn tại.");
        };
        unsafe { ctrl.poll_interrupt_in_nonblocking(hw_slot, ep, data) }
    }

    fn bulk_transfer(
        &mut self,
        dev: &mut UsbDevice,
        ep_addr: u8,
        data: &mut [u8],
        is_in: bool,
    ) -> Result<usize, &'static str> {
        let idx = dev.slot as usize;
        let Some((ctrl_idx, hw_slot)) = self.slot_map.get(idx).and_then(|&x| x) else {
            return Err("xHCI: virtual slot không tồn tại.");
        };
        let Some(ctrl) = self.controllers[ctrl_idx as usize].as_mut() else {
            return Err("xHCI: controller không tồn tại.");
        };
        unsafe { ctrl.bulk_transfer_hw(hw_slot, ep_addr, data, is_in) }
    }

    fn poll_hotplug(&mut self) {
        if self.controller_count == 0 {
            return;
        }
        let ctrl_idx = self.hotplug_ctrl % self.controller_count;
        let num_ports = match self.controllers[ctrl_idx].as_ref() {
            Some(c) => c.num_ports,
            None => return,
        };
        if num_ports == 0 {
            self.hotplug_ctrl = (ctrl_idx + 1) % self.controller_count;
            self.hotplug_port = 0;
            return;
        }
        let port = self.hotplug_port % num_ports;
        self.hotplug_port += 1;
        if self.hotplug_port >= num_ports {
            self.hotplug_port = 0;
            self.hotplug_ctrl = (ctrl_idx + 1) % self.controller_count;
        }

        let (connected, already_done) = match self.controllers[ctrl_idx].as_ref() {
            Some(c) => unsafe {
                let ccs = (c.read_port32(port, PORTSC) & PORTSC_CCS) != 0;
                let done = (c.enumerated_ports_mask & (1u32 << port)) != 0;
                (ccs, done)
            },
            None => return,
        };

        if !connected {
            if already_done {
                if let Some(c) = self.controllers[ctrl_idx].as_mut() {
                    c.enumerated_ports_mask &= !(1u32 << port);
                    c.ports[port as usize] = PortState::Empty;
                    // Vô hiệu hóa tat ca hw_slot gan truc tiep cong nay (active hoac disconnected)
                    // de tranh gui lenh vao slot chet, roi xoa root_port/disconnected de khong ro rỉ hw_slot.
                    let root_port_1based = port + 1;
                    for hw_slot in 1..=MAX_HW_SLOTS {
                        let s = &c.slots[hw_slot as usize];
                        if (s.active || s.disconnected)
                            && s.parent_hub_slot == 0
                            && s.root_port_1based == root_port_1based
                        {
                            // Goi disable_hw_slot truoc (borrow c mut), sau do moi mut borrow slot.
                            unsafe { let _ = c.disable_hw_slot(hw_slot as u8); }
                            let s = &mut c.slots[hw_slot as usize];
                            s.root_port_1based = 0;
                            s.disconnected = false;
                            crate::log_warn!(
                                "[xHCI] hotplug rut khoi cong: disable hw_slot={} (port={})",
                                hw_slot,
                                root_port_1based
                            );
                        }
                    }
                }
            }
            return;
        }
        if already_done {
            return;
        }

        unsafe {
            let reset_res = {
                let Some(c) = self.controllers[ctrl_idx].as_mut() else {
                    return;
                };
                c.reset_port_internal(port, true)
            };
            if let Ok((speed, speed_id)) = reset_res {
                let mut reg = 0usize;
                let ok = enumerate_device_at(
                    self,
                    ctrl_idx,
                    speed,
                    speed_id,
                    0,
                    port + 1,
                    0,
                    0,
                    0,
                    &mut reg,
                );
                if let Some(c) = self.controllers[ctrl_idx].as_mut() {
                    if ok {
                        c.enumerated_ports_mask |= 1u32 << port;
                    } else {
                        c.enumerated_ports_mask &= !(1u32 << port);
                    }
                }
            } else if let Err(e) = reset_res {
                crate::log_warn!("[xHCI] hotplug c{} p{} reset err: {}", ctrl_idx, port + 1, e);
            }
        }
    }
}

pub unsafe fn start(
    mapper: &mut OffsetPageTable<'static>,
    phys_offset_virt: VirtAddr,
) -> Result<(), &'static str> {
    let phys_offset = phys_offset_virt.as_u64();

    // Tim cac thiet bi xHCI tren PCI
    let mut pci_devs = [Device {
        bus: 0,
        slot: 0,
        function: 0,
    }; MAX_CONTROLLERS];
    let found = pci::find_all_by_class_prog_if(0x0C, 0x03, 0x30, &mut pci_devs);
    if found == 0 {
        return Err("xHCI: không tìm thấy controller USB 3.0 (0C:03:30) trên PCI.");
    }

    // Xoa bo nho luu tru (da o .bss) truoc khi su dung
    let mgr = &mut XHCI_STORAGE;
    mgr.controllers = [None, None, None, None];
    mgr.controller_count = 0;
    mgr.slot_map = [None; MAX_TOTAL_SLOTS + 1];
    mgr.next_virt_slot = 1;
    mgr.hotplug_ctrl = 0;
    mgr.hotplug_port = 0;

    for (i, &dev) in pci_devs.iter().take(found).enumerate() {
        // Tao SingleXhci rong o stack (co kich thuc ~10 KiB) chi de goi init_mmio_in_place,
        // sau do copy vao mgr.controllers (o .bss). Khong con tra ve SingleXhci bang gia tri.
        let mut ctrl = SingleXhci::empty();
        match ctrl.init_mmio_in_place(mapper, phys_offset, dev, i) {
            Ok(()) => match ctrl.init_controller() {
                Ok(()) => {
                    mgr.controllers[mgr.controller_count] = Some(ctrl);
                    mgr.controller_count += 1;
                }
                Err(e) => serial_println!(
                    "[xHCI {:02x}:{:02x}.{}] init lỗi: {}",
                    dev.bus,
                    dev.slot,
                    dev.function,
                    e
                ),
            },
            Err(e) => serial_println!(
                "[xHCI {:02x}:{:02x}.{}] map MMIO lỗi: {}",
                dev.bus,
                dev.slot,
                dev.function,
                e
            ),
        }
    }

    if mgr.controller_count == 0 {
        return Err("xHCI: không khởi tạo được controller nào.");
    }

    // Chuan doen: kiem tra cac controller USB khac (EHCI/UHCI/OHCI) tren PCI
    let mut ehci_devs = [pci::Device { bus: 0, slot: 0, function: 0 }; 4];
    let ehci_count = pci::find_all_by_class_prog_if(0x0C, 0x03, 0x20, &mut ehci_devs);
    let mut uhci_devs = [pci::Device { bus: 0, slot: 0, function: 0 }; 4];
    let uhci_count = pci::find_all_by_class_prog_if(0x0C, 0x03, 0x00, &mut uhci_devs);
    let mut ohci_devs = [pci::Device { bus: 0, slot: 0, function: 0 }; 4];
    let ohci_count = pci::find_all_by_class_prog_if(0x0C, 0x03, 0x10, &mut ohci_devs);
    crate::log_info!(
        "[USB PCI] xhci={} ehci={} uhci={} ohci={}",
        mgr.controller_count,
        ehci_count,
        uhci_count,
        ohci_count
    );

    xhci_set_ready();
    Ok(())
}

/// Bo nho luu tru `XhciController` o `.bss` (khong tren stack) de tranh #DF double fault
/// khi `XhciController` (~40 KiB) va `SingleXhci` (~10 KiB) duoc copy qua stack.
static mut XHCI_STORAGE: XhciController = XhciController::empty();
static mut XHCI_READY: bool = false;

/// Tra ve tham tro den `XhciController` da khoi tao (hoac `None` neu chua khoi tao).
pub fn xhci_mut() -> Option<&'static mut XhciController> {
    unsafe {
        if XHCI_READY {
            Some(&mut XHCI_STORAGE)
        } else {
            None
        }
    }
}

/// Dat `XHCI_READY = true` sau khi `XHCI_STORAGE` da duoc khoi tao xong.
pub fn xhci_set_ready() {
    unsafe {
        XHCI_READY = true;
    }
}

unsafe fn enumerate_device_at(
    xhci: &mut XhciController,
    ctrl_idx: usize,
    speed: UsbSpeed,
    speed_id: u8,
    route_string: u32,
    root_port_1based: u8,
    parent_hub_slot: u8,
    parent_port_1based: u8,
    depth: u8,
    registered_count: &mut usize,
) -> bool {
    use crate::usb::{
        add_device, u16_at, UsbInterface, MAX_ENDPOINTS, MAX_INTERFACES, USB_DESC_CONFIG,
        USB_DESC_DEVICE, USB_DESC_ENDPOINT, USB_DESC_INTERFACE, USB_DIR_IN, USB_RECIP_DEVICE,
        USB_REQ_GET_DESCRIPTOR, USB_REQ_SET_CONFIGURATION, USB_TYPE_STANDARD,
    };
    use crate::usbhid::{classify_hid_interface, hid_state, register_interface};

    let hw_slot = {
        let Some(ctrl) = xhci.controllers[ctrl_idx].as_mut() else {
            return false;
        };
        match ctrl.enable_hw_slot() {
            Ok(s) => s,
            Err(e) => {
                crate::log_warn!("[xHCI] port={} enable_slot lỗi: {}", root_port_1based, e);
                return false;
            }
        }
    };

    {
        let Some(ctrl) = xhci.controllers[ctrl_idx].as_mut() else {
            return false;
        };
        if let Err(e) = ctrl.address_hw_device(
            hw_slot,
            speed_id,
            route_string,
            root_port_1based,
            parent_hub_slot,
            parent_port_1based,
        ) {
            crate::log_warn!("[xHCI] port={} address_device lỗi: {}", root_port_1based, e);
            unsafe { xhci.release_slot(ctrl_idx, hw_slot, 0); }
            return false;
        }
    }

    let Ok(virt_slot) = xhci.alloc_virt_slot(ctrl_idx as u8, hw_slot) else {
        unsafe { xhci.release_slot(ctrl_idx, hw_slot, 0); }
        return false;
    };

    let mut dev = UsbDevice::empty();
    dev.slot = virt_slot;
    dev.address = hw_slot;
    dev.speed = speed;
    dev.ep0_max_packet = default_ep0_mps(speed_id) as u8;

    let bm_in_dev = USB_DIR_IN | USB_TYPE_STANDARD | USB_RECIP_DEVICE;

    // GET_DESCRIPTOR(8B) chi cho Full-Speed / Low-Speed.
    // High-Speed (ep0=64) va SuperSpeed (ep0=512) bo qua buoc nay, goi thang GET_DESCRIPTOR(18B).
    let is_low_or_full = matches!(speed_id, SPEED_LOW | SPEED_FULL);
    if is_low_or_full {
        let mut desc8 = [0u8; 8];
        if xhci
            .control_transfer(
                &mut dev,
                bm_in_dev,
                USB_REQ_GET_DESCRIPTOR,
                (USB_DESC_DEVICE as u16) << 8,
                0,
                8,
                &mut desc8,
            )
            .is_err()
        {
            crate::log_warn!("[xHCI] port={} GET_DESCRIPTOR(8B) that bai", root_port_1based);
            unsafe { xhci.release_slot(ctrl_idx, hw_slot, virt_slot); }
            return false;
        }
        if desc8[7] != 0 {
            let mps0 = if speed_id >= SPEED_SUPER {
                1u16 << (desc8[7].min(10))
            } else {
                desc8[7] as u16
            };
            dev.ep0_max_packet = mps0.min(255) as u8;
            if let Some(ctrl) = xhci.controllers[ctrl_idx].as_mut() {
                if let Err(e) = ctrl.update_ep0_mps(hw_slot, mps0) {
                    crate::log_warn!(
                        "[xHCI] port={} update_ep0_mps({}) err: {}",
                        root_port_1based,
                        mps0,
                        e
                    );
                    unsafe { xhci.release_slot(ctrl_idx, hw_slot, virt_slot); }
                    return false;
                }
            }
        }
        busy_wait_us(5_000);
    }

    let mut dev_desc = [0u8; 18];
    let mut desc18_ok = false;
    for attempt in 0..3 {
        if xhci
            .control_transfer(
                &mut dev,
                bm_in_dev,
                USB_REQ_GET_DESCRIPTOR,
                (USB_DESC_DEVICE as u16) << 8,
                0,
                18,
                &mut dev_desc,
            )
            .is_ok()
        {
            desc18_ok = true;
            break;
        }
        if attempt < 2 {
            busy_wait_us(10_000);
        }
    }
    if !desc18_ok {
        crate::log_warn!(
            "[xHCI] port={} spd={} GET_DESCRIPTOR(18B) that bai",
            root_port_1based,
            speed_id
        );
        unsafe { xhci.release_slot(ctrl_idx, hw_slot, virt_slot); }
        return false;
    }
    let dev_class = dev_desc[4];
    dev.vendor_id = u16_at(&dev_desc, 8);
    dev.product_id = u16_at(&dev_desc, 10);
    crate::log_info!(
        "[xHCI] p{} spd={} mps0={} {:04X}:{:04X} cls={:02X}",
        root_port_1based,
        speed_id,
        dev_desc[7],
        dev.vendor_id,
        dev.product_id,
        dev_class
    );
    serial_println!(
        "[xHCI ctrl#{}] slot={} port={} VID={:04X} PID={:04X} class={:02X}",
        ctrl_idx,
        virt_slot,
        root_port_1based,
        dev.vendor_id,
        dev.product_id,
        dev_class
    );

    let mut cfg_hdr = [0u8; 9];
    let mut cfg9_ok = false;
    for attempt in 0..3 {
        if xhci
            .control_transfer(
                &mut dev,
                bm_in_dev,
                USB_REQ_GET_DESCRIPTOR,
                (USB_DESC_CONFIG as u16) << 8,
                0,
                9,
                &mut cfg_hdr,
            )
            .is_ok()
        {
            cfg9_ok = true;
            break;
        }
        if attempt < 2 {
            busy_wait_us(10_000);
        }
    }
    if !cfg9_ok {
        crate::log_warn!("[xHCI] port={} GET_DESCRIPTOR(CONFIG 9B) that bai", root_port_1based);
        unsafe { xhci.release_slot(ctrl_idx, hw_slot, virt_slot); }
        return false;
    }
    let total_len = (u16_at(&cfg_hdr, 2) as usize).min(512);
    if total_len < 9 {
        unsafe { xhci.release_slot(ctrl_idx, hw_slot, virt_slot); }
        return false;
    }
    // Cho thiet bi USB khoi dong o t roi giua cac buoc lay mot ta CONFIG.
    busy_wait_us(10_000);
    let mut full_cfg = [0u8; 512];
    let mut cfgfull_ok = false;
    for attempt in 0..3 {
        if xhci
            .control_transfer(
                &mut dev,
                bm_in_dev,
                USB_REQ_GET_DESCRIPTOR,
                (USB_DESC_CONFIG as u16) << 8,
                0,
                total_len as u16,
                &mut full_cfg[..total_len],
            )
            .is_ok()
        {
            cfgfull_ok = true;
            break;
        }
        if attempt < 2 {
            busy_wait_us(10_000);
        }
    }
    if !cfgfull_ok {
        crate::log_warn!(
            "[xHCI] port={} GET_DESCRIPTOR(CONFIG full) that bai len={}",
            root_port_1based,
            total_len
        );
        unsafe { xhci.release_slot(ctrl_idx, hw_slot, virt_slot); }
        return false;
    }

    dev.interface_count = 0;
    let mut pos = 0;
    while pos + 2 <= total_len {
        let len = full_cfg[pos] as usize;
        if len < 2 || pos + len > total_len {
            break;
        }
        let dtype = full_cfg[pos + 1];
        if dtype == USB_DESC_INTERFACE && len >= 9 {
            let alt_setting = full_cfg[pos + 3];
            if alt_setting == 0 && dev.interface_count < MAX_INTERFACES {
                dev.interfaces[dev.interface_count] = UsbInterface {
                    number: full_cfg[pos + 2],
                    class: full_cfg[pos + 5],
                    subclass: full_cfg[pos + 6],
                    protocol: full_cfg[pos + 7],
                    endpoints: [UsbEndpoint::empty(); MAX_ENDPOINTS],
                    endpoint_count: 0,
                };
                dev.interface_count += 1;
            }
        } else if dtype == USB_DESC_ENDPOINT && len >= 7 && dev.interface_count > 0 {
            let iface = &mut dev.interfaces[dev.interface_count - 1];
            if iface.endpoint_count < MAX_ENDPOINTS {
                iface.endpoints[iface.endpoint_count] = UsbEndpoint {
                    addr: full_cfg[pos + 2],
                    attr: full_cfg[pos + 3],
                    max_packet: u16_at(&full_cfg, pos + 4) & 0x07FF,
                    interval: full_cfg[pos + 6],
                };
                iface.endpoint_count += 1;
            }
        }
        pos += len;
    }

    // Log chuan doan: thong tin thiet bi USB (tat ca thiet bi)
    let mut msd_subproto = None;
    for idx in 0..dev.interface_count {
        let itf = dev.interfaces[idx];
        if itf.class == 0x08 {
            msd_subproto = Some((itf.subclass, itf.protocol));
            break;
        }
    }
    match msd_subproto {
        Some((sub, proto)) => crate::log_info!(
            "[xHCI] p{} {:04X}:{:04X} cls={:02X} itf={} sub={:02X} proto={:02X}",
            root_port_1based,
            dev.vendor_id,
            dev.product_id,
            dev_class,
            dev.interface_count,
            sub,
            proto
        ),
        None => crate::log_info!(
            "[xHCI] p{} {:04X}:{:04X} cls={:02X} itf={}",
            root_port_1based,
            dev.vendor_id,
            dev.product_id,
            dev_class,
            dev.interface_count
        ),
    }

    // Cho thiet bi USB khoi dong o t roi truoc khi SET_CONFIGURATION.
    busy_wait_us(10_000);
    let cfg_val = full_cfg[5];
    let bm_out_dev = USB_TYPE_STANDARD | USB_RECIP_DEVICE;
    if xhci
        .control_transfer(
            &mut dev,
            bm_out_dev,
            USB_REQ_SET_CONFIGURATION,
            cfg_val as u16,
            0,
            0,
            &mut [],
        )
        .is_err()
    {
        crate::log_warn!("[xHCI] port={} SET_CONFIGURATION that bai", root_port_1based);
        unsafe { xhci.release_slot(ctrl_idx, hw_slot, virt_slot); }
        return false;
    }

    // Neu la USB Hub (class 0x09) va depth < 2, quet cac cong con (bao gom RMH noi bo tren H81/H84)
    if dev_class == 0x09 && depth < 2 {
        enumerate_usb_hub(
            xhci,
            ctrl_idx,
            hw_slot,
            &mut dev,
            speed_id,
            route_string,
            root_port_1based,
            depth,
            registered_count,
        );
        return true;
    }

    let Some(dev_idx) = add_device(dev) else {
        crate::log_warn!("[xHCI] port={} bang USB device da day", root_port_1based);
        unsafe { xhci.release_slot(ctrl_idx, hw_slot, virt_slot); }
        return false;
    };
    let mut has_hid = false;
    for iface_idx in 0..dev.interface_count {
        if let Some(protocol) = classify_hid_interface(xhci, &mut dev, iface_idx) {
            let state = hid_state();
            if state.screen_w == 0 || state.screen_h == 0 {
                state.screen_w = 1280;
                state.screen_h = 720;
            }
            if register_interface(xhci, state, dev_idx, &mut dev, iface_idx, protocol).is_ok() {
                has_hid = true;
                serial_println!(
                    "[xHCI] HID registered: slot={} VID={:04X} PID={:04X} iface={} proto={:#04x}",
                    virt_slot,
                    dev.vendor_id,
                    dev.product_id,
                    iface_idx,
                    protocol
                );
            }
        }
    }

    if has_hid {
        if let Some(ctrl) = xhci.controllers[ctrl_idx].as_mut() {
            for iface_idx in 0..dev.interface_count {
                let iface = &dev.interfaces[iface_idx];
                for ep_i in 0..iface.endpoint_count {
                    let ep = &iface.endpoints[ep_i];
                    let is_in = (ep.addr & 0x80) != 0;
                    let is_intr = (ep.attr & 0x03) == 3;
                    if is_in && is_intr {
                        if let Err(e) = ctrl.ensure_intr_in_endpoint(hw_slot, ep) {
                            serial_println!("[xHCI] configure intr EP {:#04x} lỗi: {}", ep.addr, e);
                        }
                    }
                }
            }
        }
        *registered_count += 1;
    }
    true
}

unsafe fn enumerate_usb_hub(
    xhci: &mut XhciController,
    ctrl_idx: usize,
    hub_hw_slot: u8,
    hub_dev: &mut UsbDevice,
    hub_speed_id: u8,
    parent_route: u32,
    root_port_1based: u8,
    depth: u8,
    registered_count: &mut usize,
) {
    let desc_type: u16 = if hub_speed_id >= SPEED_SUPER {
        0x2A
    } else {
        0x29
    };
    let mut hub_desc = [0u8; 8];
    if xhci
        .control_transfer(
            hub_dev,
            0xA0, // IN | CLASS | DEVICE
            0x06, // GET_DESCRIPTOR
            desc_type << 8,
            0,
            8,
            &mut hub_desc,
        )
        .is_err()
    {
        crate::log_warn!("[xHCI] hub p{} doc Hub Descriptor that bai", root_port_1based);
        return;
    }
    let nbr_ports = hub_desc[2].min(15);
    if nbr_ports == 0 {
        return;
    }
    crate::log_info!("[xHCI] hub p{} ports={}", root_port_1based, nbr_ports);
    if let Some(ctrl) = xhci.controllers[ctrl_idx].as_mut() {
        let _ = ctrl.configure_hub_slot(hub_hw_slot, nbr_ports);
    }

    for p in 1..=nbr_ports {
        let _ = xhci.control_transfer(hub_dev, 0x23, 0x03, 8, p as u16, 0, &mut []);
    }
    busy_wait_us(50_000);

    for p in 1..=nbr_ports {
        let mut status = [0u8; 4];
        if xhci
            .control_transfer(hub_dev, 0xA3, 0x00, 0, p as u16, 4, &mut status)
            .is_err()
        {
            continue;
        }
        let port_status = u16::from_le_bytes([status[0], status[1]]);
        if (port_status & 0x0001) == 0 {
            continue;
        }

        let _ = xhci.control_transfer(hub_dev, 0x23, 0x01, 16, p as u16, 0, &mut []);

        if xhci
            .control_transfer(hub_dev, 0x23, 0x03, 4, p as u16, 0, &mut [])
            .is_err()
        {
            continue;
        }
        for _ in 0..20 {
            busy_wait_us(5_000);
            if xhci
                .control_transfer(hub_dev, 0xA3, 0x00, 0, p as u16, 4, &mut status)
                .is_ok()
                && (status[2] & 0x10) != 0
            {
                break;
            }
        }
        let _ = xhci.control_transfer(hub_dev, 0x23, 0x01, 20, p as u16, 0, &mut []);
        busy_wait_us(10_000);

        if xhci
            .control_transfer(hub_dev, 0xA3, 0x00, 0, p as u16, 4, &mut status)
            .is_err()
        {
            continue;
        }
        let post_status = u16::from_le_bytes([status[0], status[1]]);
        if (post_status & 0x0002) == 0 {
            continue;
        }
        let child_speed_id = if hub_speed_id >= SPEED_SUPER {
            SPEED_SUPER
        } else if (post_status & (1 << 9)) != 0 {
            SPEED_LOW
        } else if (post_status & (1 << 10)) != 0 {
            SPEED_HIGH
        } else {
            SPEED_FULL
        };
        let child_speed = speed_from_id(child_speed_id);
        let shift = (depth as u32) * 4;
        let route_string = parent_route | (((p.min(15) as u32) & 0x0F) << shift);

        enumerate_device_at(
            xhci,
            ctrl_idx,
            child_speed,
            child_speed_id,
            route_string,
            root_port_1based,
            hub_hw_slot,
            p,
            depth + 1,
            registered_count,
        );
    }
}

/// Quet tat ca cong USB tren tat ca xHCI controller va dang ky thiet bi HID.
pub unsafe fn enumerate_usb_devices(xhci: &mut XhciController) -> usize {
    let mut registered = 0;
    let ctrl_count = xhci.controller_count;

    for ctrl_idx in 0..ctrl_count {
        let num_ports = match xhci.controllers[ctrl_idx].as_ref() {
            Some(c) => c.num_ports,
            None => continue,
        };
        crate::log_info!("[xHCI] ctrl#{} ports={}", ctrl_idx, num_ports);
        for port in 0..num_ports {
            let connected = {
                let Some(ctrl) = xhci.controllers[ctrl_idx].as_ref() else {
                    continue;
                };
                (ctrl.read_port32(port, PORTSC) & PORTSC_CCS) != 0
            };
            if !connected {
                continue;
            }

            let reset_res = {
                let Some(ctrl) = xhci.controllers[ctrl_idx].as_mut() else {
                    continue;
                };
                ctrl.reset_port_internal(port, false)
            };

            if let Ok((speed, speed_id)) = reset_res {
                let mut reg = 0usize;
                let ok = enumerate_device_at(
                    xhci,
                    ctrl_idx,
                    speed,
                    speed_id,
                    0,
                    port + 1,
                    0,
                    0,
                    0,
                    &mut reg,
                );
                if !ok {
                    // Thu lai lan 2 voi force_reset = true de dua thiet bi ve trang thai Default.
                    let reset_res2 = {
                        let Some(c) = xhci.controllers[ctrl_idx].as_mut() else {
                            continue;
                        };
                        c.reset_port_internal(port, true)
                    };
                    if let Ok((speed2, speed_id2)) = reset_res2 {
                        let mut reg2 = 0usize;
                        let ok2 = enumerate_device_at(
                            xhci,
                            ctrl_idx,
                            speed2,
                            speed_id2,
                            0,
                            port + 1,
                            0,
                            0,
                            0,
                            &mut reg2,
                        );
                        if let Some(c) = xhci.controllers[ctrl_idx].as_mut() {
                            if ok2 {
                                c.enumerated_ports_mask |= 1u32 << port;
                                registered += reg2;
                            } else {
                                c.enumerated_ports_mask &= !(1u32 << port);
                            }
                        }
                    } else if let Err(e) = reset_res2 {
                        crate::log_warn!(
                            "[xHCI] ctrl#{} port={} reset_port_internal(force) that bai: {}",
                            ctrl_idx,
                            port + 1,
                            e
                        );
                        if let Some(c) = xhci.controllers[ctrl_idx].as_mut() {
                            c.enumerated_ports_mask &= !(1u32 << port);
                        }
                    }
                } else {
                    if let Some(c) = xhci.controllers[ctrl_idx].as_mut() {
                        c.enumerated_ports_mask |= 1u32 << port;
                        registered += reg;
                    }
                }
            } else {
                crate::log_warn!(
                    "[xHCI] ctrl#{} port={} reset_port_internal that bai (CCS=1)",
                    ctrl_idx,
                    port + 1
                );
            }
        }
    }

    registered
}
