//! Phân tích Mach-O 64-bit (macOS) cho `bie-studio` (Chặng 10D-1).
//!
//! Hỗ trợ:
//! - Tệp Mach-O đơn: `MH_CIGAM_64` (little-endian, máy x86_64 thật) và
//!   `MH_MAGIC_64` (big-endian).
//! - Fat Binary (`0xCAFEBABE` / `0xBEBAFECA` / `0xCAFEBABF` / `0xBFBAFECA`):
//!   chọn slice `CPU_TYPE_X86_64`.
//! - Load commands: `LC_SEGMENT_64` (section `__TEXT`/`__DATA`/…), `LC_MAIN`,
//!   `LC_UNIXTHREAD` (điểm vào qua `__rip`), `LC_LOAD_DYLIB` và `LC_SYMTAB`
//!   (danh sách import cơ bản).
//! Không phụ thuộc crate ngoài `bie-format` + `std`.
//!
//! Ứng dụng macOS Apple Silicon (ARM64) bị từ chối với thông báo rõ ràng:
//! dịch mã lệnh ARM64→x86_64 được xóa sang giai đoạn sau (ADR-010 §3).

use crate::model::{align_up, ExeFile, ExeFormat, ExeImport, ExeSection, perms_of};
use bie_format::{BieArch, call_conv};

const MH_MAGIC_64_BE: [u8; 4] = *b"\xFE\xED\xFA\xCF";
const MH_CIGAM_64_LE: [u8; 4] = *b"\xCF\xFA\xED\xFE";
const FAT_MAGIC_BE: [u8; 4] = *b"\xCA\xFE\xBA\xBE";
const FAT_MAGIC_LE: [u8; 4] = *b"\xBE\xBA\xFE\xCA";
const FAT_MAGIC_64_BE: [u8; 4] = *b"\xCA\xFE\xBA\xBF";
const FAT_MAGIC_64_LE: [u8; 4] = *b"\xBF\xBA\xFE\xCA";

/// Kiểu CPU x86_64 (CPU_TYPE_I386 | CPU_ARCH_ABI64).
const CPU_TYPE_X86_64: u32 = 0x0100_0007;
/// Kiểu CPU i386 32-bit (không CPU_ARCH_ABI64).
const CPU_TYPE_I386: u32 = 7;
/// Nhóm kiểu CPU ARM (bao gồm ARM64 = 0x0100_000C).
const CPU_TYPE_ARM: u32 = 12;

const LC_SEGMENT_64: u32 = 0x19;
/// LC_MAIN = 0x28 | LC_REQ_DYLD (0x8000_0000).
const LC_MAIN: u32 = 0x8000_0028;
const LC_UNIXTHREAD: u32 = 0x05;
const LC_LOAD_DYLIB: u32 = 0x0C;
const LC_SYMTAB: u32 = 0x0B;

/// Flavor trạng thái luồng x86_64 trong `LC_UNIXTHREAD`.
const X86_THREAD_STATE64: u32 = 4;
/// Offset của `__rip` trong `x86_thread_state64_t` (registrat __rax..__r15 × 8 byte).
const THREAD_STATE_RIP_OFF: usize = 128;

const MACHO_HDR64_SIZE: usize = 32;
const LC_HDR_SIZE: usize = 8;
const LC_SEGMENT_64_HDR_SIZE: usize = 72;
const SECTION_64_SIZE: usize = 80;
const NLIST_64_SIZE: usize = 16;
/// Maska loại `n_type` trong `nlist_64` (N_UNDF=0, N_ABS=2, N_SECT=0xE, …).
const N_TYPE_MASK: u8 = 0x0E;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

/// Đọc u32 little-endian/big-endian tại `off`.
fn u32_at(bytes: &[u8], off: usize, e: Endian) -> Result<u32, String> {
    let s = bytes.get(off..off + 4).ok_or_else(|| format!("Mach-O: đọc u32 tại 0x{:X} vượt quá tệp", off))?;
    Ok(match e {
        Endian::Little => u32::from_le_bytes([s[0], s[1], s[2], s[3]]),
        Endian::Big => u32::from_be_bytes([s[0], s[1], s[2], s[3]]),
    })
}

/// Đọc u64 tại `off`.
fn u64_at(bytes: &[u8], off: usize, e: Endian) -> Result<u64, String> {
    let s = bytes.get(off..off + 8).ok_or_else(|| format!("Mach-O: đọc u64 tại 0x{:X} vượt quá tệp", off))?;
    Ok(match e {
        Endian::Little => u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]),
        Endian::Big => u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]),
    })
}

/// Ký hiệu endianness của tệp theo magic tại `off`.
fn endian_of(bytes: &[u8], off: usize) -> Option<Endian> {
    let b = bytes.get(off..off + 4)?;
    if b == MH_CIGAM_64_LE.as_slice()
        || b == FAT_MAGIC_LE.as_slice()
        || b == FAT_MAGIC_64_LE.as_slice()
    {
        return Some(Endian::Little);
    }
    if b == MH_MAGIC_64_BE.as_slice()
        || b == FAT_MAGIC_BE.as_slice()
        || b == FAT_MAGIC_64_BE.as_slice()
    {
        return Some(Endian::Big);
    }
    None
}

pub fn probe(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && (bytes[0..4] == MH_CIGAM_64_LE
            || bytes[0..4] == MH_MAGIC_64_BE
            || bytes[0..4] == FAT_MAGIC_LE
            || bytes[0..4] == FAT_MAGIC_BE
            || bytes[0..4] == FAT_MAGIC_64_LE
            || bytes[0..4] == FAT_MAGIC_64_BE)
}

/// Ký hiệu đây là Fat Binary (không phải Mach-O đơn).
fn is_fat(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && (bytes[0..4] == FAT_MAGIC_LE
            || bytes[0..4] == FAT_MAGIC_BE
            || bytes[0..4] == FAT_MAGIC_64_LE
            || bytes[0..4] == FAT_MAGIC_64_BE)
}

/// Cắt lát slice Mach-O `x86_64` đầu tiên từ Fat Binary (hoặc `bytes` nếu
/// đây là Mach-O đơn). Tất cả offset nội bộ sau khi cắt đều tính từ đầu lát.
fn macho_slice(bytes: &[u8]) -> Option<&[u8]> {
    if !is_fat(bytes) {
        return Some(bytes);
    }
    if bytes.len() < 8 {
        return None;
    }
    let endian = endian_of(bytes, 0)?;
    let entry_size = if bytes[0..4] == FAT_MAGIC_64_LE || bytes[0..4] == FAT_MAGIC_64_BE {
        32usize
    } else {
        20usize
    };
    let n = u32_at(bytes, 4, endian).ok()? as u64;
    for i in 0..n as usize {
        let base = 8usize.checked_add(i * entry_size)?;
        let cputype = u32_at(bytes, base, endian).ok()?;
        if cputype != CPU_TYPE_X86_64 {
            continue;
        }
        let (offset, size) = if entry_size == 32 {
            (
                u64_at(bytes, base + 8, endian).ok()?,
                u64_at(bytes, base + 16, endian).ok()?,
            )
        } else {
            (
                u32_at(bytes, base + 8, endian).ok()? as u64,
                u32_at(bytes, base + 12, endian).ok()? as u64,
            )
        };
        let end = offset.checked_add(size)?;
        if (end as usize) <= bytes.len() {
            return Some(&bytes[offset as usize..end as usize]);
        }
    }
    None
}

/// Chuỗi Ký tự kết thúc NUL trong vùng cố định 16 byte (tên section/dylib…).
fn cstr_fixed(b: &[u8]) -> String {
    let len = b.iter().position(|&x| x == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..len]).into_owned()
}

/// Chuỗi kết thúc NUL tại `o`, giới hạn trong `[o, limit)` (tối đa 4 KiB).
fn cstr_at(bytes: &[u8], o: usize, limit: usize) -> Option<String> {
    if o >= limit {
        return None;
    }
    let mut end = o;
    while end < limit && bytes[end] != 0 {
        end += 1;
        if end - o > 4096 {
            return None;
        }
    }
    if end >= limit {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes[o..end]).into_owned())
}

fn parse_macho(bytes: &[u8]) -> Result<ExeFile, String> {
    if bytes.len() < MACHO_HDR64_SIZE {
        return Err("Mach-O: header vượt quá phạm vi tệp".into());
    }
    let endian = endian_of(bytes, 0)
        .ok_or_else(|| "Mach-O: magic không xác định".to_string())?;
    let _filetype = u32_at(bytes, 12, endian)?; // MH_EXECUTE/MH_DYLIB — không lọc ở v1
    let cputype = u32_at(bytes, 4, endian)?;
    if cputype & 0xFF == CPU_TYPE_ARM {
        return Err(
            "Mach-O ARM64 (Apple Silicon) — chưa hỗ trợ ở Chặng 10D-1; cần tầng dịch mã lệnh ARM64→x86_64 (xem ADR-010 §3)".to_string(),
        );
    }
    if cputype != CPU_TYPE_X86_64 && cputype != CPU_TYPE_I386 {
        return Err(format!(
            "Mach-O: kiểu CPU 0x{:08X} không hỗ trợ (chỉ x86_64)",
            cputype
        ));
    }
    if cputype == CPU_TYPE_I386 {
        return Err("Mach-O i386 32-bit — Chặng 10D-1 chỉ hỗ trợ Mach-O x86_64".to_string());
    }

    let ncmds = u32_at(bytes, 16, endian)? as u64;
    let sizeofcmds = u32_at(bytes, 20, endian)? as u64;
    let cmds_start = MACHO_HDR64_SIZE;
    let cmds_end = cmds_start.checked_add(sizeofcmds as usize).ok_or("Mach-O: tràn sizeofcmds")?;
    if cmds_end > bytes.len() {
        return Err("Mach-O: bảng load command vượt quá phạm vi tệp".into());
    }

    let mut cursor = cmds_start;
    let mut sections: Vec<ExeSection> = Vec::new();
    let mut text_vaddr: Option<u64> = None;
    let mut main_entry_off: Option<u64> = None;
    let mut unixthread_rip: Option<u64> = None;
    let mut libs: Vec<String> = Vec::new();
    let mut symtab_off: Option<u64> = None;
    let mut symtab_nsyms: u64 = 0;
    let mut strtab_off: Option<u64> = None;
    let mut strtab_size: u64 = 0;

    for _ in 0..ncmds {
        if cursor + LC_HDR_SIZE > cmds_end {
            return Err("Mach-O: load command bị cắt đầu bảng".into());
        }
        let cmd = u32_at(bytes, cursor, endian)?;
        let cmdsize = u32_at(bytes, cursor + 4, endian)? as usize;
        if cmdsize < LC_HDR_SIZE
            || cursor.checked_add(cmdsize).map_or(true, |e| e > cmds_end)
        {
            return Err("Mach-O: load command vượt quá bảng lệnh".into());
        }
        match cmd {
            LC_SEGMENT_64 => {
                if cmdsize < LC_SEGMENT_64_HDR_SIZE {
                    return Err("Mach-O: LC_SEGMENT_64 quá ngắn".into());
                }
                let segname = cstr_fixed(&bytes[cursor + 8..cursor + 24]);
                let vmaddr = u64_at(bytes, cursor + 24, endian)?;
                let _vmsize = u64_at(bytes, cursor + 32, endian)?;
                let _fileoff = u64_at(bytes, cursor + 40, endian)?;
                let _filesize = u64_at(bytes, cursor + 48, endian)?;
                let _maxprot = u32_at(bytes, cursor + 56, endian)?;
                let initprot = u32_at(bytes, cursor + 60, endian)?;
                let nsects = u32_at(bytes, cursor + 64, endian)? as usize;
                let _segflags = u32_at(bytes, cursor + 68, endian)?;
                if segname == "__TEXT" {
                    text_vaddr = Some(vmaddr);
                }
                let needed =
                    nsects.checked_mul(SECTION_64_SIZE).ok_or("Mach-O: tràn số section")?;
                let sect_start = cursor + LC_SEGMENT_64_HDR_SIZE;
                let sect_end = cursor.checked_add(cmdsize).ok_or("Mach-O: tràn cmdsize")?;
                if sect_start
                    .checked_add(needed)
                    .map_or(true, |e| e > sect_end)
                {
                    return Err("Mach-O: bảng section vượt quá LC_SEGMENT_64".into());
                }
                for i in 0..nsects {
                    let s = sect_start + i * SECTION_64_SIZE;
                    let mut name = cstr_fixed(&bytes[s..s + 16]);
                    if name.is_empty() {
                        name = format!("sect{i}");
                    }
                    let addr = u64_at(bytes, s + 32, endian)?;
                    let size = u64_at(bytes, s + 40, endian)?;
                    // `offset` là u32 tại s + 48 (theo struct section_64).
                    let offset = u32_at(bytes, s + 48, endian)? as u64;
                    let flags = u32_at(bytes, s + 64, endian)?;
                    let is_zero_fill = (flags & 0xFF) == 0x01 || (flags & 0xFF) == 0x0C;
                    let (file_offset, file_size, data) = if is_zero_fill {
                        // S段 zero-fill không có dữ liệu trong tệp.
                        (0u64, 0u64, Vec::new())
                    } else {
                        let data_end = offset.checked_add(size).ok_or("Mach-O: tràn section offset+size")?;
                        if data_end > bytes.len() as u64 {
                            return Err(format!("Mach-O: section '{name}' dữ liệu vượt quá tệp"));
                        }
                        (
                            offset,
                            size,
                            bytes[offset as usize..data_end as usize].to_vec(),
                        )
                    };
                    let sec_perms = perms_of(
                        (initprot & 0x1) != 0,
                        (initprot & 0x2) != 0,
                        (initprot & 0x4) != 0,
                    );
                    sections.push(ExeSection {
                        name,
                        vaddr: addr,
                        vsize: size,
                        file_offset,
                        file_size,
                        perms: sec_perms,
                        data,
                    });
                }
            }
            LC_MAIN => {
                if main_entry_off.is_none() && cmdsize >= 16 {
                    // entryoff là u64 tại cursor + 8 (sau cmd/cmdsize).
                    main_entry_off = Some(u64_at(bytes, cursor + 8, endian)?);
                }
            }
            LC_UNIXTHREAD => {
                if unixthread_rip.is_none()
                    && cmdsize >= 16 + THREAD_STATE_RIP_OFF + 8
                {
                    let flavor = u32_at(bytes, cursor + 8, endian)?;
                    if flavor == X86_THREAD_STATE64 {
                        // __rip nằm sau trường `count: u32` ở cursor + 12.
                        unixthread_rip = Some(
                            u64_at(bytes, cursor + 16 + THREAD_STATE_RIP_OFF, endian)?,
                        );
                    }
                }
            }
            LC_LOAD_DYLIB => {
                if cmdsize >= 12 {
                    if let Some(name_off) = u32_at(bytes, cursor + 8, endian).ok().map(|v| v as usize) {
                        // Tên dylib bắt đầu tại cursor + name_off (không cộng thêm 8).
                        let start = cursor.checked_add(name_off).ok_or("Mach-O: tràn tên dylib")?;
                        let end = cursor.checked_add(cmdsize).ok_or("Mach-O: tràn cmdsize")?;
                        if start < end {
                            if let Some(lib) = cstr_at(bytes, start, end) {
                                libs.push(lib);
                            }
                        }
                    }
                }
            }
            LC_SYMTAB => {
                if cmdsize >= 24 {
                    // 4 trường u32: symoff(+8), nsyms(+12), stroff(+16), strsize(+20).
                    symtab_off = Some(u32_at(bytes, cursor + 8, endian)? as u64);
                    symtab_nsyms = u32_at(bytes, cursor + 12, endian)? as u64;
                    strtab_off = Some(u32_at(bytes, cursor + 16, endian)? as u64);
                    strtab_size = u32_at(bytes, cursor + 20, endian)? as u64;
                }
            }
            _ => {}
        }
        cursor = cursor.checked_add(cmdsize).ok_or("Mach-O: tràn con trỏ load command")?;
    }

    // Điểm vào: ưu tiên LC_MAIN (entryoff + __TEXT vmaddr), sau đó LC_UNIXTHREAD (__rip).
    let entry_vaddr = match (main_entry_off, text_vaddr, unixthread_rip) {
        (Some(off), Some(text), _) => text.checked_add(off).ok_or("Mach-O: tràn điểm vào")?,
        (Some(off), None, _) => off,
        (_, _, Some(rip)) => rip,
        _ => {
            return Err(
                "Mach-O: không tìm thấy điểm vào (thiếu LC_MAIN và LC_UNIXTHREAD)".to_string(),
            )
        }
    };

    if sections.is_empty() {
        return Err("Mach-O: không có section nào (cần ít nhất __TEXT)".into());
    }
    let mut preferred_base: Option<u64> = None;
    let mut max_end: Option<u64> = None;
    for sec in &sections {
        preferred_base = Some(match preferred_base {
            Some(b) => b.min(sec.vaddr),
            None => sec.vaddr,
        });
        let end = sec.vaddr.checked_add(sec.vsize).ok_or("Mach-O: tràn vaddr + vsize")?;
        max_end = Some(match max_end {
            Some(m) => m.max(end),
            None => end,
        });
    }
    let preferred_base = preferred_base.ok_or("Mach-O: không có section")?;
    let image_end = max_end.ok_or("Mach-O: không có section")?;
    let image_size = align_up(
        image_end
            .checked_sub(preferred_base)
            .ok_or("Mach-O: tràn image_size")?,
        4096,
    );
    if image_size == 0 {
        return Err("Mach-O: image_size bằng 0".into());
    }
    let image_end_full = preferred_base
        .checked_add(image_size)
        .ok_or("Mach-O: tràn preferred_base + image_size")?;
    if entry_vaddr < preferred_base || entry_vaddr >= image_end_full {
        return Err("Mach-O: điểm vào nằm ngoài khoảng image_size".into());
    }

    // Biểu tượng chưa định nghĩa trong .symtab → import cơ bản
    // (dll = tên dylib đầu tiên nếu có, khác rỗng nếu không).
    let mut imports: Vec<ExeImport> = Vec::new();
    if let (Some(off), Some(str_off)) = (symtab_off, strtab_off) {
        let str_end = str_off.checked_add(strtab_size).ok_or("Mach-O: tràn strtab")?;
        let sym_end = off.checked_add(symtab_nsyms * NLIST_64_SIZE as u64).ok_or("Mach-O: tràn symtab")?;
        if sym_end <= bytes.len() as u64 && str_end <= bytes.len() as u64 {
            let default_dll = libs.first().cloned().unwrap_or_default();
            for i in 0..symtab_nsyms {
                let n = off.checked_add(i * NLIST_64_SIZE as u64).ok_or("Mach-O: tràn offset biểu tượng")?;
                let strx = u32_at(bytes, n as usize, endian)? as u64;
                let n_type = *bytes.get(n as usize + 8).ok_or("Mach-O: đọc n_type")?;
                let n_sect = *bytes.get(n as usize + 9).ok_or("Mach-O: đọc n_sect")?;
                if n_sect == 0 && n_type & N_TYPE_MASK == 0 && strx != 0 {
                    let name_start = str_off.checked_add(strx).ok_or("Mach-O: tràn tên biểu tượng")?;
                    let name = cstr_at(bytes, name_start as usize, str_end as usize).unwrap_or_else(|| format!("sym{i}"));
                    imports.push(ExeImport {
                        dll: default_dll.clone(),
                        name,
                        patch_vaddr: 0,
                        call_conv: call_conv::SYSV64,
                    });
                }
            }
        }
    }

    Ok(ExeFile {
        format: ExeFormat::MachO64,
        arch: BieArch::X86_64,
        entry_vaddr,
        preferred_base,
        image_size,
        sections,
        imports,
        relocs: Vec::new(), // Mach-O dùng rebase (LC_DYLD_INFO) — bỏ qua ở v1, loader nạp tại preferred_base
        is_dotnet: false,
        icon_rgba: None,
    })
}

pub fn parse(bytes: &[u8]) -> Result<ExeFile, String> {
    if !probe(bytes) {
        return Err("Không phải tệp Mach-O hoặc Fat Binary".into());
    }
    let slice = macho_slice(bytes).ok_or("Tệp Mach-O quá ngắn hoặc không chứa slice x86_64")?;
    parse_macho(slice)
}

#[cfg(test)]
mod tests {
    use super::*;
    use bie_format::{self, perms, BieArch};
    use crate::pack;

    const CODE: [u8; 10] = [0x48, 0xC7, 0xC0, 0x3C, 0, 0, 0, 0, 0x0F, 0x05]; // mov rax, 60; syscall

    /// Mach-O x86_64 tối giản: 1 LC_SEGMENT_64 (__TEXT, section __text R|X) + LC_MAIN.
    fn make_macho_x64() -> Vec<u8> {
        build_macho(CPU_TYPE_X86_64, 0x1000)
    }

    fn build_macho(cputype: u32, entryoff: u64) -> Vec<u8> {
        let hdr = 32usize;
        let seg_cmd = 72 + 80; // LC_SEGMENT_64 + 1 section_64
        let main_cmd = 24;
        let sizeofcmds = seg_cmd + main_cmd;
        let payload_off = 0x1000u64;
        let mut f = vec![0u8; payload_off as usize + CODE.len()];
        f[0..4].copy_from_slice(&MH_CIGAM_64_LE);
        f[4..8].copy_from_slice(&cputype.to_le_bytes());
        f[8..12].copy_from_slice(&3u32.to_le_bytes()); // cpusubtype
        f[12..16].copy_from_slice(&2u32.to_le_bytes()); // MH_EXECUTE
        f[16..20].copy_from_slice(&2u32.to_le_bytes()); // ncmds
        f[20..24].copy_from_slice(&(sizeofcmds as u32).to_le_bytes());
        // LC_SEGMENT_64
        let seg = hdr;
        f[seg..seg + 4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
        f[seg + 4..seg + 8].copy_from_slice(&(seg_cmd as u32).to_le_bytes());
        f[seg + 8..seg + 15].copy_from_slice(b"__TEXT\0");
        f[seg + 24..seg + 32].copy_from_slice(&0x0000_0001_0000_0000u64.to_le_bytes()); // vmaddr
        f[seg + 32..seg + 40].copy_from_slice(&0x2000u64.to_le_bytes());
        f[seg + 40..seg + 48].copy_from_slice(&payload_off.to_le_bytes());
        f[seg + 48..seg + 56].copy_from_slice(&0x1000u64.to_le_bytes());
        f[seg + 56..seg + 60].copy_from_slice(&7u32.to_le_bytes());
        f[seg + 60..seg + 64].copy_from_slice(&5u32.to_le_bytes()); // initprot R|X
        f[seg + 64..seg + 68].copy_from_slice(&1u32.to_le_bytes());
        // section __text
        let s = seg + LC_SEGMENT_64_HDR_SIZE;
        f[s..s + 7].copy_from_slice(b"__text\0");
        f[s + 16..s + 23].copy_from_slice(b"__TEXT\0");
        f[s + 32..s + 40].copy_from_slice(&0x0000_0001_0000_1000u64.to_le_bytes());
        f[s + 40..s + 48].copy_from_slice(&(CODE.len() as u64).to_le_bytes()); // section size = file size của mã
        f[s + 48..s + 52].copy_from_slice(&(payload_off as u32).to_le_bytes()); // section offset (u32)
        f[s + 52..s + 56].copy_from_slice(&12u32.to_le_bytes()); // align 4 KiB
        f[payload_off as usize..payload_off as usize + CODE.len()].copy_from_slice(&CODE);
        // LC_MAIN: entryoff là u64 tại cursor + 8, cmd = 0x8000_0028.
        let main = seg + seg_cmd;
        f[main..main + 4].copy_from_slice(&LC_MAIN.to_le_bytes());
        f[main + 4..main + 8].copy_from_slice(&(main_cmd as u32).to_le_bytes());
        f[main + 8..main + 16].copy_from_slice(&entryoff.to_le_bytes());
        f
    }

    #[test]
    fn macho_parse_x64_minimal() {
        let exe = super::parse(&make_macho_x64()).expect("Mach-O x86_64 phải parse được");
        assert_eq!(exe.format, ExeFormat::MachO64);
        assert_eq!(exe.arch, BieArch::X86_64);
        assert_eq!(exe.entry_vaddr, 0x0000_0001_0000_1000); // __TEXT vmaddr + entryoff
        assert_eq!(exe.preferred_base, 0x0000_0001_0000_1000);
        assert_eq!(exe.image_size, 0x1000);
        assert_eq!(exe.sections.len(), 1);
        assert_eq!(exe.sections[0].name, "__text");
        assert_eq!(exe.sections[0].vaddr, 0x0000_0001_0000_1000);
        assert_eq!(exe.sections[0].vsize, CODE.len() as u64);
        assert_eq!(exe.sections[0].file_offset, 0x1000);
        assert_eq!(exe.sections[0].file_size, CODE.len() as u64);
        assert_eq!(exe.sections[0].perms, perms::READ | perms::EXEC);
        assert_eq!(exe.imports.len(), 0);
        assert!(exe.relocs.is_empty());
    }

    #[test]
    fn macho_pack_round_trip_verifies_as_bie() {
        let exe = super::parse(&make_macho_x64()).expect("parse");
        let bie = pack::build_bie(&exe, bie_format::cap_mask::VFS).expect("pack");
        let parsed = bie_format::parse_bie(&bie).expect("parse_bie");
        assert_eq!(parsed.header.arch, BieArch::X86_64);
        assert_eq!(parsed.header.entry_vaddr, 0x0000_0001_0000_1000);
        assert_eq!(parsed.section_count, 1);
        assert_eq!(parsed.import_count, 0);
        let sec = parsed.section_at(&bie, 0).unwrap();
        assert_eq!(sec.perms, perms::READ | perms::EXEC);
        assert_eq!(sec.vaddr, 0x0000_0001_0000_1000);
    }

    #[test]
    fn macho_reject_arm64() {
        let err = super::parse(&build_macho(0x0100_000C, 0x1000)).unwrap_err();
        assert!(
            err.contains("ARM64"),
            "phải từ chối ARM64 với thông báo rõ ràng, nhận: {err}"
        );
    }

    #[test]
    fn macho_reject_i386() {
        let err = super::parse(&build_macho(CPU_TYPE_I386, 0x1000)).unwrap_err();
        assert!(err.contains("32-bit"), "unexpected: {err}");
    }

    #[test]
    fn macho_parse_fat_binary() {
        let macho = make_macho_x64();
        let mut fat = vec![0u8; 0x1000 + macho.len()];
        fat[0..4].copy_from_slice(&FAT_MAGIC_BE); // 0xCAFEBABE big-endian
        fat[4..8].copy_from_slice(&1u32.to_be_bytes()); // nfat_arch big-endian
        // fat_arch 20 byte big-endian tại offset 8
        fat[8..12].copy_from_slice(&CPU_TYPE_X86_64.to_be_bytes());
        fat[12..16].copy_from_slice(&3u32.to_be_bytes());
        fat[16..20].copy_from_slice(&(0x1000u32).to_be_bytes()); // offset slice
        fat[20..24].copy_from_slice(&(macho.len() as u32).to_be_bytes());
        fat[0x1000..0x1000 + macho.len()].copy_from_slice(&macho);
        let exe = super::parse(&fat).expect("Fat Binary x86_64 phải parse được");
        assert_eq!(exe.arch, BieArch::X86_64);
        assert_eq!(exe.entry_vaddr, 0x0000_0001_0000_1000);
        assert_eq!(exe.sections.len(), 1);
        assert_eq!(exe.format, ExeFormat::MachO64);
    }

    #[test]
    fn macho_symtab_and_dylib() {
        // Mach-O x86_64 với LC_SYMTAB (24 byte) + LC_LOAD_DYLIB (tên dylib không bị mất 8 ký tự đầu).
        let hdr = 32usize;
        let seg_cmd = 72 + 80;
        let symtab_cmd = 24;
        let dylib_cmd = 36;
        let sizeofcmds = seg_cmd + symtab_cmd + dylib_cmd + 24;
        let payload_off = 0x1000u64;
        let dylib_name = b"libSystem.dylib\0";
        let mut f = vec![0u8; payload_off as usize + CODE.len() + 0x200];
        f[0..4].copy_from_slice(&MH_CIGAM_64_LE);
        f[4..8].copy_from_slice(&CPU_TYPE_X86_64.to_le_bytes());
        f[8..12].copy_from_slice(&3u32.to_le_bytes());
        f[12..16].copy_from_slice(&2u32.to_le_bytes());
        f[16..20].copy_from_slice(&4u32.to_le_bytes()); // ncmds
        f[20..24].copy_from_slice(&(sizeofcmds as u32).to_le_bytes());
        // LC_SEGMENT_64
        let seg = hdr;
        f[seg..seg + 4].copy_from_slice(&LC_SEGMENT_64.to_le_bytes());
        f[seg + 4..seg + 8].copy_from_slice(&(seg_cmd as u32).to_le_bytes());
        f[seg + 8..seg + 15].copy_from_slice(b"__TEXT\0");
        f[seg + 24..seg + 32].copy_from_slice(&0x0000_0001_0000_0000u64.to_le_bytes());
        f[seg + 32..seg + 40].copy_from_slice(&0x2000u64.to_le_bytes());
        f[seg + 40..seg + 48].copy_from_slice(&payload_off.to_le_bytes());
        f[seg + 48..seg + 56].copy_from_slice(&0x1000u64.to_le_bytes());
        f[seg + 56..seg + 60].copy_from_slice(&7u32.to_le_bytes());
        f[seg + 60..seg + 64].copy_from_slice(&5u32.to_le_bytes());
        f[seg + 64..seg + 68].copy_from_slice(&1u32.to_le_bytes());
        let s = seg + LC_SEGMENT_64_HDR_SIZE;
        f[s..s + 7].copy_from_slice(b"__text\0");
        f[s + 16..s + 23].copy_from_slice(b"__TEXT\0");
        f[s + 32..s + 40].copy_from_slice(&0x0000_0001_0000_1000u64.to_le_bytes());
        f[s + 40..s + 48].copy_from_slice(&(CODE.len() as u64).to_le_bytes());
        f[s + 48..s + 52].copy_from_slice(&(payload_off as u32).to_le_bytes());
        f[s + 52..s + 56].copy_from_slice(&12u32.to_le_bytes());
        f[payload_off as usize..payload_off as usize + CODE.len()].copy_from_slice(&CODE);
        // LC_SYMTAB tại seg + seg_cmd
        let sym = seg + seg_cmd;
        f[sym..sym + 4].copy_from_slice(&LC_SYMTAB.to_le_bytes());
        f[sym + 4..sym + 8].copy_from_slice(&(symtab_cmd as u32).to_le_bytes());
        f[sym + 8..sym + 12].copy_from_slice(&(0x200u32).to_le_bytes()); // symoff
        f[sym + 12..sym + 16].copy_from_slice(&(1u32).to_le_bytes()); // nsyms
        f[sym + 16..sym + 20].copy_from_slice(&(0x300u32).to_le_bytes()); // stroff
        f[sym + 20..sym + 24].copy_from_slice(&(32u32).to_le_bytes()); // strsize ("ExitProcess\0")
        // nlist_64 tại 0x200: strx=1, n_type=0 (N_UNDF), n_sect=0
        f[0x200..0x204].copy_from_slice(&1u32.to_le_bytes());
        f[0x208] = 0; // n_type
        f[0x209] = 0; // n_sect
        // strtab tại 0x300: "\0ExitProcess\0"
        f[0x301..0x301 + 12].copy_from_slice(b"ExitProcess\0");
        // LC_LOAD_DYLIB tại sym + symtab_cmd
        let dyl = sym + symtab_cmd;
        f[dyl..dyl + 4].copy_from_slice(&LC_LOAD_DYLIB.to_le_bytes());
        f[dyl + 4..dyl + 8].copy_from_slice(&(dylib_cmd as u32).to_le_bytes());
        f[dyl + 8..dyl + 12].copy_from_slice(&(16u32).to_le_bytes()); // name_off: "libSystem.dylib\0" bắt đầu ở dyl + 16
        f[dyl + 16..dyl + 16 + dylib_name.len()].copy_from_slice(dylib_name);
        // LC_MAIN
        let main = dyl + dylib_cmd;
        f[main..main + 4].copy_from_slice(&LC_MAIN.to_le_bytes());
        f[main + 4..main + 8].copy_from_slice(&24u32.to_le_bytes());
        f[main + 8..main + 16].copy_from_slice(&0x1000u64.to_le_bytes());

        let exe = super::parse(&f).expect("Mach-O symtab+dylib phải parse được");
        assert_eq!(exe.imports.len(), 1);
        assert_eq!(exe.imports[0].name, "ExitProcess");
        assert_eq!(exe.imports[0].dll, "libSystem.dylib");
    }
}
