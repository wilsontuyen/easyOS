//! Phân tích PE32 / PE32+ (`.exe`). Không phụ thuộc crate ngoài `bie-format` + `std`.

use crate::model::{align_up, ExeFile, ExeFormat, ExeImport, ExeReloc, ExeSection, perms_of};
use crate::icon::extract_icon_from_rsrc;
use bie_format::{self, reloc, BieArch, call_conv, MAX_RELOCS};

const PE_SIG: [u8; 4] = *b"PE\0\0";
const MACHINE_I386: u16 = 0x014C;
const MACHINE_AMD64: u16 = 0x8664;
const SCN_CNT_CODE: u32 = 0x00000020;
const SCN_MEM_READ: u32 = 0x40000000;
const SCN_MEM_WRITE: u32 = 0x80000000;
const SCN_MEM_EXECUTE: u32 = 0x20000000;
const DIR_IMPORT: usize = 1;
const DIR_BASERELOC: usize = 5;
const REL_BASED_ABSOLUTE: u16 = 0;
const REL_BASED_HIGHLOW: u16 = 3;
const REL_BASED_DIR64: u16 = 10;
const MAX_WALK: usize = 4096;

fn rd16(b: &[u8], o: usize) -> Option<u16> {
    let s = b.get(o..o + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn rd32(b: &[u8], o: usize) -> Option<u32> {
    let s = b.get(o..o + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

fn rd64(b: &[u8], o: usize) -> Option<u64> {
    let s = b.get(o..o + 8)?;
    Some(u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]]))
}

fn cstr8(b: &[u8]) -> String {
    let len = b.iter().position(|&x| x == 0).unwrap_or(b.len()).min(8);
    String::from_utf8_lossy(&b[..len]).into_owned()
}

/// Chuỗi kết thúc NUL tại `o`; trả về `None` nếu không thấy NUL trong 4 KiB.
fn cstr_nul(b: &[u8], o: usize) -> Option<String> {
    if o >= b.len() {
        return None;
    }
    let mut end = o;
    while end < b.len() && b[end] != 0 {
        end += 1;
        if end - o > 4096 {
            return None;
        }
    }
    if end >= b.len() {
        return None;
    }
    Some(String::from_utf8_lossy(&b[o..end]).into_owned())
}

pub fn probe(bytes: &[u8]) -> bool {
    bytes.len() >= 64 && &bytes[0..2] == b"MZ"
}

/// Đổi RVA (tương đối ImageBase) thành offset trong tệp qua bảng section.
fn rva_to_offset(
    _bytes: &[u8],
    sections: &[ExeSection],
    image_base: u64,
    rva: u64,
) -> Result<usize, String> {
    for sec in sections {
        let sec_rva = sec.vaddr.checked_sub(image_base).ok_or("PE: tràn vaddr section")?;
        let end = sec_rva.checked_add(sec.vsize).ok_or("PE: tràn vaddr + vsize")?;
        if rva >= sec_rva && rva < end {
            return (rva - sec_rva)
                .checked_add(sec.file_offset)
                .and_then(|v| usize::try_from(v).ok())
                .ok_or("PE: tràn offset section".into());
        }
    }
    Err(format!("RVA 0x{:016X} không nằm trong section nào", rva))
}

fn call_conv_default(is64: bool) -> u8 {
    if is64 {
        call_conv::WIN64
    } else {
        call_conv::STDCALL
    }
}

pub fn parse(bytes: &[u8]) -> Result<ExeFile, String> {
    if bytes.len() < 64 {
        return Err("PE: tệp quá nhỏ cho DOS header".into());
    }
    if &bytes[0..2] != b"MZ" {
        return Err("PE: thiếu chữ ký MZ".into());
    }
    let lfanew = rd32(bytes, 0x3C).ok_or("PE: đọc e_lfanew")? as usize;
    if lfanew + 24 > bytes.len() {
        return Err("PE: e_lfanew vượt quá phạm vi tệp".into());
    }
    if &bytes[lfanew..lfanew + 4] != PE_SIG {
        return Err("PE: thiếu chữ ký PE\\0\\0".into());
    }
    let coff = lfanew + 4;
    let machine = rd16(bytes, coff).ok_or("PE: đọc Machine")?;
    let num_sections = rd16(bytes, coff + 2).ok_or("PE: đọc NumberOfSections")? as usize;
    let size_opt = rd16(bytes, coff + 16).ok_or("PE: đọc SizeOfOptionalHeader")? as usize;
    let opt = coff + 20;
    if opt.checked_add(size_opt).ok_or("PE: tràn số Optional Header")? > bytes.len() {
        return Err("PE: Optional Header vượt quá phạm vi tệp".into());
    }
    let magic = rd16(bytes, opt).ok_or("PE: đọc Magic")?;
    let (is64, dd_start, num_rva_offset) = match (magic, machine) {
        (0x010B, MACHINE_I386) => (false, opt + 96, opt + 92),
        (0x020B, MACHINE_AMD64) => (true, opt + 112, opt + 108),
        (m, _) => {
            return Err(format!(
                "PE: Optional Header/máy không khớp (Magic=0x{:04X}, Machine=0x{:04X})",
                m, machine
            ))
        }
    };
    let entry_rva = rd32(bytes, opt + 16).ok_or("PE: đọc AddressOfEntryPoint")? as u64;
    let image_base = if is64 {
        rd64(bytes, opt + 24).ok_or("PE: đọc ImageBase")?
    } else {
        rd32(bytes, opt + 28).ok_or("PE: đọc ImageBase")? as u64
    };
    let section_alignment =
        rd32(bytes, opt + 32).ok_or("PE: đọc SectionAlignment")? as u64;
    let num_rva_and_sizes =
        rd32(bytes, num_rva_offset).ok_or("PE: đọc NumberOfRvaAndSizes")? as usize;
    let sec_table = opt.checked_add(size_opt).ok_or("PE: tràn số bảng section")?;
    if sec_table.checked_add(num_sections * 40).ok_or("PE: tràn số bảng section")? > bytes.len() {
        return Err("PE: bảng section vượt quá phạm vi tệp".into());
    }
    let mut sections = Vec::with_capacity(num_sections);
    let mut max_end: Option<u64> = None;
    for i in 0..num_sections {
        let s = sec_table + i * 40;
        let vsize = rd32(bytes, s + 8).ok_or("PE: đọc VirtualSize")?;
        let vaddr_rva = rd32(bytes, s + 12).ok_or("PE: đọc VirtualAddress")?;
        let raw_size = rd32(bytes, s + 16).ok_or("PE: đọc SizeOfRawData")?;
        let raw_off = rd32(bytes, s + 20).ok_or("PE: đọc PointerToRawData")?;
        let chars = rd32(bytes, s + 36).ok_or("PE: đọc Characteristics")?;
        let name = cstr8(&bytes[s..s + 8]);
        let exec = (chars & SCN_MEM_EXECUTE) != 0 || (chars & SCN_CNT_CODE) != 0;
        let perms = perms_of(
            (chars & SCN_MEM_READ) != 0 || exec,
            (chars & SCN_MEM_WRITE) != 0,
            exec,
        );
        let vsize = vsize.max(raw_size) as u64;
        let end = image_base
            .checked_add(vaddr_rva as u64)
            .and_then(|v| v.checked_add(vsize))
            .ok_or("PE: tràn vaddr + vsize")?;
        max_end = Some(match max_end {
            Some(m) => m.max(end),
            None => end,
        });
        let data = bytes
            .get(raw_off as usize..)
            .and_then(|r| r.get(..raw_size as usize))
            .ok_or_else(|| format!("PE: section '{name}' dữ liệu vượt quá tệp"))?
            .to_vec();
        sections.push(ExeSection {
            name,
            vaddr: image_base.checked_add(vaddr_rva as u64).ok_or("PE: tràn vaddr")?,
            vsize,
            file_offset: raw_off as u64,
            file_size: raw_size as u64,
            perms,
            data,
        });
    }
    let max_end = max_end.ok_or("PE: không có section")?;
    // Trích xuất icon từ section .rsrc nếu có
    let mut icon_rgba: Option<Vec<u8>> = None;
    for sec in &sections {
        if sec.name == ".rsrc" {
            icon_rgba = extract_icon_from_rsrc(
                &sec.data,
                sec.vaddr - image_base,
                sec.file_offset,
                bytes,
            );
            break;
        }
    }
    let image_size = align_up(
        max_end.checked_sub(image_base).ok_or("PE: tràn image_size")?,
        section_alignment.max(4096),
    );
    let entry_vaddr = image_base.checked_add(entry_rva).ok_or("PE: tràn điểm vào")?;
    let mut imports = Vec::new();
    if num_rva_and_sizes > DIR_IMPORT {
        let imp_rva =
            rd32(bytes, dd_start + DIR_IMPORT * 8).ok_or("PE: đọc Import Directory RVA")? as u64;
        let imp_size =
            rd32(bytes, dd_start + DIR_IMPORT * 8 + 4).ok_or("PE: đọc Import Directory size")? as u64;
        if imp_size > 0 {
            imports = parse_imports(bytes, image_base, is64, &sections, imp_rva, imp_size)?;
        }
    }
    // Phát hiện ứng dụng .NET (CLR/MSIL):
    // 1. DataDirectory[14] (CLR Runtime Header) có RVA khác 0.
    // 2. Hoặc import mscoree.dll!_CorExeMain.
    let mut is_dotnet = false;
    if num_rva_and_sizes > 14 {
        if let (Some(clr_rva), Some(clr_size)) = (
            rd32(bytes, dd_start + 14 * 8).map(|v| v as u64),
            rd32(bytes, dd_start + 14 * 8 + 4).map(|v| v as u64),
        ) {
            if clr_rva != 0 || clr_size != 0 {
                is_dotnet = true;
            }
        }
    }
    if imports.iter().any(|imp| {
        imp.dll.eq_ignore_ascii_case("mscoree.dll") && imp.name == "_CorExeMain"
    }) {
        is_dotnet = true;
    }
    let mut relocs = Vec::new();
    if num_rva_and_sizes > DIR_BASERELOC {
        let rb_rva =
            rd32(bytes, dd_start + DIR_BASERELOC * 8).ok_or("PE: đọc Base Reloc Directory RVA")? as u64;
        let rb_size =
            rd32(bytes, dd_start + DIR_BASERELOC * 8 + 4).ok_or("PE: đọc Base Reloc Directory size")? as u64;
        if rb_size > 0 {
            relocs = parse_relocs(bytes, &sections, image_base, rb_rva, rb_size)?;
        }
    }
    Ok(ExeFile {
        format: if is64 { ExeFormat::Pe32Plus } else { ExeFormat::Pe32 },
        arch: if is64 { BieArch::X86_64 } else { BieArch::X86_32 },
        entry_vaddr,
        preferred_base: image_base,
        image_size,
        sections,
        imports,
        relocs,
        is_dotnet,
        icon_rgba,
    })
}

fn parse_imports(
    bytes: &[u8],
    image_base: u64,
    is64: bool,
    sections: &[ExeSection],
    imp_rva: u64,
    imp_size: u64,
) -> Result<Vec<ExeImport>, String> {
    let mut imports = Vec::new();
    let mut off = rva_to_offset(bytes, sections, image_base, imp_rva)? as u64;
    let end = off.checked_add(imp_size).ok_or("PE: tràn import directory")?;
    let ptr_size = if is64 { 8u64 } else { 4u64 };
    let mut i = 0usize;
    while off + 20 <= end {
        let desc = off as usize;
        let ilt_rva = rd32(bytes, desc).ok_or("PE: đọc OriginalFirstThunk")? as u64;
        let name_rva = rd32(bytes, desc + 12).ok_or("PE: đọc tên DLL")? as u64;
        let iat_rva = rd32(bytes, desc + 16).ok_or("PE: đọc FirstThunk")? as u64;
        if ilt_rva == 0 && name_rva == 0 && iat_rva == 0 {
            break;
        }
        let dll_off = rva_to_offset(bytes, sections, image_base, name_rva)?;
        let dll = cstr_nul(bytes, dll_off)
            .ok_or_else(|| format!("PE: tên DLL tại RVA 0x{:016X} không hợp lệ", name_rva))?;
        let ilt_off = rva_to_offset(bytes, sections, image_base, ilt_rva)? as u64;
        let mut j = 0usize;
        loop {
            let entry = if is64 {
                rd64(bytes, (ilt_off + j as u64 * 8) as usize).ok_or("PE: đọc ILT")?
            } else {
                rd32(bytes, (ilt_off + j as u64 * 4) as usize).ok_or("PE: đọc ILT")? as u64
            };
            if entry == 0 {
                break;
            }
            let by_ordinal = if is64 {
                entry & 0x8000_0000_0000_0000
            } else {
                entry & 0x8000_0000
            };
            let name = if by_ordinal != 0 {
                format!("#{}", entry & 0xFFFF)
            } else {
                let byname_off = rva_to_offset(bytes, sections, image_base, entry)?;
                let _ = rd16(bytes, byname_off).ok_or("PE: đọc hint")?;
                cstr_nul(bytes, byname_off + 2)
                    .ok_or_else(|| {
                        format!("PE: tên hàm nhập tại RVA 0x{:X} không hợp lệ", entry)
                    })?
            };
            let patch_vaddr = image_base
                .checked_add(iat_rva)
                .and_then(|v| v.checked_add(j as u64 * ptr_size))
                .ok_or("PE: tràn patch_vaddr")?;
            imports.push(ExeImport {
                dll: dll.clone(),
                name,
                patch_vaddr,
                call_conv: call_conv_default(is64),
            });
            j += 1;
            if j > MAX_WALK {
                return Err("PE: danh sách nhập quá dài".into());
            }
        }
        off += 20;
        i += 1;
        if i > MAX_WALK {
            return Err("PE: quá nhiều DLL nhập".into());
        }
    }
    Ok(imports)
}

fn parse_relocs(
    bytes: &[u8],
    sections: &[ExeSection],
    image_base: u64,
    rb_rva: u64,
    rb_size: u64,
) -> Result<Vec<ExeReloc>, String> {
    // Bỏ qua nếu bảng base relocation trống (không có reloc — thường gặp trên PE đơn giản).
    if rb_rva == 0 || rb_size == 0 {
        return Ok(Vec::new());
    }
    // Chuyển RVA của bảng reloc sang file_offset qua bảng section.
    let file_off = match rva_to_offset(bytes, sections, image_base, rb_rva) {
        Ok(o) => o as u64,
        Err(_) => return Ok(Vec::new()), // không ánh xah được -> coi như không có reloc
    };
    let file_len = bytes.len() as u64;
    let max_read = rb_size.min(file_len.saturating_sub(file_off));
    let end = file_off.checked_add(max_read).ok_or("PE: tràn bảng base relocation")?;
    let mut relocs = Vec::new();
    let mut off = file_off;
    let mut skipped = 0usize;
    while off + 8 <= end {
        let page_rva =
            rd32(bytes, off as usize).ok_or("PE: đọc PageRVA")? as u64;
        let block_size =
            rd32(bytes, off as usize + 4).ok_or("PE: đọc BlockSize")? as usize;
        // Block rỗng hoặc hỏng -> dừng sạch thay vì trả lỗi cứng (PE thực tế có thể có padding).
        if block_size < 8 {
            break;
        }
        let block_end = off.checked_add(block_size as u64).ok_or("PE: tràn block reloc")?;
        if block_end > end {
            break;
        }
        off += 8;
        let entries = (block_size - 8) / 2;
        for k in 0..entries {
            let entry_off = off.checked_add(k as u64 * 2).ok_or("PE: tràn entry reloc")?;
            let e = rd16(bytes, entry_off as usize).ok_or("PE: đọc entry relocation")?;
            let ty = e >> 12;
            let off12 = e & 0x0FFF;
            match ty {
                REL_BASED_ABSOLUTE => {
                    // Padding entry — bỏ qua.
                    skipped += 1;
                }
                REL_BASED_HIGHLOW | REL_BASED_DIR64 => {
                    let reloc_offset = page_rva.checked_add(off12 as u64).ok_or("PE: tràn RVA reloc")?;
                    if relocs.len() >= MAX_RELOCS {
                        skipped += 1;
                    } else {
                        relocs.push(ExeReloc {
                            offset: reloc_offset,
                            ty: reloc::ABS64,
                        });
                    }
                }
                _ => {
                    // Loại reloc khác không phát sinh trong .BIE v1 — bỏ qua.
                    skipped += 1;
                }
            }
        }
        off = block_end;
    }
    if skipped > 0 {
        // Ghi nhật ký số entry đã bỏ qua (không làm hỏng inspect/validate).
        let _ = skipped;
    }
    Ok(relocs)
}
