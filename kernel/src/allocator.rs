//! Global allocator đơn giản (bump allocator) cho kernel.
//! Không giải phóng (leak by design) — đủ dùng cho hệ điều hành đơn giản
//! mà AHCI cần cấp phát command table, PRDT, DMA buffer một lần và giữ nguyên.

use alloc::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::ptr;
use core::sync::atomic::{AtomicUsize, Ordering};

/// Kích thước heap (16 MiB) — đủ chứa đối tượng fontdue (JetBrains Mono decode
/// toàn bộ TTF lên heap khi bật font động) mà không gây OOM.
const HEAP_SIZE: usize = 16 * 1024 * 1024;

/// Đệm heap căn lề 4 KiB, nằm trong vùng higher-half đã ánh xạ (0x10000000000 -> 0x0).
/// Vì kernel ánh xạ 1:1 (virt = phys + HIGHER_HALF_BASE), ta có thể đổi qua phys
/// bằng cách trừ HIGHER_HALF_BASE khi cần DMA.
#[repr(align(4096))]
struct HeapBuffer(UnsafeCell<[u8; HEAP_SIZE]>);

// UnsafeCell không impl Sync, nhưng heap chỉ được truy cập qua GlobalAlloc
// (có atomic `next` để đồng bộ) nên an toàn để đánh dấu Sync, đặt HEAP_BUFFER
// vào .bss (ghi được) thay vì .rodata (chỉ đọc) — tránh #PF [P W] khi cấp phát.
unsafe impl Sync for HeapBuffer {}

static HEAP_BUFFER: HeapBuffer = HeapBuffer(UnsafeCell::new([0; HEAP_SIZE]));

/// Bump allocator: con trỏ `next` chỉ về phía trước, không quay lại.
pub struct BumpAllocator {
    next: AtomicUsize,
}

impl BumpAllocator {
    pub const fn new() -> Self {
        Self {
            next: AtomicUsize::new(0),
        }
    }

    /// Địa chỉ bắt đầu của heap (virtual address).
    fn heap_start() -> usize {
        HEAP_BUFFER.0.get() as *mut u8 as usize
    }

    /// Đổi virtual address của heap sang physical address (identity-mapped offset).
    pub fn virt_to_phys(virt: usize) -> u64 {
        (virt as u64).checked_sub(super::memory::HIGHER_HALF_BASE).expect("heap not in higher-half")
    }

    /// Đổi physical address sang virtual address của heap.
    pub fn phys_to_virt(phys: u64) -> usize {
        (phys as usize).wrapping_add(super::memory::HIGHER_HALF_BASE as usize)
    }
}

unsafe impl GlobalAlloc for BumpAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let size = layout.size();
        let align = layout.align();
        let mut next = self.next.load(Ordering::Relaxed);
        loop {
            // Căn lề `next` lên theo `align` (align là lũy thừa của 2)
            let aligned_next = (next.wrapping_add(align.wrapping_sub(1))) & !(align.wrapping_sub(1));
            let end = aligned_next.checked_add(size).unwrap_or(0);
            if end == 0 || end > HEAP_SIZE {
                return ptr::null_mut();
            }
            match self
                .next
                .compare_exchange_weak(next, end, Ordering::AcqRel, Ordering::Relaxed)
            {
                Ok(_) => return Self::heap_start().wrapping_add(aligned_next) as *mut u8,
                Err(cur) => next = cur, // khác luồng đã cập nhật `next` → nạp lại và thử lại
            }
        }
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {
        // Bump allocator không giải phóng (leak by design).
    }
}

#[global_allocator]
static ALLOCATOR: BumpAllocator = BumpAllocator::new();

/// Khởi tạo allocator (không cần làm gì, bump bắt đầu từ 0).
pub fn init() {}
