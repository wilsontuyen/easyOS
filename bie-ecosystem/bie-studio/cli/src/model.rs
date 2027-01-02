//! Mô hình chung giữa frontend PE/ELF và bộ đóng gói `.BIE` (Chặng 10B).

use bie_format::{self, perms, BieArch, call_conv, service};
use crate::{elf, macho, pe};

const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const PE_SIG: [u8; 4] = *b"PE\0\0";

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
/// EASY_NET=5) và `fn_id` là mã hàm theo bảng ánh xạ chính thức
/// (`resolve_abi()`), khớp với `kernel/src/bie_abi.rs`; hàm chưa có ánh xạ
/// bị từ chối khi đóng gói `.BIE` (`pack`).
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
    Elf32,
    Elf64,
    /// Mach-O x86_64 (macOS) — Chặng 10D-1.
    MachO64,
}

impl ExeFormat {
    pub fn name(&self) -> &'static str {
        match self {
            ExeFormat::Pe32 => "PE32",
            ExeFormat::Pe32Plus => "PE32+",
            ExeFormat::Elf32 => "ELF32",
            ExeFormat::Elf64 => "ELF64",
            ExeFormat::MachO64 => "Mach-O x86_64",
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

/// Bản ánh xạ chính thức từ một import của hệ điều hành nguồn sang cặp
/// `(service_id, fn_id)` của Easy OS Native ABI.
///
/// Giá trị `fn_id` phải khớp hằng số trong `kernel/src/bie_abi.rs` (các module
/// `sys`/`mem`/`vfs`/`ui`/`net` của crate `bie_abi`), ví dụ:
///   - `easy.sys`: `EXIT=1`, `YIELD=2`, `TICKS=3`, `GETPID=4`, `SLEEP=6`, `GET_LAST_ERROR=7`, `SET_LAST_ERROR=8`, `GET_CMD_LINE=9`, `LOG_STR=10`
///   - `easy.mem`: `ALLOC_PAGES=1`, `FREE_PAGES=2`, `PROTECT_PAGES=3`, `HEAP_ALLOC=4`, `HEAP_FREE=5`
///   - `easy.vfs`: `OPEN=1`, `READ=2`, `WRITE=3`, `SEEK=4`, `CLOSE=5`, `GET_FILE_SIZE=7`, `DELETE_FILE=8`, `CREATE_DIR=9`
///   - `easy.ui`: `MSG_BOX=1`, `TOAST=2`
///   - `easy.net`: `STATUS=1`, `DNS_IP=2`, `WSA_STARTUP=3`, `WSA_CLEANUP=4`, `SOCKET=5`, `CONNECT=6`, `SEND=7`, `RECV=8`, `CLOSESOCKET=9`
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AbiMapping {
    pub service_id: u16,
    pub fn_id: u16,
    pub service_name: &'static str,
}

/// Ánh xạ `(dll, tên_hàm)` sang `(service_id, fn_id)` của Easy OS Native ABI.
/// Trả về `None` nếu hàm chưa có bản ánh xạ chính thức (giai đoạn sau có thể
/// bổ sung; `.BIE` sẽ không được pack cho hàm này).
pub fn resolve_abi(dll: &str, name: &str) -> Option<AbiMapping> {
    let dll = dll.to_ascii_lowercase();
    // Chấp nhận cả "kernel32" và "kernel32.dll" (tương tự user32).
    let dll = dll.strip_suffix(".dll").unwrap_or(&dll);
    match dll {
        "kernel32" => match name {
            "ExitProcess" | "_exit" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 1,
                service_name: "easy.sys",
            }),
            "SwitchToThread" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 2,
                service_name: "easy.sys",
            }),
            "GetTickCount" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 3,
                service_name: "easy.sys",
            }),
            "GetCurrentProcessId" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 4,
                service_name: "easy.sys",
            }),
            "Sleep" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 6,
                service_name: "easy.sys",
            }),
            "GetLastError" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 7,
                service_name: "easy.sys",
            }),
            "SetLastError" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 8,
                service_name: "easy.sys",
            }),
            "GetCommandLineW" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 9,
                service_name: "easy.sys",
            }),
            "GetCommandLineA" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 9,
                service_name: "easy.sys",
            }),
            "GetCurrentThreadId" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 4,
                service_name: "easy.sys",
            }),
            "OutputDebugStringA" | "OutputDebugStringW" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 10,
                service_name: "easy.sys",
            }),
            "DeleteFileA" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 8,
                service_name: "easy.vfs",
            }),
            "CreateDirectoryA" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 9,
                service_name: "easy.vfs",
            }),
            "VirtualAlloc" => Some(AbiMapping {
                service_id: service::EASY_MEM,
                fn_id: 1,
                service_name: "easy.mem",
            }),
            "VirtualFree" => Some(AbiMapping {
                service_id: service::EASY_MEM,
                fn_id: 2,
                service_name: "easy.mem",
            }),
            "VirtualProtect" => Some(AbiMapping {
                service_id: service::EASY_MEM,
                fn_id: 3,
                service_name: "easy.mem",
            }),
            "HeapAlloc" => Some(AbiMapping {
                service_id: service::EASY_MEM,
                fn_id: 4,
                service_name: "easy.mem",
            }),
            "HeapFree" => Some(AbiMapping {
                service_id: service::EASY_MEM,
                fn_id: 5,
                service_name: "easy.mem",
            }),
            "CreateFileA" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 1,
                service_name: "easy.vfs",
            }),
            "CreateFileW" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 1,
                service_name: "easy.vfs",
            }),
            "ReadFile" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 2,
                service_name: "easy.vfs",
            }),
            "WriteFile" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 3,
                service_name: "easy.vfs",
            }),
            "SetFilePointer" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 4,
                service_name: "easy.vfs",
            }),
            "SetFilePointerEx" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 4,
                service_name: "easy.vfs",
            }),
            "CloseHandle" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 5,
                service_name: "easy.vfs",
            }),
            "GetFileSizeEx" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 7,
                service_name: "easy.vfs",
            }),
            "DeleteFileW" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 8,
                service_name: "easy.vfs",
            }),
            "CreateDirectoryW" => Some(AbiMapping {
                service_id: service::EASY_VFS,
                fn_id: 9,
                service_name: "easy.vfs",
            }),
            "GetTickCount64" => Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 3,
                service_name: "easy.sys",
            }),
            _ => None,
        },
        "ws2_32" => match name {
            "WSAStartup" => Some(AbiMapping {
                service_id: service::EASY_NET,
                fn_id: 3,
                service_name: "easy.net",
            }),
            "WSACleanup" => Some(AbiMapping {
                service_id: service::EASY_NET,
                fn_id: 4,
                service_name: "easy.net",
            }),
            "socket" => Some(AbiMapping {
                service_id: service::EASY_NET,
                fn_id: 5,
                service_name: "easy.net",
            }),
            "connect" => Some(AbiMapping {
                service_id: service::EASY_NET,
                fn_id: 6,
                service_name: "easy.net",
            }),
            "send" => Some(AbiMapping {
                service_id: service::EASY_NET,
                fn_id: 7,
                service_name: "easy.net",
            }),
            "recv" => Some(AbiMapping {
                service_id: service::EASY_NET,
                fn_id: 8,
                service_name: "easy.net",
            }),
            "closesocket" => Some(AbiMapping {
                service_id: service::EASY_NET,
                fn_id: 9,
                service_name: "easy.net",
            }),
            _ => None,
        },
        "user32" => match name {
            "MessageBoxA" => Some(AbiMapping {
                service_id: service::EASY_UI,
                fn_id: 1,
                service_name: "easy.ui",
            }),
            "MessageBoxW" => Some(AbiMapping {
                service_id: service::EASY_UI,
                fn_id: 1,
                service_name: "easy.ui",
            }),
            _ => None,
        },
        _ => None,
    }
}

/// Phân tích một chuỗi đặc tả ABI `"DLL!Fn"` (hoặc `"Fn"` đơn lẻ, DLL được để
/// trống) sang `(service_id, fn_id)` của Easy OS Native ABI.
/// Dùng chung cho `profile.rs` khi hợp nhất phiên học từ trace.
pub fn resolve_abi_spec(spec: &str) -> Option<(u16, u16)> {
    let spec = spec.trim();
    if spec.is_empty() {
        return None;
    }
    match spec.split_once('!') {
        Some((dll, name)) => {
            let dll = dll.trim();
            let name = name.trim();
            if dll.is_empty() || name.is_empty() {
                return None;
            }
            resolve_abi(dll, name).map(|m| (m.service_id, m.fn_id))
        }
        None => {
            // Chỉ tên hàm đơn lẻ: thử các DLL known để khớp tên (tên hàm trong
            // bảng ánh xạ là duy nhất qua các DLL, nên khớp đầu tiên là đủ).
            let name = spec;
            ["kernel32.dll", "user32.dll", "ws2_32.dll"]
                .iter()
                .find_map(|dll| resolve_abi(dll, name).map(|m| (m.service_id, m.fn_id)))
        }
    }
}

/// Kiểm tra và mô tả chi tiết định dạng tệp trước khi phân tích.
/// Trả về `Ok(())` nếu là PE32/PE32+, ELF64LE hoặc Mach-O x86_64 (bao gồm
/// Fat Binary chứa slice x86_64) được hỗ trợ, ngược lại trả về lỗi mô tả
/// chi tiết định dạng thực tế.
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
            1 => return Ok(()),
            2 => return Ok(()),
            other => {
                return Err(format!(
                    "Tệp ELF với EI_CLASS={other} không xác định — chưa hỗ trợ"
                ))
            }
        }
    }
    // Mach-O / Fat Binary (macOS x86_64) — phân tích tiếp trong crate `macho`.
    if macho::probe(bytes) {
        return Ok(());
    }

    // Tệp khác: in 4 byte đầu dạng hex
    let header_hex: String = bytes[0..4]
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(" ");
    Err(format!("Không nhận diện định dạng (4 byte đầu: {header_hex})"))
}

/// Phân tích `bytes` làm PE32/PE32+, ELF64 hoặc Mach-O x86_64 (bao gồm
/// Fat Binary chứa slice x86_64).
pub fn parse_exe(bytes: &[u8]) -> Result<ExeFile, String> {
    detect_format(bytes)?;
    if pe::probe(bytes) {
        pe::parse(bytes)
    } else if elf::probe(bytes) {
        elf::parse(bytes)
    } else if macho::probe(bytes) {
        macho::parse(bytes)
    } else {
        Err("không nhận diện định dạng".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bie_format::service;

    #[test]
    fn resolve_abi_khop_bie_abi_rs() {
        // Các giá trị fn_id phải khớp kernel/src/bie_abi.rs:
        // service::EASY_SYS=1: sys::{EXIT=1, YIELD=2, TICKS=3, GETPID=4, SLEEP=6, GET_LAST_ERROR=7, SET_LAST_ERROR=8, GET_CMD_LINE=9, LOG_STR=10}
        // service::EASY_MEM=2: mem::{ALLOC_PAGES=1, FREE_PAGES=2, PROTECT_PAGES=3, HEAP_ALLOC=4, HEAP_FREE=5}
        // service::EASY_VFS=3: vfs::{OPEN=1, READ=2, WRITE=3, SEEK=4, CLOSE=5, GET_FILE_SIZE=7, DELETE_FILE=8, CREATE_DIR=9}
        // service::EASY_UI=4: ui::MSG_BOX=1
        // service::EASY_NET=5: net::{STATUS=1, DNS_IP=2, WSA_STARTUP=3, WSA_CLEANUP=4, SOCKET=5, CONNECT=6, SEND=7, RECV=8, CLOSESOCKET=9}
        let check = |dll: &str, name: &str, sid: u16, fid: u16, sname: &'static str| {
            assert_eq!(
                resolve_abi(dll, name),
                Some(AbiMapping {
                    service_id: sid,
                    fn_id: fid,
                    service_name: sname,
                }),
                "{dll}!{name}"
            );
        };
        check("kernel32.dll", "ExitProcess", service::EASY_SYS, 1, "easy.sys");
        check("kernel32.dll", "_exit", service::EASY_SYS, 1, "easy.sys");
        check("kernel32.dll", "SwitchToThread", service::EASY_SYS, 2, "easy.sys");
        check("kernel32.dll", "GetTickCount", service::EASY_SYS, 3, "easy.sys");
        check("kernel32.dll", "GetCurrentProcessId", service::EASY_SYS, 4, "easy.sys");
        check("kernel32.dll", "Sleep", service::EASY_SYS, 6, "easy.sys");
        check("kernel32.dll", "GetLastError", service::EASY_SYS, 7, "easy.sys");
        check("kernel32.dll", "SetLastError", service::EASY_SYS, 8, "easy.sys");
        check("kernel32.dll", "GetCommandLineW", service::EASY_SYS, 9, "easy.sys");
        check("kernel32.dll", "GetCommandLineA", service::EASY_SYS, 9, "easy.sys");
        check("kernel32.dll", "GetCurrentThreadId", service::EASY_SYS, 4, "easy.sys");
        check("kernel32.dll", "OutputDebugStringA", service::EASY_SYS, 10, "easy.sys");
        check("kernel32.dll", "OutputDebugStringW", service::EASY_SYS, 10, "easy.sys");
        check("kernel32.dll", "DeleteFileA", service::EASY_VFS, 8, "easy.vfs");
        check("kernel32.dll", "CreateDirectoryA", service::EASY_VFS, 9, "easy.vfs");
        check("kernel32.dll", "VirtualAlloc", service::EASY_MEM, 1, "easy.mem");
        check("kernel32.dll", "VirtualFree", service::EASY_MEM, 2, "easy.mem");
        check("kernel32.dll", "VirtualProtect", service::EASY_MEM, 3, "easy.mem");
        check("kernel32.dll", "HeapAlloc", service::EASY_MEM, 4, "easy.mem");
        check("kernel32.dll", "HeapFree", service::EASY_MEM, 5, "easy.mem");
        check("kernel32.dll", "CreateFileA", service::EASY_VFS, 1, "easy.vfs");
        check("kernel32.dll", "ReadFile", service::EASY_VFS, 2, "easy.vfs");
        check("kernel32.dll", "WriteFile", service::EASY_VFS, 3, "easy.vfs");
        check("kernel32.dll", "SetFilePointer", service::EASY_VFS, 4, "easy.vfs");
        check("kernel32.dll", "CloseHandle", service::EASY_VFS, 5, "easy.vfs");
        check("kernel32.dll", "GetFileSizeEx", service::EASY_VFS, 7, "easy.vfs");
        check("kernel32.dll", "DeleteFileW", service::EASY_VFS, 8, "easy.vfs");
        check("kernel32.dll", "CreateDirectoryW", service::EASY_VFS, 9, "easy.vfs");
        check("kernel32.dll", "CreateFileW", service::EASY_VFS, 1, "easy.vfs");
        check("kernel32.dll", "SetFilePointerEx", service::EASY_VFS, 4, "easy.vfs");
        check("kernel32.dll", "GetTickCount64", service::EASY_SYS, 3, "easy.sys");
        check("user32.dll", "MessageBoxA", service::EASY_UI, 1, "easy.ui");
        check("user32.dll", "MessageBoxW", service::EASY_UI, 1, "easy.ui");
        check("ws2_32.dll", "WSAStartup", service::EASY_NET, 3, "easy.net");
        check("ws2_32.dll", "WSACleanup", service::EASY_NET, 4, "easy.net");
        check("ws2_32.dll", "socket", service::EASY_NET, 5, "easy.net");
        check("ws2_32.dll", "connect", service::EASY_NET, 6, "easy.net");
        check("ws2_32.dll", "send", service::EASY_NET, 7, "easy.net");
        check("ws2_32.dll", "recv", service::EASY_NET, 8, "easy.net");
        check("ws2_32.dll", "closesocket", service::EASY_NET, 9, "easy.net");

        // DLL không phân biệt hoa thường.
        assert_eq!(
            resolve_abi("KERNEL32.DLL", "ExitProcess"),
            Some(AbiMapping {
                service_id: service::EASY_SYS,
                fn_id: 1,
                service_name: "easy.sys",
            })
        );
        // Hàm/DLL chưa có ánh xạ -> None.
        assert_eq!(resolve_abi("kernel32.dll", "NopeFunc"), None);
        assert_eq!(resolve_abi("ntdll.dll", "NtCreateFile"), None);
        assert_eq!(resolve_abi("", ""), None);
    }

    #[test]
    fn resolve_abi_spec_chap_dau_thanh_gach_kep() {
        assert_eq!(
            resolve_abi_spec("KERNEL32.DLL!CreateFileW"),
            Some((service::EASY_VFS, 1))
        );
        assert_eq!(
            resolve_abi_spec("user32.dll!MessageBoxW"),
            Some((service::EASY_UI, 1))
        );
        assert_eq!(
            resolve_abi_spec("KERNEL32.dll!GetTickCount64"),
            Some((service::EASY_SYS, 3))
        );
        // DLL có thể viết với hoặc không có đuôi ".dll".
        assert_eq!(
            resolve_abi_spec("KERNEL32!CreateFileW"),
            Some((service::EASY_VFS, 1))
        );
        assert_eq!(
            resolve_abi_spec("USER32!MessageBoxW"),
            Some((service::EASY_UI, 1))
        );
        // Hàm đơn lẻ: DLL để trống, vẫn khớp theo tên (không phân biệt DLL).
        assert_eq!(
            resolve_abi_spec("CreateFileW"),
            Some((service::EASY_VFS, 1))
        );
        assert_eq!(resolve_abi_spec(""), None);
        assert_eq!(resolve_abi_spec("   "), None);
        assert_eq!(resolve_abi_spec("UnknownDll!NopeFunc"), None);
    }
}

