//! Phân tích ELF64 little-endian. Không phụ thuộc crate ngoài `bie-format` + `std`.

use crate::model::{align_up, ExeFile, ExeFormat, ExeImport, ExeReloc, ExeSection, perms_of};
use bie_format::{self, perms, reloc, BieArch, call_conv};

const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const PT_LOAD: u32 = 1;
const PF_X: u32 = 1;
const PF_W: u32 = 2;
const PF_R: u32 = 4;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const EM_X86_64: u16 = 0x3E;
const EM_386: u16 = 3;
const SHT_SYMTAB: u32 = 2;
const SHT_RELA: u32 = 4;
const R_X86_64_64: u64 = 1;
const SHN_UNDEF: u16 = 0;
const STB_GLOBAL: u8 = 1;
const STB_WEAK: u8 = 2;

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
    bytes.len() >= 64
        && &bytes[0..4] == ELF_MAGIC
        && (bytes[4] == 1 || bytes[4] == 2) // ELFCLASS32 hoặc ELFCLASS64
        && bytes[5] == 1 // ELFDATA2LSB
}

pub fn parse(bytes: &[u8]) -> Result<ExeFile, String> {
    if bytes.len() < 64 {
        return Err("ELF: tệp quá nhỏ".into());
    }
    if &bytes[0..4] != ELF_MAGIC {
        return Err("ELF: không phải magic ELF".into());
    }
    if bytes[5] != 1 {
        return Err("ELF: chỉ hỗ trợ little-endian".into());
    }
    match bytes[4] {
        1 => parse_elf32(bytes),
        2 => parse_elf64(bytes),
        other => Err(format!("ELF: EI_CLASS={} không hỗ trợ", other)),
    }
}
fn parse_elf64(bytes: &[u8]) -> Result<ExeFile, String> {
    let e_type = rd16(bytes, 16).ok_or("ELF64: đọc e_type")?;
    let e_machine = rd16(bytes, 18).ok_or("ELF64: đọc e_machine")?;
    if e_machine != EM_X86_64 {
        return Err(format!(
            "ELF64: kiến trúc 0x{:04X} không hỗ trợ (chỉ x86_64)",
            e_machine
        ));
    }
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(format!(
            "ELF64: kiểu 0x{:04X} không hỗ trợ (chỉ ET_EXEC/ET_DYN)",
            e_type
        ));
    }
    let entry = rd64(bytes, 24).ok_or("ELF64: đọc e_entry")?;
    let phoff = rd64(bytes, 32).ok_or("ELF64: đọc e_phoff")?;
    let shoff = rd64(bytes, 40).ok_or("ELF64: đọc e_shoff")?;
    let phentsize = rd16(bytes, 54).ok_or("ELF64: đọc e_phentsize")?;
    let phnum = rd16(bytes, 56).ok_or("ELF64: đọc e_phnum")?;
    let shentsize = rd16(bytes, 58).ok_or("ELF64: đọc e_shentsize")?;
    let shnum = rd16(bytes, 60).ok_or("ELF64: đọc e_shnum")?;
    if phentsize < 56 {
        return Err("ELF64: e_phentsize quá nhỏ".into());
    }
    let mut sections = Vec::new();
    let mut preferred_base: Option<u64> = None;
    let mut max_end: Option<u64> = None;
    for i in 0..phnum as usize {
        let p = phoff
            .checked_add((i * phentsize as usize) as u64)
            .ok_or("ELF64: tràn bảng chương trình")?;
        let p_type = rd32(bytes, p as usize).ok_or("ELF64: đọc p_type")?;
        if p_type != PT_LOAD {
            continue;
        }
        let flags = rd32(bytes, p as usize + 4).ok_or("ELF64: đọc p_flags")?;
        let offset = rd64(bytes, p as usize + 8).ok_or("ELF64: đọc p_offset")?;
        let vaddr = rd64(bytes, p as usize + 16).ok_or("ELF64: đọc p_vaddr")?;
        let filesz = rd64(bytes, p as usize + 32).ok_or("ELF64: đọc p_filesz")?;
        let memsz = rd64(bytes, p as usize + 40).ok_or("ELF64: đọc p_memsz")?;
        let _align = rd64(bytes, p as usize + 48).ok_or("ELF64: đọc p_align")?.max(1);
        if offset.checked_add(filesz).ok_or("ELF64: tràn segment")? > bytes.len() as u64 {
            return Err(format!("ELF64: segment tại 0x{:016X} vượt quá tệp", vaddr));
        }
        let perms = perms_of((flags & PF_R) != 0, (flags & PF_W) != 0, (flags & PF_X) != 0);
        let end = vaddr.checked_add(memsz).ok_or("ELF64: tràn vaddr + memsz")?;
        preferred_base = Some(match preferred_base {
            Some(b) => b.min(vaddr),
            None => vaddr,
        });
        max_end = Some(match max_end {
            Some(m) => m.max(end),
            None => end,
        });
        sections.push(ExeSection {
            name: format!("segment@{:08X}", vaddr),
            vaddr,
            vsize: memsz,
            file_offset: offset,
            file_size: filesz,
            perms,
            data: bytes[offset as usize..(offset + filesz) as usize].to_vec(),
        });
    }
    let preferred_base = preferred_base.ok_or("ELF64: không có segment PT_LOAD")?;
    let image_size = align_up(max_end.unwrap_or(preferred_base) - preferred_base, 4096);
    if image_size == 0 {
        return Err("ELF64: image_size bằng 0".into());
    }
    let image_end = preferred_base.checked_add(image_size).ok_or("ELF64: tràn image_size")?;
    if entry < preferred_base || entry >= image_end {
        return Err("ELF64: điểm vào nằm ngoài image".into());
    }
    if !sections.iter().any(|s| {
        s.perms & perms::EXEC != 0
            && entry >= s.vaddr
            && entry < s.vaddr.checked_add(s.vsize).unwrap_or(0)
    }) {
        return Err("ELF64: điểm vào nằm ngoài segment có quyền thực thi".into());
    }
    let mut relocs = Vec::new();
    if shoff != 0 && shnum > 0 && shentsize >= 64 {
        for i in 0..shnum as usize {
            let s = shoff
                .checked_add((i * shentsize as usize) as u64)
                .ok_or("ELF64: tràn bảng section")?
                as usize;
            let sh_type = rd32(bytes, s + 4).ok_or("ELF64: đọc sh_type")?;
            if sh_type != SHT_RELA {
                continue;
            }
            let sh_offset = rd64(bytes, s + 24).ok_or("ELF64: đọc sh_offset")?;
            let sh_size = rd64(bytes, s + 32).ok_or("ELF64: đọc sh_size")?;
            let sh_entsize = rd64(bytes, s + 56).ok_or("ELF64: đọc sh_entsize")?.max(24);
            let mut o = sh_offset;
            let rela_end = sh_offset.checked_add(sh_size).ok_or("ELF64: tràn section rela")?;
            while o.checked_add(24).unwrap_or(0) <= rela_end {
                let r_offset = rd64(bytes, o as usize).ok_or("ELF64: đọc r_offset")?;
                let r_info = rd64(bytes, o as usize + 8).ok_or("ELF64: đọc r_info")?;
                if r_info & 0xFFFFFFFF == R_X86_64_64 {
                    if r_offset >= preferred_base {
                        relocs.push(ExeReloc {
                            offset: r_offset.checked_sub(preferred_base).ok_or("ELF64: tràn RVA reloc")?,
                            ty: reloc::ABS64,
                        });
                    }
                }
                o = o.checked_add(sh_entsize).ok_or("ELF64: tràn offset rela")?;
            }
        }
    }
    let mut imports = Vec::new();
    if shoff != 0 && shnum > 0 && shentsize >= 64 {
        // Tìm .symtab và bảng chuỗi liên kết của nó (sh_link).
        let mut symtab_offset: Option<u64> = None;
        let mut symtab_size = 0u64;
        let mut symtab_entsize = 0u64;
        let mut strtab_offset: Option<u64> = None;
        for i in 0..shnum as usize {
            let s = shoff
                .checked_add((i * shentsize as usize) as u64)
                .ok_or("ELF64: tràn bảng section")?
                as usize;
            if rd32(bytes, s + 4).ok_or("ELF64: đọc sh_type")? != SHT_SYMTAB {
                continue;
            }
            let link = rd32(bytes, s + 40).ok_or("ELF64: đọc sh_link")? as usize;
            symtab_offset = Some(rd64(bytes, s + 24).ok_or("ELF64: đọc sh_offset")?);
            symtab_size = rd64(bytes, s + 32).ok_or("ELF64: đọc sh_size")?;
            symtab_entsize = rd64(bytes, s + 56).ok_or("ELF64: đọc sh_entsize")?.max(24);
            if link < shnum as usize {
                strtab_offset = Some(
                    rd64(
                        bytes,
                        shoff.checked_add((link * shentsize as usize) as u64)
                            .ok_or("ELF64: tràn")? as usize
                            + 24,
                    )
                    .ok_or("ELF64: đọc strtab offset")?,
                );
            }
        }
        if let (Some(symtab_offset), Some(strtab_offset)) = (symtab_offset, strtab_offset) {
            let mut o = symtab_offset;
            let sym_end = symtab_offset.checked_add(symtab_size).ok_or("ELF64: tràn symtab")?;
            while o.checked_add(symtab_entsize).unwrap_or(0) <= sym_end {
                let st_name = rd32(bytes, o as usize).ok_or("ELF64: đọc st_name")? as u64;
                let st_info = bytes.get(o as usize + 16).copied().unwrap_or(0);
                let st_shndx = rd16(bytes, o as usize + 18).ok_or("ELF64: đọc st_shndx")?;
                let binding = st_info >> 4;
                if st_shndx == SHN_UNDEF
                    && (binding == STB_GLOBAL || binding == STB_WEAK)
                    && st_name != 0
                {
                    let name = cstr_nul(
                        bytes,
                        strtab_offset.checked_add(st_name).ok_or("ELF64: tràn tên biểu tượng")? as usize,
                    )
                    .ok_or_else(|| {
                        format!("ELF64: tên biểu tượng tại 0x{:X} không hợp lệ", st_name)
                    })?;
                    imports.push(ExeImport {
                        dll: String::new(),
                        name,
                        patch_vaddr: 0,
                        call_conv: call_conv::SYSV64,
                    });
                }
                o = o.checked_add(symtab_entsize).ok_or("ELF64: tràn offset biểu tượng")?;
            }
        }
    }
    Ok(ExeFile {
        format: ExeFormat::Elf64,
        arch: BieArch::X86_64,
        entry_vaddr: entry,
        preferred_base,
        image_size,
        sections,
        imports,
        relocs,
        is_dotnet: false,
        icon_rgba: None,
    })
}

/// Phân tích ELF32 little-endian (x86, `EM_386 = 3`). Không đụng nhánh ELF64.
fn parse_elf32(bytes: &[u8]) -> Result<ExeFile, String> {
    // ELF32 header: e_type(16), e_machine(18), e_entry(24), e_phoff(28), e_shoff(32),
    // e_phentsize(42), e_phnum(44), e_shentsize(46), e_shnum(48), e_shstrndx(50).
    let e_type = rd16(bytes, 16).ok_or("ELF32: đọc e_type")?;
    let e_machine = rd16(bytes, 18).ok_or("ELF32: đọc e_machine")?;
    if e_machine != EM_386 {
        return Err(format!(
            "ELF32: kiến trúc 0x{:04X} không hỗ trợ (chỉ EM_386/x86)",
            e_machine
        ));
    }
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(format!(
            "ELF32: kiểu 0x{:04X} không hỗ trợ (chỉ ET_EXEC/ET_DYN)",
            e_type
        ));
    }
    let entry = rd32(bytes, 24).ok_or("ELF32: đọc e_entry")? as u64;
    let phoff = rd32(bytes, 28).ok_or("ELF32: đọc e_phoff")? as u64;
    let _shoff = rd32(bytes, 32).ok_or("ELF32: đọc e_shoff")? as u64;
    let phentsize = rd16(bytes, 42).ok_or("ELF32: đọc e_phentsize")?;
    let phnum = rd16(bytes, 44).ok_or("ELF32: đọc e_phnum")?;
    let _shentsize = rd16(bytes, 46).ok_or("ELF32: đọc e_shentsize")?;
    let _shnum = rd16(bytes, 48).ok_or("ELF32: đọc e_shnum")?;
    let _shstrndx = rd16(bytes, 50).ok_or("ELF32: đọc e_shstrndx")?;
    if phentsize < 32 {
        return Err("ELF32: e_phentsize quá nhỏ".into());
    }
    let mut sections = Vec::new();
    let mut preferred_base: Option<u64> = None;
    let mut max_end: Option<u64> = None;
    for i in 0..phnum as usize {
        let p = phoff
            .checked_add((i * phentsize as usize) as u64)
            .ok_or("ELF32: tràn bảng chương trình")?;
        let p_type = rd32(bytes, p as usize).ok_or("ELF32: đọc p_type")?;
        if p_type != PT_LOAD {
            continue;
        }
        let offset = rd32(bytes, p as usize + 4).ok_or("ELF32: đọc p_offset")? as u64;
        let vaddr = rd32(bytes, p as usize + 8).ok_or("ELF32: đọc p_vaddr")? as u64;
        // p_paddr tại p + 12 (bỏ qua).
        let filesz = rd32(bytes, p as usize + 16).ok_or("ELF32: đọc p_filesz")? as u64;
        let memsz = rd32(bytes, p as usize + 20).ok_or("ELF32: đọc p_memsz")? as u64;
        let flags = rd32(bytes, p as usize + 24).ok_or("ELF32: đọc p_flags")?;
        let _align = rd32(bytes, p as usize + 28).ok_or("ELF32: đọc p_align")?.max(1);
        if offset.checked_add(filesz).ok_or("ELF32: tràn segment")? > bytes.len() as u64 {
            return Err(format!("ELF32: segment tại 0x{:08X} vượt quá tệp", vaddr));
        }
        let perms = perms_of((flags & PF_R) != 0, (flags & PF_W) != 0, (flags & PF_X) != 0);
        let end = vaddr.checked_add(memsz).ok_or("ELF32: tràn vaddr + memsz")?;
        preferred_base = Some(match preferred_base {
            Some(b) => b.min(vaddr),
            None => vaddr,
        });
        max_end = Some(match max_end {
            Some(m) => m.max(end),
            None => end,
        });
        sections.push(ExeSection {
            name: format!("segment@{:08X}", vaddr),
            vaddr,
            vsize: memsz,
            file_offset: offset,
            file_size: filesz,
            perms,
            data: bytes[offset as usize..(offset + filesz) as usize].to_vec(),
        });
    }
    let preferred_base = preferred_base.ok_or("ELF32: không có segment PT_LOAD")?;
    let image_size = align_up(max_end.unwrap_or(preferred_base) - preferred_base, 4096);
    if image_size == 0 {
        return Err("ELF32: image_size bằng 0".into());
    }
    let image_end = preferred_base.checked_add(image_size).ok_or("ELF32: tràn image_size")?;
    if entry < preferred_base || entry >= image_end {
        return Err("ELF32: điểm vào nằm ngoài image".into());
    }
    if !sections.iter().any(|s| {
        s.perms & perms::EXEC != 0
            && entry >= s.vaddr
            && entry < s.vaddr.checked_add(s.vsize).unwrap_or(0)
    }) {
        return Err("ELF32: điểm vào nằm ngoài segment có quyền thực thi".into());
    }
    // ELF32 dùng relazioni rel (không có addend); chưa trích xuất relocs/imports chi tiết
    // trong bản trình bày đầu tiên, để trống và pack vẫn nhận các section PT_LOAD.
    let relocs = Vec::new();
    let imports = Vec::new();
    Ok(ExeFile {
        format: ExeFormat::Elf32,
        arch: BieArch::X86_32,
        entry_vaddr: entry,
        preferred_base,
        image_size,
        sections,
        imports,
        relocs,
        is_dotnet: false,
        icon_rgba: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Xây dựng một ELF32 tối th hợp lệ: magic, ELFCLASS32/ELFDATA2LSB, ET_EXEC,
    /// EM_386, 1 segment PT_LOAD (R|X) tại vaddr 0x0800_1000, entry cùng địa chỉ.
    fn build_min_elf32() -> Vec<u8> {
        let mut b = vec![0u8; 256];
        // ELF header (e_ident + e_type..e_shstrndx, cần ít nhất 52 byte).
        b[0..4].copy_from_slice(b"\x7fELF");
        b[4] = 1; // ELFCLASS32
        b[5] = 1; // ELFDATA2LSB
        b[16..18].copy_from_slice(&2u16.to_le_bytes()); // e_type = ET_EXEC
        b[18..20].copy_from_slice(&3u16.to_le_bytes()); // e_machine = EM_386
        b[24..28].copy_from_slice(&0x0800_1000u32.to_le_bytes()); // e_entry
        b[28..32].copy_from_slice(&64u32.to_le_bytes()); // e_phoff
        b[32..36].copy_from_slice(&0u32.to_le_bytes()); // e_shoff (không có section)
        b[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
        b[44..46].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        b[46..48].copy_from_slice(&0u16.to_le_bytes()); // e_shentsize
        b[48..50].copy_from_slice(&0u16.to_le_bytes()); // e_shnum
        b[50..52].copy_from_slice(&0u16.to_le_bytes()); // e_shstrndx
        // Program header tại offset 64 (32 byte, PT_LOAD R|X).
        b[64..68].copy_from_slice(&1u32.to_le_bytes()); // p_type = PT_LOAD
        b[68..72].copy_from_slice(&128u32.to_le_bytes()); // p_offset
        b[72..76].copy_from_slice(&0x0800_1000u32.to_le_bytes()); // p_vaddr
        b[76..80].copy_from_slice(&0x0800_1000u32.to_le_bytes()); // p_paddr
        b[80..84].copy_from_slice(&4u32.to_le_bytes()); // p_filesz
        b[84..88].copy_from_slice(&4u32.to_le_bytes()); // p_memsz
        b[88..92].copy_from_slice(&5u32.to_le_bytes()); // p_flags = PF_R|PF_X
        b[92..96].copy_from_slice(&4096u32.to_le_bytes()); // p_align
        // Payload segment tại offset 128.
        b[128..132].copy_from_slice(&[0xCC, 0xCC, 0xCC, 0xCC]);
        b
    }

    #[test]
    fn elf32_detect_and_parse_min() {
        let b = build_min_elf32();
        assert!(probe(&b));
        assert!(crate::model::detect_format(&b).is_ok());
        let exe = crate::model::parse_exe(&b).unwrap();
        assert_eq!(exe.format, ExeFormat::Elf32);
        assert_eq!(exe.arch, BieArch::X86_32);
        assert_eq!(exe.entry_vaddr, 0x0800_1000);
        assert_eq!(exe.sections.len(), 1);
        assert_eq!(exe.sections[0].vaddr, 0x0800_1000);
        assert_eq!(exe.sections[0].file_size, 4);
        assert!(exe.sections[0].perms & perms::EXEC != 0);
    }

    #[test]
    fn elf32_rejects_wrong_machine() {
        let mut b = build_min_elf32();
        b[18..20].copy_from_slice(&0x3Eu16.to_le_bytes()); // e_machine = EM_X86_64
        let err = crate::model::parse_exe(&b).unwrap_err();
        assert!(err.contains("EM_386"), "lỗi thực tế: {err}");
    }

    #[test]
    fn elf32_rejects_big_endian() {
        let mut b = build_min_elf32();
        b[5] = 2; // ELFDATA2MSB
        assert!(crate::model::parse_exe(&b).is_err());
    }
}
