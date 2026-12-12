use core::cell::UnsafeCell;
use spin::Lazy;
use x86_64::registers::segmentation::{Segment, CS, DS, ES, FS, GS, SS};
use x86_64::structures::gdt::{Descriptor, GlobalDescriptorTable, SegmentSelector};
use x86_64::structures::tss::TaskStateSegment;
use x86_64::VirtAddr;

use crate::serial_println;
use crate::memory::HIGHER_HALF_BASE;

pub const DOUBLE_FAULT_IST_INDEX: u16 = 0;

#[repr(align(16))]
struct KernelStack(UnsafeCell<[u8; 16 * 1024]>);
unsafe impl Sync for KernelStack {}

/// Wrapper an toàn cho TSS với UnsafeCell
struct TssWrapper(UnsafeCell<TaskStateSegment>);
unsafe impl Sync for TssWrapper {}

static TSS: TssWrapper = TssWrapper(UnsafeCell::new(TaskStateSegment::new()));

pub struct Selectors {
    pub kernel_code: SegmentSelector,
    pub kernel_data: SegmentSelector,
    pub user_data: SegmentSelector,
    pub user_code: SegmentSelector,
    pub user_code_32: SegmentSelector,
    pub tss: SegmentSelector,
}

pub static GDT: Lazy<(GlobalDescriptorTable, Selectors)> = Lazy::new(|| {
    let mut gdt = GlobalDescriptorTable::new();

    // 1. Kernel Code 64-bit (Ring 0) - Index 1 (Offset 0x08)
    let kernel_code = gdt.append(Descriptor::kernel_code_segment());
    // 2. Kernel Data (Ring 0) - Index 2 (Offset 0x10)
    let kernel_data = gdt.append(Descriptor::kernel_data_segment());
    // 3. User Data (Ring 3) - Index 3 (Offset 0x18). Cần đứng trước User Code cho SYSRET trong x86_64
    let user_data = gdt.append(Descriptor::user_data_segment());
    // 4. User Code 64-bit (Ring 3) - Index 4 (Offset 0x20)
    let user_code = gdt.append(Descriptor::user_code_segment());
    // 5. User Code 32-bit Compatibility Mode (Ring 3) - Index 5 (Offset 0x28, L=0, D/B=1, DPL=3)
    let user_code_32 = gdt.append(Descriptor::UserSegment(
        x86_64::structures::gdt::DescriptorFlags::USER_CODE32.bits(),
    ));

    // Cấu hình TSS: Cung cấp RSP0 khi có ngắt hoặc chuyển từ Ring 3 về Ring 0
    // Stack kernel được đặt ở đỉnh vùng đã map trong memory::init():
    // hai trang liền kề HIGHER_HALF_BASE + 0xFFF000 (dưới) và HIGHER_HALF_BASE + 0x1000000 (trên).
    // Stack top = end of top page - 16 (căn lề 16 byte).
    let stack_top = VirtAddr::new(HIGHER_HALF_BASE + 0x1001000) - 16;
    let df_stack_top = VirtAddr::new(HIGHER_HALF_BASE + 0x301000) - 16;

    let tss_ref = unsafe {
        let tss_ptr = TSS.0.get();
        (*tss_ptr).privilege_stack_table[0] = stack_top;
        (*tss_ptr).interrupt_stack_table[DOUBLE_FAULT_IST_INDEX as usize] = df_stack_top;

        &*tss_ptr
    };

    // 6. TSS Segment - Index 6 & 7 (Offset 0x30, dài 16 bytes trong x86_64)
    let tss = gdt.append(Descriptor::tss_segment(tss_ref));

    (
        gdt,
        Selectors {
            kernel_code,
            kernel_data,
            user_data,
            user_code,
            user_code_32,
            tss,
        },
    )
});

/// Khởi tạo và nạp bảng GDT cùng TSS mới
pub fn init() {
    GDT.0.load();

    unsafe {
        // Nạp lại các thanh ghi đoạn với quyền Ring 0
        CS::set_reg(GDT.1.kernel_code);
        DS::set_reg(GDT.1.kernel_data);
        ES::set_reg(GDT.1.kernel_data);
        FS::set_reg(GDT.1.kernel_data);
        GS::set_reg(GDT.1.kernel_data);
        SS::set_reg(GDT.1.kernel_data);

        // Nạp Task Register (TSS)
        x86_64::instructions::tables::load_tss(GDT.1.tss);
    }

    serial_println!(
        "[GDT] Đã khởi tạo GDT & TSS: KCode=0x{:X}, KData=0x{:X}, UData=0x{:X}, UCode=0x{:X}, UCode32=0x{:X}, TSS=0x{:X}",
        GDT.1.kernel_code.0,
        GDT.1.kernel_data.0,
        GDT.1.user_data.0,
        GDT.1.user_code.0,
        GDT.1.user_code_32.0,
        GDT.1.tss.0
    );
}

/// Cập nhật RSP0 trong TSS khi chuyển đổi tiến trình
pub fn set_kernel_stack(stack_top: VirtAddr) {
    unsafe {
        let tss_ptr = TSS.0.get();
        (*tss_ptr).privilege_stack_table[0] = stack_top;
    }
}
