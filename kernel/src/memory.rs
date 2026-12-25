use bootloader_api::info::{MemoryRegionKind, MemoryRegions};
use spin::Mutex;
use x86_64::registers::control::Cr3;
use x86_64::structures::paging::{
    FrameAllocator, FrameDeallocator, Mapper, OffsetPageTable, Page, PageTable, PageTableFlags,
    PhysFrame, Size4KiB,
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
        // Đặt toàn bộ bitmap là đã dùng/không khả dụng
        self.bitmap = [u64::MAX; BITMAP_WORDS];
        self.total_usable_frames = 0;
        self.allocated_frames = 0;
        self.next_frame_index = 0;

        for region in regions.iter() {
            if region.kind == MemoryRegionKind::Usable {
                let start_frame = (region.start / 4096) as usize;
                let end_frame = (region.end / 4096) as usize;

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
                    ensure_user_accessible_hierarchy(phys_virt, page);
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
                    ensure_user_accessible_hierarchy(phys_virt, page);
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
