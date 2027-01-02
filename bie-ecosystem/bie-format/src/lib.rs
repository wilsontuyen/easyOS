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
mod sha512;
pub use sha256::Sha256;
pub use sha512::Sha512;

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
    /// Trường chữ ký Ed25519 toàn 0 (tệp chưa được ký).
    NotSigned,
    /// Chữ ký Ed25519 không hợp lệ (sai hoặc tệp đã bị sửa đổi sau khi ký).
    InvalidSignature,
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
    //! Chữ ký Ed25519 chuẩn RFC 8032, thuần `core` (không phụ thuộc crate ngoài).
    //!
    //! `BieHeader.signature_ed25519` lưu 64 byte chữ ký; tất 0 nghĩa là chưa ký.
    //! Thông điệp được ký là 96 byte đầu của tệp `.BIE` (`file[0..96]`, chứa
    //! magic, version, arch, flags, cap_mask, entry, base, image_size, counts và
    //! payload_sha256), và chữ ký nằm tại `file[96..160]`.

    use super::{parse_bie, BieError, Sha512};

    /// Số arco của curve (p = 2^255 - 19), 4 limbs little-endian (u64).
    const P_LIMBS: [u64; 4] = [
        0xFFFF_FFFF_FFFF_FFED,
        0xFFFF_FFFF_FFFF_FFFF,
        0xFFFF_FFFF_FFFF_FFFF,
        0x7FFF_FFFF_FFFF_FFFF,
    ];

    /// Lệnh bậc của điểm cơ sở l, 4 limbs little-endian (u64).
    const L_LIMBS: [u64; 4] = [
        0x5812_631A_5CF5_D3ED,
        0x14DE_F9DE_A2F7_9CD6,
        0x0000_0000_0000_0000,
        0x1000_0000_0000_0000,
    ];

    /// p - 2 (dùng để nghịch đảo Fermat: a^(p-2)).
    const P_MINUS_2_BYTES: [u8; 32] = [
        0xEB, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F,
    ];

    /// (p + 3) / 8 = 2^252 - 2 (dùng trong căn bậc 2, p ≡ 5 mod 8).
    const SQRT_EXP1_BYTES: [u8; 32] = [
        0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x0F,
    ];

    /// (p - 1) / 4 = 2^253 - 5 (căn bậc 2 của -1).
    const SQRT_EXP2_BYTES: [u8; 32] = [
        0xFB, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x1F,
    ];

    /// Điểm cơ sở Ed25519 (y = 4/5 mod p, mã hóa little-endian, bit dấu x = 0).
    const BASEPOINT_BYTES: [u8; 32] = [
        0x58, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
        0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
        0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
        0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
    ];

    // ---------------------------------------------------------------------------
    // Số trên trường GF(p), p = 2^255 - 19. Mỗi phần tử là 4 limbs u64 LE,
    // luôn được chuẩn hóa về [0, p).
    // ---------------------------------------------------------------------------

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Fe([u64; 4]);

    impl Fe {
        const ZERO: Fe = Fe([0, 0, 0, 0]);
        const ONE: Fe = Fe([1, 0, 0, 0]);
        const TWO: Fe = Fe([2, 0, 0, 0]);
    }

    fn fe_is_zero(f: &Fe) -> bool {
        f.0[0] == 0 && f.0[1] == 0 && f.0[2] == 0 && f.0[3] == 0
    }

    fn fe_eq(a: &Fe, b: &Fe) -> bool {
        a.0 == b.0
    }

    /// `true` nếu phần tử là "âm" (bit thấp nhất của mã hóa LE = 1).
    fn fe_is_negative(f: &Fe) -> bool {
        f.0[0] & 1 == 1
    }

    fn fe_ge_p(f: &Fe) -> bool {
        for i in (0..4).rev() {
            if f.0[i] != P_LIMBS[i] {
                return f.0[i] > P_LIMBS[i];
            }
        }
        true // bằng p
    }

    /// `f = f - p` (yêu cầu f >= p).
    fn fe_sub_p(f: &mut Fe) {
        let mut borrow: i128 = 0;
        for i in 0..4 {
            let cur = f.0[i] as i128 - P_LIMBS[i] as i128 - borrow;
            if cur < 0 {
                f.0[i] = (cur + (1i128 << 64)) as u64;
                borrow = 1;
            } else {
                f.0[i] = cur as u64;
                borrow = 0;
            }
        }
        debug_assert_eq!(borrow, 0);
    }

    /// Chuẩn hóa f về [0, p) (f < 2^256 + nhỏ, cần tối đa 2 lần trừ p).
    fn fe_reduce_to_p(f: &mut Fe) {
        while fe_ge_p(f) {
            fe_sub_p(f);
        }
    }

    fn fe_from_bytes(b: &[u8; 32]) -> Fe {
        let mut l = [0u64; 4];
        for i in 0..4 {
            let base = i * 8;
            l[i] = u64::from_le_bytes([b[base], b[base + 1], b[base + 2], b[base + 3], b[base + 4], b[base + 5], b[base + 6], b[base + 7]]);
        }
        let mut f = Fe(l);
        fe_reduce_to_p(&mut f);
        f
    }

    fn fe_to_bytes(f: &Fe) -> [u8; 32] {
        // f đã < p, xuất trực tiếp (không cần trừ p nữa).
        let mut out = [0u8; 32];
        for i in 0..4 {
            out[i * 8..i * 8 + 8].copy_from_slice(&f.0[i].to_le_bytes());
        }
        out
    }

    fn fe_add(a: &Fe, b: &Fe) -> Fe {
        let mut r = [0u64; 4];
        let mut carry: u128 = 0;
        for i in 0..4 {
            let cur = a.0[i] as u128 + b.0[i] as u128 + carry;
            r[i] = cur as u64;
            carry = cur >> 64;
        }
        // carry (trọng số 2^256 ≡ 38) nếu có.
        if carry != 0 {
            let mut acc = 38u128;
            for i in 0..4 {
                let cur = r[i] as u128 + acc;
                r[i] = cur as u64;
                acc = cur >> 64;
                if acc == 0 {
                    break;
                }
            }
        }
        let mut f = Fe(r);
        fe_reduce_to_p(&mut f);
        f
    }

    fn fe_sub(a: &Fe, b: &Fe) -> Fe {
        let mut r = [0u64; 4];
        let mut borrow: i128 = 0;
        for i in 0..4 {
            let cur = a.0[i] as i128 - b.0[i] as i128 - borrow;
            if cur < 0 {
                r[i] = (cur + (1i128 << 64)) as u64;
                borrow = 1;
            } else {
                r[i] = cur as u64;
                borrow = 0;
            }
        }
        if borrow != 0 {
            // f âm -> cộng p
            let mut carry: u128 = 0;
            for i in 0..4 {
                let cur = r[i] as u128 + P_LIMBS[i] as u128 + carry;
                r[i] = cur as u64;
                carry = cur >> 64;
            }
        }
        Fe(r)
    }

    fn fe_neg(a: &Fe) -> Fe {
        fe_sub(&Fe::ZERO, a)
    }

    /// Nhân hai phần tử trường, chuẩn hóa mod p.
    fn fe_mul(a: &Fe, b: &Fe) -> Fe {
        // Nhân trường com 4 limbs u64, giữ mọi t[k] < 2^64 (carry fit u64
        // vì cur <= t + a[i]*b[j] + carry <= 2^128 - 1).
        let mut t = [0u64; 9];
        for i in 0..4 {
            let mut carry: u64 = 0;
            for j in 0..4 {
                let cur = (t[i + j] as u128)
                    + (a.0[i] as u128) * (b.0[j] as u128)
                    + (carry as u128);
                t[i + j] = cur as u64;
                carry = (cur >> 64) as u64;
            }
            // Lan truyền carry còn lại vào t[i+4] và các limb phía trên.
            let mut k = i + 4;
            while carry != 0 {
                let cur = t[k] as u128 + carry as u128;
                t[k] = cur as u64;
                carry = (cur >> 64) as u64;
                k += 1;
            }
        }
        // t[0..8] mỗi < 2^64; tích < 2^510 nên t[8] = 0. Dùng t[0..8] làm 8 limbs p_lo/p_hi.
        let limbs: [u64; 8] = [t[0], t[1], t[2], t[3], t[4], t[5], t[6], t[7]];
        debug_assert_eq!(t[8], 0);
        fe_reduce8(&limbs)
    }

    /// Reduce một số 512-bit (8 limbs LE) mod p. Vì 2^256 ≡ 38 (mod p):
    /// S = p_lo + p_hi * 38, sau đó fold lại và chuẩn hóa.
    fn fe_reduce8(limbs: &[u64; 8]) -> Fe {
        let mut s = [0u64; 5];
        for i in 0..4 {
            s[i] = limbs[i];
        }
        // s += limbs[4..8] * 38 (trọng số 2^256 ≡ 38).
        for i in 0..4 {
            let hi = limbs[4 + i] as u128;
            if hi == 0 {
                continue;
            }
            let mut acc = hi * 38;
            for j in i..=4 {
                let cur = s[j] as u128 + acc;
                s[j] = cur as u64;
                acc = cur >> 64;
                if acc == 0 {
                    break;
                }
            }
            debug_assert_eq!(acc, 0); // tổng < 2^262, không chảy qua s[4]
        }
        // Fold s[4] (trọng số 2^256 ≡ 38) về các limb thấp.
        let mut acc = s[4] as u128 * 38;
        s[4] = 0;
        for i in 0..4 {
            let cur = s[i] as u128 + acc;
            s[i] = cur as u64;
            acc = cur >> 64;
        }
        // carry thừa (trọng số 2^256) rất nhỏ, fold lại một lần nữa.
        if acc != 0 {
            let mut acc2 = acc as u128 * 38;
            for i in 0..4 {
                if acc2 == 0 {
                    break;
                }
                let cur = s[i] as u128 + acc2;
                s[i] = cur as u64;
                acc2 = cur >> 64;
            }
        }
        let mut f = Fe([s[0], s[1], s[2], s[3]]);
        fe_reduce_to_p(&mut f);
        f
    }

    fn fe_square(a: &Fe) -> Fe {
        fe_mul(a, a)
    }

    /// Lũy thừa f^exp (exp là 32 byte LE, duyệt bit từ MSB).
    fn fe_pow(f: &Fe, exp: &[u8; 32]) -> Fe {
        let mut result = Fe::ONE;
        for byte in exp.iter().rev() {
            for bit in (0..8).rev() {
                result = fe_square(&result);
                if (byte >> bit) & 1 == 1 {
                    result = fe_mul(&result, f);
                }
            }
        }
        result
    }

    /// Nghịch đảo modular (Fermat): a^(p-2). a phải khác 0.
    fn fe_invert(a: &Fe) -> Fe {
        fe_pow(a, &P_MINUS_2_BYTES)
    }

    /// Căn bậc 2 modulo p (p ≡ 5 mod 8). Trả về None nếu không tồn tại.
    fn fe_sqrt(a: &Fe) -> Option<Fe> {
        let x = fe_pow(a, &SQRT_EXP1_BYTES);
        if fe_eq(&fe_square(&x), a) {
            return Some(x);
        }
        let sqrt_neg_one = fe_pow(&Fe::TWO, &SQRT_EXP2_BYTES);
        let x = fe_mul(&x, &sqrt_neg_one);
        if fe_eq(&fe_square(&x), a) {
            return Some(x);
        }
        None
    }

    // ---------------------------------------------------------------------------
    // Scalar mod l (l = lệnh bậc của điểm cơ sở). 4 limbs u64 LE.
    // ---------------------------------------------------------------------------

    fn sc_from_bytes(b: &[u8; 32]) -> [u64; 4] {
        let mut l = [0u64; 4];
        for i in 0..4 {
            let base = i * 8;
            l[i] = u64::from_le_bytes([b[base], b[base + 1], b[base + 2], b[base + 3], b[base + 4], b[base + 5], b[base + 6], b[base + 7]]);
        }
        l
    }

    fn sc_to_bytes(s: &[u64; 4]) -> [u8; 32] {
        let mut out = [0u8; 32];
        for i in 0..4 {
            out[i * 8..i * 8 + 8].copy_from_slice(&s[i].to_le_bytes());
        }
        out
    }

    fn sc_cmp(a: &[u64; 4], b: &[u64; 4]) -> core::cmp::Ordering {
        for i in (0..4).rev() {
            if a[i] != b[i] {
                return if a[i] > b[i] { core::cmp::Ordering::Greater } else { core::cmp::Ordering::Less };
            }
        }
        core::cmp::Ordering::Equal
    }

    fn sc_ge(a: &[u64; 4], b: &[u64; 4]) -> bool {
        matches!(sc_cmp(a, b), core::cmp::Ordering::Greater | core::cmp::Ordering::Equal)
    }

    /// `r = a - b` (yêu cầu a >= b).
    fn sc_sub(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
        let mut r = [0u64; 4];
        let mut borrow: i128 = 0;
        for i in 0..4 {
            let cur = a[i] as i128 - b[i] as i128 - borrow;
            if cur < 0 {
                r[i] = (cur + (1i128 << 64)) as u64;
                borrow = 1;
            } else {
                r[i] = cur as u64;
                borrow = 0;
            }
        }
        debug_assert_eq!(borrow, 0);
        r
    }

    /// Reduce một số 512-bit mod l bằng chia nhị phân.
    fn sc_reduce8(limbs: &[u64; 8]) -> [u64; 4] {
        let mut rem = [0u64; 4];
        for bit in (0..512usize).rev() {
            // rem <<= 1
            let mut carry: u128 = 0;
            for i in 0..4 {
                let cur = (rem[i] as u128) << 1 | carry;
                rem[i] = cur as u64;
                carry = cur >> 64;
            }
            // rem |= bit (bit 0 đã được đặt bằng 0 sau dịch, set trực tiếp)
            let bit_val = (limbs[bit / 64] >> (bit % 64)) & 1;
            rem[0] |= bit_val;
            if sc_ge(&rem, &L_LIMBS) {
                rem = sc_sub(&rem, &L_LIMBS);
            }
        }
        rem
    }

    /// `(a * b) mod l`.
    fn sc_mul_mod(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
        let mut t = [0u64; 9];
        for i in 0..4 {
            let mut carry: u64 = 0;
            for j in 0..4 {
                let cur = (t[i + j] as u128)
                    + (a[i] as u128) * (b[j] as u128)
                    + (carry as u128);
                t[i + j] = cur as u64;
                carry = (cur >> 64) as u64;
            }
            let mut k = i + 4;
            while carry != 0 {
                let cur = t[k] as u128 + carry as u128;
                t[k] = cur as u64;
                carry = (cur >> 64) as u64;
                k += 1;
            }
        }
        let limbs: [u64; 8] = [t[0], t[1], t[2], t[3], t[4], t[5], t[6], t[7]];
        debug_assert_eq!(t[8], 0);
        sc_reduce8(&limbs)
    }

    /// `(a + b) mod l`.
    fn sc_add_mod(a: &[u64; 4], b: &[u64; 4]) -> [u64; 4] {
        let mut r = [0u64; 4];
        let mut carry: u128 = 0;
        for i in 0..4 {
            let cur = a[i] as u128 + b[i] as u128 + carry;
            r[i] = cur as u64;
            carry = cur >> 64;
        }
        if carry != 0 || sc_ge(&r, &L_LIMBS) {
            // r < 2l, trừ l một lần nếu cần
            if sc_ge(&r, &L_LIMBS) {
                r = sc_sub(&r, &L_LIMBS);
            }
        }
        r
    }

    // ---------------------------------------------------------------------------
    // Điểm trên đường cong Ed25519 (tọa độ mở rộng X:Y:Z:T, a = -1).
    // ---------------------------------------------------------------------------

    /// d = -121665/121666 mod p (tham số cong Edward, a = -1).
    fn curve_d() -> Fe {
        fe_mul(
            &fe_neg(&Fe([121665, 0, 0, 0])),
            &fe_invert(&Fe([121666, 0, 0, 0])),
        )
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Pt {
        x: Fe,
        y: Fe,
        z: Fe,
        t: Fe,
    }

    const PT_IDENTITY: Pt = Pt {
        x: Fe([0, 0, 0, 0]),
        y: Fe([1, 0, 0, 0]),
        z: Fe([1, 0, 0, 0]),
        t: Fe([0, 0, 0, 0]),
    };

    /// Cộng hai điểm (công thức thống nhất, đúng cả khi p1 == p2). `d` là tham số
    /// cong (không phải 2d).
    fn pt_add(d: &Fe, p1: &Pt, p2: &Pt) -> Pt {
        let a = fe_mul(&p1.x, &p2.x);
        let b = fe_mul(&p1.y, &p2.y);
        let c = fe_mul(&fe_mul(&p1.t, &p2.t), d);
        let d_ = fe_mul(&p1.z, &p2.z);
        let e = fe_sub(
            &fe_sub(&fe_mul(&fe_add(&p1.x, &p1.y), &fe_add(&p2.x, &p2.y)), &a),
            &b,
        );
        let f = fe_sub(&d_, &c);
        let g = fe_add(&d_, &c);
        let h = fe_add(&b, &a); // a_curve = -1 => h = b - (-1)*a = b + a
        Pt {
            x: fe_mul(&e, &f),
            y: fe_mul(&g, &h),
            z: fe_mul(&f, &g),
            t: fe_mul(&e, &h),
        }
    }

    /// Nhân Standard scalar (double-and-add, bit MSB → LSB). `p` là điểm cần nhân.
    fn pt_scalar_mul(d: &Fe, scalar: &[u64; 4], p: &Pt) -> Pt {
        let mut result = PT_IDENTITY;
        let addend = *p;
        // Duyệt 256 bit từ MSB (bit 255) xuống bit 0.
        for bit in (0..256usize).rev() {
            result = pt_add(d, &result, &result);
            let bit_val = (scalar[bit / 64] >> (bit % 64)) & 1;
            if bit_val == 1 {
                result = pt_add(d, &result, &addend);
            }
        }
        result
    }

    /// Mã hóa điểm về 32 byte: y (có bit cao của byte31 = dấu của x).
    fn pt_encode(p: &Pt) -> [u8; 32] {
        let zinvert = fe_invert(&p.z);
        let y = fe_mul(&p.y, &zinvert);
        let x = fe_mul(&p.x, &zinvert);
        let mut out = fe_to_bytes(&y);
        if fe_is_negative(&x) {
            out[31] |= 0x80;
        }
        out
    }

    /// Giải mã (điều áp) 32 byte thành điểm. None nếu không hợp lệ.
    fn pt_decode(bytes: &[u8; 32]) -> Option<Pt> {
        let sign = (bytes[31] >> 7) & 1;
        let mut yb = *bytes;
        yb[31] &= 0x7F;
        let y = fe_from_bytes(&yb);
        // Chuẩn hóa kiểm tra: giá trị mã hóa phải đã là bentuk reduced (< p).
        if fe_to_bytes(&y) != yb {
            return None;
        }
        let yy = fe_square(&y);
        let yy1 = fe_sub(&yy, &Fe::ONE);
        let d = curve_d();
        let den = fe_add(&Fe::ONE, &fe_mul(&d, &yy));
        if fe_is_zero(&den) {
            return None;
        }
        let x2 = fe_mul(&yy1, &fe_invert(&den));
        let x = fe_sqrt(&x2)?;
        // RFC 8032 §5.1.3: x = 0 và sign = 1 là không hợp lệ (điểm không xác định duy nhất).
        if fe_is_zero(&x) && sign == 1 {
            return None;
        }
        // Đảm bảo dấu x khớp với sign bit: nếu fe_is_negative(x) != sign thì x = -x.
        let x = if fe_is_negative(&x) != (sign == 1) {
            fe_neg(&x)
        } else {
            x
        };
        let t = fe_mul(&x, &y);
        Some(Pt { x, y, z: Fe::ONE, t })
    }

    fn pt_eq_affine(a: &Pt, b: &Pt) -> bool {
        let a_invz = fe_invert(&a.z);
        let b_invz = fe_invert(&b.z);
        let ax = fe_mul(&a.x, &a_invz);
        let ay = fe_mul(&a.y, &a_invz);
        let bx = fe_mul(&b.x, &b_invz);
        let by = fe_mul(&b.y, &b_invz);
        fe_eq(&ax, &bx) && fe_eq(&ay, &by)
    }

    // ---------------------------------------------------------------------------
    // Khóa & ký/xác thực (RFC 8032).
    // ---------------------------------------------------------------------------

    /// Làm volgens khóa bí mật (RFC 8032 §5.1.5).
    fn clamp_secret(a: &mut [u8; 32]) {
        a[0] &= 248;
        a[31] &= 127;
        a[31] |= 64;
    }

    /// Đ츨 ra khóa công khai từ khóa bí mật 32 byte.
    pub fn secret_to_public(secret_key: &[u8; 32]) -> [u8; 32] {
        let h = Sha512::hash(secret_key);
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&h[0..32]);
        clamp_secret(&mut digest);
        let a = sc_from_bytes(&digest);
        let d = curve_d();
        let base = pt_decode(&BASEPOINT_BYTES).expect("điểm cơ sở phải giải mã được");
        let pub_point = pt_scalar_mul(&d, &a, &base);
        pt_encode(&pub_point)
    }

    /// Ký `message` bằng `secret_key` (32 byte), trả về chữ ký 64 byte.
    pub fn sign_message(secret_key: &[u8; 32], message: &[u8]) -> [u8; 64] {
        let h = Sha512::hash(secret_key);
        let mut digest = [0u8; 32];
        digest.copy_from_slice(&h[0..32]);
        clamp_secret(&mut digest);
        let a = sc_from_bytes(&digest);
        let d = curve_d();
        let base = pt_decode(&BASEPOINT_BYTES).expect("điểm cơ sở phải giải mã được");
        let pub_point = pt_scalar_mul(&d, &a, &base);
        let pub_bytes = pt_encode(&pub_point);

        // r = SHA-512(prefix || message) mod l, prefix = h[32..64] (RFC 8032 §5.1.6).
        let mut hasher = Sha512::new();
        hasher.update(&h[32..64]);
        hasher.update(message);
        let r_digest = hasher.finalize();
        let r_limbs: [u64; 8] = [
            u64::from_le_bytes([r_digest[0], r_digest[1], r_digest[2], r_digest[3], r_digest[4], r_digest[5], r_digest[6], r_digest[7]]),
            u64::from_le_bytes([r_digest[8], r_digest[9], r_digest[10], r_digest[11], r_digest[12], r_digest[13], r_digest[14], r_digest[15]]),
            u64::from_le_bytes([r_digest[16], r_digest[17], r_digest[18], r_digest[19], r_digest[20], r_digest[21], r_digest[22], r_digest[23]]),
            u64::from_le_bytes([r_digest[24], r_digest[25], r_digest[26], r_digest[27], r_digest[28], r_digest[29], r_digest[30], r_digest[31]]),
            u64::from_le_bytes([r_digest[32], r_digest[33], r_digest[34], r_digest[35], r_digest[36], r_digest[37], r_digest[38], r_digest[39]]),
            u64::from_le_bytes([r_digest[40], r_digest[41], r_digest[42], r_digest[43], r_digest[44], r_digest[45], r_digest[46], r_digest[47]]),
            u64::from_le_bytes([r_digest[48], r_digest[49], r_digest[50], r_digest[51], r_digest[52], r_digest[53], r_digest[54], r_digest[55]]),
            u64::from_le_bytes([r_digest[56], r_digest[57], r_digest[58], r_digest[59], r_digest[60], r_digest[61], r_digest[62], r_digest[63]]),
        ];
        let r = sc_reduce8(&r_limbs);
        let r_point = pt_scalar_mul(&d, &r, &base);
        let r_bytes = pt_encode(&r_point);

        // h2 = SHA-512(r_bytes || pub_bytes || message) mod l.
        let mut hasher2 = Sha512::new();
        hasher2.update(&r_bytes);
        hasher2.update(&pub_bytes);
        hasher2.update(message);
        let h2_digest = hasher2.finalize();
        let h2_limbs: [u64; 8] = [
            u64::from_le_bytes([h2_digest[0], h2_digest[1], h2_digest[2], h2_digest[3], h2_digest[4], h2_digest[5], h2_digest[6], h2_digest[7]]),
            u64::from_le_bytes([h2_digest[8], h2_digest[9], h2_digest[10], h2_digest[11], h2_digest[12], h2_digest[13], h2_digest[14], h2_digest[15]]),
            u64::from_le_bytes([h2_digest[16], h2_digest[17], h2_digest[18], h2_digest[19], h2_digest[20], h2_digest[21], h2_digest[22], h2_digest[23]]),
            u64::from_le_bytes([h2_digest[24], h2_digest[25], h2_digest[26], h2_digest[27], h2_digest[28], h2_digest[29], h2_digest[30], h2_digest[31]]),
            u64::from_le_bytes([h2_digest[32], h2_digest[33], h2_digest[34], h2_digest[35], h2_digest[36], h2_digest[37], h2_digest[38], h2_digest[39]]),
            u64::from_le_bytes([h2_digest[40], h2_digest[41], h2_digest[42], h2_digest[43], h2_digest[44], h2_digest[45], h2_digest[46], h2_digest[47]]),
            u64::from_le_bytes([h2_digest[48], h2_digest[49], h2_digest[50], h2_digest[51], h2_digest[52], h2_digest[53], h2_digest[54], h2_digest[55]]),
            u64::from_le_bytes([h2_digest[56], h2_digest[57], h2_digest[58], h2_digest[59], h2_digest[60], h2_digest[61], h2_digest[62], h2_digest[63]]),
        ];
        let h2 = sc_reduce8(&h2_limbs);

        // s = (r + h2 * a) mod l.
        let ha = sc_mul_mod(&h2, &a);
        let s = sc_add_mod(&r, &ha);

        let mut sig = [0u8; 64];
        sig[0..32].copy_from_slice(&r_bytes);
        sig[32..64].copy_from_slice(&sc_to_bytes(&s));
        sig
    }

    /// Lỗi khi xác thực chữ ký Ed25519.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Error {
        /// Chữ ký không hợp lệ.
        InvalidSignature,
        /// Khóa công khai không hợp lệ.
        InvalidPublicKey,
    }

    /// Xác thực chữ ký Ed25519 của `message` bằng `public_key`.
    pub fn verify_signature(
        public_key: &[u8; 32],
        message: &[u8],
        signature: &[u8; 64],
    ) -> Result<(), Error> {
        // Khóa công khai tất 0 không hợp lệ.
        if public_key == &[0u8; 32] {
            return Err(Error::InvalidPublicKey);
        }
        let d = curve_d();
        let base = pt_decode(&BASEPOINT_BYTES).expect("điểm cơ sở phải giải mã được");
        let a_pt = pt_decode(public_key).ok_or(Error::InvalidPublicKey)?;
        let r_pt = pt_decode(
            &signature[0..32]
                .try_into()
                .map_err(|_| Error::InvalidSignature)?,
        )
        .ok_or(Error::InvalidSignature)?;
        let s = sc_from_bytes(&signature[32..64].try_into().map_err(|_| Error::InvalidSignature)?);
        if sc_ge(&s, &L_LIMBS) {
            return Err(Error::InvalidSignature);
        }
        // h = SHA-512(R_bytes || A_bytes || message) mod l.
        let mut hasher = Sha512::new();
        hasher.update(&signature[0..32]);
        hasher.update(public_key);
        hasher.update(message);
        let digest = hasher.finalize();
        let h_limbs: [u64; 8] = [
            u64::from_le_bytes([digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7]]),
            u64::from_le_bytes([digest[8], digest[9], digest[10], digest[11], digest[12], digest[13], digest[14], digest[15]]),
            u64::from_le_bytes([digest[16], digest[17], digest[18], digest[19], digest[20], digest[21], digest[22], digest[23]]),
            u64::from_le_bytes([digest[24], digest[25], digest[26], digest[27], digest[28], digest[29], digest[30], digest[31]]),
            u64::from_le_bytes([digest[32], digest[33], digest[34], digest[35], digest[36], digest[37], digest[38], digest[39]]),
            u64::from_le_bytes([digest[40], digest[41], digest[42], digest[43], digest[44], digest[45], digest[46], digest[47]]),
            u64::from_le_bytes([digest[48], digest[49], digest[50], digest[51], digest[52], digest[53], digest[54], digest[55]]),
            u64::from_le_bytes([digest[56], digest[57], digest[58], digest[59], digest[60], digest[61], digest[62], digest[63]]),
        ];
        let h = sc_reduce8(&h_limbs);

        // Kiểm tra s*B == R + h*A.
        let left = pt_scalar_mul(&d, &s, &base);
        let h_a = pt_scalar_mul(&d, &h, &a_pt);
        let right = pt_add(&d, &r_pt, &h_a);
        if pt_eq_affine(&left, &right) {
            Ok(())
        } else {
            Err(Error::InvalidSignature)
        }
    }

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

    /// Xác thực chữ ký Ed25519 của tệp `.BIE` v1.
    ///
    /// Gọi `parse_bie(file)`, kiểm tra đã ký, rồi xác thực chữ ký `file[96..160]`
    /// trên thông điệp `file[0..96]`.
    pub fn verify_bie(file: &[u8], pubkey: &[u8; 32]) -> Result<(), BieError> {
        let _parsed = parse_bie(file).map_err(|e| e)?;
        let signature = &_parsed.header.signature_ed25519;
        if !is_signed(signature) {
            return Err(BieError::NotSigned);
        }
        verify_signature(pubkey, &file[0..96], signature)
            .map_err(|_| BieError::InvalidSignature)?;
        Ok(())
    }

    #[cfg(test)]
    mod ed25519_tests {
        use super::*;

        // RFC 8032, test vector 1 (khóa bí mật).
        const RFC_SK: [u8; 32] = [
            0x9d, 0x61, 0xb1, 0x9d, 0xef, 0xfd, 0x5a, 0x60,
            0xba, 0x84, 0x4a, 0xf4, 0x92, 0xec, 0x2c, 0xc4,
            0x44, 0x49, 0xc5, 0x69, 0x7b, 0x32, 0x69, 0x19,
            0x70, 0x3b, 0xac, 0x03, 0x1c, 0xae, 0x7f, 0x60,
        ];

        #[test]
        fn secret_to_public_roundtrip() {
            let pk = secret_to_public(&RFC_SK);
            // Khóa công khai phải giải mã được và mã hóa ngược lại trùng.
            let pt = pt_decode(&pk).expect("khóa công khai phải giải mã được");
            assert_eq!(pt_encode(&pt), pk);
            // Ký với RFC_SK rồi xác thực bằng khóa công khai suy daraus phải thành công.
            let msg = b"Hello Ed25519!";
            let sig = sign_message(&RFC_SK, msg);
            assert!(verify_signature(&pk, msg, &sig).is_ok());
        }

        #[test]
        fn sign_verify_roundtrip() {
            let msg = b"Hello Ed25519!";
            let sig = sign_message(&RFC_SK, msg);
            let pk = secret_to_public(&RFC_SK);
            assert!(verify_signature(&pk, msg, &sig).is_ok());
            // Thông điệp khác -> thất bại.
            assert!(verify_signature(&pk, b"another message", &sig).is_err());
            // Chữ ký bị thay đổi 1 bit -> thất bại.
            let mut bad = sig;
            bad[0] ^= 0x01;
            assert!(verify_signature(&pk, msg, &bad).is_err());
            // Khóa công khai sai -> thất bại.
            let wrong_pk = secret_to_public(&[0x43u8; 32]);
            assert_ne!(wrong_pk, pk);
            assert!(verify_signature(&wrong_pk, msg, &sig).is_err());
            // Khóa công khai tất 0 -> thất bại.
            assert!(verify_signature(&[0u8; 32], msg, &sig).is_err());
        }

        #[test]
        fn decode_then_encode_is_identity() {
            let pk = secret_to_public(&RFC_SK);
            let pt = pt_decode(&pk).expect("khóa công khai RFC phải giải mã được");
            let enc = pt_encode(&pt);
            assert_eq!(enc, pk);
        }

        #[test]
        fn rfc8032_test_vector_1() {
            // RFC 8032 §7.1 Test Vector 1, message rỗng.
            const EXPECTED_PK: [u8; 32] = [
                0xd7, 0x5a, 0x98, 0x01, 0x82, 0xb1, 0x0a, 0xb7,
                0xd5, 0x4b, 0xfe, 0xd3, 0xc9, 0x64, 0x07, 0x3a,
                0x0e, 0xe1, 0x72, 0xf3, 0xda, 0xa6, 0x23, 0x25,
                0xaf, 0x02, 0x1a, 0x68, 0xf7, 0x07, 0x51, 0x1a,
            ];
            const EXPECTED_SIG: [u8; 64] = [
                0xe5, 0x56, 0x43, 0x00, 0xc3, 0x60, 0xac, 0x72,
                0x90, 0x86, 0xe2, 0xcc, 0x80, 0x6e, 0x82, 0x8a,
                0x84, 0x87, 0x7f, 0x1e, 0xb8, 0xe5, 0xd9, 0x74,
                0xd8, 0x73, 0xe0, 0x65, 0x22, 0x49, 0x01, 0x55,
                0x5f, 0xb8, 0x82, 0x15, 0x90, 0xa3, 0x3b, 0xac,
                0xc6, 0x1e, 0x39, 0x70, 0x1c, 0xf9, 0xb4, 0x6b,
                0xd2, 0x5b, 0xf5, 0xf0, 0x59, 0x5b, 0xbe, 0x24,
                0x65, 0x51, 0x41, 0x43, 0x8e, 0x7a, 0x10, 0x0b,
            ];

            // secret_to_public(RFC_SK) phải khớp chính xác pk công khai của RFC.
            let pk = secret_to_public(&RFC_SK);
            assert_eq!(pk, EXPECTED_PK);

            // Chữ ký RFC trên thông điệp rỗng phải xác thực được.
            assert!(verify_signature(&EXPECTED_PK, b"", &EXPECTED_SIG).is_ok());

            // Thông điệp khác -> thất bại.
            assert!(verify_signature(&EXPECTED_PK, b"message", &EXPECTED_SIG).is_err());
        }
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
        // Khóa công khai tất 0 không hợp lệ.
        assert_eq!(
            ed25519::verify_signature(&[0u8; 32], b"", &sig),
            Err(ed25519::Error::InvalidPublicKey)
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

    /// Xây dựng một tệp `.BIE` đơn giản, hợp lệ, chưa ký (dùng cho các test ký).
    fn build_unsigned_bie() -> Vec<u8> {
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
        full
    }

    #[test]
    fn verify_bie_signed_valid_passes() {
        let mut full = build_unsigned_bie();
        let sk: [u8; 32] = [0x42; 32];
        let pk = ed25519::secret_to_public(&sk);
        let sig = ed25519::sign_message(&sk, &full[0..96]);
        full[96..160].copy_from_slice(&sig);
        assert!(ed25519::verify_bie(&full, &pk).is_ok());
    }

    #[test]
    fn verify_bie_tampered_payload_fails() {
        let mut full = build_unsigned_bie();
        let sk: [u8; 32] = [0x42; 32];
        let pk = ed25519::secret_to_public(&sk);
        let sig = ed25519::sign_message(&sk, &full[0..96]);
        full[96..160].copy_from_slice(&sig);
        // Đổi 1 bit dữ liệu payload -> SHA-256 payload không khớp.
        let payload_offset = (BIE_HEADER_SIZE + BIE_SECTION_SIZE) as usize;
        full[payload_offset] ^= 0x01;
        assert!(ed25519::verify_bie(&full, &pk).is_err());
    }

    #[test]
    fn verify_bie_tampered_header_fails() {
        let mut full = build_unsigned_bie();
        let sk: [u8; 32] = [0x42; 32];
        let pk = ed25519::secret_to_public(&sk);
        let sig = ed25519::sign_message(&sk, &full[0..96]);
        full[96..160].copy_from_slice(&sig);
        // Đổi 1 bit trong vùng đã ký (cap_mask tại byte 16) -> chữ ký sai.
        full[16] ^= 0x01;
        assert!(ed25519::verify_bie(&full, &pk).is_err());
    }

    #[test]
    fn verify_bie_unsigned_fails() {
        let full = build_unsigned_bie();
        let pk = ed25519::secret_to_public(&[0x42u8; 32]);
        assert_eq!(ed25519::verify_bie(&full, &pk), Err(BieError::NotSigned));
    }

    #[test]
    fn verify_bie_wrong_pubkey_fails() {
        let mut full = build_unsigned_bie();
        let sk: [u8; 32] = [0x42; 32];
        let pk = ed25519::secret_to_public(&sk);
        let sig = ed25519::sign_message(&sk, &full[0..96]);
        full[96..160].copy_from_slice(&sig);
        assert!(ed25519::verify_bie(&full, &pk).is_ok());
        let wrong_pk = ed25519::secret_to_public(&[0x43u8; 32]);
        assert!(ed25519::verify_bie(&full, &wrong_pk).is_err());
    }
}
