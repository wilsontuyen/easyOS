//! virtio-gpu 1.0 (`1AF4:1050`, QEMU virtio-gpu-pci) — P1 trong `docs/DISPLAY_DRIVERS_ROADMAP.md`.
//!
//! Mô hình: một backing buffer tĩnh trong RAM guest (`VRAM_BUF`) làm nguồn ảnh 2D.
//! Mỗi lần present, driver đẩy hai lệnh lên control queue:
//!   `TRANSFER_TO_HOST_2D` (DMA đọc vùng lỗi từ backing vào resource phía host)
//!   rồi `RESOURCE_FLUSH` (host blit resource lên scanout).
//! Hoạt động hoàn toàn bằng polling, không dùng PCI interrupt, không cấp phát động.
//! Mọi địa chỉ vật lý (virtqueue, buffer lệnh, backing) được dịch đúng một lần
//! trong `init()` — khi mapper gốc của kernel còn dùng được — rồi lưu static.
use crate::canvas::{GuiCanvas, MAX_BUFFER_SIZE};
use bootloader_api::info::{FrameBuffer, FrameBufferInfo, PixelFormat};
use core::ptr::{addr_of_mut, read_volatile, write_volatile};
use core::sync::atomic::{fence, AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use spin::Mutex;
use x86_64::structures::paging::{
    mapper::OffsetPageTable, Mapper, Page, PageTableFlags, PhysFrame, Size4KiB, Translate,
};
use x86_64::{PhysAddr, VirtAddr};

// ==== Khung MMIO ảo dùng riêng (bảng trong roadmap §4.2: ô trống kế tiếp) ====
const VIRTIO_MMIO_BASE: u64 = 0xffff_c000_0400_0000;
const SLOT_COMMON: u64 = 0x0000;
const SLOT_NOTIFY: u64 = 0x3000;
const SLOT_MAP_LIMIT: usize = 64 * 1024;

// ==== PCI ====
const VENDOR_VIRTIO: u16 = 0x1af4;
const DEVICE_VIRTIO_GPU: u16 = 0x1050;
const PCI_CAP_VENDOR: u8 = 0x09;

// Loại capability virtio-pci hiện đại (vendor 0x09) — theo spec 4.1.4:
// common=1, notify=2, isr=3, device=4, pci_cfg=5, shared_memory=8.
// Driver chỉ cần common (thanh ghi queue/status) và notify (doorbell).
const CAP_COMMON_CFG: u8 = 1;
const CAP_NOTIFY_CFG: u8 = 2;

// ==== Common config (struct virtio_pci_common_cfg) ====
const CC_DEVICE_FEATURE_SELECT: usize = 0x00; // u32
const CC_DEVICE_FEATURE: usize = 0x04; // u32
const CC_DRIVER_FEATURE_SELECT: usize = 0x08; // u32
const CC_DRIVER_FEATURE: usize = 0x0c; // u32
const CC_QUEUE_SELECT: usize = 0x16; // u16
const CC_QUEUE_SIZE: usize = 0x18; // u16
const CC_QUEUE_ENABLE: usize = 0x1c; // u16 (u16 thấp) — notify_off là u16 cao
const CC_QUEUE_DESC: usize = 0x20; // u64
const CC_QUEUE_AVAIL: usize = 0x28; // u64
const CC_QUEUE_USED: usize = 0x30; // u64
const CC_STATUS: usize = 0x14; // u8

const S_ACKNOWLEDGE: u8 = 1;
const S_DRIVER: u8 = 2;
const S_FEATURES_OK: u8 = 8;
const S_DRIVER_OK: u8 = 4;

const F_VERSION_1: u32 = 1; // bit 32 của feature bits => dword cao

// ==== Device config (virtio-gpu) ====
// events_read@0, num_scanouts@4, num_capsets@8 — nhưng num_scanouts của
// một số bản QEMU báo 0, nên driver lấy số scanout từ GET_DISPLAY_INFO.

// ==== Lệnh control queue ====
const CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const CMD_RESOURCE_UNREF: u32 = 0x0102;
const CMD_SET_SCANOUT: u32 = 0x0103;
const CMD_RESOURCE_FLUSH: u32 = 0x0104;
const CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;

const RESP_OK_NODATA: u32 = 0x1100;
const RESP_OK_DISPLAY_INFO: u32 = 0x1101;

const HDR_LEN: usize = 24; // virtio_gpu_ctrl_hdr: type, flags, fence_id, ctx_id, pad
const FMT_B8G8R8X8: u32 = 1;

// Virtqueue split: kích thước tối đa chấp nhận từ thiết bị (tĩnh, căn lề trang).
const QSIZE_MAX: usize = 256;
const DESC_FLAG_NEXT: u16 = 1;
const DESC_FLAG_WRITE: u16 = 2;

// Giới hạn chờ hoàn tất một lệnh (QEMU xử lý trong vài micro-giây).
const CMD_SPIN_LIMIT: u32 = 1_000_000;

#[repr(C)]
#[derive(Clone, Copy)]
struct Desc {
    addr: u64,
    len: u32,
    flags: u16,
    next: u16,
}

#[repr(C, align(4096))]
struct DescTable([Desc; QSIZE_MAX]);

#[repr(C, align(4096))]
struct AvailRing {
    flags: u16,
    idx: u16,
    ring: [u16; QSIZE_MAX],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct UsedElem {
    id: u32,
    len: u32,
}

#[repr(C, align(4096))]
struct UsedRing {
    flags: u16,
    idx: u16,
    ring: [UsedElem; QSIZE_MAX],
}

#[repr(C, align(4096))]
struct ReqBuf([u8; 64]);

#[repr(C, align(4096))]
struct RespBuf([u8; 512]);

// Backing buffer của resource 2D — canvas.vram sẽ trỏ vào đây khi virtio hoạt động.
#[repr(C, align(4096))]
struct VramBuf([u8; MAX_BUFFER_SIZE]);

// ATTACH_BACKING dùng scatter-gather: .bss của kernel KHÔNG đảm bảo liên tục vật lý
// (bootloader cấp từng trang khi map bss), nên backing được mô tả bằng danh sách
// entry {addr, len} gộp các trang vật lý liền kề thành run.
#[repr(C)]
#[derive(Clone, Copy)]
struct MemEntry {
    addr: u64,
    len: u32,
    _pad: u32,
}

const PAGE_RUNS_MAX: usize = 512;
const ENTRY_SIZE: usize = 16;
const ATTACH_HDR: usize = HDR_LEN + 8; // hdr + resource_id + num_entries

#[repr(C, align(4096))]
struct AttachBuf([u8; ATTACH_HDR + PAGE_RUNS_MAX * ENTRY_SIZE]);

static mut REQ_BUF: ReqBuf = ReqBuf([0; 64]);
static mut RESP_BUF: RespBuf = RespBuf([0; 512]);
static mut ATTACH_BUF: AttachBuf = AttachBuf([0; ATTACH_HDR + PAGE_RUNS_MAX * ENTRY_SIZE]);
static mut VRAM_BUF: VramBuf = VramBuf([0; MAX_BUFFER_SIZE]);
static mut MEM_ENTRIES: [MemEntry; PAGE_RUNS_MAX] = [MemEntry {
    addr: 0,
    len: 0,
    _pad: 0,
}; PAGE_RUNS_MAX];

static mut DESC_TABLE: DescTable = DescTable([Desc {
    addr: 0,
    len: 0,
    flags: 0,
    next: 0,
}; QSIZE_MAX]);
static mut AVAIL_RING: AvailRing = AvailRing {
    flags: 0,
    idx: 0,
    ring: [0; QSIZE_MAX],
};
static mut USED_RING: UsedRing = UsedRing {
    flags: 0,
    idx: 0,
    ring: [UsedElem { id: 0, len: 0 }; QSIZE_MAX],
};

#[derive(Clone, Copy)]
struct Queue {
    common: u64,
    notify: u64,
    notify_mult: u32,
    notify_off: u16,
    size: u16,
    avail_idx: u16,
    last_used: u16,
}

static READY: AtomicBool = AtomicBool::new(false);
static BROKEN: AtomicBool = AtomicBool::new(false);
static MODE_W: AtomicU32 = AtomicU32::new(0);
static MODE_H: AtomicU32 = AtomicU32::new(0);
static RESOURCE_ID: AtomicU32 = AtomicU32::new(1);
static NEXT_ID: AtomicU32 = AtomicU32::new(2);
static DESC_PHYS: AtomicU64 = AtomicU64::new(0);
static REQ_PHYS: AtomicU64 = AtomicU64::new(0);
static RESP_PHYS: AtomicU64 = AtomicU64::new(0);
static ATTACH_PHYS: AtomicU64 = AtomicU64::new(0);
static RUN_COUNT: AtomicUsize = AtomicUsize::new(0);
static BOOT_INFO: Mutex<Option<FrameBufferInfo>> = Mutex::new(None);
static QUEUE: Mutex<Queue> = Mutex::new(Queue {
    common: 0,
    notify: 0,
    notify_mult: 0,
    notify_off: 0,
    size: 0,
    avail_idx: 0,
    last_used: 0,
});

pub fn active() -> bool {
    READY.load(Ordering::Acquire)
}

/// Boot `FrameBufferInfo` 32bpp của driver virtio (dùng sau khi init thành công).
pub fn boot_info() -> Option<FrameBufferInfo> {
    *BOOT_INFO.lock()
}

/// `canvas.vram` cho virtio là backing buffer tĩnh thay vì LFB của bootloader.
pub fn canvas_vram() -> Option<&'static mut [u8]> {
    if !active() {
        return None;
    }
    // SAFETY: static mut chỉ được truy cập qua chuỗi GUI đơn luồng,
    // tương tự mẫu BACK_BUFFER trong main.rs.
    Some(unsafe { &mut (*addr_of_mut!(VRAM_BUF)).0 })
}

// ==== Truy cập MMIO ====
#[inline]
fn read32(addr: u64, off: usize) -> u32 {
    unsafe { read_volatile((addr + off as u64) as *const u32) }
}

#[inline]
fn write32(addr: u64, off: usize, val: u32) {
    unsafe { write_volatile((addr + off as u64) as *mut u32, val) }
}

#[inline]
fn write16(addr: u64, off: usize, val: u16) {
    unsafe { write_volatile((addr + off as u64) as *mut u16, val) }
}

#[inline]
fn write64(addr: u64, off: usize, val: u64) {
    unsafe { write_volatile((addr + off as u64) as *mut u64, val) }
}

fn read_cfg8(dev: crate::pci::Device, off: u8) -> u8 {
    ((dev.read(off & 0xfc) >> ((off & 3) * 8)) & 0xff) as u8
}

/// Địa chỉ vật lý của BAR nhớ (hỗ trợ 64-bit), `None` nếu là BAR I/O.
fn bar_phys(dev: crate::pci::Device, index: u8) -> Option<u64> {
    let off = 0x10 + index * 4;
    if off > 0x24 {
        return None;
    }
    let low = dev.read(off);
    if low & 1 != 0 {
        return None;
    }
    let is64 = (low >> 1) & 3 == 2;
    let high = if is64 { dev.read(off + 4) as u64 } else { 0 };
    Some((high << 32) | (low & !15) as u64)
}

/// Ánh xạ một vùng BAR vào một khung MMIO ảo cố định, trả về địa chỉ ảo của offset.
fn map_window(
    mapper: &mut OffsetPageTable<'_>,
    bar: u64,
    offset: u32,
    length: u32,
    slot: u64,
) -> Option<u64> {
    if length == 0 || length as usize > SLOT_MAP_LIMIT {
        return None;
    }
    let phys = bar + offset as u64;
    let span = ((length as usize + 4095) & !4095) as u64;
    let start = phys & !4095;
    let flags = PageTableFlags::PRESENT
        | PageTableFlags::WRITABLE
        | PageTableFlags::NO_CACHE
        | PageTableFlags::WRITE_THROUGH
        | PageTableFlags::NO_EXECUTE;
    let mut allocator = crate::memory::FRAME_ALLOCATOR.lock();
    for off in (0..span).step_by(4096) {
        let page =
            Page::<Size4KiB>::containing_address(VirtAddr::new(VIRTIO_MMIO_BASE + slot + off));
        let frame = PhysFrame::containing_address(PhysAddr::new(start + off));
        if let Some(existing) = mapper.translate_addr(page.start_address()) {
            if existing != frame.start_address() {
                return None;
            }
            continue;
        }
        // SAFETY: khung MMIO ảo dành riêng cho virtio, chưa từng được ánh xạ trước đó.
        unsafe {
            mapper
                .map_to(page, frame, flags, &mut *allocator)
                .ok()?
                .flush();
        }
    }
    Some(VIRTIO_MMIO_BASE + slot + (phys & 4095))
}

struct Caps {
    common: (u8, u32, u32),
    notify: (u8, u32, u32),
    notify_mult: u32,
}

/// Đọc danh sách PCI capability để tìm các vùng cấu hình virtio hiện đại.
fn parse_caps(dev: crate::pci::Device) -> Option<Caps> {
    let status = (dev.read(4) >> 16) as u16;
    if status & 0x10 == 0 {
        crate::serial_println!(
            "[DISPLAY] virtio-gpu: status={:#06x} không có capability list",
            status
        );
        return None; // Không có capability list
    }
    let mut caps = Caps {
        common: (0, 0, 0),
        notify: (0, 0, 0),
        notify_mult: 0,
    };
    let mut ptr = (dev.read(0x34) & 0xff) as u8;
    let mut found = 0;
    for _ in 0..48 {
        if ptr == 0 {
            break;
        }
        let cap_id = read_cfg8(dev, ptr);
        if cap_id == PCI_CAP_VENDOR {
            let cfg_type = read_cfg8(dev, ptr + 3);
            let bar = read_cfg8(dev, ptr + 4);
            let offset = dev.read(ptr + 8);
            let length = dev.read(ptr + 12);
            match cfg_type {
                CAP_COMMON_CFG => {
                    caps.common = (bar, offset, length);
                    found += 1;
                }
                CAP_NOTIFY_CFG => {
                    caps.notify = (bar, offset, length);
                    caps.notify_mult = dev.read(ptr + 16);
                    found += 1;
                }
                _ => {}
            }
        }
        ptr = read_cfg8(dev, ptr + 1);
    }
    if found == 2 {
        Some(caps)
    } else {
        None
    }
}

/// Dịch địa chỉ ảo của một static sang địa chỉ vật lý và xác nhận liên tục.
fn dma_phys(mapper: &OffsetPageTable<'_>, ptr: *const u8, len: usize) -> Option<u64> {
    let virt = VirtAddr::from_ptr(ptr);
    let first = mapper.translate_addr(virt)?.as_u64();
    let mut checked = ((first + 4096) & !4095) - first;
    while checked < len as u64 {
        let p = mapper.translate_addr(virt + checked)?.as_u64();
        if p != first + checked {
            return None; // Static bị rời rạc vật lý — không dùng được cho DMA
        }
        checked += 4096;
    }
    Some(first)
}

unsafe fn reset_device(common: u64) {
    write32(common, CC_DRIVER_FEATURE_SELECT, 0);
    write32(common, CC_DRIVER_FEATURE, 0);
    write_volatile((common + CC_STATUS as u64) as *mut u8, 0);
}

/// Thiết lập control queue (queue 0) theo thứ tự spec virtio 1.0.
unsafe fn setup_ctrl_queue(q: &mut Queue, mapper: &OffsetPageTable<'_>) -> Result<(), &'static str> {
    write16(q.common, CC_QUEUE_SELECT, 0);
    let size = read32(q.common, CC_QUEUE_SIZE) as u16;
    if size == 0 || size as usize > QSIZE_MAX {
        return Err("virtio-gpu: queue size ngoài giới hạn tĩnh");
    }
    q.size = size;
    // Ghi lại queue_size: QEMU chỉ commit ring khi common cfg biết num của queue
    // (lệnh Q_ENABLE gọi virtio_queue_set_num bằng giá trị driver đã ghi).
    write16(q.common, CC_QUEUE_SIZE, size);
    // notify_off nằm ở u16 cao của dword 0x1c (cạnh queue_enable).
    q.notify_off = ((read32(q.common, CC_QUEUE_ENABLE) >> 16) & 0xffff) as u16;

    let table_ptr = addr_of_mut!(DESC_TABLE) as *const u8;
    let avail_ptr = addr_of_mut!(AVAIL_RING) as *const u8;
    let used_ptr = addr_of_mut!(USED_RING) as *const u8;
    let (Some(desc_phys), Some(avail_phys), Some(used_phys)) = (
        dma_phys(mapper, table_ptr, core::mem::size_of::<DescTable>()),
        dma_phys(mapper, avail_ptr, core::mem::size_of::<AvailRing>()),
        dma_phys(mapper, used_ptr, core::mem::size_of::<UsedRing>()),
    ) else {
        return Err("virtio-gpu: không dịch được địa chỉ vật lý của virtqueue");
    };
    DESC_PHYS.store(desc_phys, Ordering::Relaxed);
    write64(q.common, CC_QUEUE_DESC, desc_phys);
    write64(q.common, CC_QUEUE_AVAIL, avail_phys);
    write64(q.common, CC_QUEUE_USED, used_phys);
    write16(q.common, CC_QUEUE_ENABLE, 1);
    Ok(())
}

/// Gửi một lệnh trên control queue và chờ phản hồi (polling).
/// Trả về `type` của response, hoặc `None` nếu quá thời gian chờ.
/// Bản tổng quát: yêu cầu nằm trong buffer tùy ý (mặc định REQ_BUF).
fn ctrl_cmd_buf(req_phys: u64, req_len: usize, resp_len: usize) -> Option<u32> {
    let desc_phys = DESC_PHYS.load(Ordering::Acquire);
    let resp_phys = RESP_PHYS.load(Ordering::Acquire);
    if desc_phys == 0 || req_phys == 0 || resp_phys == 0 {
        return None;
    }
    let mut q = QUEUE.lock();
    unsafe {
        // Cặp desc 0 (yêu cầu, readonly) -> 1 (phản hồi, writeonly).
        let table = &mut *addr_of_mut!(DESC_TABLE);
        table.0[0] = Desc {
            addr: req_phys,
            len: req_len as u32,
            flags: DESC_FLAG_NEXT,
            next: 1,
        };
        table.0[1] = Desc {
            addr: resp_phys,
            len: resp_len as u32,
            // Desc CUỐI của chuỗi không được mang cờ NEXT — ngược lại thiết bị
            // theo next=0 quay lại desc 0 và báo lỗi vòng lặp (NEEDS_RESET).
            flags: DESC_FLAG_WRITE,
            next: 0,
        };
        fence(Ordering::SeqCst);

        let avail = &mut *addr_of_mut!(AVAIL_RING);
        let head = (q.avail_idx % q.size as u16) as usize;
        write_volatile(&mut avail.ring[head] as *mut u16, 0);
        fence(Ordering::SeqCst);
        q.avail_idx = q.avail_idx.wrapping_add(1);
        write_volatile(&mut avail.idx as *mut u16, q.avail_idx);
        fence(Ordering::SeqCst);
        // Doorbell: ghi chỉ số queue tại cap_offset + notify_off * multiplier.
        let doorbell = q.notify + q.notify_off as u64 * q.notify_mult as u64;
        write_volatile(doorbell as *mut u16, 0u16);

        // Polling used ring cho đến khi thiết bị tiêu thụ desc 0..1.
        // Đọc volatile: DMA của device ghi thẳng vào RAM, không có gì bảo đảm
        // compiler giữ nguyên lệnh load thường trong vòng chờ.
        let used_ptr = addr_of_mut!(USED_RING);
        let mut spins = 0u32;
        while read_volatile(&raw const (*used_ptr).idx) == q.last_used {
            spins += 1;
            if spins > CMD_SPIN_LIMIT {
                BROKEN.store(true, Ordering::Release);
                return None;
            }
            core::hint::spin_loop();
        }
        let elem_slot = (q.last_used % q.size as u16) as usize;
        let elem = read_volatile(&raw const (*used_ptr).ring[elem_slot]);
        q.last_used = q.last_used.wrapping_add(1);
        if elem.id != 0 {
            // Thiết bị trả sai descriptor — tín hiệu bất thường, ngừng gửi.
            BROKEN.store(true, Ordering::Release);
            return None;
        }
        Some(read_volatile(addr_of_mut!(RESP_BUF).cast::<u32>()))
    }
}

/// Gửi lệnh với yêu cầu trong REQ_BUF.
fn ctrl_cmd(req_len: usize, resp_len: usize) -> Option<u32> {
    let req_phys = REQ_PHYS.load(Ordering::Acquire);
    if req_phys == 0 {
        return None;
    }
    ctrl_cmd_buf(req_phys, req_len, resp_len)
}

/// Ghi header lệnh vào REQ_BUF (type ở dword 0, phần còn lại = 0).
unsafe fn req_hdr(cmd: u32) {
    unsafe {
        let req = &mut *addr_of_mut!(REQ_BUF);
        req.0.fill(0);
        req.0[..4].copy_from_slice(&cmd.to_le_bytes());
    }
}

/// Tạo resource 2D mới (id, kích thước, format B8G8R8X8).
fn resource_create_2d(id: u32, width: u32, height: u32) -> bool {
    unsafe {
        req_hdr(CMD_RESOURCE_CREATE_2D);
        let req = &mut *addr_of_mut!(REQ_BUF);
        req.0[24..28].copy_from_slice(&id.to_le_bytes());
        req.0[28..32].copy_from_slice(&FMT_B8G8R8X8.to_le_bytes());
        req.0[32..36].copy_from_slice(&width.to_le_bytes());
        req.0[36..40].copy_from_slice(&height.to_le_bytes());
    }
    ctrl_cmd(40, HDR_LEN) == Some(RESP_OK_NODATA)
}

fn resource_unref(id: u32) -> bool {
    unsafe {
        req_hdr(CMD_RESOURCE_UNREF);
        let req = &mut *addr_of_mut!(REQ_BUF);
        req.0[24..28].copy_from_slice(&id.to_le_bytes());
    }
    ctrl_cmd(32, HDR_LEN) == Some(RESP_OK_NODATA)
}

/// Gắn backing scatter-gather (từ bảng run trong MEM_ENTRIES) phủ `len` byte đầu
/// của backing cho resource `id`. Run đã được quét trong init.
fn attach_backing(id: u32, len: u32) -> bool {
    let attach_phys = ATTACH_PHYS.load(Ordering::Acquire);
    if attach_phys == 0 {
        return false;
    }
    let runs = RUN_COUNT.load(Ordering::Acquire);
    if runs == 0 {
        return false;
    }
    unsafe {
        let buf = &mut *addr_of_mut!(ATTACH_BUF);
        buf.0[..ATTACH_HDR].fill(0);
        buf.0[..4].copy_from_slice(&CMD_RESOURCE_ATTACH_BACKING.to_le_bytes());
        buf.0[24..28].copy_from_slice(&id.to_le_bytes());
        // Chọn số run đủ phủ `len` byte (run sắp theo thứ tự offset tăng dần).
        let mut needed = 0usize;
        let mut covered = 0u64;
        let entries = &*addr_of_mut!(MEM_ENTRIES);
        for run in entries.iter().take(runs) {
            needed += 1;
            covered += run.len as u64;
            if covered >= len as u64 {
                break;
            }
        }
        if covered < len as u64 {
            return false;
        }
        buf.0[28..32].copy_from_slice(&(needed as u32).to_le_bytes());
        for (i, run) in entries.iter().take(needed).enumerate() {
            let base = ATTACH_HDR + i * ENTRY_SIZE;
            buf.0[base..base + 8].copy_from_slice(&run.addr.to_le_bytes());
            buf.0[base + 8..base + 12].copy_from_slice(&run.len.to_le_bytes());
        }
        ctrl_cmd_buf(attach_phys, ATTACH_HDR + needed * ENTRY_SIZE, HDR_LEN) == Some(RESP_OK_NODATA)
    }
}

fn set_scanout(scanout: u32, id: u32, x: u32, y: u32, w: u32, h: u32) -> bool {
    unsafe {
        req_hdr(CMD_SET_SCANOUT);
        let req = &mut *addr_of_mut!(REQ_BUF);
        req.0[24..28].copy_from_slice(&x.to_le_bytes());
        req.0[28..32].copy_from_slice(&y.to_le_bytes());
        req.0[32..36].copy_from_slice(&w.to_le_bytes());
        req.0[36..40].copy_from_slice(&h.to_le_bytes());
        req.0[40..44].copy_from_slice(&scanout.to_le_bytes());
        req.0[44..48].copy_from_slice(&id.to_le_bytes());
    }
    ctrl_cmd(48, HDR_LEN) == Some(RESP_OK_NODATA)
}

fn transfer_to_host(id: u32, x: u32, y: u32, w: u32, h: u32, offset: u64) -> bool {
    unsafe {
        req_hdr(CMD_TRANSFER_TO_HOST_2D);
        let req = &mut *addr_of_mut!(REQ_BUF);
        req.0[24..28].copy_from_slice(&x.to_le_bytes());
        req.0[28..32].copy_from_slice(&y.to_le_bytes());
        req.0[32..36].copy_from_slice(&w.to_le_bytes());
        req.0[36..40].copy_from_slice(&h.to_le_bytes());
        req.0[40..48].copy_from_slice(&offset.to_le_bytes());
        req.0[48..52].copy_from_slice(&id.to_le_bytes());
    }
    ctrl_cmd(56, HDR_LEN) == Some(RESP_OK_NODATA)
}

fn resource_flush(id: u32, x: u32, y: u32, w: u32, h: u32) -> bool {
    unsafe {
        req_hdr(CMD_RESOURCE_FLUSH);
        let req = &mut *addr_of_mut!(REQ_BUF);
        req.0[24..28].copy_from_slice(&x.to_le_bytes());
        req.0[28..32].copy_from_slice(&y.to_le_bytes());
        req.0[32..36].copy_from_slice(&w.to_le_bytes());
        req.0[36..40].copy_from_slice(&h.to_le_bytes());
        req.0[40..44].copy_from_slice(&id.to_le_bytes());
    }
    ctrl_cmd(48, HDR_LEN) == Some(RESP_OK_NODATA)
}

/// Đẩy vùng lỗi lên scanout: present đã copy `back_buf` vào backing, ở đây
/// DMA vùng lỗi lên host rồi blit ra màn hình. Trả về true nếu đã xử lý.
pub fn flush_rect(x: usize, y: usize, w: usize, h: usize) -> bool {
    if !active() || BROKEN.load(Ordering::Acquire) {
        return false;
    }
    let mw = MODE_W.load(Ordering::Acquire) as usize;
    let mh = MODE_H.load(Ordering::Acquire) as usize;
    let id = RESOURCE_ID.load(Ordering::Acquire);
    let max_x = (x + w).min(mw);
    let max_y = (y + h).min(mh);
    if x >= max_x || y >= max_y || mw == 0 || mh == 0 {
        return true; // vùng rỗng: coi như đã xử lý để không rơi xuống driver khác
    }
    let offset = (y * mw + x) * 4;
    x86_64::instructions::interrupts::without_interrupts(|| {
        if !transfer_to_host(
            id,
            x as u32,
            y as u32,
            (max_x - x) as u32,
            (max_y - y) as u32,
            offset as u64,
        ) {
            return;
        }
        resource_flush(id, x as u32, y as u32, (max_x - x) as u32, (max_y - y) as u32);
    });
    true
}

/// Đổi độ phân giải: tạo resource mới, chuyển scanout, thu hồi resource cũ.
pub fn set_mode(canvas: &mut GuiCanvas, width: usize, height: usize) -> Result<(), &'static str> {
    if !active() {
        return Err("virtio-gpu chưa sẵn sàng.");
    }
    let len = width
        .checked_mul(height)
        .and_then(|v| v.checked_mul(4))
        .ok_or("Độ phân giải vượt giới hạn bộ đệm.")?;
    if len > MAX_BUFFER_SIZE {
        return Err("Chế độ này vượt khả năng backing buffer virtio-gpu.");
    }
    if BROKEN.load(Ordering::Acquire) {
        return Err("virtio-gpu mất giao tiếp với host.");
    }
    let old_id = RESOURCE_ID.load(Ordering::Acquire);
    let mut new_id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    if new_id == 0 || new_id == old_id {
        new_id = old_id.wrapping_add(1);
        NEXT_ID.store(new_id.wrapping_add(1), Ordering::Relaxed);
    }
    if !resource_create_2d(new_id, width as u32, height as u32) {
        return Err("virtio-gpu từ chối tạo resource mới.");
    }
    let phys = ATTACH_PHYS.load(Ordering::Acquire);
    if phys == 0 || !attach_backing(new_id, len as u32) {
        let _ = resource_unref(new_id);
        return Err("virtio-gpu từ chối gắn backing buffer.");
    }
    if !set_scanout(0, new_id, 0, 0, width as u32, height as u32) {
        let _ = resource_unref(new_id);
        return Err("virtio-gpu từ chối độ phân giải đã chọn.");
    }
    let _ = resource_unref(old_id);
    RESOURCE_ID.store(new_id, Ordering::Release);
    MODE_W.store(width as u32, Ordering::Release);
    MODE_H.store(height as u32, Ordering::Release);

    canvas.saved_pos = None;
    canvas.info.width = width;
    canvas.info.height = height;
    canvas.info.stride = width;
    canvas.info.bytes_per_pixel = 4;
    canvas.info.pixel_format = PixelFormat::Bgr;
    canvas.info.byte_len = len;
    canvas.active_len = len;
    // Virtio-gpu reprogram output résolution → vật lý == logic, không cần scale.
    canvas.phys_w = width;
    canvas.phys_h = height;
    canvas.phys_stride = width;
    Ok(())
}

/// Khởi tạo driver: chạy trước khi page table process được clone.
/// Trả về true nếu đã chuyển sang virtio-gpu thành công.
pub fn init(fb: &mut FrameBuffer, mapper: &mut OffsetPageTable<'_>) -> bool {
    let Some(dev) = crate::pci::find(VENDOR_VIRTIO, DEVICE_VIRTIO_GPU) else {
        return false;
    };
    if fb.info().width == 0 || fb.info().height == 0 {
        return false;
    }
    // Bật Memory Space + Bus Master (virtqueue là DMA vào RAM guest).
    dev.command(dev.read(4) as u16 | 0x07);

    let Some(caps) = parse_caps(dev) else {
        crate::serial_println!("[DISPLAY] virtio-gpu: thiếu PCI capability hiện đại");
        return false;
    };
    let (Some(common_bar), Some(notify_bar)) = (
        bar_phys(dev, caps.common.0),
        bar_phys(dev, caps.notify.0),
    ) else {
        crate::serial_println!("[DISPLAY] virtio-gpu: BAR không hợp lệ");
        return false;
    };
    let Some(common) = map_window(mapper, common_bar, caps.common.1, caps.common.2, SLOT_COMMON)
    else {
        crate::serial_println!("[DISPLAY] virtio-gpu: map common cfg thất bại");
        return false;
    };
    let Some(notify) = map_window(mapper, notify_bar, caps.notify.1, caps.notify.2, SLOT_NOTIFY)
    else {
        crate::serial_println!("[DISPLAY] virtio-gpu: map notify thất bại");
        unsafe { reset_device(common) };
        return false;
    };

    let num_scanouts;
    unsafe {
        reset_device(common);
        let status_addr = (common + CC_STATUS as u64) as *mut u8;
        write_volatile(status_addr, S_ACKNOWLEDGE | S_DRIVER);
        // VERSION_1 nằm ở dword cao của feature bits.
        write32(common, CC_DEVICE_FEATURE_SELECT, 1);
        let hi = read32(common, CC_DEVICE_FEATURE);
        if hi & F_VERSION_1 == 0 {
            crate::serial_println!("[DISPLAY] virtio-gpu: thiếu VIRTIO_F_VERSION_1");
            write_volatile(status_addr, 0);
            return false;
        }
        write32(common, CC_DRIVER_FEATURE_SELECT, 1);
        write32(common, CC_DRIVER_FEATURE, F_VERSION_1);
        write32(common, CC_DRIVER_FEATURE_SELECT, 0);
        write32(common, CC_DRIVER_FEATURE, 0);
        write_volatile(status_addr, S_ACKNOWLEDGE | S_DRIVER | S_FEATURES_OK);
        if read_volatile(status_addr) & S_FEATURES_OK == 0 {
            crate::serial_println!("[DISPLAY] virtio-gpu: thương lượng feature thất bại");
            write_volatile(status_addr, 0);
            return false;
        }

        let mut q = Queue {
            common,
            notify,
            notify_mult: caps.notify_mult.max(1),
            notify_off: 0,
            size: 0,
            avail_idx: 0,
            last_used: 0,
        };
        if setup_ctrl_queue(&mut q, mapper).is_err() {
            crate::serial_println!("[DISPLAY] virtio-gpu: thiết lập queue thất bại");
            write_volatile(status_addr, 0);
            return false;
        }
        // Địa chỉ vật lý các buffer lệnh — dùng cho mọi ctrl_cmd về sau.
        let (Some(req_phys), Some(resp_phys), Some(attach_phys)) = (
            dma_phys(mapper, addr_of_mut!(REQ_BUF) as *const u8, core::mem::size_of::<ReqBuf>()),
            dma_phys(mapper, addr_of_mut!(RESP_BUF) as *const u8, core::mem::size_of::<RespBuf>()),
            dma_phys(mapper, addr_of_mut!(ATTACH_BUF) as *const u8, core::mem::size_of::<AttachBuf>()),
        ) else {
            crate::serial_println!("[DISPLAY] virtio-gpu: buffer lệnh không liên tục vật lý");
            write_volatile(status_addr, 0);
            return false;
        };
        REQ_PHYS.store(req_phys, Ordering::Relaxed);
        RESP_PHYS.store(resp_phys, Ordering::Relaxed);
        ATTACH_PHYS.store(attach_phys, Ordering::Relaxed);
        write_volatile(status_addr, S_ACKNOWLEDGE | S_DRIVER | S_FEATURES_OK | S_DRIVER_OK);

        *QUEUE.lock() = q;
    }

    // Quét backing buffer theo trang và gộp các trang vật lý liền kề thành run
    // scatter-gather (bss không liên tục vật lý là bình thường).
    {
        let virt = VirtAddr::from_ptr(addr_of_mut!(VRAM_BUF) as *const u8);
        let mut runs = 0usize;
        let mut run_addr = 0u64;
        let mut run_len = 0u64;
        let mut bad = false;
        for off in (0..MAX_BUFFER_SIZE as u64).step_by(4096) {
            match mapper.translate_addr(virt + off) {
                Some(p) => {
                    let p = p.as_u64();
                    if run_len > 0 && p == run_addr + run_len {
                        run_len += 4096;
                    } else {
                        if run_len > 0 {
                            if runs >= PAGE_RUNS_MAX {
                                bad = true;
                                break;
                            }
                            unsafe {
                                (*addr_of_mut!(MEM_ENTRIES))[runs] = MemEntry {
                                    addr: run_addr,
                                    len: run_len as u32,
                                    _pad: 0,
                                };
                            }
                            runs += 1;
                        }
                        run_addr = p;
                        run_len = 4096;
                    }
                }
                None => {
                    crate::serial_println!(
                        "[DISPLAY] virtio-gpu: vram không map tại off={:#x}",
                        off
                    );
                    bad = true;
                    break;
                }
            }
        }
        if !bad && run_len > 0 {
            if runs >= PAGE_RUNS_MAX {
                bad = true;
            } else {
                unsafe {
                    (*addr_of_mut!(MEM_ENTRIES))[runs] = MemEntry {
                        addr: run_addr,
                        len: run_len as u32,
                        _pad: 0,
                    };
                }
                runs += 1;
            }
        }
        if bad || runs == 0 {
            crate::serial_println!(
                "[DISPLAY] virtio-gpu: backing buffer quá phân mảnh (runs={})",
                runs
            );
            unsafe { reset_device(common) };
            return false;
        }
        crate::serial_println!(
            "[DISPLAY] virtio-gpu: backing scatter-gather runs={} ({} trang)",
            runs,
            MAX_BUFFER_SIZE / 4096
        );
        RUN_COUNT.store(runs, Ordering::Release);
    }

    // Đọc mode ưa thích của scanout 0 (log + groundwork cho preset động).
    // Lưu ý: num_scanouts trong device config có thể bằng 0 ở một số bản QEMU,
    // nên số scanout thật được lấy từ response của GET_DISPLAY_INFO.
    unsafe { req_hdr(CMD_GET_DISPLAY_INFO) };
    let mut preferred = (0u32, 0u32);
    let display_resp = ctrl_cmd(HDR_LEN, 512);
    if display_resp != Some(RESP_OK_DISPLAY_INFO) {
        crate::serial_println!(
            "[DISPLAY] virtio-gpu: GET_DISPLAY_INFO thất bại resp={:?}",
            display_resp
        );
        unsafe { reset_device(common) };
        return false;
    }
    unsafe {
        let resp = &*addr_of_mut!(RESP_BUF);
        // Layout thực tế của QEMU: hdr(24 byte) rồi pmode[] ngay sau đó
        // (rect x,y,w,h + enabled). Bản QEMU 11 không ghi trường num_scanouts
        // như spec — số scanout đếm qua cờ enabled.
        let mut num = 0usize;
        for scanout in 0..4usize {
            let base = 24 + scanout * 24;
            let enabled = u32::from_le_bytes(resp.0[base + 16..base + 20].try_into().unwrap());
            if enabled != 0 {
                num += 1;
                if scanout == 0 {
                    let w = u32::from_le_bytes(resp.0[base + 8..base + 12].try_into().unwrap());
                    let h = u32::from_le_bytes(resp.0[base + 12..base + 16].try_into().unwrap());
                    preferred = (w, h);
                }
            }
        }
        if num == 0 {
            crate::serial_println!("[DISPLAY] virtio-gpu: GET_DISPLAY_INFO trả về 0 scanout");
            reset_device(common);
            return false;
        }
        num_scanouts = num as u32;
    }

    // Tạo resource khởi đầu cùng kích thước mode boot (VBE của std VGA).
    let boot_w = fb.info().width;
    let boot_h = fb.info().height;
    let boot_len = match boot_w.checked_mul(boot_h).and_then(|v| v.checked_mul(4)) {
        Some(v) if v <= MAX_BUFFER_SIZE => v,
        _ => {
            crate::serial_println!(
                "[DISPLAY] virtio-gpu: mode boot {}x{} vượt backing buffer",
                boot_w,
                boot_h
            );
            unsafe { reset_device(common) };
            return false;
        }
    };
    if !resource_create_2d(1, boot_w as u32, boot_h as u32)
        || !attach_backing(1, boot_len as u32)
        || !set_scanout(0, 1, 0, 0, boot_w as u32, boot_h as u32)
    {
        crate::serial_println!("[DISPLAY] virtio-gpu: thiết lập scanout ban đầu thất bại");
        unsafe { reset_device(common) };
        return false;
    }

    MODE_W.store(boot_w as u32, Ordering::Release);
    MODE_H.store(boot_h as u32, Ordering::Release);
    RESOURCE_ID.store(1, Ordering::Release);
    NEXT_ID.store(2, Ordering::Release);
    *BOOT_INFO.lock() = Some(FrameBufferInfo {
        byte_len: boot_len,
        width: boot_w,
        height: boot_h,
        pixel_format: PixelFormat::Bgr,
        bytes_per_pixel: 4,
        stride: boot_w,
    });
    READY.store(true, Ordering::Release);
    BROKEN.store(false, Ordering::Release);

    crate::serial_println!(
        "[DISPLAY] adapter=virtio-gpu pci=1af4:1050 io={:#x} notify_mult={} scanouts={} boot={}x{} preferred={}x{}",
        common,
        caps.notify_mult,
        num_scanouts,
        boot_w,
        boot_h,
        preferred.0,
        preferred.1
    );
    true
}
