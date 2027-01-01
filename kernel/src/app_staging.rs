//! `AppStaging` — bộ đệm staging tổng quát cho việc nạp tệp ứng dụng (`.BIE`, ...)
//! từ VFS vào RAM kernel tạm thời trước khi sao chép vào không gian tiến trình
//! cô lập (`PML4[0]`).
//!
//! Tổng quát hóa `Win32Staging` (ADR-009, `kernel/src/win32/mod.rs`) mà **không**
//! sửa module `win32/` đang đóng băng (ADR-010 §6.2): VA base, chỉ mục PML4 và
//! số trang tối đa là tham số.
//!
//! Mỗi trang 4 KiB được ánh xạ rời rạc vào vùng VA của kernel; không yêu cầu
//! RAM vật lý liên tục và không cấp phát Kernel Heap. Trang chỉ dành cho kernel
//! (`PRESENT | WRITABLE | NO_EXECUTE`, không `USER_ACCESSIBLE`). Toàn bộ cây
//! phân trang dưới `PML4[pml4_index]` được tự quản lý và dọn sạch hoàn toàn khi
//! giải phóng → 0 rò rỉ frame trong mọi nhánh thành công hay lỗi.

use core::fmt;
use x86_64::instructions::tlb;
use x86_64::structures::paging::{
    FrameAllocator, FrameDeallocator, Page, PageTable, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::{PhysAddr, VirtAddr};

use crate::memory::{kernel_cr3, phys_memory_offset, FRAME_ALLOCATOR};

/// Bộ đệm staging nạp tệp ứng dụng: từng trang 4 KiB rời rạc được ánh xạ vào
/// vùng VA kernel với cờ `PRESENT | WRITABLE | NO_EXECUTE` (kernel-only).
pub struct AppStaging {
    va_base: VirtAddr,
    phys_off: VirtAddr,
    pml4_index: usize,
    pages_mapped: usize,
    released: bool,
}

impl AppStaging {
    /// Ánh xạ `pages_needed` trang 4 KiB liên tiếp từ `va_base` vào các khung
    /// vật lý rời râteaux dưới `PML4[pml4_index]` của bảng trang kernel hiện hành
    /// (dùng `kernel_cr3()`). Mỗi khung bảng trang mới (PDPT/PD/PT) được `zero()`
    /// trước khi gắn vào entry cha. Nếu bất kỳ `allocate_frame()` nào trả `None`
    /// giữa chừng, toàn bộ cây đã tạo được dọn sạch qua `cleanup_staging_tree()`
    /// rồi trả `Err(...)` — không rò rỉ frame, không để dở dang.
    pub fn map(
        va_base: u64,
        pml4_index: usize,
        pages_needed: usize,
    ) -> Result<Self, &'static str> {
        if pages_needed == 0 {
            return Err("Số trang staging phải lớn hơn 0!");
        }
        if va_base & 0xFFF != 0 {
            return Err("Địa chỉ VA staging phải căn 4 KiB!");
        }
        let p4_index_of_va = ((va_base >> 39) & 0x1FF) as usize;
        if p4_index_of_va != pml4_index {
            return Err("VA base không nằm trong PML4[pml4_index] được chỉ định!");
        }
        // Đảm bảo toàn bộ vùng staging (trang cuối cùng) vẫn thuộc cùng PML4[pml4_index].
        let last_va = va_base
            .checked_add((pages_needed as u64) * 4096 - 1)
            .ok_or("Tràn số địa chỉ VA staging!")?;
        if ((last_va >> 39) & 0x1FF) as usize != pml4_index {
            return Err("Vùng staging tràn ra ngoài PML4[pml4_index]!");
        }
        let phys_off = phys_memory_offset();
        let va_base = VirtAddr::new(va_base);
        let pml4_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(kernel_cr3()));
        let kv = |addr: u64| -> *mut PageTable {
            (phys_off.as_u64() + addr) as *mut PageTable
        };
        let pml4 = unsafe { &mut *kv(pml4_frame.start_address().as_u64()) };

        let p4e = &mut pml4[pml4_index];
        if p4e.flags().contains(PageTableFlags::PRESENT) {
            return Err("Vùng staging đã được ánh xạ");
        }

        let leaf_flags =
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
        let table_flags = PageTableFlags::PRESENT | PageTableFlags::WRITABLE;
        let mut allocator = FRAME_ALLOCATOR.lock();
        let err_nomem = "Không đủ RAM trống để nạp tệp ứng dụng!";

        for i in 0..pages_needed {
            let vaddr = VirtAddr::new(va_base.as_u64() + (i as u64) * 4096);
            let page = Page::<Size4KiB>::containing_address(vaddr);
            let p3_idx = usize::from(page.p3_index());
            let p2_idx = usize::from(page.p2_index());
            let p1_idx = usize::from(page.p1_index());

            let pdpt_frame = if p4e.flags().contains(PageTableFlags::PRESENT) {
                PhysFrame::containing_address(p4e.addr())
            } else {
                let f = match allocator.allocate_frame() {
                    Some(f) => f,
                    None => {
                        cleanup_staging_tree(pml4, pml4_index, &kv, &mut *allocator);
                        drop(allocator);
                        tlb::flush_all();
                        return Err(err_nomem);
                    }
                };
                unsafe { &mut *kv(f.start_address().as_u64()) }.zero();
                p4e.set_frame(f, table_flags);
                f
            };
            let pdpt = unsafe { &mut *kv(pdpt_frame.start_address().as_u64()) };

            let p3e = &mut pdpt[p3_idx];
            let pd_frame = if p3e.flags().contains(PageTableFlags::PRESENT) {
                PhysFrame::containing_address(p3e.addr())
            } else {
                let f = match allocator.allocate_frame() {
                    Some(f) => f,
                    None => {
                        cleanup_staging_tree(pml4, pml4_index, &kv, &mut *allocator);
                        drop(allocator);
                        tlb::flush_all();
                        return Err(err_nomem);
                    }
                };
                unsafe { &mut *kv(f.start_address().as_u64()) }.zero();
                p3e.set_frame(f, table_flags);
                f
            };
            let pd = unsafe { &mut *kv(pd_frame.start_address().as_u64()) };

            let p2e = &mut pd[p2_idx];
            let pt_frame = if p2e.flags().contains(PageTableFlags::PRESENT) {
                PhysFrame::containing_address(p2e.addr())
            } else {
                let f = match allocator.allocate_frame() {
                    Some(f) => f,
                    None => {
                        cleanup_staging_tree(pml4, pml4_index, &kv, &mut *allocator);
                        drop(allocator);
                        tlb::flush_all();
                        return Err(err_nomem);
                    }
                };
                unsafe { &mut *kv(f.start_address().as_u64()) }.zero();
                p2e.set_frame(f, table_flags);
                f
            };
            let pt = unsafe { &mut *kv(pt_frame.start_address().as_u64()) };

            let p1e = &mut pt[p1_idx];
            if p1e.flags().contains(PageTableFlags::PRESENT) {
                cleanup_staging_tree(pml4, pml4_index, &kv, &mut *allocator);
                drop(allocator);
                tlb::flush_all();
                return Err("Vùng staging đã được ánh xạ");
            }
            let data_frame = match allocator.allocate_frame() {
                Some(f) => f,
                None => {
                    cleanup_staging_tree(pml4, pml4_index, &kv, &mut *allocator);
                    drop(allocator);
                    tlb::flush_all();
                    return Err(err_nomem);
                }
            };
            p1e.set_frame(data_frame, leaf_flags);
        }

        drop(allocator);
        tlb::flush_all();

        Ok(Self {
            va_base,
            phys_off,
            pml4_index,
            pages_mapped: pages_needed,
            released: false,
        })
    }

    /// Trả về slice mutable phủ toàn bộ `file_len` byte đầu của vùng staging.
    /// Kiểm tra `!self.released` và `file_len <= self.pages_mapped * 4096`.
    pub fn as_mut_slice(&mut self, file_len: usize) -> Result<&mut [u8], &'static str> {
        if self.released {
            return Err("Vùng staging đã được giải phóng!");
        }
        if file_len > self.pages_mapped * 4096 {
            return Err("file_len vượt quá số trang staging đã ánh xạ!");
        }
        Ok(unsafe { core::slice::from_raw_parts_mut(self.va_base.as_mut_ptr(), file_len) })
    }

    /// Giải phóng toàn bộ tài nguyên staging: duyệt cây phân trang dưới
    /// `PML4[pml4_index]`, trả mọi khung vật lý (lá + PT + PD + PDPT) về
    /// `FRAME_ALLOCATOR`, xóa các entry, đặt entry PML4 thành unused, rồi
    /// `tlb::flush_all()`. Có thể gọi nhiều lần (lần thứ hai no-op nhờ cờ
    /// `released`).
    pub fn release(&mut self) {
        if self.released {
            return;
        }
        let phys_off = self.phys_off;
        let pml4_frame = PhysFrame::<Size4KiB>::containing_address(PhysAddr::new(kernel_cr3()));
        let kv = |addr: u64| -> *mut PageTable {
            (phys_off.as_u64() + addr) as *mut PageTable
        };
        let pml4 = unsafe { &mut *kv(pml4_frame.start_address().as_u64()) };
        let mut allocator = FRAME_ALLOCATOR.lock();
        cleanup_staging_tree(pml4, self.pml4_index, &kv, &mut *allocator);
        self.released = true;
        drop(allocator);
        tlb::flush_all();
    }
}

impl Drop for AppStaging {
    fn drop(&mut self) {
        self.release();
    }
}

/// Dọn sạch toàn bộ cây phân trang dưới `PML4[pml4_index]`: trả mọi khung dữ
/// liệu (`p1e`), toàn bộ bảng `PT` (`p2e`), bảng `PD` (`p3e`), bảng `PDPT`
/// (`p4e`) về `FRAME_ALLOCATOR`, xóa các entry, đặt entry PML4 thành unused.
fn cleanup_staging_tree<A: FrameAllocator<Size4KiB> + FrameDeallocator<Size4KiB>>(
    pml4: &mut PageTable,
    pml4_index: usize,
    kv: &impl Fn(u64) -> *mut PageTable,
    allocator: &mut A,
) {
    let p4e = &mut pml4[pml4_index];
    if !p4e.flags().contains(PageTableFlags::PRESENT) {
        return;
    }
    let pdpt_frame = p4e.addr();
    let pdpt = unsafe { &mut *kv(pdpt_frame.as_u64()) };
    for p3_idx in 0..512 {
        let p3e = &mut pdpt[p3_idx];
        if !p3e.flags().contains(PageTableFlags::PRESENT) {
            continue;
        }
        let pd_frame = p3e.addr();
        let pd = unsafe { &mut *kv(pd_frame.as_u64()) };
        for p2_idx in 0..512 {
            let p2e = &mut pd[p2_idx];
            if !p2e.flags().contains(PageTableFlags::PRESENT) {
                continue;
            }
            let pt_frame = p2e.addr();
            let pt = unsafe { &mut *kv(pt_frame.as_u64()) };
            for p1_idx in 0..512 {
                let p1e = &mut pt[p1_idx];
                if p1e.flags().contains(PageTableFlags::PRESENT) {
                    unsafe {
                        allocator.deallocate_frame(PhysFrame::containing_address(p1e.addr()));
                    }
                    p1e.set_unused();
                }
            }
            p2e.set_unused();
            unsafe {
                allocator.deallocate_frame(PhysFrame::containing_address(pt_frame));
            }
        }
        p3e.set_unused();
        unsafe {
            allocator.deallocate_frame(PhysFrame::containing_address(pd_frame));
        }
    }
    p4e.set_unused();
    unsafe {
        allocator.deallocate_frame(PhysFrame::containing_address(pdpt_frame));
    }
}

impl fmt::Debug for AppStaging {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AppStaging")
            .field("va_base", &self.va_base)
            .field("pml4_index", &self.pml4_index)
            .field("released", &self.released)
            .finish()
    }
}
