use x86_64::structures::paging::{
    FrameAllocator, Mapper, OffsetPageTable, Page, PageTable, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::VirtAddr;

use crate::memory::{
    ensure_user_accessible_hierarchy, ensure_user_page_in_pml4, FRAME_ALLOCATOR,
};
use crate::serial_println;

pub use crate::pe_format::*;

/// Kết quả sau khi nạp thành công một tệp thực thi `PE32` (32-bit) hoặc `PE32+` (64-bit)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeLoadedImage {
    pub arch: PeArch,
    pub entry_point: VirtAddr,
    pub image_base: u64,
    pub preferred_image_base: u64,
    pub size_of_image: u64,
    pub section_count: usize,
    pub relocations_applied: usize,
    pub imports_resolved: usize,
    pub subsystem: u16,
}

impl From<PeMappedSummary> for PeLoadedImage {
    fn from(s: PeMappedSummary) -> Self {
        Self {
            arch: s.arch,
            entry_point: VirtAddr::new(s.entry_point),
            image_base: s.image_base,
            preferred_image_base: s.preferred_image_base,
            size_of_image: s.size_of_image,
            section_count: s.section_count,
            relocations_applied: s.relocations_applied,
            imports_resolved: s.imports_resolved,
            subsystem: s.subsystem,
        }
    }
}

/// Bộ điều hợp `PeAddressSpace` ghi trực tiếp vào bảng phân trang `PML4[0]` cô lập của tiến trình.
pub struct IsolatedPml4AddressSpace {
    pub pml4_frame: PhysFrame<Size4KiB>,
    pub phys_mem_offset: VirtAddr,
}

impl IsolatedPml4AddressSpace {
    pub const fn new(pml4_frame: PhysFrame<Size4KiB>, phys_mem_offset: VirtAddr) -> Self {
        Self {
            pml4_frame,
            phys_mem_offset,
        }
    }

    /// Dịch địa chỉ đầu trang 4 KiB trong `PML4[0]` của tiến trình sang `PhysFrame`.
    fn translate_user_page(&self, page_base_virt: u64) -> Option<PhysFrame<Size4KiB>> {
        let vaddr = VirtAddr::try_new(page_base_virt).ok()?;
        if u16::from(vaddr.p4_index()) != 0 {
            return None;
        }
        unsafe {
            let pml4 = &*((self.phys_mem_offset + self.pml4_frame.start_address().as_u64())
                .as_ptr::<PageTable>());
            let p4e = &pml4[usize::from(vaddr.p4_index())];
            if !p4e.flags().contains(PageTableFlags::PRESENT) {
                return None;
            }
            let pdpt = &*((self.phys_mem_offset + p4e.addr().as_u64()).as_ptr::<PageTable>());
            let p3e = &pdpt[usize::from(vaddr.p3_index())];
            if !p3e.flags().contains(PageTableFlags::PRESENT)
                || p3e.flags().contains(PageTableFlags::HUGE_PAGE)
            {
                return None;
            }
            let pd = &*((self.phys_mem_offset + p3e.addr().as_u64()).as_ptr::<PageTable>());
            let p2e = &pd[usize::from(vaddr.p2_index())];
            if !p2e.flags().contains(PageTableFlags::PRESENT)
                || p2e.flags().contains(PageTableFlags::HUGE_PAGE)
            {
                return None;
            }
            let pt = &*((self.phys_mem_offset + p2e.addr().as_u64()).as_ptr::<PageTable>());
            let p1e = &pt[usize::from(vaddr.p1_index())];
            if !p1e.flags().contains(PageTableFlags::PRESENT)
                || !p1e.flags().contains(PageTableFlags::USER_ACCESSIBLE)
            {
                return None;
            }
            Some(PhysFrame::containing_address(p1e.addr()))
        }
    }
}

impl PeAddressSpace for IsolatedPml4AddressSpace {
    fn map_page(
        &mut self,
        page_base_virt: u64,
        writable: bool,
        executable: bool,
    ) -> Result<(), &'static str> {
        if (page_base_virt & 0xFFF) != 0 {
            return Err("Địa chỉ map_page của PE không căn lề 4 KiB!");
        }
        let vaddr = VirtAddr::try_new(page_base_virt)
            .map_err(|_| "Địa chỉ ảo trong PE không chuẩn canonical x86_64!")?;
        let page = Page::<Size4KiB>::containing_address(vaddr);
        let mut allocator = FRAME_ALLOCATOR.lock();
        unsafe {
            ensure_user_page_in_pml4(
                self.pml4_frame,
                self.phys_mem_offset,
                page,
                writable,
                executable,
                &mut *allocator,
            )?;
        }
        Ok(())
    }

    fn read_bytes(&self, virt_addr: u64, dst: &mut [u8]) -> Result<(), &'static str> {
        let mut done = 0usize;
        while done < dst.len() {
            let cur = virt_addr
                .checked_add(done as u64)
                .ok_or("Tràn số địa chỉ ảo khi đọc ảnh PE!")?;
            let page_base = cur & !0xFFFu64;
            let page_off = (cur & 0xFFFu64) as usize;
            let chunk = (4096 - page_off).min(dst.len() - done);
            let frame = self
                .translate_user_page(page_base)
                .ok_or("Bảng .reloc hoặc Import trong PE trỏ tới trang chưa ánh xạ!")?;
            unsafe {
                let src_ptr = (self.phys_mem_offset
                    + frame.start_address().as_u64()
                    + page_off as u64)
                    .as_ptr::<u8>();
                core::ptr::copy_nonoverlapping(src_ptr, dst.as_mut_ptr().add(done), chunk);
            }
            done += chunk;
        }
        Ok(())
    }

    fn write_bytes(&mut self, virt_addr: u64, src: &[u8]) -> Result<(), &'static str> {
        let mut done = 0usize;
        while done < src.len() {
            let cur = virt_addr
                .checked_add(done as u64)
                .ok_or("Tràn số địa chỉ ảo khi ghi ảnh PE!")?;
            let page_base = cur & !0xFFFu64;
            let page_off = (cur & 0xFFFu64) as usize;
            let chunk = (4096 - page_off).min(src.len() - done);
            let frame = self
                .translate_user_page(page_base)
                .ok_or("Cố ghi dữ liệu PE vào trang chưa được ánh xạ!")?;
            unsafe {
                let dst_ptr = (self.phys_mem_offset
                    + frame.start_address().as_u64()
                    + page_off as u64)
                    .as_mut_ptr::<u8>();
                core::ptr::copy_nonoverlapping(src.as_ptr().add(done), dst_ptr, chunk);
            }
            done += chunk;
        }
        Ok(())
    }
}

/// Nạp tệp `PE32` (32-bit) hoặc `PE32+` (64-bit) vào `PML4[0]` cô lập với tùy chọn
/// ghi đè `load_base_override` (tự động xử lý `.reloc`) và callback phân giải hàm DLL (`IAT`).
pub fn load_pe_into_isolated_pml4_with_imports<R>(
    file_bytes: &[u8],
    pml4_frame: PhysFrame<Size4KiB>,
    phys_mem_offset: VirtAddr,
    load_base_override: Option<u64>,
    resolve_import: R,
) -> Result<PeLoadedImage, &'static str>
where
    R: FnMut(&str, ImportSymbol<'_>) -> Result<u64, &'static str>,
{
    let mut space = IsolatedPml4AddressSpace::new(pml4_frame, phys_mem_offset);
    let summary =
        load_pe_into_address_space(file_bytes, &mut space, load_base_override, resolve_import)?;
    serial_println!(
        "[PE] Đã nạp {:?} vào PML4 0x{:016X} | Base=0x{:X} (pref=0x{:X}) | Entry=0x{:X} | relocs={} | imports={}",
        summary.arch,
        pml4_frame.start_address().as_u64(),
        summary.image_base,
        summary.preferred_image_base,
        summary.entry_point,
        summary.relocations_applied,
        summary.imports_resolved
    );
    Ok(PeLoadedImage::from(summary))
}

/// Nạp tệp `PE32` / `PE32+` độc lập (không có DLL import ngoài) vào `PML4[0]` cô lập tại `ImageBase` gốc.
/// Nếu tệp yêu cầu import từ DLL mà chưa gắn tầng Win32 resolver, trả lỗi rõ ràng.
pub fn load_pe_into_isolated_pml4(
    file_bytes: &[u8],
    pml4_frame: PhysFrame<Size4KiB>,
    phys_mem_offset: VirtAddr,
) -> Result<PeLoadedImage, &'static str> {
    load_pe_into_isolated_pml4_with_imports(
        file_bytes,
        pml4_frame,
        phys_mem_offset,
        None,
        |_dll, _sym| Err("File PE yêu cầu import hàm DLL nhưng chưa cung cấp bộ phân giải Win32 API!"),
    )
}

/// Hàm legacy: phân tích và nạp tệp PE vào `OffsetPageTable` hiện hành (giữ tương thích ngược).
#[allow(dead_code)]
pub fn load_pe_binary(
    file_bytes: &[u8],
    mapper: &mut OffsetPageTable<'static>,
    phys_mem_offset: VirtAddr,
) -> Result<PeLoadedImage, &'static str> {
    let headers = parse_pe_headers(file_bytes)?;
    if headers.arch != PeArch::Pe64 {
        return Err("load_pe_binary legacy chỉ hỗ trợ PE32+; hãy dùng load_pe_into_isolated_pml4_with_imports!");
    }
    let image_base = headers.preferred_image_base;
    let entry_point_virt = VirtAddr::new(image_base + headers.entry_point_rva as u64);
    let mut allocator = FRAME_ALLOCATOR.lock();

    for i in 0..headers.section_count {
        let sec = read_section_header(file_bytes, &headers, i)?;
        let vsize = if sec.virtual_size != 0 {
            sec.virtual_size as u64
        } else {
            sec.size_of_raw_data as u64
        };
        if vsize == 0 {
            continue;
        }
        let sec_virt_start = image_base + sec.virtual_address as u64;
        let pages_count = align_up_4k(vsize)? / 4096;
        let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
        if (sec.characteristics & IMAGE_SCN_MEM_WRITE) != 0 {
            flags |= PageTableFlags::WRITABLE;
        }
        for p in 0..pages_count {
            let page_virt = VirtAddr::new(sec_virt_start + p * 4096);
            let page = Page::<Size4KiB>::containing_address(page_virt);
            let frame = allocator
                .allocate_frame()
                .ok_or("Không đủ RAM vật lý để cấp phát Section PE!")?;
            unsafe {
                match mapper.map_to(page, frame, flags, &mut *allocator) {
                    Ok(flush) => flush.ignore(),
                    Err(x86_64::structures::paging::mapper::MapToError::PageAlreadyMapped(_)) => {}
                    Err(_) => return Err("Lỗi khi map trang Section vào bảng phân trang 4 cấp!"),
                }
                ensure_user_accessible_hierarchy(phys_mem_offset, page);
                let frame_dst =
                    (phys_mem_offset + frame.start_address().as_u64()).as_mut_ptr::<u8>();
                core::ptr::write_bytes(frame_dst, 0, 4096);

                let page_off = (p * 4096) as usize;
                if (page_off as u64) < sec.size_of_raw_data as u64 {
                    let src_off = sec.pointer_to_raw_data as usize + page_off;
                    let avail = file_bytes.len().saturating_sub(src_off);
                    let copy_len = ((sec.size_of_raw_data as usize) - page_off)
                        .min(4096)
                        .min(avail);
                    if copy_len > 0 {
                        core::ptr::copy_nonoverlapping(
                            file_bytes.as_ptr().add(src_off),
                            frame_dst,
                            copy_len,
                        );
                    }
                }
            }
        }
    }

    Ok(PeLoadedImage {
        arch: PeArch::Pe64,
        entry_point: entry_point_virt,
        image_base,
        preferred_image_base: image_base,
        size_of_image: headers.size_of_image as u64,
        section_count: headers.section_count,
        relocations_applied: 0,
        imports_resolved: 0,
        subsystem: headers.subsystem,
    })
}

/// Dữ liệu file PE 64-bit mẫu (.exe) hoàn chỉnh được tạo sẵn để kiểm thử
#[rustfmt::skip]
pub static SAMPLE_WINDOWS_EXE: &[u8] = &[
    // --- 1. IMAGE_DOS_HEADER (64 bytes) ---
    0x4D, 0x5A,
    0x90, 0x00, 0x03, 0x00, 0x00, 0x00,
    0x04, 0x00, 0x00, 0x00, 0xFF, 0xFF,
    0x00, 0x00, 0xB8, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x40, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, // e_lfanew = 0x80 (128)

    // --- DOS Stub (64 bytes đệm từ 0x40 đến 0x80) ---
    0x0E, 0x1F, 0xBA, 0x0E, 0x00, 0xB4, 0x09, 0xCD, 0x21, 0xB8, 0x01, 0x4C, 0xCD, 0x21, 0x54, 0x68,
    0x69, 0x73, 0x20, 0x70, 0x72, 0x6F, 0x67, 0x72, 0x61, 0x6D, 0x20, 0x63, 0x61, 0x6E, 0x6E, 0x6F,
    0x74, 0x20, 0x62, 0x65, 0x20, 0x72, 0x75, 0x6E, 0x20, 0x69, 0x6E, 0x20, 0x44, 0x4F, 0x53, 0x20,
    0x6D, 0x6F, 0x64, 0x65, 0x2E, 0x24, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,

    // --- 2. PE SIGNATURE (Offset 0x80) ---
    0x50, 0x45, 0x00, 0x00,

    // --- 3. IMAGE_FILE_HEADER (COFF Header, 20 bytes) ---
    0x64, 0x86,                         // Machine = 0x8664 (AMD64 / x86_64)
    0x01, 0x00,                         // NumberOfSections = 1 (.text)
    0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0xF0, 0x00,                         // SizeOfOptionalHeader = 0xF0 (240 bytes)
    0x22, 0x00,                         // EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE

    // --- 4. IMAGE_OPTIONAL_HEADER64 (240 bytes) ---
    0x0B, 0x02,                         // Magic = 0x020B (PE32+)
    0x0E, 0x00,
    0x00, 0x02, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0x00, 0x10, 0x00, 0x00,             // AddressOfEntryPoint = RVA 0x1000
    0x00, 0x10, 0x00, 0x00,             // BaseOfCode = RVA 0x1000
    0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, // ImageBase = 0x0000000040000000
    0x00, 0x10, 0x00, 0x00,             // SectionAlignment = 0x1000 (4096)
    0x00, 0x02, 0x00, 0x00,             // FileAlignment = 0x200 (512)
    0x06, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0x06, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0x00, 0x20, 0x00, 0x00,             // SizeOfImage = 0x2000 (8192)
    0x00, 0x02, 0x00, 0x00,             // SizeOfHeaders = 0x200 (512)
    0x00, 0x00, 0x00, 0x00,
    0x03, 0x00,                         // IMAGE_SUBSYSTEM_WINDOWS_CUI
    0x60, 0x81,
    0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0x10, 0x00, 0x00, 0x00,             // NumberOfRvaAndSizes = 16
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,

    // --- 5. IMAGE_SECTION_HEADER (.text, 40 bytes) ---
    0x2E, 0x74, 0x65, 0x78, 0x74, 0x00, 0x00, 0x00,
    0x80, 0x00, 0x00, 0x00,                         // VirtualSize = 128 bytes
    0x00, 0x10, 0x00, 0x00,                         // VirtualAddress = RVA 0x1000
    0x00, 0x02, 0x00, 0x00,                         // SizeOfRawData = 512 bytes (0x200)
    0x00, 0x02, 0x00, 0x00,                         // PointerToRawData = 0x200 (512)
    0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00,
    0x00, 0x00,
    0x00, 0x00,
    0x20, 0x00, 0x00, 0x60,                         // EXECUTE | READ | CODE

    // --- Đệm Headers tới FileAlignment (0x200 = 512 bytes) ---
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,

    // --- 6. SECTION .text DỮ LIỆU FILE (Offset 0x200) ---
    0x48, 0xC7, 0xC0, 0x01, 0x00, 0x00, 0x00,
    0x48, 0x8D, 0x3D, 0x17, 0x00, 0x00, 0x00,
    0x48, 0xC7, 0xC6, 0x36, 0x00, 0x00, 0x00,
    0x0F, 0x05,
    0x48, 0xC7, 0xC0, 0x03, 0x00, 0x00, 0x00,
    0x48, 0x31, 0xFF,
    0x0F, 0x05,
    0xEB, 0xFE,

    // "[PE LOADER (Ring 3)] Chay file .EXE 64-bit thanh cong!" (54 bytes)
    0x5B, 0x50, 0x45, 0x20, 0x4C, 0x4F, 0x41, 0x44, 0x45, 0x52, 0x20, 0x28, 0x52, 0x69, 0x6E, 0x67,
    0x20, 0x33, 0x29, 0x5D, 0x20, 0x43, 0x68, 0x61, 0x79, 0x20, 0x66, 0x69, 0x6C, 0x65, 0x20, 0x2E,
    0x45, 0x58, 0x45, 0x20, 0x36, 0x34, 0x2D, 0x62, 0x69, 0x74, 0x20, 0x74, 0x68, 0x61, 0x6E, 0x68,
    0x20, 0x63, 0x6F, 0x6E, 0x67, 0x21,

    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
