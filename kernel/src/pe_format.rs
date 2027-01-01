//! Bộ phân tích định dạng PE32 (32-bit) & PE32+ (64-bit), Base Relocation (`.reloc`)
//! và Import Directory / IAT thuần `core` (`#![no_std]`, không cấp phát động).
//!
//! Thiết kế tách rời phần cứng thông qua trait [`PeAddressSpace`] để dùng chung 100%
//! giữa bộ nạp `PML4[0]` cô lập trong nhân Easy OS và bộ unit test trên máy host.

use core::mem::size_of;

pub const IMAGE_DOS_SIGNATURE: u16 = 0x5A4D; // "MZ"
pub const IMAGE_NT_SIGNATURE: u32 = 0x0000_4550; // "PE\0\0"

pub const IMAGE_FILE_MACHINE_I386: u16 = 0x014C; // x86 32-bit
pub const IMAGE_FILE_MACHINE_AMD64: u16 = 0x8664; // x86_64 64-bit

pub const IMAGE_NT_OPTIONAL_HDR32_MAGIC: u16 = 0x010B; // PE32 (32-bit)
pub const IMAGE_NT_OPTIONAL_HDR64_MAGIC: u16 = 0x020B; // PE32+ (64-bit)

pub const IMAGE_FILE_RELOCS_STRIPPED: u16 = 0x0001;
pub const IMAGE_FILE_EXECUTABLE_IMAGE: u16 = 0x0002;
pub const IMAGE_FILE_DLL: u16 = 0x2000;

pub const IMAGE_SCN_MEM_EXECUTE: u32 = 0x2000_0000;
pub const IMAGE_SCN_MEM_READ: u32 = 0x4000_0000;
pub const IMAGE_SCN_MEM_WRITE: u32 = 0x8000_0000;

pub const IMAGE_DIRECTORY_ENTRY_EXPORT: usize = 0;
pub const IMAGE_DIRECTORY_ENTRY_IMPORT: usize = 1;
pub const IMAGE_DIRECTORY_ENTRY_BASERELOC: usize = 5;
pub const IMAGE_DIRECTORY_ENTRY_TLS: usize = 9;
pub const IMAGE_DIRECTORY_ENTRY_IAT: usize = 12;

pub const IMAGE_REL_BASED_ABSOLUTE: u16 = 0;
pub const IMAGE_REL_BASED_HIGH: u16 = 1;
pub const IMAGE_REL_BASED_LOW: u16 = 2;
pub const IMAGE_REL_BASED_HIGHLOW: u16 = 3;
pub const IMAGE_REL_BASED_DIR64: u16 = 10;

/// Ngưỡng địa chỉ User hợp lệ tối thiểu (chừa 64 KiB đầu để bắt lỗi con trỏ NULL).
pub const PE_USER_ADDR_MIN: u64 = 0x0000_0000_0001_0000;
/// Giới hạn không gian User 32-bit chuẩn Win32 (`2 GiB`).
pub const PE_USER_SPACE_32_END: u64 = 0x0000_0000_8000_0000;
/// Giới hạn không gian User 64-bit (`512 GiB` = trọn `PML4[0]`).
pub const PE_USER_SPACE_64_END: u64 = 0x0000_0080_0000_0000;
/// Giới hạn an toàn kích thước tối đa một ảnh PE trong Easy OS (`512 MiB`).
pub const MAX_PE_IMAGE_SIZE: u32 = 512 * 1024 * 1024;
/// Số lượng section tối đa theo chuẩn bộ nạp Windows NT.
pub const MAX_PE_SECTIONS: usize = 96;

/// Kiến trúc của tệp thực thi PE
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeArch {
    /// PE32 (`IMAGE_FILE_MACHINE_I386 = 0x014C`, Optional Header `0x010B`)
    Pe32,
    /// PE32+ (`IMAGE_FILE_MACHINE_AMD64 = 0x8664`, Optional Header `0x020B`)
    Pe64,
}

impl PeArch {
    #[inline]
    pub const fn is_32bit(self) -> bool {
        matches!(self, Self::Pe32)
    }

    #[inline]
    pub const fn pointer_size(self) -> usize {
        match self {
            Self::Pe32 => 4,
            Self::Pe64 => 8,
        }
    }
}

/// Cấu trúc DOS Header chuẩn (64 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct ImageDosHeader {
    pub e_magic: u16,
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
    pub e_lfanew: i32,
}

/// Cấu trúc COFF File Header chuẩn (20 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct ImageFileHeader {
    pub machine: u16,
    pub number_of_sections: u16,
    pub time_date_stamp: u32,
    pub pointer_to_symbol_table: u32,
    pub number_of_symbols: u32,
    pub size_of_optional_header: u16,
    pub characteristics: u16,
}

/// Cấu trúc thư mục dữ liệu Data Directory (8 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImageDataDirectory {
    pub virtual_address: u32,
    pub size: u32,
}

/// Cấu trúc Optional Header 32-bit (PE32, 224 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct ImageOptionalHeader32 {
    pub magic: u16,
    pub major_linker_version: u8,
    pub minor_linker_version: u8,
    pub size_of_code: u32,
    pub size_of_initialized_data: u32,
    pub size_of_uninitialized_data: u32,
    pub address_of_entry_point: u32,
    pub base_of_code: u32,
    pub base_of_data: u32,
    pub image_base: u32,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub major_operating_system_version: u16,
    pub minor_operating_system_version: u16,
    pub major_image_version: u16,
    pub minor_image_version: u16,
    pub major_subsystem_version: u16,
    pub minor_subsystem_version: u16,
    pub win32_version_value: u32,
    pub size_of_image: u32,
    pub size_of_headers: u32,
    pub check_sum: u32,
    pub subsystem: u16,
    pub dll_characteristics: u16,
    pub size_of_stack_reserve: u32,
    pub size_of_stack_commit: u32,
    pub size_of_heap_reserve: u32,
    pub size_of_heap_commit: u32,
    pub loader_flags: u32,
    pub number_of_rva_and_sizes: u32,
    pub data_directory: [ImageDataDirectory; 16],
}

/// Cấu trúc Optional Header 64-bit (PE32+, 240 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct ImageOptionalHeader64 {
    pub magic: u16,
    pub major_linker_version: u8,
    pub minor_linker_version: u8,
    pub size_of_code: u32,
    pub size_of_initialized_data: u32,
    pub size_of_uninitialized_data: u32,
    pub address_of_entry_point: u32,
    pub base_of_code: u32,
    pub image_base: u64,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub major_operating_system_version: u16,
    pub minor_operating_system_version: u16,
    pub major_image_version: u16,
    pub minor_image_version: u16,
    pub major_subsystem_version: u16,
    pub minor_subsystem_version: u16,
    pub win32_version_value: u32,
    pub size_of_image: u32,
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
    pub name: [u8; 8],
    pub virtual_size: u32,
    pub virtual_address: u32,
    pub size_of_raw_data: u32,
    pub pointer_to_raw_data: u32,
    pub pointer_to_relocations: u32,
    pub pointer_to_linenumbers: u32,
    pub number_of_relocations: u16,
    pub number_of_linenumbers: u16,
    pub characteristics: u32,
}

/// Đầu khối Base Relocation trong `.reloc` (8 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct ImageBaseRelocation {
    pub virtual_address: u32,
    pub size_of_block: u32,
}

/// Mục mô tả một DLL được import trong Import Directory (20 bytes)
#[repr(C, packed)]
#[derive(Debug, Clone, Copy)]
pub struct ImageImportDescriptor {
    pub original_first_thunk: u32,
    pub time_date_stamp: u32,
    pub forwarder_chain: u32,
    pub name: u32,
    pub first_thunk: u32,
}

const _: () = {
    assert!(size_of::<ImageDosHeader>() == 64);
    assert!(size_of::<ImageFileHeader>() == 20);
    assert!(size_of::<ImageDataDirectory>() == 8);
    assert!(size_of::<ImageOptionalHeader32>() == 224);
    assert!(size_of::<ImageOptionalHeader64>() == 240);
    assert!(size_of::<ImageSectionHeader>() == 40);
    assert!(size_of::<ImageBaseRelocation>() == 8);
    assert!(size_of::<ImageImportDescriptor>() == 20);
};

/// Ký hiệu hàm được import từ DLL (theo tên hoặc theo số thứ tự Ordinal)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportSymbol<'a> {
    Name { hint: u16, name: &'a str },
    Ordinal(u16),
}

/// Một mục hàm import đã trích xuất từ bảng Import Directory
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeImportEntry<'a> {
    pub dll_name: &'a str,
    pub symbol: ImportSymbol<'a>,
    /// RVA của ô con trỏ hàm tương ứng trong bảng IAT (`FirstThunk + slot * ptr_size`)
    pub iat_rva: u32,
}

/// Thông tin Header PE32 / PE32+ đã xác thực
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeParsedHeaders {
    pub arch: PeArch,
    pub characteristics: u16,
    pub subsystem: u16,
    pub dll_characteristics: u16,
    pub preferred_image_base: u64,
    pub entry_point_rva: u32,
    pub size_of_image: u32,
    pub size_of_headers: u32,
    pub section_alignment: u32,
    pub file_alignment: u32,
    pub stack_reserve: u64,
    pub stack_commit: u64,
    pub section_count: usize,
    pub section_table_offset: usize,
    pub data_directories: [ImageDataDirectory; 16],
}

/// Kết quả sau khi nạp, relocate và điền IAT thành công cho một ảnh PE32 hoặc PE32+
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeMappedSummary {
    pub arch: PeArch,
    pub entry_point: u64,
    pub image_base: u64,
    pub preferred_image_base: u64,
    pub size_of_image: u64,
    pub section_count: usize,
    pub relocations_applied: usize,
    pub imports_resolved: usize,
    pub subsystem: u16,
}

/// Giao diện trừu tượng không gian địa chỉ đích khi nạp ảnh PE
pub trait PeAddressSpace {
    /// Cấp phát (hoặc mở rộng quyền nếu trang đã tồn tại) cho trang 4 KiB tại `page_base_virt`.
    fn map_page(
        &mut self,
        page_base_virt: u64,
        writable: bool,
        executable: bool,
    ) -> Result<(), &'static str>;

    /// Đọc `dst.len()` byte từ ảnh đã ánh xạ tại `virt_addr` (hỗ trợ vắt qua ranh giới trang 4 KiB).
    fn read_bytes(&self, virt_addr: u64, dst: &mut [u8]) -> Result<(), &'static str>;

    /// Ghi `src` vào ảnh đã ánh xạ tại `virt_addr` trong giai đoạn nạp/reloc/điền IAT
    /// (kể cả khi trang đích được đánh dấu chỉ đọc `R+NX` hoặc `R+X` đối với Ring 3).
    fn write_bytes(&mut self, virt_addr: u64, src: &[u8]) -> Result<(), &'static str>;
}

/// So sánh tên DLL/hàm ASCII không phân biệt hoa thường (chuẩn Windows Loader).
#[inline]
pub fn ascii_eq_ignore_case(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

#[inline]
pub fn align_up_4k(val: u64) -> Result<u64, &'static str> {
    val.checked_add(4095)
        .map(|v| v & !4095u64)
        .ok_or("Tràn số khi căn lề trang 4 KiB!")
}

/// Kiểm tra dải địa chỉ ảo `[start, start + size)` nằm gọn trong vùng User của `arch`.
pub fn validate_pe_user_range(start: u64, size: u64, arch: PeArch) -> Result<(), &'static str> {
    if size == 0 {
        return Err("Kích thước vùng nhớ PE bằng 0!");
    }
    if start < PE_USER_ADDR_MIN {
        return Err("Địa chỉ nạp PE nằm trong vùng bảo vệ NULL (< 0x10000)!");
    }
    let end = start
        .checked_add(size)
        .ok_or("Tràn số khi tính giới hạn địa chỉ ảo PE!")?;
    let limit = match arch {
        PeArch::Pe32 => PE_USER_SPACE_32_END,
        PeArch::Pe64 => PE_USER_SPACE_64_END,
    };
    if end > limit {
        return Err("Địa chỉ nạp PE vượt quá không gian địa chỉ User cho phép!");
    }
    Ok(())
}

/// Đọc Section Header thứ `index` (`0..headers.section_count`) từ `file_bytes`.
pub fn read_section_header(
    file_bytes: &[u8],
    headers: &PeParsedHeaders,
    index: usize,
) -> Result<ImageSectionHeader, &'static str> {
    if index >= headers.section_count {
        return Err("Chỉ số Section vượt quá số lượng Section của PE!");
    }
    let off = headers
        .section_table_offset
        .checked_add(index * size_of::<ImageSectionHeader>())
        .ok_or("Tràn số offset Section Header!")?;
    let end = off
        .checked_add(size_of::<ImageSectionHeader>())
        .ok_or("Tràn số kích thước Section Header!")?;
    if end > file_bytes.len() {
        return Err("Section Header vượt quá kích thước tệp PE!");
    }
    let sec = unsafe {
        core::ptr::read_unaligned(file_bytes.as_ptr().add(off) as *const ImageSectionHeader)
    };
    Ok(sec)
}

/// Phân tích và kiểm tra tính hợp lệ toàn bộ Header + bảng Section của tệp `PE32` hoặc `PE32+`.
pub fn parse_pe_headers(file_bytes: &[u8]) -> Result<PeParsedHeaders, &'static str> {
    if file_bytes.len() < size_of::<ImageDosHeader>() {
        return Err("File quá nhỏ, không đủ chứa DOS Header!");
    }

    let dos_header: ImageDosHeader =
        unsafe { core::ptr::read_unaligned(file_bytes.as_ptr() as *const ImageDosHeader) };
    if dos_header.e_magic != IMAGE_DOS_SIGNATURE {
        return Err("Chữ ký DOS Header không hợp lệ (không phải 'MZ')!");
    }
    if dos_header.e_lfanew < 0 {
        return Err("Offset e_lfanew âm không hợp lệ!");
    }

    let pe_offset = dos_header.e_lfanew as usize;
    let file_header_offset = pe_offset
        .checked_add(4)
        .ok_or("Tràn số offset COFF Header!")?;
    let opt_header_offset = file_header_offset
        .checked_add(size_of::<ImageFileHeader>())
        .ok_or("Tràn số offset Optional Header!")?;
    if opt_header_offset + 2 > file_bytes.len() {
        return Err("Offset e_lfanew vượt quá kích thước file!");
    }

    let pe_sig =
        unsafe { core::ptr::read_unaligned(file_bytes.as_ptr().add(pe_offset) as *const u32) };
    if pe_sig != IMAGE_NT_SIGNATURE {
        return Err("Chữ ký PE Signature không hợp lệ (không phải 'PE\\0\\0')!");
    }

    let file_header: ImageFileHeader = unsafe {
        core::ptr::read_unaligned(
            file_bytes.as_ptr().add(file_header_offset) as *const ImageFileHeader,
        )
    };

    let section_count = file_header.number_of_sections as usize;
    if section_count == 0 || section_count > MAX_PE_SECTIONS {
        return Err("Số lượng Section trong COFF Header không hợp lệ (phải từ 1 đến 96)!");
    }

    let opt_size = file_header.size_of_optional_header as usize;
    if opt_size < 2 {
        return Err("SizeOfOptionalHeader quá nhỏ!");
    }
    let section_table_offset = opt_header_offset
        .checked_add(opt_size)
        .ok_or("Tràn số kích thước Optional Header!")?;
    let section_table_end = section_table_offset
        .checked_add(section_count * size_of::<ImageSectionHeader>())
        .ok_or("Tràn số bảng Section Headers!")?;
    if section_table_end > file_bytes.len() {
        return Err("Bảng Optional Header hoặc Section Headers vượt quá kích thước file!");
    }

    let magic = unsafe {
        core::ptr::read_unaligned(file_bytes.as_ptr().add(opt_header_offset) as *const u16)
    };

    let parsed = match (file_header.machine, magic) {
        (IMAGE_FILE_MACHINE_I386, IMAGE_NT_OPTIONAL_HDR32_MAGIC) => {
            const FIXED32: usize = 96;
            if opt_size < FIXED32 {
                return Err("Optional Header PE32 nhỏ hơn kích thước tối thiểu (96 bytes)!");
            }
            let mut raw = [0u8; size_of::<ImageOptionalHeader32>()];
            let copy_len = opt_size.min(raw.len());
            raw[..copy_len]
                .copy_from_slice(&file_bytes[opt_header_offset..opt_header_offset + copy_len]);
            let opt: ImageOptionalHeader32 =
                unsafe { core::ptr::read_unaligned(raw.as_ptr() as *const ImageOptionalHeader32) };

            let avail_dirs = ((opt_size - FIXED32) / size_of::<ImageDataDirectory>())
                .min(opt.number_of_rva_and_sizes as usize)
                .min(16);
            let mut dirs = [ImageDataDirectory::default(); 16];
            let opt_dirs = unsafe { core::ptr::addr_of!(opt.data_directory).read_unaligned() };
            dirs[..avail_dirs].copy_from_slice(&opt_dirs[..avail_dirs]);

            PeParsedHeaders {
                arch: PeArch::Pe32,
                characteristics: file_header.characteristics,
                subsystem: opt.subsystem,
                dll_characteristics: opt.dll_characteristics,
                preferred_image_base: opt.image_base as u64,
                entry_point_rva: opt.address_of_entry_point,
                size_of_image: opt.size_of_image,
                size_of_headers: opt.size_of_headers,
                section_alignment: opt.section_alignment,
                file_alignment: opt.file_alignment,
                stack_reserve: opt.size_of_stack_reserve as u64,
                stack_commit: opt.size_of_stack_commit as u64,
                section_count,
                section_table_offset,
                data_directories: dirs,
            }
        }
        (IMAGE_FILE_MACHINE_AMD64, IMAGE_NT_OPTIONAL_HDR64_MAGIC) => {
            const FIXED64: usize = 112;
            if opt_size < FIXED64 {
                return Err("Optional Header PE32+ nhỏ hơn kích thước tối thiểu (112 bytes)!");
            }
            let mut raw = [0u8; size_of::<ImageOptionalHeader64>()];
            let copy_len = opt_size.min(raw.len());
            raw[..copy_len]
                .copy_from_slice(&file_bytes[opt_header_offset..opt_header_offset + copy_len]);
            let opt: ImageOptionalHeader64 =
                unsafe { core::ptr::read_unaligned(raw.as_ptr() as *const ImageOptionalHeader64) };

            let avail_dirs = ((opt_size - FIXED64) / size_of::<ImageDataDirectory>())
                .min(opt.number_of_rva_and_sizes as usize)
                .min(16);
            let mut dirs = [ImageDataDirectory::default(); 16];
            let opt_dirs = unsafe { core::ptr::addr_of!(opt.data_directory).read_unaligned() };
            dirs[..avail_dirs].copy_from_slice(&opt_dirs[..avail_dirs]);

            PeParsedHeaders {
                arch: PeArch::Pe64,
                characteristics: file_header.characteristics,
                subsystem: opt.subsystem,
                dll_characteristics: opt.dll_characteristics,
                preferred_image_base: opt.image_base,
                entry_point_rva: opt.address_of_entry_point,
                size_of_image: opt.size_of_image,
                size_of_headers: opt.size_of_headers,
                section_alignment: opt.section_alignment,
                file_alignment: opt.file_alignment,
                stack_reserve: opt.size_of_stack_reserve,
                stack_commit: opt.size_of_stack_commit,
                section_count,
                section_table_offset,
                data_directories: dirs,
            }
        }
        (IMAGE_FILE_MACHINE_I386, _) | (IMAGE_FILE_MACHINE_AMD64, _) => {
            return Err("Machine type và Optional Header Magic (PE32/PE32+) không khớp nhau!");
        }
        _ => {
            return Err("Kiến trúc CPU trong COFF Header không được hỗ trợ (chỉ nhận I386/AMD64)!");
        }
    };

    if parsed.section_alignment == 0 || !parsed.section_alignment.is_power_of_two() {
        return Err("SectionAlignment không phải lũy thừa của 2!");
    }
    if parsed.file_alignment == 0
        || !parsed.file_alignment.is_power_of_two()
        || parsed.section_alignment < parsed.file_alignment
    {
        return Err("FileAlignment không hợp lệ hoặc lớn hơn SectionAlignment!");
    }
    if parsed.size_of_image == 0 || parsed.size_of_image > MAX_PE_IMAGE_SIZE {
        return Err("SizeOfImage bằng 0 hoặc vượt giới hạn an toàn (512 MiB)!");
    }
    if parsed.size_of_headers == 0 || parsed.size_of_headers > parsed.size_of_image {
        return Err("SizeOfHeaders bằng 0 hoặc vượt quá SizeOfImage!");
    }

    let is_dll = (parsed.characteristics & IMAGE_FILE_DLL) != 0;
    if (!is_dll || parsed.entry_point_rva != 0) && parsed.entry_point_rva >= parsed.size_of_image {
        return Err("AddressOfEntryPoint nằm ngoài phạm vi SizeOfImage!");
    }

    let aligned_image_size = align_up_4k(parsed.size_of_image as u64)?;
    for i in 0..parsed.section_count {
        let sec = read_section_header(file_bytes, &parsed, i)?;
        let vsize = if sec.virtual_size != 0 {
            sec.virtual_size as u64
        } else {
            sec.size_of_raw_data as u64
        };
        let sec_end = (sec.virtual_address as u64)
            .checked_add(vsize)
            .ok_or("Tràn số RVA của Section!")?;
        if sec_end > aligned_image_size {
            return Err("Section có dải RVA vượt ra ngoài SizeOfImage!");
        }
        if sec.size_of_raw_data > 0 && (sec.pointer_to_raw_data as usize) >= file_bytes.len() {
            return Err("Section có PointerToRawData nằm ngoài kích thước file!");
        }
    }

    Ok(parsed)
}

/// Đổi một địa chỉ tương đối `RVA` sang vị trí byte tương ứng trong `file_bytes` (khi chưa ánh xạ RAM).
pub fn rva_to_file_offset(
    file_bytes: &[u8],
    headers: &PeParsedHeaders,
    rva: u32,
) -> Option<usize> {
    if rva < headers.size_of_headers {
        let off = rva as usize;
        return (off < file_bytes.len()).then_some(off);
    }
    for i in 0..headers.section_count {
        let sec = read_section_header(file_bytes, headers, i).ok()?;
        let vsize = if sec.virtual_size != 0 {
            sec.virtual_size.max(sec.size_of_raw_data)
        } else {
            sec.size_of_raw_data
        };
        if rva >= sec.virtual_address && rva < sec.virtual_address.saturating_add(vsize) {
            let delta = rva - sec.virtual_address;
            if delta >= sec.size_of_raw_data {
                return None; // Nằm trong phần BSS zero-fill, không có byte vật lý trên đĩa
            }
            let file_off = (sec.pointer_to_raw_data as usize).checked_add(delta as usize)?;
            return (file_off < file_bytes.len()).then_some(file_off);
        }
    }
    None
}

fn read_file_cstr_at_rva<'a>(
    file_bytes: &'a [u8],
    headers: &PeParsedHeaders,
    rva: u32,
    max_len: usize,
) -> Result<&'a str, &'static str> {
    let start = rva_to_file_offset(file_bytes, headers, rva)
        .ok_or("Chuỗi tên DLL/API trong Import Directory có RVA không hợp lệ!")?;
    let max_avail = file_bytes.len() - start;
    let limit = max_avail.min(max_len);
    let slice = &file_bytes[start..start + limit];
    let end = slice
        .iter()
        .position(|&b| b == 0)
        .ok_or("Chuỗi tên DLL/API trong Import Directory thiếu ký tự kết thúc NULL!")?;
    if end == 0 {
        return Err("Chuỗi tên DLL/API trong Import Directory bị rỗng!");
    }
    core::str::from_utf8(&slice[..end])
        .map_err(|_| "Tên DLL/API trong Import Directory không phải chuỗi UTF-8/ASCII hợp lệ!")
}

fn read_unmapped_u16(
    file_bytes: &[u8],
    headers: &PeParsedHeaders,
    rva: u32,
) -> Result<u16, &'static str> {
    let mut b = [0u8; 2];
    for i in 0..2u32 {
        let byte_rva = rva.checked_add(i).ok_or("Tràn số RVA khi đọc u16!")?;
        if byte_rva >= headers.size_of_image {
            return Err("RVA vượt quá SizeOfImage khi đọc u16!");
        }
        b[i as usize] = rva_to_file_offset(file_bytes, headers, byte_rva)
            .map(|off| file_bytes[off])
            .unwrap_or(0);
    }
    Ok(u16::from_le_bytes(b))
}

fn read_unmapped_u32(
    file_bytes: &[u8],
    headers: &PeParsedHeaders,
    rva: u32,
) -> Result<u32, &'static str> {
    let mut b = [0u8; 4];
    for i in 0..4u32 {
        let byte_rva = rva.checked_add(i).ok_or("Tràn số RVA khi đọc u32!")?;
        if byte_rva >= headers.size_of_image {
            return Err("RVA vượt quá SizeOfImage khi đọc u32!");
        }
        b[i as usize] = rva_to_file_offset(file_bytes, headers, byte_rva)
            .map(|off| file_bytes[off])
            .unwrap_or(0);
    }
    Ok(u32::from_le_bytes(b))
}

fn read_unmapped_u64(
    file_bytes: &[u8],
    headers: &PeParsedHeaders,
    rva: u32,
) -> Result<u64, &'static str> {
    let mut b = [0u8; 8];
    for i in 0..8u32 {
        let byte_rva = rva.checked_add(i).ok_or("Tràn số RVA khi đọc u64!")?;
        if byte_rva >= headers.size_of_image {
            return Err("RVA vượt quá SizeOfImage khi đọc u64!");
        }
        b[i as usize] = rva_to_file_offset(file_bytes, headers, byte_rva)
            .map(|off| file_bytes[off])
            .unwrap_or(0);
    }
    Ok(u64::from_le_bytes(b))
}

/// Quét toàn bộ bảng `Import Directory` trực tiếp trên `file_bytes` (không cần cấp phát hay map trang)
/// để kiểm tra phụ thuộc DLL và API của một tệp `PE32` hoặc `PE32+`.
pub fn inspect_pe_imports<'a, F>(
    file_bytes: &'a [u8],
    headers: &PeParsedHeaders,
    mut on_import: F,
) -> Result<usize, &'static str>
where
    F: FnMut(PeImportEntry<'a>) -> Result<(), &'static str>,
{
    let dir = headers.data_directories[IMAGE_DIRECTORY_ENTRY_IMPORT];
    if dir.virtual_address == 0 || dir.size == 0 {
        return Ok(0);
    }
    if dir.virtual_address >= headers.size_of_image {
        return Err("Import Directory RVA nằm ngoài SizeOfImage!");
    }

    let mut total_imports = 0usize;
    let max_descs = ((dir.size as usize) / size_of::<ImageImportDescriptor>()).min(4096);
    if max_descs == 0 {
        return Err("Import Directory có kích thước nhỏ hơn 1 ImageImportDescriptor (20 bytes)!");
    }

    for desc_idx in 0..max_descs {
        let desc_rva = dir
            .virtual_address
            .checked_add((desc_idx * size_of::<ImageImportDescriptor>()) as u32)
            .ok_or("Tràn số RVA của ImageImportDescriptor!")?;
        if desc_rva.saturating_add(20) > headers.size_of_image {
            return Err("ImageImportDescriptor vượt ra ngoài SizeOfImage!");
        }

        let oft = read_unmapped_u32(file_bytes, headers, desc_rva)?;
        let tds = read_unmapped_u32(file_bytes, headers, desc_rva + 4)?;
        let fwd = read_unmapped_u32(file_bytes, headers, desc_rva + 8)?;
        let name_rva = read_unmapped_u32(file_bytes, headers, desc_rva + 12)?;
        let ft = read_unmapped_u32(file_bytes, headers, desc_rva + 16)?;

        if oft == 0 && tds == 0 && fwd == 0 && name_rva == 0 && ft == 0 {
            break;
        }
        if name_rva == 0 || ft == 0 {
            return Err("ImageImportDescriptor thiếu RVA tên DLL hoặc FirstThunk (IAT)!");
        }

        let dll_name = read_file_cstr_at_rva(file_bytes, headers, name_rva, 128)?;
        let ilt_base = if oft != 0 { oft } else { ft };
        let ptr_size = headers.arch.pointer_size() as u32;

        for slot in 0..16384u32 {
            let ilt_rva = ilt_base
                .checked_add(slot * ptr_size)
                .ok_or("Tràn số RVA trong Import Lookup Table!")?;
            let iat_rva = ft
                .checked_add(slot * ptr_size)
                .ok_or("Tràn số RVA trong Import Address Table!")?;
            if iat_rva.checked_add(ptr_size).map_or(true, |e| e > headers.size_of_image) {
                return Err("Ô IAT vượt ra ngoài SizeOfImage!");
            }

            let symbol = match headers.arch {
                PeArch::Pe32 => {
                    let thunk = read_unmapped_u32(file_bytes, headers, ilt_rva)?;
                    if thunk == 0 {
                        break;
                    }
                    if (thunk & 0x8000_0000) != 0 {
                        ImportSymbol::Ordinal((thunk & 0xFFFF) as u16)
                    } else {
                        let ibn_rva = thunk & 0x7FFF_FFFF;
                        let hint = read_unmapped_u16(file_bytes, headers, ibn_rva)?;
                        let fn_name = read_file_cstr_at_rva(file_bytes, headers, ibn_rva + 2, 256)?;
                        ImportSymbol::Name {
                            hint,
                            name: fn_name,
                        }
                    }
                }
                PeArch::Pe64 => {
                    let thunk = read_unmapped_u64(file_bytes, headers, ilt_rva)?;
                    if thunk == 0 {
                        break;
                    }
                    if (thunk & 0x8000_0000_0000_0000) != 0 {
                        ImportSymbol::Ordinal((thunk & 0xFFFF) as u16)
                    } else {
                        let ibn_rva64 = thunk & 0x7FFF_FFFF_FFFF_FFFF;
                        if ibn_rva64 >= headers.size_of_image as u64 {
                            return Err("RVA của IMAGE_IMPORT_BY_NAME vượt quá SizeOfImage!");
                        }
                        let ibn_rva = ibn_rva64 as u32;
                        let hint = read_unmapped_u16(file_bytes, headers, ibn_rva)?;
                        let fn_name = read_file_cstr_at_rva(file_bytes, headers, ibn_rva + 2, 256)?;
                        ImportSymbol::Name {
                            hint,
                            name: fn_name,
                        }
                    }
                }
            };

            on_import(PeImportEntry {
                dll_name,
                symbol,
                iat_rva,
            })?;
            total_imports += 1;
        }
    }

    Ok(total_imports)
}

fn read_mapped_cstr<'b, A: PeAddressSpace>(
    target: &A,
    image_base: u64,
    aligned_image_size: u64,
    rva: u64,
    buf: &'b mut [u8],
) -> Result<&'b str, &'static str> {
    if rva >= aligned_image_size {
        return Err("Chuỗi Import trong ảnh đã ánh xạ có RVA vượt quá SizeOfImage!");
    }
    let max_len = ((aligned_image_size - rva) as usize).min(buf.len());
    let mut len = 0usize;
    let mut found_nul = false;
    while len < max_len {
        let mut ch = [0u8; 1];
        target.read_bytes(image_base + rva + len as u64, &mut ch)?;
        if ch[0] == 0 {
            found_nul = true;
            break;
        }
        buf[len] = ch[0];
        len += 1;
    }
    if !found_nul {
        return Err("Chuỗi tên DLL/API trong ảnh PE thiếu ký tự kết thúc NULL!");
    }
    if len == 0 {
        return Err("Chuỗi tên DLL/API trong ảnh PE bị rỗng!");
    }
    core::str::from_utf8(&buf[..len])
        .map_err(|_| "Tên DLL/API trong ảnh PE không phải UTF-8/ASCII hợp lệ!")
}

/// Nạp toàn diện tệp `PE32` hoặc `PE32+` vào không gian địa chỉ `target`:
/// 1. Xác thực Header, Section và dải địa chỉ User (`2 GiB` cho PE32, `512 GiB` cho PE32+).
/// 2. Ánh xạ PE Headers (`R + NX`) và các Section theo đúng quyền `W` / `X` (`NX`).
/// 3. Áp dụng bảng **Base Relocation (`.reloc`)** nếu `load_base_override` khác `preferred_image_base`.
/// 4. Phân giải bảng **Import Directory** qua callback `resolve_import` và ghi địa chỉ hàm vào **IAT**.
pub fn load_pe_into_address_space<A, R>(
    file_bytes: &[u8],
    target: &mut A,
    load_base_override: Option<u64>,
    mut resolve_import: R,
) -> Result<PeMappedSummary, &'static str>
where
    A: PeAddressSpace,
    R: FnMut(&str, ImportSymbol<'_>) -> Result<u64, &'static str>,
{
    let headers = parse_pe_headers(file_bytes)?;
    let actual_base = load_base_override.unwrap_or(headers.preferred_image_base);
    if (actual_base & 0xFFF) != 0 {
        return Err("Địa chỉ ImageBase nạp PE phải căn lề trang 4 KiB!");
    }

    let aligned_image_size = align_up_4k(headers.size_of_image as u64)?;
    validate_pe_user_range(actual_base, aligned_image_size, headers.arch)?;

    let need_reloc = actual_base != headers.preferred_image_base;
    if need_reloc && (headers.characteristics & IMAGE_FILE_RELOCS_STRIPPED) != 0 {
        return Err(
            "File PE đã bị lược bỏ bảng .reloc (RELOCS_STRIPPED), không thể nạp lệch ImageBase!",
        );
    }

    // 1. Ánh xạ và chép vùng PE Headers ở chế độ chỉ đọc + không thực thi (R + NX)
    let headers_copy_len = (headers.size_of_headers as usize).min(file_bytes.len());
    let header_aligned = align_up_4k(headers_copy_len as u64)?;
    let mut page_off = 0u64;
    while page_off < header_aligned {
        target.map_page(actual_base + page_off, false, false)?;
        page_off += 4096;
    }
    if headers_copy_len > 0 {
        target.write_bytes(actual_base, &file_bytes[..headers_copy_len])?;
    }

    // 2. Ánh xạ và chép dữ liệu từng Section theo đúng cờ quyền hạn (R / W / X)
    for i in 0..headers.section_count {
        let sec = read_section_header(file_bytes, &headers, i)?;
        let sec_rva = sec.virtual_address as u64;
        let vsize = if sec.virtual_size != 0 {
            sec.virtual_size as u64
        } else {
            sec.size_of_raw_data as u64
        };
        if vsize == 0 {
            continue;
        }

        let sec_virt_start = actual_base
            .checked_add(sec_rva)
            .ok_or("Tràn số địa chỉ ảo Section!")?;
        let sec_virt_end = sec_virt_start
            .checked_add(vsize)
            .ok_or("Tràn số giới hạn cuối Section!")?;
        let map_start = sec_virt_start & !0xFFFu64;
        let map_end = align_up_4k(sec_virt_end)?;

        let writable = (sec.characteristics & IMAGE_SCN_MEM_WRITE) != 0;
        let executable = (sec.characteristics & IMAGE_SCN_MEM_EXECUTE) != 0;

        let mut p = map_start;
        while p < map_end {
            target.map_page(p, writable, executable)?;
            p += 4096;
        }

        if sec.size_of_raw_data > 0 {
            let raw_ptr = sec.pointer_to_raw_data as usize;
            let available = file_bytes.len().saturating_sub(raw_ptr);
            let max_sec_bytes = if sec.virtual_size != 0 {
                (sec.size_of_raw_data.min(sec.virtual_size)) as usize
            } else {
                sec.size_of_raw_data as usize
            };
            let copy_len = max_sec_bytes.min(available);
            if copy_len > 0 {
                target.write_bytes(sec_virt_start, &file_bytes[raw_ptr..raw_ptr + copy_len])?;
            }
        }
    }

    // 3. Xử lý Base Relocation (.reloc, Data Directory [5]) khi nạp lệch ImageBase
    let mut relocations_applied = 0usize;
    if need_reloc {
        let reloc_dir = headers.data_directories[IMAGE_DIRECTORY_ENTRY_BASERELOC];
        if reloc_dir.virtual_address != 0 && reloc_dir.size > 0 {
            let reloc_base_rva = reloc_dir.virtual_address as u64;
            let reloc_total = reloc_dir.size as u64;
            let reloc_end = reloc_base_rva
                .checked_add(reloc_total)
                .ok_or("Tràn số phạm vi bảng .reloc!")?;
            if reloc_end > aligned_image_size {
                return Err("Bảng Base Relocation (.reloc) vượt ra ngoài SizeOfImage!");
            }

            let delta_u64 = actual_base.wrapping_sub(headers.preferred_image_base);
            let mut cursor = 0u64;
            while cursor < reloc_total {
                if reloc_total - cursor < size_of::<ImageBaseRelocation>() as u64 {
                    return Err("Khối ImageBaseRelocation bị cắt cụt (< 8 bytes)!");
                }
                let mut hdr_bytes = [0u8; 8];
                target.read_bytes(actual_base + reloc_base_rva + cursor, &mut hdr_bytes)?;
                let page_rva = u32::from_le_bytes([
                    hdr_bytes[0],
                    hdr_bytes[1],
                    hdr_bytes[2],
                    hdr_bytes[3],
                ]) as u64;
                let block_size = u32::from_le_bytes([
                    hdr_bytes[4],
                    hdr_bytes[5],
                    hdr_bytes[6],
                    hdr_bytes[7],
                ]) as u64;

                // Khối đệm 0 ở cuối thư mục .reloc
                if page_rva == 0 && block_size == 0 {
                    break;
                }
                if block_size < 8 || (block_size & 1) != 0 || cursor + block_size > reloc_total {
                    return Err("Kích thước khối ImageBaseRelocation trong .reloc không hợp lệ!");
                }

                let entry_count = (block_size - 8) / 2;
                for e in 0..entry_count {
                    let mut entry_bytes = [0u8; 2];
                    target.read_bytes(
                        actual_base + reloc_base_rva + cursor + 8 + e * 2,
                        &mut entry_bytes,
                    )?;
                    let entry = u16::from_le_bytes(entry_bytes);
                    let rel_type = entry >> 12;
                    let rel_offset = (entry & 0x0FFF) as u64;
                    let patch_rva = page_rva + rel_offset;

                    match rel_type {
                        IMAGE_REL_BASED_ABSOLUTE => {}
                        IMAGE_REL_BASED_HIGH => {
                            if patch_rva + 2 > aligned_image_size {
                                return Err("Địa chỉ vá .reloc (HIGH) vượt quá SizeOfImage!");
                            }
                            let mut b = [0u8; 2];
                            target.read_bytes(actual_base + patch_rva, &mut b)?;
                            let old = u16::from_le_bytes(b);
                            let patched = old.wrapping_add(((delta_u64 >> 16) & 0xFFFF) as u16);
                            target.write_bytes(actual_base + patch_rva, &patched.to_le_bytes())?;
                            relocations_applied += 1;
                        }
                        IMAGE_REL_BASED_LOW => {
                            if patch_rva + 2 > aligned_image_size {
                                return Err("Địa chỉ vá .reloc (LOW) vượt quá SizeOfImage!");
                            }
                            let mut b = [0u8; 2];
                            target.read_bytes(actual_base + patch_rva, &mut b)?;
                            let old = u16::from_le_bytes(b);
                            let patched = old.wrapping_add((delta_u64 & 0xFFFF) as u16);
                            target.write_bytes(actual_base + patch_rva, &patched.to_le_bytes())?;
                            relocations_applied += 1;
                        }
                        IMAGE_REL_BASED_HIGHLOW => {
                            if patch_rva + 4 > aligned_image_size {
                                return Err("Địa chỉ vá .reloc (HIGHLOW) vượt quá SizeOfImage!");
                            }
                            let mut b = [0u8; 4];
                            target.read_bytes(actual_base + patch_rva, &mut b)?;
                            let old = u32::from_le_bytes(b);
                            let patched = old.wrapping_add(delta_u64 as u32);
                            target.write_bytes(actual_base + patch_rva, &patched.to_le_bytes())?;
                            relocations_applied += 1;
                        }
                        IMAGE_REL_BASED_DIR64 => {
                            if patch_rva + 8 > aligned_image_size {
                                return Err("Địa chỉ vá .reloc (DIR64) vượt quá SizeOfImage!");
                            }
                            let mut b = [0u8; 8];
                            target.read_bytes(actual_base + patch_rva, &mut b)?;
                            let old = u64::from_le_bytes(b);
                            let patched = old.wrapping_add(delta_u64);
                            target.write_bytes(actual_base + patch_rva, &patched.to_le_bytes())?;
                            relocations_applied += 1;
                        }
                        _ => {
                            return Err(
                                "Loại Base Relocation trong bảng .reloc không được hỗ trợ!",
                            );
                        }
                    }
                }

                cursor += block_size;
            }
        }
    }

    // 4. Phân giải Import Directory (Data Directory [1]) và ghi địa chỉ hàm vào bảng IAT
    let mut imports_resolved = 0usize;
    let import_dir = headers.data_directories[IMAGE_DIRECTORY_ENTRY_IMPORT];
    if import_dir.virtual_address != 0 && import_dir.size > 0 {
        let import_base_rva = import_dir.virtual_address as u64;
        if import_base_rva >= aligned_image_size {
            return Err("Import Directory RVA nằm ngoài SizeOfImage!");
        }
        let max_descs =
            ((import_dir.size as usize) / size_of::<ImageImportDescriptor>()).min(4096);
        if max_descs == 0 {
            return Err("Import Directory có kích thước nhỏ hơn 20 bytes!");
        }

        let ptr_size = headers.arch.pointer_size() as u64;
        let mut dll_buf = [0u8; 128];
        let mut fn_buf = [0u8; 256];

        for desc_idx in 0..max_descs {
            let desc_rva = import_base_rva + (desc_idx * size_of::<ImageImportDescriptor>()) as u64;
            if desc_rva + 20 > aligned_image_size {
                return Err("ImageImportDescriptor vượt ra ngoài SizeOfImage!");
            }

            let mut raw_desc = [0u8; 20];
            target.read_bytes(actual_base + desc_rva, &mut raw_desc)?;
            let desc: ImageImportDescriptor = unsafe {
                core::ptr::read_unaligned(raw_desc.as_ptr() as *const ImageImportDescriptor)
            };

            if desc.original_first_thunk == 0
                && desc.time_date_stamp == 0
                && desc.forwarder_chain == 0
                && desc.name == 0
                && desc.first_thunk == 0
            {
                break;
            }
            if desc.name == 0 || desc.first_thunk == 0 {
                return Err("ImageImportDescriptor thiếu RVA tên DLL hoặc FirstThunk (IAT)!");
            }

            let dll_name = read_mapped_cstr(
                target,
                actual_base,
                aligned_image_size,
                desc.name as u64,
                &mut dll_buf,
            )?;

            let ilt_base = if desc.original_first_thunk != 0 {
                desc.original_first_thunk as u64
            } else {
                desc.first_thunk as u64
            };
            let iat_base = desc.first_thunk as u64;

            for slot in 0..16384u64 {
                let ilt_rva = ilt_base + slot * ptr_size;
                let iat_rva = iat_base + slot * ptr_size;
                if ilt_rva + ptr_size > aligned_image_size
                    || iat_rva + ptr_size > aligned_image_size
                {
                    return Err("Bảng ILT/IAT trong Import Directory vượt quá SizeOfImage!");
                }

                match headers.arch {
                    PeArch::Pe32 => {
                        let mut b = [0u8; 4];
                        target.read_bytes(actual_base + ilt_rva, &mut b)?;
                        let thunk = u32::from_le_bytes(b);
                        if thunk == 0 {
                            break;
                        }
                        let resolved = if (thunk & 0x8000_0000) != 0 {
                            let ordinal = (thunk & 0xFFFF) as u16;
                            resolve_import(dll_name, ImportSymbol::Ordinal(ordinal))?
                        } else {
                            let ibn_rva = (thunk & 0x7FFF_FFFF) as u64;
                            if ibn_rva + 3 > aligned_image_size {
                                return Err("IMAGE_IMPORT_BY_NAME vượt quá SizeOfImage!");
                            }
                            let mut hb = [0u8; 2];
                            target.read_bytes(actual_base + ibn_rva, &mut hb)?;
                            let hint = u16::from_le_bytes(hb);
                            let fn_name = read_mapped_cstr(
                                target,
                                actual_base,
                                aligned_image_size,
                                ibn_rva + 2,
                                &mut fn_buf,
                            )?;
                            resolve_import(
                                dll_name,
                                ImportSymbol::Name {
                                    hint,
                                    name: fn_name,
                                },
                            )?
                        };
                        if resolved > u32::MAX as u64 {
                            return Err(
                                "Địa chỉ hàm API nạp cho tiến trình PE32 vượt quá giới hạn 32-bit!",
                            );
                        }
                        target
                            .write_bytes(actual_base + iat_rva, &(resolved as u32).to_le_bytes())?;
                        imports_resolved += 1;
                    }
                    PeArch::Pe64 => {
                        let mut b = [0u8; 8];
                        target.read_bytes(actual_base + ilt_rva, &mut b)?;
                        let thunk = u64::from_le_bytes(b);
                        if thunk == 0 {
                            break;
                        }
                        let resolved = if (thunk & 0x8000_0000_0000_0000) != 0 {
                            let ordinal = (thunk & 0xFFFF) as u16;
                            resolve_import(dll_name, ImportSymbol::Ordinal(ordinal))?
                        } else {
                            let ibn_rva = thunk & 0x7FFF_FFFF_FFFF_FFFF;
                            if ibn_rva + 3 > aligned_image_size {
                                return Err("IMAGE_IMPORT_BY_NAME vượt quá SizeOfImage!");
                            }
                            let mut hb = [0u8; 2];
                            target.read_bytes(actual_base + ibn_rva, &mut hb)?;
                            let hint = u16::from_le_bytes(hb);
                            let fn_name = read_mapped_cstr(
                                target,
                                actual_base,
                                aligned_image_size,
                                ibn_rva + 2,
                                &mut fn_buf,
                            )?;
                            resolve_import(
                                dll_name,
                                ImportSymbol::Name {
                                    hint,
                                    name: fn_name,
                                },
                            )?
                        };
                        target.write_bytes(actual_base + iat_rva, &resolved.to_le_bytes())?;
                        imports_resolved += 1;
                    }
                }
            }
        }
    }

    let entry_point = actual_base
        .checked_add(headers.entry_point_rva as u64)
        .ok_or("Tràn số khi tính địa chỉ ảo EntryPoint!")?;

    Ok(PeMappedSummary {
        arch: headers.arch,
        entry_point,
        image_base: actual_base,
        preferred_image_base: headers.preferred_image_base,
        size_of_image: headers.size_of_image as u64,
        section_count: headers.section_count,
        relocations_applied,
        imports_resolved,
        subsystem: headers.subsystem,
    })
}
