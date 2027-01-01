use bootloader_api::info::{MemoryRegionKind, MemoryRegions};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use spin::Mutex;
use x86_64::instructions::tlb;
use x86_64::registers::control::Cr3;
use x86_64::registers::model_specific::Msr;
use x86_64::structures::paging::{
    FrameAllocator, FrameDeallocator, Mapper, OffsetPageTable, Page, PageTable, PageTableFlags,
    PageSize, PhysFrame, Size2MiB, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

use crate::serial_println;

/// Địa chỉ ảo cơ sở Higher-Half Kernel (phải KHỚP với virtual_address_offset của bootloader,
/// hiện là 0x10000000000 = 1 TiB, xem log bootloader). Sai ở đây sẽ đặt stack vào vùng chưa
/// được bootloader ánh xạ -> page fault ngay lenh dau tien -> double/triple fault.
pub const HIGHER_HALF_BASE: u64 = 0x10000000000;

/// Kích thước vùng nhớ ánh xạ Higher-Half Kernel (256 MiB, đủ chứa kernel + stack + các biến static).
/// Bootloader da anh xa vung [1 TiB, 1 TiB + 512 MiB), voi MAP_SIZE <= 512 MiB tat ca cac trang
/// da duoc anh xa -> map_to bi bo qua (PageAlreadyMapped) -> khoi tao ngay lap tuc, khong het frame.
pub const HIGHER_HALF_MAP_SIZE: u64 = 256 * 1024 * 1024;

/// Physical memory offset (Higher-Half), gán bởi `main.rs` sau khi đọc từ boot_info.
/// Dùng để dựng `OffsetPageTable` tạm khi module probe (network_probling) cần ánh xạ MMIO/DMA
/// sau khi kernel đã khởi động xong.
pub static mut PHYS_MEMORY_OFFSET: u64 = 0;

/// Bản lưu nguyên tử của `CR3` gốc của Kernel (PML4 master) và `physical_memory_offset`.
static KERNEL_CR3: AtomicU64 = AtomicU64::new(0);
static PHYS_MEMORY_OFFSET_ATOMIC: AtomicU64 = AtomicU64::new(0);
static NX_ENABLED: AtomicBool = AtomicBool::new(false);

/// Vùng địa chỉ ảo User hợp lệ nằm trọn trong `PML4[0]` (`< 512 GiB`), chừa 64 KiB đầu bắt NULL.
pub const USER_ADDR_MIN: u64 = 0x0000_0000_0001_0000;
/// Giới hạn không gian User 32-bit chuẩn Win32 (`2 GiB`).
pub const USER_SPACE_32_END: u64 = 0x0000_0000_8000_0000;
/// Giới hạn không gian User 64-bit (`512 GiB` = toàn bộ `PML4[0]`).
pub const USER_SPACE_64_END: u64 = 0x0000_0080_0000_0000;
/// Bit phần mềm (OS-available bit 9 trong PTE x86_64) đánh dấu frame vật lý thuộc sở hữu riêng của tiến trình.
pub const USER_OWNED_FRAME: PageTableFlags = PageTableFlags::BIT_9;

#[inline]
pub fn set_nx_enabled(enabled: bool) {
    NX_ENABLED.store(enabled, Ordering::Relaxed);
}

#[inline]
pub fn nx_enabled() -> bool {
    NX_ENABLED.load(Ordering::Relaxed)
}

/// Trả về `CR3` gốc của Kernel đã ghi nhận trong `memory::init()`.
#[inline]
pub fn kernel_cr3() -> u64 {
    let saved = KERNEL_CR3.load(Ordering::Relaxed);
    if saved != 0 {
        saved
    } else {
        active_kernel_cr3()
    }
}

/// Trả về `VirtAddr` của `physical_memory_offset` đã ghi nhận trong `memory::init()`.
#[inline]
pub fn phys_memory_offset() -> VirtAddr {
    VirtAddr::new(PHYS_MEMORY_OFFSET_ATOMIC.load(Ordering::Relaxed))
}

/// Kiểm tra dải địa chỉ `[start, start + size)` có nằm gọn trong vùng User hợp lệ hay không.
pub fn validate_user_range(start: u64, size: u64, is_32bit: bool) -> Result<(), &'static str> {
    if size == 0 {
        return Err("Kích thước vùng nhớ user bằng 0!");
    }
    if start < USER_ADDR_MIN {
        return Err("Địa chỉ user nằm trong vùng bảo vệ NULL (< 0x10000)!");
    }
    let end = start
        .checked_add(size)
        .ok_or("Tràn số khi tính giới hạn vùng nhớ user!")?;
    let limit = if is_32bit {
        USER_SPACE_32_END
    } else {
        USER_SPACE_64_END
    };
    if end > limit {
        return Err("Vùng nhớ user vượt quá ranh giới không gian địa chỉ cho phép!");
    }
    Ok(())
}

/// Số lượng khung trang (4KiB) quản lý tối đa trong Bitmap (2,097,152 frames = 8 GiB RAM)
const MAX_FRAMES: usize = 2_097_152;
const BITMAP_WORDS: usize = MAX_FRAMES / 64; // 32,768 u64 = 256 KiB

/// Trình cấp phát khung trang vật lý (Physical Frame Allocator) dạng Bitmap
pub struct BitmapFrameAllocator {
    /// Mảng bit: bit 1 = đã cấp phát / reserved, bit 0 = còn trống (free)
    bitmap: [u64; BITMAP_WORDS],
    /// Khung trang bắt đầu tìm kiếm lần sau (Next-fit optimization)
    next_frame_index: usize,
    /// Tổng số frame vật lý khả dụng
    total_usable_frames: usize,
    /// Số frame đã được cấp phát
    allocated_frames: usize,
}

impl BitmapFrameAllocator {
    /// Khởi tạo Bitmap với tất cả frame được đánh dấu là ALLOCATED/RESERVED (toàn bộ bit 1)
    pub const fn new() -> Self {
        Self {
            bitmap: [u64::MAX; BITMAP_WORDS],
            next_frame_index: 0,
            total_usable_frames: 0,
            allocated_frames: 0,
        }
    }

    /// Đọc Memory Map từ Bootloader và giải phóng (mark 0) các khung trang thuộc vùng `Usable`
    pub fn init_from_memory_regions(&mut self, regions: &MemoryRegions) {
        // Đặt toàn bộ bitmap là đã dùng/không khả dụng.
        // Dung `fill` thay khoi tao bang `[u64::MAX; BITMAP_WORDS]` (256 KiB)
        // de khong nguy co tran stack 256 KiB cua kernel khi khoi tao bitmap.
        self.bitmap.fill(u64::MAX);
        self.total_usable_frames = 0;
        self.allocated_frames = 0;
        self.next_frame_index = 0;

        let mut truncated = false;
        for region in regions.iter() {
            if region.kind == MemoryRegionKind::Usable {
                let start_frame = (region.start / 4096) as usize;
                let end_frame = (region.end / 4096) as usize;

                if end_frame > MAX_FRAMES {
                    truncated = true;
                }
                let limit_end = end_frame.min(MAX_FRAMES);
                for frame_idx in start_frame..limit_end {
                    // Frame 0 (0x0..0x1000) luôn được giữ lại (reserved) để tránh con trỏ null
                    if frame_idx == 0 {
                        continue;
                    }
                    self.mark_free(frame_idx);
                    self.total_usable_frames += 1;
                }
            }
        }

        let (usable, _allocated, free) = self.stats();
        serial_println!(
            "[MEM] Bitmap khoi tao: usable_frames={} (MAX_FRAMES={} = {} MiB), free={}",
            usable,
            MAX_FRAMES,
            MAX_FRAMES * 4096 / (1024 * 1024),
            free,
        );
        if truncated {
            serial_println!(
                "[MEM CANH BAO] Bang bo nho UEFI co vung Usable vuot qua 8 GiB (vd: may 128 GB RAM);\
                 chi quan ly toi da {} frames (~8 GiB), vung con lai bo qua.",
                MAX_FRAMES
            );
        }
    }

    #[inline]
    fn mark_allocated(&mut self, frame_idx: usize) {
        if frame_idx < MAX_FRAMES {
            let word = frame_idx / 64;
            let bit = frame_idx % 64;
            self.bitmap[word] |= 1u64 << bit;
        }
    }

    #[inline]
    fn mark_free(&mut self, frame_idx: usize) {
        if frame_idx < MAX_FRAMES {
            let word = frame_idx / 64;
            let bit = frame_idx % 64;
            self.bitmap[word] &= !(1u64 << bit);
        }
    }

    #[inline]
    fn is_allocated(&self, frame_idx: usize) -> bool {
        if frame_idx >= MAX_FRAMES {
            return true;
        }
        let word = frame_idx / 64;
        let bit = frame_idx % 64;
        (self.bitmap[word] & (1u64 << bit)) != 0
    }

    /// Cấp phát một khung trang vật lý 4KiB
    pub fn alloc(&mut self) -> Option<PhysFrame<Size4KiB>> {
        let start_word = self.next_frame_index / 64;

        // Vòng lặp tìm kiếm từ next_frame_index tới cuối, sau đó quay lại đầu
        for i in 0..BITMAP_WORDS {
            let word_idx = (start_word + i) % BITMAP_WORDS;
            let val = self.bitmap[word_idx];

            // Nếu val != u64::MAX nghĩa là có ít nhất 1 bit 0 (free)
            if val != u64::MAX {
                let bit_idx = (!val).trailing_zeros() as usize;
                let frame_idx = word_idx * 64 + bit_idx;
                if frame_idx < MAX_FRAMES {
                    self.mark_allocated(frame_idx);
                    self.allocated_frames += 1;
                    self.next_frame_index = frame_idx + 1;
                    let phys_addr = PhysAddr::new((frame_idx as u64) * 4096);
                    return Some(PhysFrame::containing_address(phys_addr));
                }
            }
        }
        None
    }

    /// Giải phóng một khung trang vật lý 4KiB
    pub fn free(&mut self, frame: PhysFrame<Size4KiB>) {
        let frame_idx = (frame.start_address().as_u64() / 4096) as usize;
        if frame_idx < MAX_FRAMES && self.is_allocated(frame_idx) {
            self.mark_free(frame_idx);
            if self.allocated_frames > 0 {
                self.allocated_frames -= 1;
            }
            if frame_idx < self.next_frame_index {
                self.next_frame_index = frame_idx;
            }
        }
    }

    pub fn stats(&self) -> (usize, usize, usize) {
        (
            self.total_usable_frames,
            self.allocated_frames,
            self.total_usable_frames.saturating_sub(self.allocated_frames),
        )
    }

    /// Cấp phát `count` khung trang vật lý 4 KiB **liên tục nhau** nằm hoàn toàn trong không gian
    /// địa chỉ vật lý 32-bit (`< 4 GiB`, tức `frame_idx < 1_048_576`) phục vụ bộ đệm DMA lớn
    /// (ví dụ: vòng RX/TX và staging firmware `.ucode` của card Wi-Fi Intel `iwlwifi`).
    pub fn alloc_contiguous_32bit(&mut self, count: usize) -> Option<PhysAddr> {
        if count == 0 {
            return None;
        }
        const MAX_32BIT_FRAMES: usize = 1_048_576; // 4 GiB / 4 KiB
        let limit = MAX_FRAMES.min(MAX_32BIT_FRAMES);
        if count > limit {
            return None;
        }

        let mut run_start = 1usize; // Bỏ qua frame 0
        let mut run_len = 0usize;
        let mut idx = 1usize;

        while idx < limit {
            // Bỏ qua nhanh cả khối 64 trang nếu tất cả đều đã cấp phát.
            if run_len == 0 && (idx & 63) == 0 && self.bitmap[idx / 64] == u64::MAX {
                idx += 64;
                run_start = idx;
                continue;
            }
            if !self.is_allocated(idx) {
                if run_len == 0 {
                    run_start = idx;
                }
                run_len += 1;
                if run_len == count {
                    for f in run_start..run_start + count {
                        self.mark_allocated(f);
                    }
                    self.allocated_frames += count;
                    return Some(PhysAddr::new((run_start as u64) * 4096));
                }
            } else {
                run_len = 0;
            }
            idx += 1;
        }
        None
    }
}

// Cài đặt trait FrameAllocator của crate x86_64
unsafe impl FrameAllocator<Size4KiB> for BitmapFrameAllocator {
    fn allocate_frame(&mut self) -> Option<PhysFrame<Size4KiB>> {
        self.alloc()
    }
}

// Cài đặt trait FrameDeallocator của crate x86_64
impl FrameDeallocator<Size4KiB> for BitmapFrameAllocator {
    unsafe fn deallocate_frame(&mut self, frame: PhysFrame<Size4KiB>) {
        self.free(frame);
    }
}

/// Instance toàn cục cho BitmapFrameAllocator bảo vệ bởi Mutex
pub static FRAME_ALLOCATOR: Mutex<BitmapFrameAllocator> = Mutex::new(BitmapFrameAllocator::new());

/// Trả về giá trị CR3 (địa chỉ vật lý PML4) hiện đang kích hoạt trên CPU.
/// Dùng để gán CR3 mặc định cho thread khi chưa có process isolation riêng.
#[inline]
pub fn active_kernel_cr3() -> u64 {
    let (frame, _) = Cr3::read();
    frame.start_address().as_u64()
}

/// Tạo PML4 mới cho process bằng cách sao chép toàn bộ entries từ PML4 kernel.
/// PML4 mới thừa hérit tất cả mapping của kernel (higher-half, GDT, IDT, stack,
/// các trang user đã được map), do đó quá trình switch CR3 không gây page fault.
/// Sau này có thể xóa/träge các entry kernel khỏi PML4 process để隔离 tốt hơn.
///
/// # Safety
/// Caller phải đảm bảo `physical_memory_offset` hợp lệ và `frame_allocator` có thể cấp phát.
pub unsafe fn create_process_pml4(
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<PhysFrame<Size4KiB>, &'static str> {
    let new_pml4_frame = frame_allocator
        .allocate_frame()
        .ok_or("Không thể cấp phát frame cho PML4 mới")?;

    let kernel_pml4 = active_level_4_table(physical_memory_offset);
    let new_pml4_ptr = (physical_memory_offset + new_pml4_frame.start_address().as_u64())
        .as_mut_ptr::<PageTable>();
    let new_pml4 = &mut *new_pml4_ptr;

    // Shallow copy: copy 512 entries tu PML4 kernel (PDPT/PD/PT duoc chia chung)
    for i in 0..512 {
        new_pml4[i] = kernel_pml4[i].clone();
    }

    Ok(new_pml4_frame)
}

/// Tạo bảng `PML4` cô lập thực sự cho tiến trình User (ADR-009 §4.1):
/// - `PML4[0]` (`0 .. 512 GiB`) được khởi tạo hoàn toàn trống (`unused`) cho riêng tiến trình.
/// - `PML4[1..512]` kế thừa ánh xạ của `KERNEL_CR3` nhưng **xóa cờ `USER_ACCESSIBLE`** ở cấp PML4
///   để chặn tuyệt đối Ring 3 đọc/ghi/thực thi bất kỳ trang nào của Kernel, PhysMemOffset hay MMIO.
pub unsafe fn create_isolated_process_pml4(
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<PhysFrame<Size4KiB>, &'static str> {
    let new_pml4_frame = frame_allocator
        .allocate_frame()
        .ok_or("Không thể cấp phát frame cho PML4 tiến trình cô lập!")?;

    let k_cr3 = kernel_cr3();
    let kernel_pml4 = &*((physical_memory_offset + k_cr3).as_ptr::<PageTable>());
    let new_pml4 = &mut *((physical_memory_offset + new_pml4_frame.start_address().as_u64())
        .as_mut_ptr::<PageTable>());

    new_pml4.zero();
    new_pml4[0].set_unused();
    for i in 1..512 {
        if !kernel_pml4[i].is_unused() {
            let flags = kernel_pml4[i].flags() & !PageTableFlags::USER_ACCESSIBLE;
            new_pml4[i].set_addr(kernel_pml4[i].addr(), flags);
        }
    }

    Ok(new_pml4_frame)
}

/// Cấp phát (hoặc cập nhật quyền nếu trang đã tồn tại trong cùng tiến trình) một trang 4 KiB
/// thuộc vùng User (`PML4[0]`) bên trong `pml4_frame` cô lập, kèm cờ `NO_EXECUTE` (`W^X`) và `USER_OWNED_FRAME`.
pub unsafe fn ensure_user_page_in_pml4(
    pml4_frame: PhysFrame<Size4KiB>,
    physical_memory_offset: VirtAddr,
    page: Page<Size4KiB>,
    writable: bool,
    executable: bool,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<PhysFrame<Size4KiB>, &'static str> {
    let vaddr = page.start_address().as_u64();
    validate_user_range(vaddr, 4096, false)?;

    let parent_flags =
        PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;

    let pml4 = &mut *((physical_memory_offset + pml4_frame.start_address().as_u64())
        .as_mut_ptr::<PageTable>());

    // Cấp 4 -> Cấp 3 (PDPT tại PML4[0])
    let p4e = &mut pml4[usize::from(page.p4_index())];
    if !p4e.flags().contains(PageTableFlags::PRESENT) {
        let pdpt_frame = frame_allocator
            .allocate_frame()
            .ok_or("Không đủ RAM cấp phát bảng PDPT cho tiến trình!")?;
        let pdpt_ptr = (physical_memory_offset + pdpt_frame.start_address().as_u64())
            .as_mut_ptr::<PageTable>();
        (*pdpt_ptr).zero();
        p4e.set_frame(pdpt_frame, parent_flags);
    } else {
        p4e.set_flags(p4e.flags() | parent_flags);
    }

    // Cấp 3 -> Cấp 2 (PD)
    let pdpt = &mut *((physical_memory_offset + p4e.addr().as_u64()).as_mut_ptr::<PageTable>());
    let p3e = &mut pdpt[usize::from(page.p3_index())];
    if !p3e.flags().contains(PageTableFlags::PRESENT) {
        let pd_frame = frame_allocator
            .allocate_frame()
            .ok_or("Không đủ RAM cấp phát bảng PD cho tiến trình!")?;
        let pd_ptr =
            (physical_memory_offset + pd_frame.start_address().as_u64()).as_mut_ptr::<PageTable>();
        (*pd_ptr).zero();
        p3e.set_frame(pd_frame, parent_flags);
    } else {
        p3e.set_flags(p3e.flags() | parent_flags);
    }

    // Cấp 2 -> Cấp 1 (PT)
    let pd = &mut *((physical_memory_offset + p3e.addr().as_u64()).as_mut_ptr::<PageTable>());
    let p2e = &mut pd[usize::from(page.p2_index())];
    if !p2e.flags().contains(PageTableFlags::PRESENT) {
        let pt_frame = frame_allocator
            .allocate_frame()
            .ok_or("Không đủ RAM cấp phát bảng PT cho tiến trình!")?;
        let pt_ptr =
            (physical_memory_offset + pt_frame.start_address().as_u64()).as_mut_ptr::<PageTable>();
        (*pt_ptr).zero();
        p2e.set_frame(pt_frame, parent_flags);
    } else {
        p2e.set_flags(p2e.flags() | parent_flags);
    }

    // Cấp 1 -> Khung trang vật lý 4 KiB
    let pt = &mut *((physical_memory_offset + p2e.addr().as_u64()).as_mut_ptr::<PageTable>());
    let p1e = &mut pt[usize::from(page.p1_index())];

    let mut leaf_flags =
        PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | USER_OWNED_FRAME;
    if writable {
        leaf_flags |= PageTableFlags::WRITABLE;
    }
    if !executable && nx_enabled() {
        leaf_flags |= PageTableFlags::NO_EXECUTE;
    }

    if !p1e.flags().contains(PageTableFlags::PRESENT) {
        let data_frame = frame_allocator
            .allocate_frame()
            .ok_or("Không đủ RAM cấp phát trang dữ liệu/code cho tiến trình!")?;
        let dst =
            (physical_memory_offset + data_frame.start_address().as_u64()).as_mut_ptr::<u8>();
        core::ptr::write_bytes(dst, 0, 4096);
        p1e.set_frame(data_frame, leaf_flags);
        Ok(data_frame)
    } else {
        let existing_frame = PhysFrame::containing_address(p1e.addr());
        let mut merged = p1e.flags() | (leaf_flags & PageTableFlags::WRITABLE);
        if executable {
            merged.remove(PageTableFlags::NO_EXECUTE);
        }
        p1e.set_flags(merged);
        Ok(existing_frame)
    }
}

/// Thu hồi toàn bộ khung trang dữ liệu (`USER_OWNED_FRAME`), các bảng `PT`/`PD`/`PDPT` dưới `PML4[0]`
/// và chính khung `pml4_frame` của một tiến trình cô lập. Trả về tổng số frame 4 KiB đã giải phóng.
pub unsafe fn destroy_isolated_process_pml4(
    pml4_frame: PhysFrame<Size4KiB>,
    physical_memory_offset: VirtAddr,
    frame_allocator: &mut BitmapFrameAllocator,
) -> usize {
    let pml4_phys = pml4_frame.start_address().as_u64();
    let k_cr3 = kernel_cr3();
    if pml4_phys == 0 || pml4_phys == k_cr3 {
        return 0;
    }

    // Nếu CPU vẫn đang trỏ CR3 vào bảng trang sắp hủy, chuyển ngay về CR3 gốc của Kernel.
    let (active_frame, _) = Cr3::read();
    if active_frame == pml4_frame && k_cr3 != 0 {
        crate::context::write_cr3(k_cr3);
    }

    let mut freed = 0usize;
    let pml4 =
        &mut *((physical_memory_offset + pml4_phys).as_mut_ptr::<PageTable>());

    let p4e = &mut pml4[0];
    if p4e.flags().contains(PageTableFlags::PRESENT) {
        let pdpt_phys = p4e.addr();
        let pdpt = &mut *((physical_memory_offset + pdpt_phys.as_u64()).as_mut_ptr::<PageTable>());
        for i3 in 0..512 {
            let p3e = &mut pdpt[i3];
            if p3e.flags().contains(PageTableFlags::PRESENT)
                && !p3e.flags().contains(PageTableFlags::HUGE_PAGE)
            {
                let pd_phys = p3e.addr();
                let pd =
                    &mut *((physical_memory_offset + pd_phys.as_u64()).as_mut_ptr::<PageTable>());
                for i2 in 0..512 {
                    let p2e = &mut pd[i2];
                    if p2e.flags().contains(PageTableFlags::PRESENT)
                        && !p2e.flags().contains(PageTableFlags::HUGE_PAGE)
                    {
                        let pt_phys = p2e.addr();
                        let pt = &mut *((physical_memory_offset + pt_phys.as_u64())
                            .as_mut_ptr::<PageTable>());
                        for i1 in 0..512 {
                            let p1e = &mut pt[i1];
                            if p1e.flags().contains(PageTableFlags::PRESENT) {
                                if p1e.flags().contains(USER_OWNED_FRAME) {
                                    frame_allocator.free(PhysFrame::containing_address(p1e.addr()));
                                    freed += 1;
                                }
                                p1e.set_unused();
                            }
                        }
                        p2e.set_unused();
                        frame_allocator.free(PhysFrame::containing_address(pt_phys));
                        freed += 1;
                    }
                }
                p3e.set_unused();
                frame_allocator.free(PhysFrame::containing_address(pd_phys));
                freed += 1;
            }
        }
        p4e.set_unused();
        frame_allocator.free(PhysFrame::containing_address(pdpt_phys));
        freed += 1;
    }

    pml4.zero();
    frame_allocator.free(pml4_frame);
    freed += 1;
    freed
}

/// Đọc và hiển thị thông tin Memory Map từ Bootloader ra cổng Serial COM1
pub fn print_memory_map(regions: &MemoryRegions) {
    serial_println!("========== [MEMORY MAP (bootloader_api)] ==========");
    let mut total_usable_bytes: u64 = 0;
    let mut total_reserved_bytes: u64 = 0;

    for (i, region) in regions.iter().enumerate() {
        let size = region.end - region.start;
        let kind_str = match region.kind {
            MemoryRegionKind::Usable => {
                total_usable_bytes += size;
                "Usable (RAM Khả Dụng)"
            }
            MemoryRegionKind::Bootloader => {
                total_reserved_bytes += size;
                "Reserved (Bootloader)"
            }
            _ => {
                total_reserved_bytes += size;
                "Reserved (System / ACPI / MMIO)"
            }
        };

        serial_println!(
            "  [{:02}] 0x{:010X} - 0x{:010X} | {:6} KiB | {}",
            i,
            region.start,
            region.end,
            size / 1024,
            kind_str
        );
    }

    serial_println!(
        "[MEM] Tổng Usable RAM: {} MiB | Reserved/System: {} MiB",
        total_usable_bytes / (1024 * 1024),
        total_reserved_bytes / (1024 * 1024)
    );
    serial_println!("====================================================");
}

/// Trả về con trỏ tới bảng phân trang cấp 4 (PML4) đang kích hoạt
/// 
/// # Safety
/// Caller phải đảm bảo rằng `physical_memory_offset` trỏ tới điểm ánh xạ toàn bộ bộ nhớ vật lý
pub unsafe fn active_level_4_table(physical_memory_offset: VirtAddr) -> &'static mut PageTable {
    let (level_4_table_frame, _) = Cr3::read();
    let phys = level_4_table_frame.start_address();
    let virt = physical_memory_offset + phys.as_u64();
    let page_table_ptr: *mut PageTable = virt.as_mut_ptr();
    &mut *page_table_ptr
}

/// Khởi tạo OffsetPageTable dựa trên PML4 hiện tại và physical memory offset
///
/// # Safety
/// Hàm này yêu cầu physical memory offset hợp lệ và ánh xạ toàn bộ physical memory
pub unsafe fn init_offset_page_table(physical_memory_offset: VirtAddr) -> OffsetPageTable<'static> {
    let level_4_table = active_level_4_table(physical_memory_offset);
    OffsetPageTable::new(level_4_table, physical_memory_offset)
}

/// Đảm bảo tất cả các bảng trang cha (PML4, PDPT, PD) dẫn tới `page` đều có cờ USER_ACCESSIBLE
/// 
/// # Safety
/// Caller phải đảm bảo physical_memory_offset hợp lệ và các bảng trang cha đã tồn tại
pub unsafe fn ensure_user_accessible_hierarchy(
    physical_memory_offset: VirtAddr,
    page: Page<Size4KiB>,
) {
    let l4_table = active_level_4_table(physical_memory_offset);
    let p4_entry = &mut l4_table[page.p4_index()];
    p4_entry.set_flags(p4_entry.flags() | PageTableFlags::USER_ACCESSIBLE);

    if !p4_entry.is_unused() {
        let p3_phys = p4_entry.addr();
        let p3_table: &mut PageTable = &mut *((physical_memory_offset + p3_phys.as_u64()).as_mut_ptr());
        let p3_entry = &mut p3_table[page.p3_index()];
        p3_entry.set_flags(p3_entry.flags() | PageTableFlags::USER_ACCESSIBLE);

        if !p3_entry.is_unused() {
            let p2_phys = p3_entry.addr();
            let p2_table: &mut PageTable = &mut *((physical_memory_offset + p2_phys.as_u64()).as_mut_ptr());
            let p2_entry = &mut p2_table[page.p2_index()];
            p2_entry.set_flags(p2_entry.flags() | PageTableFlags::USER_ACCESSIBLE);
        }
    }
}

/// Ánh xạ vùng nhớ Higher-Half Kernel:
/// Ánh xạ từ địa chỉ ảo `virt_start` sang địa chỉ vật lý `phys_start` với kích thước `size_bytes`.
///
/// Mặc định ánh xạ: 0xFFFFFFFF80000000 -> 0x00000000
pub fn map_higher_half<M, A>(
    mapper: &mut M,
    frame_allocator: &mut A,
    virt_start: VirtAddr,
    phys_start: PhysAddr,
    size_bytes: u64,
) -> Result<(), &'static str>
where
    M: Mapper<Size4KiB>,
    A: FrameAllocator<Size4KiB>,
{
    let start_page: Page<Size4KiB> = Page::containing_address(virt_start);
    let end_page: Page<Size4KiB> = Page::containing_address(virt_start + size_bytes - 1u64);
    let page_range = Page::range_inclusive(start_page, end_page);

    let mut current_phys = phys_start;
    let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;

    for page in page_range {
        let frame = PhysFrame::<Size4KiB>::containing_address(current_phys);
        unsafe {
            match mapper.map_to(page, frame, flags, frame_allocator) {
                Ok(flush) => flush.ignore(),
                Err(x86_64::structures::paging::mapper::MapToError::PageAlreadyMapped(_)) => {
                    // Nếu đã được ánh xạ trước đó, bỏ qua
                }
                Err(_) => return Err("Lỗi khi map page trong bảng phân trang 4 cấp!"),
            }
        }
        current_phys += 4096u64;
    }

    Ok(())
}

/// Hàm khởi tạo toàn bộ hệ thống bộ nhớ ảo & quản lý khung trang vật lý
pub fn init(
    regions: &MemoryRegions,
    physical_memory_offset: Option<u64>,
) -> OffsetPageTable<'static> {
    // 1. Đọc và in Memory Map
    print_memory_map(regions);

    // 2. Khởi tạo Bitmap Physical Frame Allocator
    {
        let mut allocator = FRAME_ALLOCATOR.lock();
        allocator.init_from_memory_regions(regions);
        let (usable, _alloc, free) = allocator.stats();
        serial_println!(
            "[MEM] Physical Frame Allocator (Bitmap) san sang: Usable = {} frames ({} KiB), Free = {} frames",
            usable,
            usable * 4,
            free
        );
    }

    // 3. Khởi tạo bảng phân trang 4 cấp (OffsetPageTable)
    let phys_offset = physical_memory_offset
        .expect("Bootloader phải bật mapping physical memory!");
    PHYS_MEMORY_OFFSET_ATOMIC.store(phys_offset, Ordering::Relaxed);
    KERNEL_CR3.store(active_kernel_cr3(), Ordering::Relaxed);
    let phys_virt = VirtAddr::new(phys_offset);

    let mut mapper = unsafe { init_offset_page_table(phys_virt) };
    serial_println!(
        "[MEM] Bảng phân trang 4 cấp (PML4, PDPT, PD, PT) đã được thiết lập tại PhysMemOffset: 0x{:016X}",
        phys_offset
    );

    // 4. Ánh xạ Higher-Half Kernel: HIGHER_HALF_BASE -> 0x00000000 (1 GiB, đủ chứa kernel image + stack + GDT/IDT)
    let higher_half_virt = VirtAddr::new(HIGHER_HALF_BASE);
    let phys_base = PhysAddr::new(0x0);
    let map_size = HIGHER_HALF_MAP_SIZE; // 1 GiB

    {
        let mut allocator = FRAME_ALLOCATOR.lock();
        match map_higher_half(&mut mapper, &mut *allocator, higher_half_virt, phys_base, map_size) {
            Ok(_) => {
                serial_println!(
                    "[MEM] Ánh xạ Higher-Half thành công: Virt 0x{:016X} -> Phys 0x{:016X} ({} MiB)",
                    HIGHER_HALF_BASE,
                    0x0,
                    map_size / (1024 * 1024)
                );
            }
            Err(e) => {
                serial_println!("[MEM LỖI] Ánh xạ Higher-Half thất bại: {}", e);
            }
        }
    }

    // 5. Cap phat 2 trang cho kernel stack (trang chua RSP + trang duoi de stack tang xuong)
    //    Map tai HIGHER_HALF_BASE + 0xFF0000 (duoi) va HIGHER_HALF_BASE + 0x1000000 (tren).
    //    RSP bat dau tai tren cung cua trang tren (0x100001000000).
    let stack_page_top = Page::<Size4KiB>::containing_address(VirtAddr::new(HIGHER_HALF_BASE + 0x1000000));
    // Trang duoi phai lien ke truc tiep voi trang tren: 0x1000000 - 0x1000 = 0xFFF000 (KHONG phai 0xFF0000).
    let stack_page_bottom = Page::<Size4KiB>::containing_address(VirtAddr::new(HIGHER_HALF_BASE + 0xFFF000));
    {
        let mut allocator = FRAME_ALLOCATOR.lock();
        for page in [stack_page_bottom, stack_page_top] {
            if let Some(frame) = allocator.allocate_frame() {
                let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
                unsafe {
                    let _ = mapper.map_to(page, frame, flags, &mut *allocator);
                }
                serial_println!(
                    "[MEM] Kernel stack page duoc map: Virt 0x{:016X} -> Phys {:?}",
                    page.start_address(),
                    frame.start_address()
                );
            } else {
                serial_println!("[MEM LỖI] Không thể cấp phát frame cho kernel stack!");
            }
        }
    }

    // 6. Cap phat 2 trang cho Double Fault IST stack (tuong tu)
    let df_stack_page_top = Page::<Size4KiB>::containing_address(VirtAddr::new(HIGHER_HALF_BASE + 0x300000));
    let df_stack_page_bottom = Page::<Size4KiB>::containing_address(VirtAddr::new(HIGHER_HALF_BASE + 0x2FF000));
    {
        let mut allocator = FRAME_ALLOCATOR.lock();
        for page in [df_stack_page_bottom, df_stack_page_top] {
            if let Some(frame) = allocator.allocate_frame() {
                let flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
                unsafe {
                    let _ = mapper.map_to(page, frame, flags, &mut *allocator);
                }
                serial_println!(
                    "[MEM] Double Fault IST stack page duoc map: Virt 0x{:016X} -> Phys {:?}",
                    page.start_address(),
                    frame.start_address()
                );
            } else {
                serial_println!("[MEM LỖI] Không thể cấp phát frame cho Double Fault IST stack!");
            }
        }
    }

    mapper
}

// ==== Write-Combining (PAT) cho Framebuffer VRAM ====
// Gán kiểu bộ nhớ Write-Combining cho vùng framebuffer qua MSR IA32_PAT (0x277):
// CPU ghi ghép (write-combine) các lần viết liên tiếp vào VRAM thay vì đọc-để-đối-phối
// (read-for-ownership) -> loại lằn quét từ trên xuống dưới ("kéo rèm") khi khởi động
// và vẽ màn hình trên phần cứng thật (NVIDIA RTX + 4K, v.v.).

/// MSR IA32_PAT: chứa 8 khe 8 bit (PA0..PA7), mỗi khe chọn một loại bộ nhớ.
const IA32_PAT_MSR: u32 = 0x277;

/// Mã loại bộ nhớ (giống MTRR) nằm ở bits 2:0 của mỗi khe PAT.
const PAT_MEM_UC: u8 = 0x00; // Uncacheable
const PAT_MEM_WC: u8 = 0x01; // Write Combining (mục tiêu cho framebuffer)
const PAT_MEM_WT: u8 = 0x04; // Write Through (giá trị mặc định của PA1 sau reset)

/// Kiểm tra CPU có hỗ trợ Page Attribute Table (PAT) hay không (CPUID leaf 1, EDX bit 16).
fn cpuid_pat_available() -> bool {
    let regs = unsafe { core::arch::x86_64::__cpuid(1) };
    (regs.edx >> 16) & 1 == 1
}

/// Trả về giá trị 8 bit của khe PAT thứ `index` (0..=7) trong IA32_PAT.
#[inline]
fn pat_entry(pat: u64, index: usize) -> u8 {
    (pat >> (index * 8)) as u8
}


/// Đặt vùng framebuffer `[virt_start, virt_start + size_bytes)` sang kiểu bộ nhớ
/// Write-Combining qua IA32_PAT (MSR 0x277):
///   - Ưu tiên khe PA1 (index = 1 = PAT=0, PCD=0, PWT=1). PA1 mặc định sau reset là WT (0x04)
///     -> ghi WC (0x01). Mỗi entry trang ánh xạ vùng thì bật WRITE_THROUGH (bit 3), xóa
///     NO_CACHE (bit 4), đảm bảo bit PAT = 0 (index 1).
///   - Nếu PA1 đã được firmware dùng cho mục đích khác, dự phòng khe PA5 (index = 5 =
///     PAT=1, PCD=0, PWT=1). Mỗi entry trang thì bật WRITE_THROUGH, xóa NO_CACHE, set bit PAT.
///     Bit PAT = bit 7 của PTE (4 KiB), bit 12 của PDE (2 MiB).
/// Sau khi sửa xong bảng trang -> `tlb::flush_all()`.
///
/// Thực hiện đọc/ghi MSR và duyệt sửa bảng trang trong `without_interrupts` để tránh ngắt
/// xen vào giữa lúc đổi kiểu bộ nhớ.
///
/// Trả về true nếu đã áp dụng ít nhất một entry, false nếu bỏ qua (CPU không hỗ trợ PAT
/// hoặc cả hai khe PAT PA1/PA5 đều đã được dùng).
///
/// # Safety
/// `physical_memory_offset` phải là offset ánh xạ toàn bộ bộ nhớ vật lý và vùng đã được
/// ánh xạ trong bảng trang hiện tại.
pub unsafe fn set_framebuffer_write_combining(
    physical_memory_offset: VirtAddr,
    virt_start: VirtAddr,
    size_bytes: usize,
) -> bool {
    if size_bytes == 0 {
        return true;
    }
    if !cpuid_pat_available() {
        crate::log_warn!(
            "[DISPLAY] CPU không hỗ trợ PAT (Page Attribute Table), bỏ qua Write-Combining cho framebuffer"
        );
        return false;
    }

    let (slot, count_4k, count_2m, applied) = match x86_64::instructions::interrupts::without_interrupts(
        || -> Result<(usize, u64, u64, bool), &'static str> {
            let msr = Msr::new(IA32_PAT_MSR);
            let pat = msr.read();

            // Chọn khe PAT: ưu tiên PA1, dự phòng PA5.
            let pa1 = pat_entry(pat, 1);
            let (slot, entry_pat_bit): (usize, bool) = if pa1 == PAT_MEM_WT {
                // PA1 đang WT -> đổi sang WC, entry dùng PAT=0 (index 1).
                (1, false)
            } else if pa1 == PAT_MEM_WC {
                // PA1 đã WC, không cần ghi MSR.
                (1, false)
            } else {
                // PA1 đã được dùng cho mục đích khác -> dự phòng PA5 (index 5, entry cần PAT=1).
                let pa5 = pat_entry(pat, 5);
                if pa5 != PAT_MEM_UC && pa5 != PAT_MEM_WT && pa5 != PAT_MEM_WC {
                    return Err("Khe PAT PA1 và PA5 đã được dùng");
                }
                (5, true)
            };

            // Cập nhật giá trị khe PAT MSR nếu cần (giữ nguyên các khe khác).
            if slot == 1 && pa1 == PAT_MEM_WT {
                let mut m = Msr::new(IA32_PAT_MSR);
                let p = m.read();
                m.write((p & !(0xFFu64 << 8)) | ((PAT_MEM_WC as u64) << 8));
            } else if slot == 5 {
                let pa5 = pat_entry(pat, 5);
                if pa5 != PAT_MEM_WC {
                    let mut m = Msr::new(IA32_PAT_MSR);
                    let p = m.read();
                    m.write(
                        (p & !(0xFFu64 << (5 * 8))) | ((PAT_MEM_WC as u64) << (5 * 8)),
                    );
                }
            }

            // Duyệt bảng trang và設 lập cờ PAT trên mọi entry ánh xạ vùng.
            let (pml4_frame, _) = Cr3::read();
            let pml4 = &mut *((physical_memory_offset + pml4_frame.start_address().as_u64())
                .as_mut_ptr::<PageTable>());

            let mut addr = virt_start.as_u64();
            let end = addr.checked_add(size_bytes as u64).ok_or("phạm vi framebuffer tràn")?;
            let mut count_4k: u64 = 0;
            let mut count_2m: u64 = 0;
            let mut applied = false;

            while addr < end {
                let vaddr = VirtAddr::new(addr);

                let p4e = &mut pml4[vaddr.p4_index()];
                if !p4e.flags().contains(PageTableFlags::PRESENT) {
                    addr += Size4KiB::SIZE;
                    continue;
                }
                let pdpt = &mut *((physical_memory_offset + p4e.addr().as_u64())
                    .as_mut_ptr::<PageTable>());
                let p3e = &mut pdpt[vaddr.p3_index()];
                if !p3e.flags().contains(PageTableFlags::PRESENT) {
                    addr += Size4KiB::SIZE;
                    continue;
                }
                if p3e.flags().contains(PageTableFlags::HUGE_PAGE) {
                    // Trang 1 GiB (không dùng cho framebuffer) — nhảy sang trang 1 GiB tiếp theo.
                    addr = (addr + (1u64 << 30)) & !((1u64 << 30) - 1);
                    continue;
                }
                let pd = &mut *((physical_memory_offset + p3e.addr().as_u64())
                    .as_mut_ptr::<PageTable>());
                let p2e = &mut pd[vaddr.p2_index()];
                let p2_flags = p2e.flags();
                if !p2_flags.contains(PageTableFlags::PRESENT) {
                    addr += Size4KiB::SIZE;
                    continue;
                }
                if p2_flags.contains(PageTableFlags::HUGE_PAGE) {
                    // Trang 2 MiB: cờ PAT là bit 12 của PDE.
                    let p2_addr = p2e.addr().as_u64();
                    let mut bits = p2_flags.bits();
                    // WRITE_THROUGH = bit 3, NO_CACHE = bit 4, PAT = bit 12 (PDE).
                    bits = (bits & !(1 << 4)) | (1 << 3); // xóa NO_CACHE, bật WRITE_THROUGH
                    if entry_pat_bit {
                        bits |= 1 << 12;
                    } else {
                        bits &= !(1 << 12);
                    }
                    p2e.set_addr(
                        PhysAddr::new(p2_addr),
                        PageTableFlags::from_bits_truncate(bits),
                    );
                    count_2m += 1;
                    applied = true;
                    addr = (addr + Size2MiB::SIZE) & !(Size2MiB::SIZE - 1);
                    continue;
                }
                let pt = &mut *((physical_memory_offset + p2e.addr().as_u64())
                    .as_mut_ptr::<PageTable>());
                let p1e = &mut pt[vaddr.p1_index()];
                if !p1e.flags().contains(PageTableFlags::PRESENT) {
                    addr += Size4KiB::SIZE;
                    continue;
                }
                // Trang 4 KiB: cờ PAT là bit 7 của PTE.
                let p1_addr = p1e.addr().as_u64();
                let mut bits = p1e.flags().bits();
                bits = (bits & !(1 << 4)) | (1 << 3); // xóa NO_CACHE, bật WRITE_THROUGH
                if entry_pat_bit {
                    bits |= 1 << 7;
                } else {
                    bits &= !(1 << 7);
                }
                p1e.set_addr(
                    PhysAddr::new(p1_addr),
                    PageTableFlags::from_bits_truncate(bits),
                );
                count_4k += 1;
                applied = true;
                addr += Size4KiB::SIZE;
            }

            Ok((slot, count_4k, count_2m, applied))
        }
    ) {
        Ok(v) => v,
        Err(e) => {
            crate::log_warn!(
                "[DISPLAY] Không thể bật Write-Combining cho framebuffer: {}",
                e
            );
            return false;
        }
    };

    tlb::flush_all();
    if applied {
        crate::log_info!(
            "[DISPLAY] Framebuffer VRAM bật Write-Combining (PAT khe PA{}, 4K={} 2M={}, {} bytes)",
            slot,
            count_4k,
            count_2m,
            size_bytes
        );
    }
    applied
}
