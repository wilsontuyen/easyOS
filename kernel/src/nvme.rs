//! NVMe NVM Express (chỉ-đọc). Tuân thủ NVMe 1.0+.
//! Không alloc: hàng đợi và bộ đệm được cấp từ FRAME_ALLOCATOR và truy cập
//! qua `phys_offset_virt` (RAM ánh xạ 1:1); thanh ghi BAR0 được ánh xạ qua
//! `mapper` ở vùng MMIO riêng. Ghi hiện tại bị chặn ("NVMe hiện chỉ hỗ trợ đọc.")
//! MỖI controller sở hữu riêng 6 trang DMA (Admin SQ/CQ, IO SQ/CQ, Identify,
//! đọc sector) để tránh ghi đè hàng đợi và sai phase bit CQ giữa các controller.

use crate::block::{BlockDevice, Sector};
use crate::memory;
use crate::pci;
use alloc::vec::Vec;
use x86_64::structures::paging::{FrameAllocator, Mapper, OffsetPageTable, Page, PageTableFlags, PhysFrame, Size4KiB};
use x86_64::{PhysAddr, VirtAddr};

const MAX_CTRLS: usize = 8;
const MAX_DISKS: usize = 16;

// Thanh registre NVMe (tính từ BAR0).
const CAP: u64 = 0x00;
const CC: u64 = 0x14;
const CSTS: u64 = 0x1C;
const AQA: u64 = 0x24;
const ASQ_LO: u64 = 0x28;
const ASQ_HI: u64 = 0x2C;
const ACQ_LO: u64 = 0x30;
const ACQ_HI: u64 = 0x34;

const CC_EN: u32 = 1 << 0;
const CC_IOSQES_SHIFT: u32 = 16;
const CC_IOCQES_SHIFT: u32 = 20;
const CSTS_RDY: u32 = 1 << 0;

const ADMIN_IDENTIFY: u8 = 0x06;
const ADMIN_CREATE_IO_CQ: u8 = 0x05;
const ADMIN_CREATE_IO_SQ: u8 = 0x01;
const NVM_READ: u8 = 0x02;

const CNS_CONTROLLER: u32 = 1;
const CNS_NAMESPACE: u32 = 0;

const SQE_SIZE: usize = 64;
const CQE_SIZE: usize = 16;
const QSIZE: u16 = 4; // 4 entry mỗi hàng đợi (AQA = QSIZE-1 = 3)

/// Vùng MMIO riêng cho NVMe (không trùng AHCI `..._0000_0000`, xHCI
/// `..._0100_0000`, Realtek `..._0200_0000`, VMware SVGA `..._0300_0000`,
/// i2c_hid/virtio_gpu `..._0400_0000`).
const NVME_MMIO_BASE: u64 = 0xffff_c000_0500_0000;
// Doorbell bắt đầu ở trang sau vùng thanh ghi (thông thường).
const DOORBELL_BASE: u64 = 0x1000;

/// Số namespace tối đa quét trên mỗi controller (clamp từ trường Identify `NN`).
const MAX_NS_PER_CTRL: u32 = 16;

/// Trạng thái điều khiển mỗi NVMe controller (mutable, tĩnh, Polling không ngắt).
/// Mỗi controller sở hữu riêng 6 trang DMA để tránh va chạm giữa các controller.
struct NvmeCtrl {
    bar_virt: u64,
    doorbell_stride: u32, // byte, thường 4096
    phys_offset: u64,     // physical_memory_offset của bootloader
    asq_tail: u16,
    acq_head: u16,
    acq_phase: bool,
    iosq_tail: u16,
    iocq_head: u16,
    iocq_phase: bool,
    // Địa chỉ vật lý các trang DMA riêng của controller này.
    admin_sq_phys: u64,
    admin_cq_phys: u64,
    io_sq_phys: u64,
    io_cq_phys: u64,
    ident_phys: u64,
    read_phys: u64,
}

/// Một ổ NVMe (namespace). Copy để nhúng vào `DiskSource`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct NvmeDisk {
    pub index: u8,          // 0x40 + slot (64..127), không trùng ATA (0..3),
                            // AHCI (4 + port = 4..35) và USB (0x80..)
    pub sector_count: u64,  // tổng sector nguyên gốc của namespace (đơn vị sector_size)
    pub sector_size: u32,   // 512 hoặc 4096
    pub model: [u8; 40],
    pub serial: [u8; 20],
    pub ctrl: u8,           // chỉ số controller trong CTRLS
    pub nsid: u32,          // ID namespace (thường 1)
    pub bar_virt: u64,      // BAR0 virtual
    pub doorbell_stride: u32,
    pub read_phys: u64,     // địa chỉ vật lý bộ đệm đọc (DMA) của controller sở hữu
}

impl NvmeDisk {
    pub fn index(&self) -> u8 {
        self.index
    }
    pub fn model_text(&self) -> &str {
        core::str::from_utf8(&self.model).unwrap_or("NVMe disk").trim()
    }
    pub fn serial_text(&self) -> &str {
        core::str::from_utf8(&self.serial).unwrap_or("unknown").trim()
    }
}

static mut CTRLS: [Option<NvmeCtrl>; MAX_CTRLS] = [const { None }; MAX_CTRLS];
static mut CTRL_COUNT: usize = 0;
static mut DISKS: [Option<NvmeDisk>; MAX_DISKS] = [const { None }; MAX_DISKS];
static mut DISK_COUNT: usize = 0;

fn read32(addr: u64) -> u32 {
    unsafe { core::ptr::read_volatile(addr as *const u32) }
}
fn write32(addr: u64, value: u32) {
    unsafe { core::ptr::write_volatile(addr as *mut u32, value); }
}
fn write64(addr: u64, value: u64) {
    write32(addr, value as u32);
    write32(addr + 4, (value >> 32) as u32);
}

/// Đợi điều kiện phần cứng NVMe (polling, không ngắt). `timeout_ticks` là số tick PIT (10 ms/tick).
fn nvme_wait(mut ready: impl FnMut() -> bool, timeout_ticks: u64) -> Result<(), &'static str> {
    let start = crate::timer::ticks();
    for _ in 0..5_000_000 {
        if ready() {
            return Ok(());
        }
        if crate::timer::ticks().wrapping_sub(start) >= timeout_ticks {
            break;
        }
        core::hint::spin_loop();
    }
    Err("NVMe: hardware timeout.")
}

/// Địa chỉ ảo CPU của một khung RAM vật lý (qua physical_memory_offset của bootloader).
fn virt_from_phys(phys_offset: u64, phys: u64) -> *mut u8 {
    (phys_offset + phys) as *mut u8
}

/// Ghi một SQE (64 byte) vào hàng đợi SQ và ghi doorbell SQ để controller lấy lệnh.
unsafe fn ring_sq(ctrl: &mut NvmeCtrl, is_admin: bool, sqe: &[u8; SQE_SIZE]) -> Result<(), &'static str> {
    let (tail, base_phys) = if is_admin {
        (ctrl.asq_tail, ctrl.admin_sq_phys)
    } else {
        (ctrl.iosq_tail, ctrl.io_sq_phys)
    };
    let dst = virt_from_phys(ctrl.phys_offset, base_phys).add(tail as usize * SQE_SIZE);
    core::ptr::copy_nonoverlapping(sqe.as_ptr(), dst, SQE_SIZE);
    let new_tail = tail.wrapping_add(1) % QSIZE;
    // Doorbell SQ của queue qid: bar_virt + DOORBELL_BASE + (2*qid)*stride.
    let qid: u64 = if is_admin { 0 } else { 1 };
    let db_addr = ctrl.bar_virt + DOORBELL_BASE + (2 * qid) * ctrl.doorbell_stride as u64;
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    write32(db_addr, new_tail as u32);
    if is_admin {
        ctrl.asq_tail = new_tail;
    } else {
        ctrl.iosq_tail = new_tail;
    }
    Ok(())
}

/// Đợi một CQE (16 byte) hoàn tất trên CQ, trả về nội dung CQE. Kiểm tra phase bit.
unsafe fn poll_cq(ctrl: &mut NvmeCtrl, is_admin: bool) -> Result<[u8; CQE_SIZE], &'static str> {
    let (mut head, mut phase, base_phys) = if is_admin {
        (ctrl.acq_head, ctrl.acq_phase, ctrl.admin_cq_phys)
    } else {
        (ctrl.iocq_head, ctrl.iocq_phase, ctrl.io_cq_phys)
    };
    let phys_offset = ctrl.phys_offset;
    let expected: u8 = if phase { 1 } else { 0 };
    let start = crate::timer::ticks();
    let mut completed = false;
    for _ in 0..5_000_000 {
        let src = virt_from_phys(phys_offset, base_phys).add(head as usize * CQE_SIZE);
        let cqe_phase = core::ptr::read_volatile(src.add(14) as *const u8) & 1;
        if cqe_phase == expected {
            completed = true;
            break;
        }
        if crate::timer::ticks().wrapping_sub(start) >= 200 {
            break;
        }
        core::hint::spin_loop();
    }
    if !completed {
        return Err("NVMe: hardware timeout.");
    }
    let src = virt_from_phys(phys_offset, base_phys).add(head as usize * CQE_SIZE);
    core::sync::atomic::fence(core::sync::atomic::Ordering::Acquire);
    let mut cqe = [0u8; CQE_SIZE];
    core::ptr::copy_nonoverlapping(src, cqe.as_mut_ptr(), CQE_SIZE);
    let status = u16::from_le_bytes([cqe[14], cqe[15]]) >> 1;
    head = head.wrapping_add(1) % QSIZE;
    if head == 0 {
        phase = !phase;
    }
    if is_admin {
        ctrl.acq_head = head;
        ctrl.acq_phase = phase;
    } else {
        ctrl.iocq_head = head;
        ctrl.iocq_phase = phase;
    }
    // Ghi CQ Head Doorbell để thông báo controller biết head đã tiến lên.
    let qid: u64 = if is_admin { 0 } else { 1 };
    let cq_db = ctrl.bar_virt + DOORBELL_BASE + (2 * qid + 1) * ctrl.doorbell_stride as u64;
    write32(cq_db, head as u32);
    if status != 0 {
        return Err("NVMe: completion status nonzero.");
    }
    Ok(cqe)
}

/// Gửi một lệnh Admin qua Admin SQ (qid=0) và đợi xong trên Admin CQ.
unsafe fn admin_command(
    ctrl: &mut NvmeCtrl,
    opcode: u8,
    nsid: u32,
    cdw10: u32,
    prp1: u64,
) -> Result<[u8; CQE_SIZE], &'static str> {
    let mut sqe = [0u8; SQE_SIZE];
    sqe[0] = opcode;
    // NVMe 1.0+ SQE 64-byte: DW1(4..8)=NSID, DW6..7(24..32)=PRP1,
    // DW10(40..44)=CDW10, DW11(44..48)=CDW11.
    sqe[4..8].copy_from_slice(&nsid.to_le_bytes());
    sqe[24..32].copy_from_slice(&prp1.to_le_bytes()); // PRP1
    sqe[40..44].copy_from_slice(&cdw10.to_le_bytes());
    ring_sq(ctrl, true, &sqe)?;
    poll_cq(ctrl, true)
}

/// Khởi tạo một NVMe controller (tắt → cài hàng đợi Admin → bật).
fn init_controller(ctrl: &mut NvmeCtrl) -> Result<(), &'static str> {
    // Tắt controller (CC.EN = 0), chờ CSTS.RDY == 0.
    write32(ctrl.bar_virt + CC, read32(ctrl.bar_virt + CC) & !CC_EN);
    nvme_wait(|| read32(ctrl.bar_virt + CSTS) & CSTS_RDY == 0, 200)?;
    // AQA: 4 entry Admin SQ/CQ (entries-1 = 3).
    write32(ctrl.bar_virt + AQA, (3u32 << 16) | 3u32);
    unsafe {
        write64(ctrl.bar_virt + ASQ_LO, ctrl.admin_sq_phys);
        write64(ctrl.bar_virt + ACQ_LO, ctrl.admin_cq_phys);
    }
    // Bật controller: CC.EN = 1, MPS=0 (4 KiB), IOSQES=6 (64B), IOCQES=4 (16B).
    let cc: u32 = CC_EN | (6u32 << CC_IOSQES_SHIFT) | (4u32 << CC_IOCQES_SHIFT);
    write32(ctrl.bar_virt + CC, cc);
    nvme_wait(|| read32(ctrl.bar_virt + CSTS) & CSTS_RDY != 0, 200)?;
    Ok(())
}

/// Đọc Identify Namespace tại `nsid`: tổng sector (NSZE) và kích thước sector (LBADS).
unsafe fn identify_ns(ctrl: &mut NvmeCtrl, phys_offset: u64, nsid: u32) -> Result<(u64, u32), &'static str> {
    let _cqe = admin_command(ctrl, ADMIN_IDENTIFY, nsid, CNS_NAMESPACE, ctrl.ident_phys)?;
    let ident_ptr = virt_from_phys(phys_offset, ctrl.ident_phys);
    let nsze = core::ptr::read_volatile(ident_ptr.add(0) as *const u64);
    if nsze == 0 {
        return Err("NVMe: namespace rỗng (NSZE=0).");
    }
    let flbas = core::ptr::read_volatile(ident_ptr.add(0x1A) as *const u8) & 0x0F;
    let lbads = core::ptr::read_volatile(ident_ptr.add(0x80 + (flbas as usize) * 4 + 2) as *const u8);
    let sector_size = 1u32 << lbads;
    let sector_size = if sector_size == 512 || sector_size == 4096 {
        sector_size
    } else {
        512
    };
    Ok((nsze, sector_size))
}

/// Tạo IO Completion Queue (qid=1).
unsafe fn create_io_cq(ctrl: &mut NvmeCtrl) -> Result<(), &'static str> {
    let mut sqe = [0u8; SQE_SIZE];
    sqe[0] = ADMIN_CREATE_IO_CQ;
    let qsize_0based = (QSIZE - 1) as u32;
    // CDW10(40..44): QID=1 (bits 15:0), QSIZE-1 (bits 31:16);
    // CDW11(44..48): PC=1, IEN=0;
    // PRP1(24..32): địa chỉ physical CQ.
    sqe[40..44].copy_from_slice(&(1u32 | (qsize_0based << 16)).to_le_bytes());
    sqe[44..48].copy_from_slice(&1u32.to_le_bytes());
    sqe[24..32].copy_from_slice(&ctrl.io_cq_phys.to_le_bytes());
    ring_sq(ctrl, true, &sqe)?;
    poll_cq(ctrl, true)?;
    Ok(())
}

/// Tạo IO Submission Queue (qid=1).
unsafe fn create_io_sq(ctrl: &mut NvmeCtrl) -> Result<(), &'static str> {
    let mut sqe = [0u8; SQE_SIZE];
    sqe[0] = ADMIN_CREATE_IO_SQ;
    let qsize_0based = (QSIZE - 1) as u32;
    // CDW10(40..44): QID=1 (bits 15:0), QSIZE-1 (bits 31:16);
    // CDW11(44..48): PC=1, CQID=1 (bits 31:16);
    // PRP1(24..32): địa chỉ physical SQ.
    sqe[40..44].copy_from_slice(&(1u32 | (qsize_0based << 16)).to_le_bytes());
    sqe[44..48].copy_from_slice(&(1u32 | (1u32 << 16)).to_le_bytes());
    sqe[24..32].copy_from_slice(&ctrl.io_sq_phys.to_le_bytes());
    ring_sq(ctrl, true, &sqe)?;
    poll_cq(ctrl, true)?;
    Ok(())
}

/// Đọc 1 sector (512 byte) tại LBA 64-bit qua lệnh NVM Read (opcode 0x02).
/// `lba` là LBA đơn vị 512 byte (là `hw_lba * ratio + sub`); `sub_offset` là
/// offset byte (512B-aligned) bên trong trang DMA 4KiB của controller (dùng cho 4Kn).
unsafe fn nvme_read(
    ctrl: &mut NvmeCtrl,
    disk: &NvmeDisk,
    lba: u64,
    sub_offset: usize,
    buf: &mut Sector,
) -> Result<(), &'static str> {
    let mut sqe = [0u8; SQE_SIZE];
    sqe[0] = NVM_READ;
    // NVMe 1.0+ SQE: DW1(4..8)=NSID, DW10..11(40..48)=SLBA 64-bit,
    // DW12(48..51)=NLB (0 = 1 sector, đã 0), DW6..7(24..32)=PRP1.
    sqe[4..8].copy_from_slice(&disk.nsid.to_le_bytes());
    sqe[40..48].copy_from_slice(&lba.to_le_bytes()); // SLBA (64-bit) = hardware LBA
    sqe[24..32].copy_from_slice(&disk.read_phys.to_le_bytes()); // PRP1
    ring_sq(ctrl, false, &sqe)?;
    poll_cq(ctrl, false)?;
    // Sao chép 512 byte từ bộ đệm đọc DMA (có thể chứa 1 sector 4Kn) vào buf của gọi lệnh.
    let src = virt_from_phys(ctrl.phys_offset, disk.read_phys).add(sub_offset);
    core::ptr::copy_nonoverlapping(src, buf.as_mut_ptr(), 512);
    Ok(())
}

impl BlockDevice for NvmeDisk {
    /// Tổng số sector đơn vị 512 byte (quy đổi từ sector_count × sector_size/512),
    /// hỗ trợ đúng ổ NVMe 4Kn (sector_size == 4096).
    fn sectors(&self) -> u64 {
        self.sector_count.saturating_mul((self.sector_size / 512).max(1) as u64)
    }
    fn read(&mut self, lba: u64, b: &mut Sector) -> Result<(), &'static str> {
        let ratio = (self.sector_size / 512).max(1) as u64;
        if lba >= self.sectors() {
            return Err("NVMe: LBA vượt giới hạn ổ đĩa.");
        }
        // Quy đổi LBA đơn vị 512B sang hardware LBA (đơn vị sector_size) và offset
        // sub-sector bên trong trang DMA 4KiB.
        let hw_lba = lba / ratio;
        let sub_offset = ((lba % ratio) as usize) * 512;
        unsafe {
            let ctrl = CTRLS[self.ctrl as usize]
                .as_mut()
                .ok_or("NVMe: controller không khởi tạo.")?;
            nvme_read(ctrl, self, hw_lba, sub_offset, b)
        }
    }
    fn write(&mut self, _lba: u64, _b: &Sector) -> Result<(), &'static str> {
        Err("NVMe hiện chỉ hỗ trợ đọc.")
    }
    fn flush(&mut self) -> Result<(), &'static str> {
        Err("NVMe hiện chỉ hỗ trợ đọc.")
    }
}

/// Trả về danh sách ổ NVMe đã khởi tạo (dùng cho `ahci::scan_disks`).
pub fn nvme_disks() -> Vec<NvmeDisk> {
    unsafe { DISKS.iter().flatten().copied().collect() }
}
pub fn nvme_disk_count() -> usize {
    unsafe { DISK_COUNT }
}

/// Quét PCI, khởi tạo các controller NVMe và đăng ký từng namespace hợp lệ
/// làm một ổ NVMe riêng. Mỗi controller được cấp 6 trang DMA riêng.
pub unsafe fn init(mapper: &mut OffsetPageTable<'static>, phys_offset_virt: VirtAddr) -> Result<(), &'static str> {
    let phys_offset = phys_offset_virt.as_u64();
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::NO_EXECUTE;

    let mut devs = [pci::Device {
        bus: 0,
        slot: 0,
        function: 0,
    }; MAX_CTRLS];
    let n = pci::find_all_by_class_prog_if(0x01, 0x08, 0x02, &mut devs);
    if n == 0 {
        crate::log_info!("[NVMe] không tìm thấy controller NVMe.");
        return Ok(());
    }

    for i in 0..n {
        let dev = devs[i];
        dev.enable_mmio_bus_master();
        pci::enable_upstream_bus_master(dev);

        let raw_lo = dev.read_bar(0x10);
        if raw_lo & 1 != 0 {
            continue; // không phải MMIO
        }
        if (raw_lo & 0x6) != 0x4 {
            continue; // không phải BAR 64-bit
        }
        let bar_hi = dev.read_bar(0x14);
        let bar_phys = ((bar_hi as u64) << 32) | ((raw_lo & !0xF) as u64);
        if bar_phys == 0 {
            continue; // BAR chưa chỉ định, bỏ qua controller này
        }

        // Ánh xạ BAR0 (trang 0) để đọc CAP, sau đó ánh xạ đủ vùng MMIO bao gồm cả
        // thanh ghi Doorbell của Admin Queue (qid=0) và I/O Queue (qid=1):
        // doorbell(qid) nằm ở BAR0 + 0x1000 + (2*qid)*stride → qid=1 là xa nhất.
        let start = bar_phys & !4095;
        // Vị trí ảo của BAR0: MMIO_BASE + khoảng trống mỗi controller + offset trong trang
        // (giống AHCI: abar = MMIO + phys - start) để truy cập đúng physical address.
        let ctrl_bar_virt =
            NVME_MMIO_BASE + i as u64 * 0x100000 + (bar_phys & 4095);
        // Ánh xạ trang 0 (chứa các thanh ghi NVMe: CAP, CC, CSTS, AQA, ASQ, ACQ).
        {
            let mut frames = memory::FRAME_ALLOCATOR.lock();
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(ctrl_bar_virt));
            let frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(start));
            unsafe {
                mapper
                    .map_to(page, frame, flags, &mut *frames)
                    .map_err(|_| "NVMe: ánh xạ MMIO thất bại.")?
                    .flush();
            }
        }
        // Đọc CAP để lấy doorbell_stride (CAP offset 0x08 byte 3, bit 0-3).
        let _cap_lo = read32(ctrl_bar_virt + CAP);
        let cap_hi = read32(ctrl_bar_virt + CAP + 4);
        let dstrd = (cap_hi & 0x0F) as u32;
        let doorbell_stride: u32 = 4u32 << dstrd;
        // Chiều dài MMIO cần thiết: doorbell của qid=1 là xa nhất (0x1000 + 4*stride).
        let doorbell_end = DOORBELL_BASE + (4 * doorbell_stride as u64);
        let mmio_len = doorbell_end.next_multiple_of(4096);
        // Ánh xạ các trang còn lại (trang 0 đã ánh xạ ở trên).
        {
            let mut frames = memory::FRAME_ALLOCATOR.lock();
            let mut offset = 4096u64;
            while offset < mmio_len {
                let page =
                    Page::<Size4KiB>::containing_address(VirtAddr::new(ctrl_bar_virt + offset));
                let frame =
                    PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(start + offset));
                unsafe {
                    mapper
                        .map_to(page, frame, flags, &mut *frames)
                        .map_err(|_| "NVMe: ánh xạ MMIO thất bại.")?
                        .flush();
                }
                offset += 4096;
            }
        }

        // Cấp 6 trang DMA riêng cho controller này VÀ xóa trắng bên trong vòng lặp
        // cho từng controller (tránh controller sau ghi đè hàng đợi/controller trước).
        let mut frames = memory::FRAME_ALLOCATOR.lock();
        let admin_sq = frames.allocate_frame().ok_or("NVMe: hết frame Admin SQ")?;
        let admin_cq = frames.allocate_frame().ok_or("NVMe: hết frame Admin CQ")?;
        let io_sq = frames.allocate_frame().ok_or("NVMe: hết frame IO SQ")?;
        let io_cq = frames.allocate_frame().ok_or("NVMe: hết frame IO CQ")?;
        let ident = frames.allocate_frame().ok_or("NVMe: hết frame Identify")?;
        let read = frames.allocate_frame().ok_or("NVMe: hết frame đọc sector")?;
        drop(frames);
        let (admin_sq_phys, admin_cq_phys, io_sq_phys, io_cq_phys, ident_phys, read_phys) = (
            admin_sq.start_address().as_u64(),
            admin_cq.start_address().as_u64(),
            io_sq.start_address().as_u64(),
            io_cq.start_address().as_u64(),
            ident.start_address().as_u64(),
            read.start_address().as_u64(),
        );
        for phys in [
            admin_sq_phys,
            admin_cq_phys,
            io_sq_phys,
            io_cq_phys,
            ident_phys,
            read_phys,
        ] {
            core::ptr::write_bytes(virt_from_phys(phys_offset, phys), 0, 4096);
        }

        let mut ctrl = NvmeCtrl {
            bar_virt: ctrl_bar_virt,
            doorbell_stride,
            phys_offset,
            asq_tail: 0,
            acq_head: 0,
            acq_phase: true,
            iosq_tail: 0,
            iocq_head: 0,
            iocq_phase: true,
            admin_sq_phys,
            admin_cq_phys,
            io_sq_phys,
            io_cq_phys,
            ident_phys,
            read_phys,
        };

        if let Err(e) = init_controller(&mut ctrl) {
            crate::log_warn!("[NVMe] controller {} khởi tạo thất bại: {}", i, e);
            continue;
        }
        crate::log_info!(
            "[NVMe] controller {} BDF={:02x}:{:02x}.{} đã sẵn sàng",
            i,
            dev.bus,
            dev.slot,
            dev.function
        );

        // Identify Controller để lấy tên model + số namespace (NN).
        let ident_phys_local = ctrl.ident_phys;
        if let Err(e) = admin_command(
            &mut ctrl,
            ADMIN_IDENTIFY,
            0,
            CNS_CONTROLLER,
            ident_phys_local,
        ) {
            crate::log_warn!("[NVMe] identify controller thất bại: {}", e);
            continue;
        }
        let ident_ptr = virt_from_phys(phys_offset, ctrl.ident_phys);
        let mut model = [0u8; 40];
        let mut serial = [0u8; 20];
        unsafe {
            // NVMe Identify Controller data: SN at offset 4..24 (20 byte),
            // MN at offset 24..64 (40 byte).
            core::ptr::copy_nonoverlapping(ident_ptr.add(4), serial.as_mut_ptr(), 20);
            core::ptr::copy_nonoverlapping(ident_ptr.add(24), model.as_mut_ptr(), 40);
        }
        // Đọc trường NN (Number of Namespaces) tại offset 516 (0x204), clamp tối đa 16.
        let nn_raw = core::ptr::read_volatile(ident_ptr.add(516) as *const u32);
        let mut nn = nn_raw.min(MAX_NS_PER_CTRL);
        if nn == 0 {
            // Bảo vệ: controller hợp lệ phải có ít nhất 1 namespace; nếu đọc sai
            // trường NN thì vẫn thử nsid = 1 và để identify_ns loại bỏ NSZE == 0.
            nn = 1;
        }

        // Tạo IO Completion Queue + IO Submission Queue (qid=1).
        if let Err(e) = create_io_cq(&mut ctrl) {
            crate::log_warn!("[NVMe] tạo IO CQ thất bại: {}", e);
            continue;
        }
        if let Err(e) = create_io_sq(&mut ctrl) {
            crate::log_warn!("[NVMe] tạo IO SQ thất bại: {}", e);
            continue;
        }

        // Đăng ký từng namespace hợp lệ làm một NvmeDisk riêng.
        for nsid in 1..=nn {
            if DISK_COUNT >= MAX_DISKS {
                break;
            }
            // Xóa trắng trang Identify trước mỗi lần đọc để tránh đọc sót nsze
            // của namespace trước đó khi identify_ns trả về dữ liệu cũ/bị hỏng.
            core::ptr::write_bytes(
                virt_from_phys(phys_offset, ctrl.ident_phys),
                0,
                4096,
            );
            let (nsze, sector_size) = match identify_ns(&mut ctrl, phys_offset, nsid) {
                Ok(r) => r,
                Err(e) => {
                    crate::log_warn!("[NVMe] identify namespace {} thất bại: {}", nsid, e);
                    continue;
                }
            };
            let disk_index = 0x40u8.saturating_add(DISK_COUNT as u8);
            unsafe {
                DISKS[DISK_COUNT] = Some(NvmeDisk {
                    index: disk_index,
                    sector_count: nsze,
                    sector_size,
                    model,
                    serial,
                    ctrl: i as u8,
                    nsid,
                    bar_virt: ctrl_bar_virt,
                    doorbell_stride,
                    read_phys: ctrl.read_phys,
                });
                DISK_COUNT += 1;
            }
            crate::log_info!(
                "[NVMe] ổ {} model={} nsid={} sectors={} sector_size={} BDF={:02x}:{:02x}.{}",
                disk_index,
                core::str::from_utf8(&model)
                    .unwrap_or("NVMe")
                    .trim_matches(|c: char| c == '\0' || c.is_ascii_whitespace()),
                nsid,
                nsze,
                sector_size,
                dev.bus,
                dev.slot,
                dev.function
            );
        }

        // Chỉ ghi vào CTRLS và tăng CTRL_COUNT sau khi init_controller, Identify
        // Controller, create_io_cq, create_io_sq đều thành công.
        unsafe {
            CTRLS[i as usize] = Some(ctrl);
            CTRL_COUNT += 1;
        }
    }

    crate::log_info!(
        "[NVMe] {} controller, {} ổ NVMe đã khởi tạo.",
        CTRL_COUNT,
        DISK_COUNT
    );
    Ok(())
}
