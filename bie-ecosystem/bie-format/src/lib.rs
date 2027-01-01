//! Định dạng tệp `.BIE` v1 (Binary Interface Executable).
//!
//! Chuẩn dùng chung giữa `bie-studio` (công cụ phân tích/chuyển đổi đa nền
//! trên Windows/Linux/macOS) và nhân Easy OS (`.BIE` Loader).
//!
//! - `#![no_std]`, không phụ thuộc crate bên ngoài (SHA-256 tự viết thuần `core`).
//! - Tất cả số nguyên trong tệp lưu **Little-Endian**.
//! - Xem thêm: `docs/ADR-010-bie-format-and-studio.md` (§4, §6), `AI_RULES.md` (§5, §6).
//!
//! # Bố cục tệp `.BIE` v1
//!
//! ```text
//! +0   BieHeader (160 byte)
//!      +0  magic          [u8; 4]  = *b"BIE\0"
//!      +4  version        u32      = 1
//!      +8  arch           u32      (1 = x86_32, 2 = x86_64)
//!      +12 flags          u32
//!      +16 cap_mask       u32      (Zero-Trust: VFS=1, UI=2, Net=4)
//!      +20 entry_vaddr    u64
//!      +28 preferred_base u64
//!      +36 image_size     u64
//!      +44 section_count  u32
//!      +48 import_count   u32
//!      +52 reloc_count    u32
//!      +56 reserved       [u8; 8]
//!      +64 payload_sha256 [u8; 32]
//!      +96 signature_ed25519 [u8; 64] (tất 0 = chưa ký)
//! +160 BieSection[section_count] (40 byte / mục)
//! +...   BieImport[import_count]   (16 byte / mục)
//! +...   BieReloc[reloc_count]     (16 byte / mục)
//! +...   dữ liệu section + metadata tùy chọn
//! ```
//!
//! `payload_sha256` là mã băm SHA-256 nối các payload section (theo thứ tự bảng
//! section, mỗi mục lấy `file_size` byte từ `file_offset`). Loader nhân phải
//! kiểm tra mã băm này trước khi ánh xạ section.

#![cfg_attr(not(test), no_std)]

mod sha256;
pub use sha256::Sha256;

pub mod perms {
    //! Quyền truy cập section (`BieSection.perms`).
    pub const READ: u64 = 1;
    pub const WRITE: u64 = 2;
    pub const EXEC: u64 = 4;
}

pub mod cap_mask {
    //! Bit quyền hạn Zero-Trust (`BieHeader.cap_mask`).
    pub const VFS: u32 = 1 << 0;
    pub const UI: u32 = 1 << 1;
    pub const NET: u32 = 1 << 2;
    /// Tất cả bit được biết đến trong v1.
    pub const ALL: u32 = VFS | UI | NET;
}

pub mod service {
    //! Nhóm dịch vụ Easy OS Native ABI (`BieImport.service_id`).
    pub const EASY_SYS: u16 = 0x0001; // thoát, nhường CPU, thời gian, thông tin tiến trình
    pub const EASY_MEM: u16 = 0x0002; // cấp/giải phóng trang (tuân thủ W^X)
    pub const EASY_VFS: u16 = 0x0003; // mở/đọc/ghi/seek/liet kê qua Vfs
    pub const EASY_UI: u16 = 0x0004; // cửa sổ, hộp thoại, sự kiện phím/chuột
    pub const EASY_NET: u16 = 0x0005; // socket TCP/UDP, phân giải DNS
}

pub mod reloc {
    //! Loại relocation (`BieReloc.ty`).
    /// Công cộng giá trị 64-bit tại địa chỉ: `*patch += delta`
    /// (tương đương `IMAGE_REL_BASED_DIR64` của PE).
    pub const ABS64: u16 = 1;
}

pub mod call_conv {
    //! Gọi chuẩn (`BieImport.call_conv`).
    pub const CDECL: u8 = 0;
    pub const STDCALL: u8 = 1;
    pub const SYSV64: u8 = 2;
    pub const WIN64: u8 = 3;
}

/// Mã kiến trúc CPU trong `BieHeader.arch`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BieArch {
    /// x86 32-bit (PE32 / I386, IA-32e Compatibility Mode, CS=0x2B).
    X86_32 = 1,
    /// x86_64 64-bit (PE32+ / AMD64, CS=0x23).
    X86_64 = 2,
}

impl core::fmt::Display for BieArch {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::X86_32 => f.write_str("x86_32"),
            Self::X86_64 => f.write_str("x86_64"),
        }
    }
}

impl BieArch {
    pub const fn from_u32(v: u32) -> Option<Self> {
        match v {
            1 => Some(Self::X86_32),
            2 => Some(Self::X86_64),
            _ => None,
        }
    }
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
    /// Kích thước con trỏ (byte) theo kiến trúc.
    pub const fn pointer_size(self) -> usize {
        match self {
            Self::X86_32 => 4,
            Self::X86_64 => 8,
        }
    }
}

/// Chữ ký magic của tệp `.BIE` v1: `"BIE\0"`.
pub const BIE_MAGIC: [u8; 4] = *b"BIE\0";
/// Phiên bản định dạng hiện tại.
pub const BIE_VERSION: u32 = 1;
/// Kích thước cố định của `BieHeader` (byte).
pub const BIE_HEADER_SIZE: usize = 160;
/// Kích thước cố định của mỗi `BieSection` (byte).
pub const BIE_SECTION_SIZE: usize = 40;
/// Kích thước cố định của mỗi `BieImport` (byte).
pub const BIE_IMPORT_SIZE: usize = 16;
/// Kích thước cố định của mỗi `BieReloc` (byte).
pub const BIE_RELOC_SIZE: usize = 16;
/// Kích thước chữ ký Ed25519 (byte) trong `BieHeader`.
pub const ED25519_SIG_SIZE: usize = 64;
/// Chữ ký magic của khối metadata icon tùy chọn (đặt ở cuối tệp, sau payload section).
pub const BIE_ICON_MAGIC: [u8; 4] = *b"BIEI";
/// Kích thước cố định của footer khối icon (byte): magic(4) + width(2) + height(2) + data_len(4) + crc32(4).
pub const BIE_ICON_FOOTER_SIZE: usize = 16;

/// Mã băm CRC32 (đa thức 0xEDB88320, dạng reflected). Không phụ thuộc crate ngoài.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    crc ^ 0xFFFF_FFFF
}

/// Trích xuất dữ liệu icon RGBA từ khối metadata `BIEI` ở cuối tệp `.BIE`.
/// Trả về `(width, height, pixel_data)` nếu tìm thấy và xác thực CRC32 thành công.
/// Hàm này `#![no_std]`, không cấp phát heap.
pub fn extract_icon_rgba(file: &[u8]) -> Option<(u16, u16, &[u8])> {
    if file.len() < BIE_ICON_FOOTER_SIZE {
        return None;
    }
    let footer_start = file.len() - BIE_ICON_FOOTER_SIZE;
    let footer = &file[footer_start..];
    if &footer[0..4] != BIE_ICON_MAGIC {
        return None;
    }
    let width = u16::from_le_bytes([footer[4], footer[5]]);
    let height = u16::from_le_bytes([footer[6], footer[7]]);
    let data_len = u32::from_le_bytes([footer[8], footer[9], footer[10], footer[11]]);
    let expected_crc = u32::from_le_bytes([footer[12], footer[13], footer[14], footer[15]]);

    let data_start = footer_start.checked_sub(data_len as usize)?;
    if data_start > footer_start {
        return None;
    }
    let pixel_data = file.get(data_start..footer_start)?;
    if pixel_data.len() != data_len as usize {
        return None;
    }
    if crc32(pixel_data) != expected_crc {
        return None;
    }

    Some((width, height, pixel_data))
}

// Kiểm tra thời gian biên dịch cho kích thước bố cục.
const _: () = {
    assert!(BIE_HEADER_SIZE == 160);
    assert!(BIE_SECTION_SIZE == 40);
    assert!(BIE_IMPORT_SIZE == 16);
    assert!(BIE_RELOC_SIZE == 16);
    assert!(BIE_HEADER_SIZE
        + 4 * BIE_SECTION_SIZE
        + 4 * BIE_IMPORT_SIZE
        + 4 * BIE_RELOC_SIZE
        <= 4096);
};

/// Số section tối đa được bảng header v1 chứa.
pub const MAX_SECTIONS: usize = 256;
/// Số mục import tối đa.
pub const MAX_IMPORTS: usize = 16384;
/// Số mục relocation tối đa.
pub const MAX_RELOCS: usize = 262144;

/// Trường của `BieHeader` sau khi giải mã (magic cố định `BIE\0` không lưu lại).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BieHeaderFields {
    pub version: u32,
    pub arch: BieArch,
    pub flags: u32,
    pub cap_mask: u32,
    pub entry_vaddr: u64,
    pub preferred_base: u64,
    pub image_size: u64,
    pub section_count: u32,
    pub import_count: u32,
    pub reloc_count: u32,
    pub payload_sha256: [u8; 32],
    pub signature_ed25519: [u8; 64],
}

/// Một section trong tệp `.BIE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BieSection {
    pub vaddr: u64,
    pub vsize: u64,
    pub file_offset: u64,
    pub file_size: u64,
    pub perms: u64,
}

impl BieSection {
    /// Trái phép `W^X`: section đồng thời `WRITE` và `EXEC`.
    pub const fn is_wx_violation(self) -> bool {
        (self.perms & perms::WRITE) != 0 && (self.perms & perms::EXEC) != 0
    }

    /// Kiểm tra tính hợp lệ cơ bản của section so với độ dài tệp, `preferred_base`
    /// và `image_end = preferred_base + image_size`.
    pub fn validate(
        self,
        file_len: u64,
        preferred_base: u64,
        image_end: u64,
    ) -> Result<(), BieError> {
        if self.perms & !(perms::READ | perms::WRITE | perms::EXEC) != 0 {
            return Err(BieError::InvalidSectionPerms);
        }
        if self.file_size > self.vsize {
            return Err(BieError::SectionFileSizeLargerThanVsize);
        }
        let file_end = self
            .file_offset
            .checked_add(self.file_size)
            .ok_or(BieError::SectionOffsetOverflow)?;
        if file_end > file_len {
            return Err(BieError::SectionBeyondFile);
        }
        if self.vaddr & 0xFFF != 0 {
            return Err(BieError::SectionVaddrNotAligned);
        }
        if self.vaddr < preferred_base {
            return Err(BieError::SectionBelowPreferredBase);
        }
        let mem_end = self
            .vaddr
            .checked_add(self.vsize)
            .ok_or(BieError::SectionVaddrOverflow)?;
        if mem_end > image_end {
            return Err(BieError::SectionBeyondImage);
        }
        Ok(())
    }
}

/// Một mục nhập Import trong bảng `BieImport`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BieImport {
    pub service_id: u16,
    pub fn_id: u16,
    /// Địa chỉ ảo trong quá trình người dùng cần điền (patch).
    pub patch_vaddr: u64,
    pub call_conv: u8,
}

/// Một mục Relocation trong bảng `BieReloc`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BieReloc {
    /// Offset RVA (tương đối từ `preferred_base`) đến địa chỉ chứa giá trị cần vá.
    pub offset: u64,
    pub ty: u16,
}

/// Kết quả phân tích một tệp `.BIE` v1 (thông tin header + số lượng bảng).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedBie {
    pub header: BieHeaderFields,
    pub section_count: usize,
    pub import_count: usize,
    pub reloc_count: usize,
}

/// Lỗi khi phân tích/xác thực tệp `.BIE` v1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BieError {
    /// Tệp quá ngắn, không chứa đủ `BieHeader` (160 byte).
    FileTooSmall,
    /// Chữ ký magic không phải `BIE\0`.
    BadMagic,
    /// Phiên bản định dạng không hỗ trợ (v1 hy vọng `version = 1`).
    UnsupportedVersion(u32),
    /// Mã kiến trúc CPU không phải 1 (x86_32) hoặc 2 (x86_64).
    UnknownArch(u32),
    /// Bảng section/import/reloc làm vượt quá kích thước tệp.
    TruncatedTable,
    /// Số lượng mục import/reloc vượt quá giới hạn của chuẩn `.BIE` v1.
    TableLimitExceeded,
    /// `image_size` bằng 0.
    ImageSizeZero,
    /// `preferred_base + image_size` tràn số.
    ImageSizeOverflow,
    /// `entry_vaddr` nằm ngoài khoảng `[preferred_base, preferred_base + image_size)`.
    EntryOutsideImage,
    /// Section bắt đầu dưới `preferred_base`.
    SectionBelowPreferredBase,
    /// Bit `cap_mask` chứa quyền không được biết đến trong v1.
    UnknownCapMask(u32),
    /// Section chứa quyền không xác định (ngoài `READ`/`WRITE`/`EXEC`).
    InvalidSectionPerms,
    /// `file_size` lớn hơn `vsize`.
    SectionFileSizeLargerThanVsize,
    /// `file_offset + file_size` tràn số.
    SectionOffsetOverflow,
    /// Section nằm ngoài phạm vi tệp.
    SectionBeyondFile,
    /// `vaddr` không căn lề 4 KiB.
    SectionVaddrNotAligned,
    /// `vaddr + vsize` tràn số.
    SectionVaddrOverflow,
    /// Section nằm ngoài khoảng `image_size`.
    SectionBeyondImage,
    /// Section đồng thời `WRITE | EXEC` (vi phạm `W^X`).
    WxSection,
    /// Mã băm SHA-256 của payload section không khớp `payload_sha256`.
    Sha256Mismatch,
}

impl ParsedBie {
    /// Vùng byte của bảng Section trong tệp.
    fn section_table_range(&self) -> Result<(usize, usize), BieError> {
        let start = BIE_HEADER_SIZE;
        let end = start.checked_add(
            self.section_count
                .checked_mul(BIE_SECTION_SIZE)
                .ok_or(BieError::TruncatedTable)?,
        )
        .ok_or(BieError::TruncatedTable)?;
        Ok((start, end))
    }

    /// Vùng byte của bảng Import trong tệp (đặt ngay sau bảng Section).
    fn import_table_range(&self) -> Result<(usize, usize), BieError> {
        let (_start, sections_end) = self.section_table_range()?;
        let end = sections_end.checked_add(
            self.import_count
                .checked_mul(BIE_IMPORT_SIZE)
                .ok_or(BieError::TruncatedTable)?,
        )
        .ok_or(BieError::TruncatedTable)?;
        Ok((sections_end, end))
    }

    /// Vùng byte của bảng Relocation trong tệp (đặt ngay sau bảng Import).
    fn reloc_table_range(&self) -> Result<(usize, usize), BieError> {
        let (_start, imports_end) = self.import_table_range()?;
        let end = imports_end.checked_add(
            self.reloc_count
                .checked_mul(BIE_RELOC_SIZE)
                .ok_or(BieError::TruncatedTable)?,
        )
        .ok_or(BieError::TruncatedTable)?;
        Ok((imports_end, end))
    }

    /// Giải mã `BieSection` thứ `index` trực tiếp từ bytes tệp (không cấp phát).
    pub fn section_at(&self, file: &[u8], index: usize) -> Result<BieSection, BieError> {
        if index >= self.section_count {
            return Err(BieError::TruncatedTable);
        }
        let (start, _) = self.section_table_range()?;
        let offset = start.checked_add(
            index
                .checked_mul(BIE_SECTION_SIZE)
                .ok_or(BieError::TruncatedTable)?,
        )
        .ok_or(BieError::TruncatedTable)?;
        let end = offset.checked_add(BIE_SECTION_SIZE).ok_or(BieError::TruncatedTable)?;
        if end > file.len() {
            return Err(BieError::TruncatedTable);
        }
        Ok(BieSection {
            vaddr: read_u64(file, offset)?,
            vsize: read_u64(file, offset + 8)?,
            file_offset: read_u64(file, offset + 16)?,
            file_size: read_u64(file, offset + 24)?,
            perms: read_u64(file, offset + 32)?,
        })
    }

    /// Giải mã `BieImport` thứ `index` trực tiếp từ bytes tệp.
    pub fn import_at(&self, file: &[u8], index: usize) -> Result<BieImport, BieError> {
        if index >= self.import_count {
            return Err(BieError::TruncatedTable);
        }
        let (start, _) = self.import_table_range()?;
        let offset = start.checked_add(
            index
                .checked_mul(BIE_IMPORT_SIZE)
                .ok_or(BieError::TruncatedTable)?,
        )
        .ok_or(BieError::TruncatedTable)?;
        let end = offset.checked_add(BIE_IMPORT_SIZE).ok_or(BieError::TruncatedTable)?;
        if end > file.len() {
            return Err(BieError::TruncatedTable);
        }
        Ok(BieImport {
            service_id: read_u16(file, offset)?,
            fn_id: read_u16(file, offset + 2)?,
            patch_vaddr: read_u64(file, offset + 4)?,
            call_conv: file[offset + 12],
        })
    }

    /// Giải mã `BieReloc` thứ `index` trực tiếp từ bytes tệp.
    pub fn reloc_at(&self, file: &[u8], index: usize) -> Result<BieReloc, BieError> {
        if index >= self.reloc_count {
            return Err(BieError::TruncatedTable);
        }
        let (start, _) = self.reloc_table_range()?;
        let offset = start.checked_add(
            index
                .checked_mul(BIE_RELOC_SIZE)
                .ok_or(BieError::TruncatedTable)?,
        )
        .ok_or(BieError::TruncatedTable)?;
        let end = offset.checked_add(BIE_RELOC_SIZE).ok_or(BieError::TruncatedTable)?;
        if end > file.len() {
            return Err(BieError::TruncatedTable);
        }
        Ok(BieReloc {
            offset: read_u64(file, offset)?,
            ty: read_u16(file, offset + 8)?,
        })
    }
}

/// Giải mã `BieSection` thứ `index` trực tiếp từ bytes tệp (không cấp phát).
pub fn section_at(file: &[u8], index: usize) -> Result<BieSection, BieError> {
    let start = BIE_HEADER_SIZE
        .checked_add(index * BIE_SECTION_SIZE)
        .ok_or(BieError::TruncatedTable)?;
    let end = start.checked_add(BIE_SECTION_SIZE).ok_or(BieError::TruncatedTable)?;
    if end > file.len() {
        return Err(BieError::TruncatedTable);
    }
    Ok(BieSection {
        vaddr: read_u64(file, start)?,
        vsize: read_u64(file, start + 8)?,
        file_offset: read_u64(file, start + 16)?,
        file_size: read_u64(file, start + 24)?,
        perms: read_u64(file, start + 32)?,
    })
}

/// Phân tích và xác thực toàn bộ nội dung tệp `.BIE` v1.
///
/// Kiểm tra: magic, version, arch, phạm vi bảng trong tệp, `image_size` > 0,
/// `entry_vaddr` trong khoảng image, mỗi section (phạm vi tệp, căn 4 KiB,
/// nằm trong image, quyền hợp lệ, không `WRITE | EXEC`), và mã băm SHA-256
/// của payload section.
pub fn parse_bie(file: &[u8]) -> Result<ParsedBie, BieError> {
    if file.len() < BIE_HEADER_SIZE {
        return Err(BieError::FileTooSmall);
    }
    if &file[0..4] != BIE_MAGIC {
        return Err(BieError::BadMagic);
    }
    let version = read_u32(file, 4)?;
    if version != BIE_VERSION {
        return Err(BieError::UnsupportedVersion(version));
    }
    let arch_val = read_u32(file, 8)?;
    let arch = BieArch::from_u32(arch_val).ok_or(BieError::UnknownArch(arch_val))?;
    let flags = read_u32(file, 12)?;
    let cap_mask = read_u32(file, 16)?;
    if cap_mask & !cap_mask::ALL != 0 {
        return Err(BieError::UnknownCapMask(cap_mask));
    }
    let entry_vaddr = read_u64(file, 20)?;
    let preferred_base = read_u64(file, 28)?;
    let image_size = read_u64(file, 36)?;
    if image_size == 0 {
        return Err(BieError::ImageSizeZero);
    }
    let image_end = preferred_base
        .checked_add(image_size)
        .ok_or(BieError::ImageSizeOverflow)?;
    if entry_vaddr < preferred_base || entry_vaddr >= image_end {
        return Err(BieError::EntryOutsideImage);
    }
    let section_count = read_u32(file, 44)? as usize;
    let import_count = read_u32(file, 48)? as usize;
    let reloc_count = read_u32(file, 52)? as usize;

    if section_count > MAX_SECTIONS {
        return Err(BieError::TruncatedTable);
    }
    if import_count > MAX_IMPORTS || reloc_count > MAX_RELOCS {
        return Err(BieError::TableLimitExceeded);
    }
    let sections_end = BIE_HEADER_SIZE
        .checked_add(section_count * BIE_SECTION_SIZE)
        .ok_or(BieError::TruncatedTable)?;
    let imports_end = sections_end
        .checked_add(import_count * BIE_IMPORT_SIZE)
        .ok_or(BieError::TruncatedTable)?;
    let relocs_end = imports_end
        .checked_add(reloc_count * BIE_RELOC_SIZE)
        .ok_or(BieError::TruncatedTable)?;
    if relocs_end > file.len() {
        return Err(BieError::TruncatedTable);
    }

    let file_len = file.len() as u64;
    let mut page_ranges: [(u64, u64); MAX_SECTIONS] = [(0, 0); MAX_SECTIONS];
    let mut page_count = 0usize;
    let mut entry_in_exec_section = false;
    for i in 0..section_count {
        let sec = section_at(file, i)?;
        if sec.is_wx_violation() {
            return Err(BieError::WxSection);
        }
        sec.validate(file_len, preferred_base, image_end)?;

        // Phải có ít nhất một section chứa entry_vaddr và có quyền EXEC.
        if sec.perms & perms::EXEC != 0 {
            let sec_end = sec.vaddr.checked_add(sec.vsize).unwrap_or(0);
            if entry_vaddr >= sec.vaddr && entry_vaddr < sec_end {
                entry_in_exec_section = true;
            }
        }

        // Đảm bảo payload section không chồng lấn vùng bảng (header + section/import/reloc).
        if sec.file_size > 0 && sec.file_offset < relocs_end as u64 {
            return Err(BieError::SectionBeyondFile);
        }

        // Thu dải trang ảo 4 KiB để kiểm tra chồng lấn giữa các section.
        let start_page = sec.vaddr >> 12;
        let end_page = (sec.vaddr.checked_add(sec.vsize).unwrap_or(0) + 4095) >> 12;
        page_ranges[page_count] = (start_page, end_page);
        page_count += 1;
    }
    if section_count == 0 {
        return Err(BieError::ImageSizeZero);
    }
    if !entry_in_exec_section {
        return Err(BieError::EntryOutsideImage);
    }

    // Kiểm tra các section không chồng lấn dải trang ảo 4 KiB với nhau.
    page_ranges[..page_count].sort_unstable();
    for pair in page_ranges[..page_count].windows(2) {
        if pair[1].0 < pair[0].1 {
            return Err(BieError::SectionBeyondImage);
        }
    }

    // Xác thực toàn vẹn: SHA-256 nối các payload section (theo thứ tự bảng section).
    let mut hasher = Sha256::new();
    for i in 0..section_count {
        let sec = section_at(file, i)?;
        let range_start = sec.file_offset as usize;
        let range_end = range_start
            .checked_add(sec.file_size as usize)
            .ok_or(BieError::SectionOffsetOverflow)?;
        hasher.update(&file[range_start..range_end]);
    }
    let digest = hasher.finalize();
    let expected: [u8; 32] = file[64..96]
        .try_into()
        .map_err(|_| BieError::FileTooSmall)?;
    if digest != expected {
        return Err(BieError::Sha256Mismatch);
    }

    Ok(ParsedBie {
        header: BieHeaderFields {
            version,
            arch,
            flags,
            cap_mask,
            entry_vaddr,
            preferred_base,
            image_size,
            section_count: section_count as u32,
            import_count: import_count as u32,
            reloc_count: reloc_count as u32,
            payload_sha256: expected,
            signature_ed25519: file[96..160]
                .try_into()
                .map_err(|_| BieError::FileTooSmall)?,
        },
        section_count,
        import_count,
        reloc_count,
    })
}

fn read_u16(file: &[u8], off: usize) -> Result<u16, BieError> {
    let bytes = file.get(off..off + 2).ok_or(BieError::FileTooSmall)?;
    Ok(u16::from_le_bytes([bytes[0], bytes[1]]))
}

fn read_u32(file: &[u8], off: usize) -> Result<u32, BieError> {
    let bytes = file.get(off..off + 4).ok_or(BieError::FileTooSmall)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn read_u64(file: &[u8], off: usize) -> Result<u64, BieError> {
    let bytes = file.get(off..off + 8).ok_or(BieError::FileTooSmall)?;
    Ok(u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]))
}

pub mod ed25519 {
    //! Khung chữ ký Ed25519 (tùy chọn trong v1).
    //!
    //! `BieHeader.signature_ed25519` lưu 64 byte chữ ký; tất 0 nghĩa là chưa ký.
    //! Xác thực mã hóa thực sự bị hoãn sang công cụ `bie-studio` / phiên bản sau
    //! của nhân (v1 chỉ lưu trữ khung, còn xử lý chữ ký là PLANNED cho 10B/10C).

    /// `true` nếu trường chữ ký không phải toàn 0 (gói `.BIE` đã được ký).
    pub const fn is_signed(signature: &[u8; 64]) -> bool {
        let mut i = 0usize;
        while i < 64 {
            if signature[i] != 0 {
                return true;
            }
            i += 1;
        }
        false
    }

    /// Lỗi khi xác thực chữ ký Ed25519.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Error {
        /// Chức năng xác thực Ed25519 chưa triển khai trong v1.
        NotImplemented,
        /// Chữ ký không hợp lệ.
        InvalidSignature,
        /// Khóa công khai không hợp lệ.
        InvalidPublicKey,
    }

    /// Xác thực chữ ký Ed25519 của `message` bằng `public_key`.
    ///
    /// # Lưu ý (v1)
    /// Trả về `Err(Error::NotImplemented)`: khung chữ ký (64 byte trong
    // `BieHeader`) đã được lưu trữ, còn xác thực mã hóa sẽ được bổ sung khi
    // `bie-studio` ký gói `.BIE` và nhân Easy OS cần kiểm tra trước khi nạp.
    pub fn verify_signature(
        _public_key: &[u8; 32],
        _message: &[u8],
        _signature: &[u8; 64],
    ) -> Result<(), Error> {
        Err(Error::NotImplemented)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_minimal_header(
        arch: u32,
        entry_vaddr: u64,
        preferred_base: u64,
        image_size: u64,
    ) -> [u8; BIE_HEADER_SIZE] {
        let mut h = [0u8; BIE_HEADER_SIZE];
        h[0..4].copy_from_slice(&BIE_MAGIC);
        h[4..8].copy_from_slice(&BIE_VERSION.to_le_bytes());
        h[8..12].copy_from_slice(&arch.to_le_bytes());
        // flags = 0, cap_mask = VFS
        h[16..20].copy_from_slice(&1u32.to_le_bytes());
        h[20..28].copy_from_slice(&entry_vaddr.to_le_bytes());
        h[28..36].copy_from_slice(&preferred_base.to_le_bytes());
        h[36..44].copy_from_slice(&image_size.to_le_bytes());
        h[44..48].copy_from_slice(&1u32.to_le_bytes()); // section_count = 1
        // import_count = 0, reloc_count = 0 (mã mặc định)
        h
    }

    fn build_section(vaddr: u64, vsize: u64, file_offset: u64, file_size: u64, perms: u64) -> [u8; BIE_SECTION_SIZE] {
        let mut s = [0u8; BIE_SECTION_SIZE];
        s[0..8].copy_from_slice(&vaddr.to_le_bytes());
        s[8..16].copy_from_slice(&vsize.to_le_bytes());
        s[16..24].copy_from_slice(&file_offset.to_le_bytes());
        s[24..32].copy_from_slice(&file_size.to_le_bytes());
        s[32..40].copy_from_slice(&perms.to_le_bytes());
        s
    }

    #[test]
    fn parse_valid_x64_bie() {
        let code: [u8; 8] = [0x48, 0xC7, 0xC0, 0x03, 0x00, 0x00, 0x00, 0x00]; // mov rax, 3
        let payload_sha256 = Sha256::hash(&code);
        let mut file = make_minimal_header(2, 0x0000_0000_4000_0000, 0x0000_0000_4000_0000, 4096);
        let payload_offset = (BIE_HEADER_SIZE + BIE_SECTION_SIZE) as u64;
        let section = build_section(
            0x0000_0000_4000_0000,
            4096,
            payload_offset,
            code.len() as u64,
            perms::READ | perms::EXEC,
        );
        file[64..96].copy_from_slice(&payload_sha256);
        let mut full = file.to_vec();
        full.extend_from_slice(&section);
        full.extend_from_slice(&code);

        let parsed = parse_bie(&full).expect("BIE hợp lệ phải parse thành công");
        assert_eq!(parsed.header.arch, BieArch::X86_64);
        assert_eq!(parsed.header.entry_vaddr, 0x0000_0000_4000_0000);
        assert_eq!(parsed.section_count, 1);
        assert_eq!(parsed.import_count, 0);
        assert_eq!(parsed.reloc_count, 0);

        let sec = section_at(&full, 0).expect("section 0");
        assert_eq!(sec.vaddr, 0x0000_0000_4000_0000);
        assert_eq!(sec.vsize, 4096);
        assert_eq!(sec.file_offset, payload_offset);
        assert_eq!(sec.file_size, code.len() as u64);
        assert_eq!(sec.perms, perms::READ | perms::EXEC);
        assert!(!sec.is_wx_violation());
    }

    #[test]
    fn parse_valid_x32_bie() {
        let code: [u8; 5] = [0xB8, 0x02, 0x00, 0x00, 0x00]; // mov eax, 2
        let payload_sha256 = Sha256::hash(&code);
        let mut file = make_minimal_header(1, 0x0000_0000_0040_0000, 0x0000_0000_0040_0000, 0x1000);
        let payload_offset = (BIE_HEADER_SIZE + BIE_SECTION_SIZE) as u64;
        let section = build_section(
            0x0000_0000_0040_0000,
            0x1000,
            payload_offset,
            code.len() as u64,
            perms::READ | perms::EXEC,
        );
        file[64..96].copy_from_slice(&payload_sha256);
        let mut full = file.to_vec();
        full.extend_from_slice(&section);
        full.extend_from_slice(&code);

        let parsed = parse_bie(&full).expect("BIE x86_32 hợp lệ phải parse thành công");
        assert_eq!(parsed.header.arch, BieArch::X86_32);
        assert_eq!(parsed.section_count, 1);

        let sec = section_at(&full, 0).expect("section 0");
        assert_eq!(sec.file_offset, payload_offset);
        assert!(!sec.is_wx_violation());
    }

    #[test]
    fn reject_wx_section() {
        let mut file = make_minimal_header(2, 0x0000_0000_4000_0000, 0x0000_0000_4000_0000, 4096);
        let section = build_section(
            0x0000_0000_4000_0000,
            4096,
            BIE_HEADER_SIZE as u64,
            0,
            perms::WRITE | perms::EXEC,
        );
        file[64..96].copy_from_slice(&[0u8; 32]); // SHA sẽ sai nữa, nhưng W^X phải nỗi trước
        let mut full = file.to_vec();
        full.extend_from_slice(&section);
        match parse_bie(&full) {
            Err(BieError::WxSection) => {}
            other => panic!("Phải từ chối WRITE|EXEC, nhận: {:?}", other),
        }
    }

    #[test]
    fn reject_bad_magic_and_version() {
        let mut file = make_minimal_header(2, 0x0000_0000_4000_0000, 0x0000_0000_4000_0000, 4096);
        file[0] = b'X';
        assert_eq!(parse_bie(&file), Err(BieError::BadMagic));

        let mut file = make_minimal_header(2, 0x0000_0000_4000_0000, 0x0000_0000_4000_0000, 4096);
        file[4..8].copy_from_slice(&2u32.to_le_bytes());
        assert_eq!(
            parse_bie(&file),
            Err(BieError::UnsupportedVersion(2))
        );

        let file = make_minimal_header(9, 0x0000_0000_4000_0000, 0x0000_0000_4000_0000, 4096);
        assert_eq!(parse_bie(&file), Err(BieError::UnknownArch(9)));
    }

    #[test]
    fn reject_sha256_mismatch() {
        let mut file = make_minimal_header(2, 0x0000_0000_4000_0000, 0x0000_0000_4000_0000, 4096);
        file[64..96].copy_from_slice(&[0xFFu8; 32]); // sai hash
        let section = build_section(
            0x0000_0000_4000_0000,
            4096,
            (BIE_HEADER_SIZE + BIE_SECTION_SIZE) as u64,
            0,
            perms::READ | perms::EXEC,
        );
        let mut full = file.to_vec();
        full.extend_from_slice(&section);
        assert_eq!(parse_bie(&full), Err(BieError::Sha256Mismatch));
    }

    #[test]
    fn entry_and_ed25519_frame() {
        // Chưa ký: signature toàn 0 -> is_signed = false
        let sig = [0u8; 64];
        assert!(!ed25519::is_signed(&sig));
        let signed = [0x42u8; 64];
        assert!(ed25519::is_signed(&signed));
        // Xác thực mã hóa v1 hiện chưa triển khai
        assert_eq!(
            ed25519::verify_signature(&[0u8; 32], b"", &sig),
            Err(ed25519::Error::NotImplemented)
        );
    }

    #[test]
    fn crc32_test() {
        // CRC32 của chuỗi rỗng là 0.
        assert_eq!(crc32(&[]), 0);
        // CRC32 của "123456789" là 0xCBF43926 (giá trị chuẩn).
        assert_eq!(crc32(b"123456789"), 0xCBF43926);
        // CRC32 của "a" là 0xE8B7BE43.
        assert_eq!(crc32(b"a"), 0xE8B7BE43);
    }

    #[test]
    fn extract_icon_rgba_test() {
        // Tạo pixel RGBA 32x32 (4096 byte) đơn giản.
        let width: u16 = 32;
        let height: u16 = 32;
        let mut pixels = Vec::with_capacity((width * height * 4) as usize);
        for _ in 0..(width * height) {
            pixels.extend_from_slice(&[0xFF, 0x00, 0x00, 0xFF]); // đỏ
        }
        let crc = crc32(&pixels);

        // Xây dựng tệp: header 160 byte + pixel data + footer 16 byte.
        let mut file = vec![0u8; BIE_HEADER_SIZE];
        file.extend_from_slice(&pixels);
        file.extend_from_slice(&BIE_ICON_MAGIC);
        file.extend_from_slice(&width.to_le_bytes());
        file.extend_from_slice(&height.to_le_bytes());
        file.extend_from_slice(&(pixels.len() as u32).to_le_bytes());
        file.extend_from_slice(&crc.to_le_bytes());

        let (w, h, data) = extract_icon_rgba(&file).expect("phải trích xuất icon");
        assert_eq!(w, width);
        assert_eq!(h, height);
        assert_eq!(data, &pixels);

        // Tệp không có khối icon -> None.
        let no_icon = vec![0u8; BIE_ICON_FOOTER_SIZE];
        assert_eq!(extract_icon_rgba(&no_icon), None);

        // Footer sai magic -> None.
        let mut bad_magic = file.clone();
        bad_magic[file.len() - 16] = b'X';
        assert_eq!(extract_icon_rgba(&bad_magic), None);

        // CRC sai -> None.
        let mut bad_crc = file.clone();
        bad_crc[file.len() - 4] ^= 0xFF;
        assert_eq!(extract_icon_rgba(&bad_crc), None);
    }

    #[test]
    fn parse_valid_bie_with_section_import_reloc() {
        let code: [u8; 8] = [0x48, 0xC7, 0xC0, 0x03, 0x00, 0x00, 0x00, 0x00]; // mov rax, 3
        let payload_sha256 = Sha256::hash(&code);
        let mut file = make_minimal_header(2, 0x0000_0000_4000_0000, 0x0000_0000_4000_0000, 4096);
        // section_count = 1, import_count = 1, reloc_count = 1
        file[44..48].copy_from_slice(&1u32.to_le_bytes());
        file[48..52].copy_from_slice(&1u32.to_le_bytes());
        file[52..56].copy_from_slice(&1u32.to_le_bytes());

        let section_offset = BIE_HEADER_SIZE as u64;
        let import_offset = section_offset + BIE_SECTION_SIZE as u64;
        let reloc_offset = import_offset + BIE_IMPORT_SIZE as u64;
        let payload_offset = reloc_offset + BIE_RELOC_SIZE as u64;

        let section = build_section(
            0x0000_0000_4000_0000,
            4096,
            payload_offset,
            code.len() as u64,
            perms::READ | perms::EXEC,
        );
        let import: [u8; BIE_IMPORT_SIZE] = [
            0x01, 0x00, // service_id = 1 (EASY_SYS)
            0x02, 0x00, // fn_id = 2
            0x00, 0x00, 0x00, 0x40, 0x00, 0x00, 0x00, 0x00, // patch_vaddr = 0x4000_0000
            0x02, // call_conv = SYSV64
            0x00, 0x00, 0x00, // padding
        ];
        let reloc: [u8; BIE_RELOC_SIZE] = [
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // offset RVA = 0 (-> 0x4000_0000)
            0x01, 0x00, // ty = ABS64
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, // padding
        ];

        file[64..96].copy_from_slice(&payload_sha256);
        let mut full = file.to_vec();
        full.extend_from_slice(&section);
        full.extend_from_slice(&import);
        full.extend_from_slice(&reloc);
        full.extend_from_slice(&code);

        let parsed = parse_bie(&full).expect("BIE hợp lệ phải parse thành công");
        assert_eq!(parsed.section_count, 1);
        assert_eq!(parsed.import_count, 1);
        assert_eq!(parsed.reloc_count, 1);

        let sec = parsed.section_at(&full, 0).expect("section 0");
        assert_eq!(sec.vaddr, 0x0000_0000_4000_0000);
        assert_eq!(sec.file_offset, payload_offset);
        assert_eq!(sec.perms, perms::READ | perms::EXEC);

        let imp = parsed.import_at(&full, 0).expect("import 0");
        assert_eq!(imp.service_id, 1);
        assert_eq!(imp.fn_id, 2);
        assert_eq!(imp.patch_vaddr, 0x0000_0000_4000_0000);
        assert_eq!(imp.call_conv, 2);

        let rel = parsed.reloc_at(&full, 0).expect("reloc 0");
        assert_eq!(rel.offset, 0); // RVA = 0 (-> preferred_base + 0 = 0x4000_0000)
        assert_eq!(rel.ty, 1);
    }
}
