use core::mem::size_of;
use x86_64::structures::paging::{
    FrameAllocator, Mapper, OffsetPageTable, Page, PageTableFlags, Size4KiB,
};
use x86_64::VirtAddr;

use crate::memory::{ensure_user_accessible_hierarchy, FRAME_ALLOCATOR};
use crate::serial_println;

pub const IMAGE_DOS_SIGNATURE: u16 = 0x5A4D; // "MZ"
pub const IMAGE_NT_SIGNATURE: u32 = 0x0000_4550; // "PE\0\0"
pub const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664; // x86_64
pub const IMAGE_NT_OPTIONAL_HDR64_MAGIC: u16 = 0x020B; // PE32+ (64-bit)

pub const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
pub const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
pub const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;

/// Cấu trúc DOS Header chuẩn (64 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct ImageDosHeader {
    pub e_magic: u16,      // Magic "MZ" (0x5A4D)
    pub e_cblp: u16,
    pub e_cp: u16,
    pub e_crlc: u16,
    pub e_cparhdr: u16,
    pub e_minalloc: u16,
    pub e_maxalloc: u16,
    pub e_ss: u16,
    pub e_sp: u16,
    pub e_csum: u16,
    pub e_ip: u16,
    pub e_cs: u16,
    pub e_lfarlc: u16,
    pub e_ovno: u16,
    pub e_res: [u16; 4],
    pub e_oemid: u16,
    pub e_oeminfo: u16,
    pub e_res2: [u16; 10],
    pub e_lfanew: i32,     // Offset tới PE Header (NT Headers)
}

/// Cấu trúc COFF File Header chuẩn (20 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct ImageFileHeader {
    pub machine: u16,                   // Kiến trúc (0x8664 = x86_64)
    pub number_of_sections: u16,         // Số lượng Section (.text, .data, ...)
    pub time_date_stamp: u32,
    pub pointer_to_symbol_table: u32,
    pub number_of_symbols: u32,
    pub size_of_optional_header: u16,   // Kích thước Optional Header
    pub characteristics: u16,
}

/// Cấu trúc thư mục dữ liệu Data Directory (8 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default)]
pub struct ImageDataDirectory {
    pub virtual_address: u32,
    pub size: u32,
}

/// Cấu trúc Optional Header 64-bit (PE32+)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct ImageOptionalHeader64 {
    pub magic: u16,                         // 0x020B cho PE32+ (64-bit)
    pub major_linker_version: u8,
    pub minor_linker_version: u8,
    pub size_of_code: u32,
    pub size_of_initialized_data: u32,
    pub size_of_uninitialized_data: u32,
    pub address_of_entry_point: u32,        // RVA của điểm vào (EntryPoint)
    pub base_of_code: u32,
    pub image_base: u64,                    // Địa chỉ nạp gốc ưu tiên (thường là 0x140000000)
    pub section_alignment: u32,             // Căn lề trong bộ nhớ (thường 4096 bytes)
    pub file_alignment: u32,                // Căn lề trên đĩa (thường 512 bytes)
    pub major_operating_system_version: u16,
    pub minor_operating_system_version: u16,
    pub major_image_version: u16,
    pub minor_image_version: u16,
    pub major_subsystem_version: u16,
    pub minor_subsystem_version: u16,
    pub win32_version_value: u32,
    pub size_of_image: u32,                 // Tổng kích thước ảnh trong bộ nhớ ảo
    pub size_of_headers: u32,
    pub check_sum: u32,
    pub subsystem: u16,
    pub dll_characteristics: u16,
    pub size_of_stack_reserve: u64,
    pub size_of_stack_commit: u64,
    pub size_of_heap_reserve: u64,
    pub size_of_heap_commit: u64,
    pub loader_flags: u32,
    pub number_of_rva_and_sizes: u32,
    pub data_directory: [ImageDataDirectory; 16],
}

/// Cấu trúc Section Header chuẩn (40 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct ImageSectionHeader {
    pub name: [u8; 8],                  // Tên phân vùng, ví dụ: ".text\0\0\0"
    pub virtual_size: u32,              // Kích thước thực tế trong RAM
    pub virtual_address: u32,           // Địa chỉ ảo tương đối (RVA)
    pub size_of_raw_data: u32,          // Kích thước dữ liệu trên file
    pub pointer_to_raw_data: u32,       // Offset dữ liệu trong file
    pub pointer_to_relocations: u32,
    pub pointer_to_linenumbers: u32,
    pub number_of_relocations: u16,
    pub number_of_linenumbers: u16,
    pub characteristics: u32,           // Cờ quyền hạn (READ, WRITE, EXECUTE)
}

/// Kết quả sau khi nạp thành công một file PE 64-bit
#[derive(Debug, Clone, Copy)]
pub struct PeLoadedImage {
    pub entry_point: VirtAddr,
    pub image_base: u64,
    pub size_of_image: u64,
    pub section_count: usize,
}

/// Hàm phân tích và nạp một file thực thi PE 64-bit (.exe) vào bộ nhớ ảo
pub fn load_pe_binary(
    file_bytes: &[u8],
    mapper: &mut OffsetPageTable<'static>,
    phys_mem_offset: VirtAddr,
) -> Result<PeLoadedImage, &'static str> {
    serial_println!("================ [PE BINARY LOADER] ================");

    // 1. Kiểm tra kích thước tối thiểu cho DOS Header
    if file_bytes.len() < size_of::<ImageDosHeader>() {
        return Err("File quá nhỏ, không đủ chứa DOS Header!");
    }

    let dos_header: ImageDosHeader = unsafe { core::ptr::read_unaligned(file_bytes.as_ptr() as *const ImageDosHeader) };
    if dos_header.e_magic != IMAGE_DOS_SIGNATURE {
        return Err("Chữ ký DOS Header không hợp lệ (không phải 'MZ')!");
    }

    let pe_offset = dos_header.e_lfanew as usize;
    if pe_offset + 4 + size_of::<ImageFileHeader>() + size_of::<ImageOptionalHeader64>() > file_bytes.len() {
        return Err("Offset e_lfanew vuot qua kich thuoc file!");
    }

    // 2. Kiểm tra chữ ký PE Signature ("PE\0\0")
    let pe_sig = unsafe { core::ptr::read_unaligned(file_bytes.as_ptr().add(pe_offset) as *const u32) };
    if pe_sig != IMAGE_NT_SIGNATURE {
        return Err("Chữ ký PE Signature không hợp lệ (không phải 'PE\\0\\0')!");
    }

    // 3. Đọc COFF File Header
    let file_header_offset = pe_offset + 4;
    let file_header: ImageFileHeader = unsafe {
        core::ptr::read_unaligned(file_bytes.as_ptr().add(file_header_offset) as *const ImageFileHeader)
    };

    if file_header.machine != IMAGE_FILE_MACHINE_AMD64 {
        return Err("Kiến trúc file PE không phải là x86_64 (IMAGE_FILE_MACHINE_AMD64)!");
    }

    // 4. Đọc Optional Header 64-bit (PE32+)
    let opt_header_offset = file_header_offset + size_of::<ImageFileHeader>();
    let opt_header: ImageOptionalHeader64 = unsafe {
        core::ptr::read_unaligned(file_bytes.as_ptr().add(opt_header_offset) as *const ImageOptionalHeader64)
    };

    if opt_header.magic != IMAGE_NT_OPTIONAL_HDR64_MAGIC {
        return Err("Định dạng không phải PE32+ (64-bit Optional Header)!");
    }

    let image_base = opt_header.image_base;
    let entry_point_rva = opt_header.address_of_entry_point;
    let entry_point_virt = VirtAddr::new(image_base + entry_point_rva as u64);
    let size_of_image = opt_header.size_of_image as u64;
    let num_sections = file_header.number_of_sections as usize;

    serial_println!(
        "[PE] ImageBase: 0x{:016X} | EntryPoint RVA: 0x{:08X} (Virt: 0x{:016X})",
        image_base,
        entry_point_rva,
        entry_point_virt.as_u64()
    );
    serial_println!(
        "[PE] SizeOfImage: {} KiB | So luong Section: {}",
        size_of_image / 1024,
        num_sections
    );

    // 5. Duyệt danh sách Section Headers và ánh xạ vào bộ nhớ ảo
    let section_headers_offset = opt_header_offset + (file_header.size_of_optional_header as usize);
    let mut allocator = FRAME_ALLOCATOR.lock();

    for i in 0..num_sections {
        let sec_offset = section_headers_offset + i * size_of::<ImageSectionHeader>();
        if sec_offset + size_of::<ImageSectionHeader>() > file_bytes.len() {
            return Err("Section header vuot qua kich thuoc file!");
        }

        let sec: ImageSectionHeader = unsafe {
            core::ptr::read_unaligned(file_bytes.as_ptr().add(sec_offset) as *const ImageSectionHeader)
        };

        // Lấy tên Section (tối đa 8 bytes)
        let name_end = sec.name.iter().position(|&b| b == 0).unwrap_or(8);
        let name_str = core::str::from_utf8(&sec.name[..name_end]).unwrap_or("<unknown>");

        let sec_rva = sec.virtual_address as u64;
        let sec_virt_size = sec.virtual_size as u64;
        let sec_raw_size = sec.size_of_raw_data as u64;
        let sec_raw_ptr = sec.pointer_to_raw_data as usize;

        if sec_virt_size == 0 {
            continue;
        }

        let sec_virt_start = image_base + sec_rva;
        let align_size = ((sec_virt_size + 4095) / 4096) * 4096;
        let pages_count = align_size / 4096;

        // Xác định quyền hạn trang nhớ (Flags)
        let mut flags = PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE;
        if (sec.characteristics & IMAGE_SCN_MEM_WRITE) != 0 {
            flags |= PageTableFlags::WRITABLE;
        }

        serial_println!(
            "  [{}] {:<8} | RVA 0x{:08X} -> Virt 0x{:016X} | Size: {} B ({} trang)",
            i,
            name_str,
            sec_rva,
            sec_virt_start,
            sec_virt_size,
            pages_count
        );

        // Cấp phát các frame vật lý và ánh xạ vào không gian bộ nhớ ảo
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

                // Đảm bảo toàn bộ bảng trang cha (PML4, PDPT, PD) có cờ USER_ACCESSIBLE
                ensure_user_accessible_hierarchy(phys_mem_offset, page);

                // Điểm truy cập vật lý qua physical_memory_offset
                let frame_dst = (phys_mem_offset + frame.start_address().as_u64()).as_mut_ptr::<u8>();

                // Xóa trắng toàn bộ 4KiB của frame (xử lý phần BSS / uninitialized data)
                core::ptr::write_bytes(frame_dst, 0, 4096);

                // Sao chép dữ liệu từ file vào frame nếu nằm trong phạm vi raw data
                let page_offset_in_sec = (p * 4096) as usize;
                if (page_offset_in_sec as u64) < sec_raw_size {
                    let file_src_offset = sec_raw_ptr + page_offset_in_sec;
                    let available_in_file = if file_bytes.len() > file_src_offset {
                        file_bytes.len() - file_src_offset
                    } else {
                        0
                    };
                    let bytes_to_copy = ((sec_raw_size - (page_offset_in_sec as u64)) as usize)
                        .min(4096)
                        .min(available_in_file);

                    if bytes_to_copy > 0 {
                        let src_ptr = file_bytes.as_ptr().add(file_src_offset);
                        core::ptr::copy_nonoverlapping(src_ptr, frame_dst, bytes_to_copy);
                        serial_println!(
                            "  [PE] Đã chép {} bytes từ file offset 0x{:X} vào RAM Virt 0x{:016X}",
                            bytes_to_copy,
                            file_src_offset,
                            page_virt.as_u64()
                        );
                    }
                }
            }
        }
    }

    serial_println!("====================================================");
    serial_println!(
        "[PE] Nạp thành công file PE 64-bit vào RAM! EntryPoint: 0x{:016X}",
        entry_point_virt.as_u64()
    );

    Ok(PeLoadedImage {
        entry_point: entry_point_virt,
        image_base,
        size_of_image,
        section_count: num_sections,
    })
}

/// Dữ liệu file PE 64-bit mẫu (.exe) hoàn chỉnh được tạo sẵn để kiểm thử
/// File này chứa DOS Header, PE Signature, COFF Header (AMD64), Optional Header 64-bit,
/// Section .text chứa mã máy thực hiện System Call SYS_PRINT và SYS_EXIT, và chuỗi dữ liệu.
#[rustfmt::skip]
pub static SAMPLE_WINDOWS_EXE: &[u8] = &[
    // --- 1. IMAGE_DOS_HEADER (64 bytes) ---
    0x4D, 0x5A,                         // e_magic: "MZ"
    0x90, 0x00, 0x03, 0x00, 0x00, 0x00, // e_cblp, e_cp, e_crlc
    0x04, 0x00, 0x00, 0x00, 0xFF, 0xFF, // e_cparhdr, e_minalloc, e_maxalloc
    0x00, 0x00, 0xB8, 0x00, 0x00, 0x00, // e_ss, e_sp, e_csum
    0x00, 0x00, 0x00, 0x00, 0x40, 0x00, // e_ip, e_cs, e_lfarlc
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // e_ovno, e_res
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // e_oemid, e_oeminfo, e_res2
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x00, // e_lfanew = 0x80 (128)

    // --- DOS Stub (64 bytes đệm từ 0x40 đến 0x80) ---
    0x0E, 0x1F, 0xBA, 0x0E, 0x00, 0xB4, 0x09, 0xCD, 0x21, 0xB8, 0x01, 0x4C, 0xCD, 0x21, 0x54, 0x68,
    0x69, 0x73, 0x20, 0x70, 0x72, 0x6F, 0x67, 0x72, 0x61, 0x6D, 0x20, 0x63, 0x61, 0x6E, 0x6E, 0x6F,
    0x74, 0x20, 0x62, 0x65, 0x20, 0x72, 0x75, 0x6E, 0x20, 0x69, 0x6E, 0x20, 0x44, 0x4F, 0x53, 0x20,
    0x6D, 0x6F, 0x64, 0x65, 0x2E, 0x24, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,

    // --- 2. PE SIGNATURE (Offset 0x80) ---
    0x50, 0x45, 0x00, 0x00,             // "PE\0\0"

    // --- 3. IMAGE_FILE_HEADER (COFF Header, 20 bytes) ---
    0x64, 0x86,                         // Machine = 0x8664 (AMD64 / x86_64)
    0x01, 0x00,                         // NumberOfSections = 1 (.text)
    0x00, 0x00, 0x00, 0x00,             // TimeDateStamp
    0x00, 0x00, 0x00, 0x00,             // PointerToSymbolTable
    0x00, 0x00, 0x00, 0x00,             // NumberOfSymbols
    0xF0, 0x00,                         // SizeOfOptionalHeader = 0xF0 (240 bytes)
    0x22, 0x00,                         // Characteristics = EXECUTABLE_IMAGE | LARGE_ADDRESS_AWARE

    // --- 4. IMAGE_OPTIONAL_HEADER64 (240 bytes) ---
    0x0B, 0x02,                         // Magic = 0x020B (PE32+)
    0x0E, 0x00,                         // Major/MinorLinkerVersion
    0x00, 0x02, 0x00, 0x00,             // SizeOfCode = 512
    0x00, 0x00, 0x00, 0x00,             // SizeOfInitializedData
    0x00, 0x00, 0x00, 0x00,             // SizeOfUninitializedData
    0x00, 0x10, 0x00, 0x00,             // AddressOfEntryPoint = RVA 0x1000
    0x00, 0x10, 0x00, 0x00,             // BaseOfCode = RVA 0x1000
    0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, // ImageBase = 0x0000000040000000
    0x00, 0x10, 0x00, 0x00,             // SectionAlignment = 0x1000 (4096)
    0x00, 0x02, 0x00, 0x00,             // FileAlignment = 0x200 (512)
    0x06, 0x00, 0x00, 0x00,             // OS Version 6.0
    0x00, 0x00, 0x00, 0x00,             // Image Version
    0x06, 0x00, 0x00, 0x00,             // Subsystem Version 6.0
    0x00, 0x00, 0x00, 0x00,             // Win32VersionValue
    0x00, 0x20, 0x00, 0x00,             // SizeOfImage = 0x2000 (8192)
    0x00, 0x02, 0x00, 0x00,             // SizeOfHeaders = 0x200 (512)
    0x00, 0x00, 0x00, 0x00,             // CheckSum
    0x03, 0x00,                         // Subsystem = IMAGE_SUBSYSTEM_WINDOWS_CUI (Console)
    0x60, 0x81,                         // DllCharacteristics
    0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, // SizeOfStackReserve = 1 MiB
    0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // SizeOfStackCommit = 4 KiB
    0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, // SizeOfHeapReserve
    0x00, 0x10, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // SizeOfHeapCommit
    0x00, 0x00, 0x00, 0x00,             // LoaderFlags
    0x10, 0x00, 0x00, 0x00,             // NumberOfRvaAndSizes = 16
    // 16 Data Directories (16 * 8 = 128 bytes, all zero)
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
    0x2E, 0x74, 0x65, 0x78, 0x74, 0x00, 0x00, 0x00, // Name = ".text\0\0\0"
    0x80, 0x00, 0x00, 0x00,                         // VirtualSize = 128 bytes
    0x00, 0x10, 0x00, 0x00,                         // VirtualAddress = RVA 0x1000
    0x00, 0x02, 0x00, 0x00,                         // SizeOfRawData = 512 bytes (0x200)
    0x00, 0x02, 0x00, 0x00,                         // PointerToRawData = 0x200 (512)
    0x00, 0x00, 0x00, 0x00,                         // PointerToRelocations
    0x00, 0x00, 0x00, 0x00,                         // PointerToLinenumbers
    0x00, 0x00,                                     // NumberOfRelocations
    0x00, 0x00,                                     // NumberOfLinenumbers
    0x20, 0x00, 0x00, 0x60,                         // Characteristics = EXECUTE | READ | CODE (0x60000020)

    // --- Đệm Headers tới FileAlignment (0x200 = 512 bytes) ---
    // Hiện tại: 0x80 (128) + 4 (PE) + 20 (COFF) + 240 (Opt) + 40 (Sec) = 432 bytes.
    // Cần đệm thêm 512 - 432 = 80 bytes số 0:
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

    // --- 6. SECTION .text DỮ LIỆU FILE (Bắt đầu tại offset 0x200, dài 512 bytes) ---
    // Mã máy x86_64 chạy ở Ring 3:
    // 1. mov rax, 1 (SYS_PRINT)
    0x48, 0xC7, 0xC0, 0x01, 0x00, 0x00, 0x00,
    // 2. lea rdi, [rip + 23] (trỏ tới chuỗi bên dưới)
    0x48, 0x8D, 0x3D, 0x17, 0x00, 0x00, 0x00,
    // 3. mov rsi, 54 (độ dài chuỗi 54 bytes)
    0x48, 0xC7, 0xC6, 0x36, 0x00, 0x00, 0x00,
    // 4. syscall
    0x0F, 0x05,
    // 5. mov rax, 3 (SYS_EXIT)
    0x48, 0xC7, 0xC0, 0x03, 0x00, 0x00, 0x00,
    // 6. xor rdi, rdi (exit code = 0)
    0x48, 0x31, 0xFF,
    // 7. syscall
    0x0F, 0x05,
    // 8. loop: jmp loop
    0xEB, 0xFE,

    // Chuỗi thông điệp in ra: "[PE LOADER (Ring 3)] Chay file .EXE 64-bit thanh cong!" (54 bytes)
    0x5B, 0x50, 0x45, 0x20, 0x4C, 0x4F, 0x41, 0x44, 0x45, 0x52, 0x20, 0x28, 0x52, 0x69, 0x6E, 0x67,
    0x20, 0x33, 0x29, 0x5D, 0x20, 0x43, 0x68, 0x61, 0x79, 0x20, 0x66, 0x69, 0x6C, 0x65, 0x20, 0x2E,
    0x45, 0x58, 0x45, 0x20, 0x36, 0x34, 0x2D, 0x62, 0x69, 0x74, 0x20, 0x74, 0x68, 0x61, 0x6E, 0x68,
    0x20, 0x63, 0x6F, 0x6E, 0x67, 0x21,

    // Đệm phần còn lại của Section .text cho đủ 512 bytes (512 - 32 - 54 = 426 bytes)
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];
