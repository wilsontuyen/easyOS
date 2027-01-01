//! Mô hình chung giữa frontend PE/ELF và bộ đóng gói `.BIE` (Chặng 10B).

use bie_format::{self, perms, BieArch, call_conv};
use crate::{elf, pe};

const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const PE_SIG: [u8; 4] = *b"PE\0\0";
const MACHO_MH_MAGIC: [u8; 4] = *b"\xFE\xED\xFA\xCE";
const MACHO_MH_CIGAM: [u8; 4] = *b"\xCE\xFA\xED\xFE";
const MACHO_MH_MAGIC_64: [u8; 4] = *b"\xFE\xED\xFA\xCF";
const MACHO_MH_CIGAM_64: [u8; 4] = *b"\xCF\xFA\xED\xFE";
const MACHO_FAT_MAGIC: [u8; 4] = *b"\xCA\xFE\xBA\xBE";
const MACHO_FAT_CIGAM: [u8; 4] = *b"\xBE\xBA\xFE\xCA";

/// Quyền truy cập của section (bit READ/WRITE/EXEC của `bie_format::perms`).
pub fn perms_of(read: bool, write: bool, exec: bool) -> u64 {
    let mut p = 0u64;
    if read {
        p |= perms::READ;
    }
    if write {
        p |= perms::WRITE;
    }
    if exec {
        p |= perms::EXEC;
    }
    p
}

/// Căn `v` lên bội số của `a` (a phải là lũy thừa của 2).
pub const fn align_up(v: u64, a: u64) -> u64 {
    (v + a - 1) & !(a - 1)
}

/// Một section executabile đã trích xuất từ tệp nguồn (PE/ELF).
#[derive(Debug, Clone)]
pub struct ExeSection {
    pub name: String,
    /// Địa chỉ ảo (VA) tuyệt đối. Đối với PE đây là ImageBase + VirtualAddress.
    pub vaddr: u64,
    pub vsize: u64,
    /// Vị trí payload trong tệp nguồn.
    pub file_offset: u64,
    pub file_size: u64,
    pub perms: u64,
    /// Nội dung payload (ít nhất `file_size` byte).
    pub data: Vec<u8>,
}

/// Một mục nhập import. `service_id` là mã dịch vụ Native ABI Easy OS
/// (`bie_format::service`: EASY_SYS=1, EASY_MEM=2, EASY_VFS=3, EASY_UI=4,
/// EASY_NET=5), ánh xạ từ tên DLL khi đóng gói `.BIE` (xem `bie-studio/cli/src/pack.rs`).
/// `fn_id` là mã hàm deterministik (CRC32 của `"dll!name"`); sổ đăng ký fn_id chính
/// thức dành cho giai đoạn sau.
#[derive(Debug, Clone)]
pub struct ExeImport {
    pub dll: String,
    pub name: String,
    pub patch_vaddr: u64,
    pub call_conv: u8,
}

/// Một mục relocation. `offset` là RVA tính từ `preferred_base`.
#[derive(Debug, Clone)]
pub struct ExeReloc {
    pub offset: u64,
    pub ty: u16,
}

/// Kết quả phân tích một tệp PE32 / PE32+ / ELF64.
#[derive(Debug, Clone)]
pub struct ExeFile {
    pub format: ExeFormat,
    pub arch: BieArch,
    pub entry_vaddr: u64,
    pub preferred_base: u64,
    pub image_size: u64,
    pub sections: Vec<ExeSection>,
    pub imports: Vec<ExeImport>,
    pub relocs: Vec<ExeReloc>,
    /// Ứng dụng .NET (CLR/MSIL) — Easy OS chưa có .NET Runtime, không thể chạy trực tiếp.
    pub is_dotnet: bool,
    /// Dữ liệu icon RGBA 32x32 (4096 byte) trích xuất từ PE `.rsrc`, nếu có.
    pub icon_rgba: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExeFormat {
    Pe32,
    Pe32Plus,
    Elf64,
}

impl ExeFormat {
    pub fn name(&self) -> &'static str {
        match self {
            ExeFormat::Pe32 => "PE32",
            ExeFormat::Pe32Plus => "PE32+",
            ExeFormat::Elf64 => "ELF64",
        }
    }
}

impl ExeFile {
    pub fn image_end(&self) -> Option<u64> {
        self.preferred_base.checked_add(self.image_size)
    }

    pub fn call_conv_default(&self, is_windows_pe: bool) -> u8 {
        match self.arch {
            BieArch::X86_32 => {
                if is_windows_pe {
                    call_conv::STDCALL
                } else {
                    call_conv::CDECL
                }
            }
            BieArch::X86_64 => call_conv::SYSV64,
        }
    }
}

/// Kiểm tra và mô tả chi tiết định dạng tệp trước khi phân tích.
/// Trả về `Ok(())` nếu là PE32/PE32+ hoặc ELF64LE được hỗ trợ,
/// ngược lại trả về lỗi mô tả chi tiết định dạng thực tế.
pub fn detect_format(bytes: &[u8]) -> Result<(), String> {
    if bytes.is_empty() {
        return Err("Tệp rỗng (0 byte)".into());
    }
    if bytes.len() < 4 {
        return Err(format!(
            "Tệp quá nhỏ ({} byte) — không đủ magic để nhận diện",
            bytes.len()
        ));
    }
    // DOS / PE
    if &bytes[0..2] == b"MZ" {
        if bytes.len() < 0x40 {
            return Err(
                "Tệp bắt đầu bằng MZ nhưng quá ngắn để chứa e_lfanew — không phải PE32/PE32+"
                    .into(),
            );
        }
        let lfanew =
            u32::from_le_bytes([bytes[0x3C], bytes[0x3D], bytes[0x3E], bytes[0x3F]]) as usize;
        if lfanew + 4 > bytes.len() {
            return Err(
                "Tệp thực thi DOS 16-bit (MZ) hoặc NE/LE — không phải PE32/PE32+ (e_lfanew vượt kích thước tệp)"
                    .into(),
            );
        }
        if &bytes[lfanew..lfanew + 4] != PE_SIG {
            return Err(
                "Tệp thực thi DOS 16-bit (MZ) hoặc NE/LE — không có chữ ký PE\\0\\0, không phải PE32/PE32+"
                    .into(),
            );
        }
        return Ok(());
    }
    // ELF
    if &bytes[0..4] == ELF_MAGIC {
        if bytes.len() < 5 {
            return Err("Tệp ELF quá ngắn — không đủ EI_CLASS".into());
        }
        match bytes[4] {
            1 => {
                return Err("Tệp ELF 32-bit (EI_CLASS=1) — chưa hỗ trợ ở Chặng 10B".into())
            }
            2 => return Ok(()),
            other => {
                return Err(format!(
                    "Tệp ELF với EI_CLASS={other} không xác định — chưa hỗ trợ"
                ))
            }
        }
    }
    // Mach-O
    if &bytes[0..4] == MACHO_MH_MAGIC
        || &bytes[0..4] == MACHO_MH_CIGAM
        || &bytes[0..4] == MACHO_MH_MAGIC_64
        || &bytes[0..4] == MACHO_MH_CIGAM_64
        || &bytes[0..4] == MACHO_FAT_MAGIC
        || &bytes[0..4] == MACHO_FAT_CIGAM
    {
        return Err("Tệp Mach-O (macOS) — chưa hỗ trợ ở Chặng 10B".into());
    }
    // Tệp khác: in 4 byte đầu dạng hex
    let header_hex: String = bytes[0..4]
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    Err(format!("Không nhận diện định dạng (4 byte đầu: {header_hex})"))
}

/// Phân tích `bytes` làm PE32/PE32+ hoặc ELF64.
pub fn parse_exe(bytes: &[u8]) -> Result<ExeFile, String> {
    detect_format(bytes)?;
    if pe::probe(bytes) {
        pe::parse(bytes)
    } else if elf::probe(bytes) {
        elf::parse(bytes)
    } else {
        Err("không nhận diện định dạng".into())
    }
}
