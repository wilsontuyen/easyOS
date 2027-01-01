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
        && bytes[4] == 2 // ELFCLASS64
        && bytes[5] == 1 // ELFDATA2LSB
}

pub fn parse(bytes: &[u8]) -> Result<ExeFile, String> {
    if bytes.len() < 64 {
        return Err("ELF: tệp quá nhỏ".into());
    }
    if !probe(bytes) {
        return Err("ELF: không phải ELF64 little-endian".into());
    }
    let e_type = rd16(bytes, 16).ok_or("ELF: đọc e_type")?;
    let e_machine = rd16(bytes, 18).ok_or("ELF: đọc e_machine")?;
    if e_machine != EM_X86_64 {
        return Err(format!(
            "ELF: kiến trúc 0x{:04X} không hỗ trợ (chỉ x86_64)",
            e_machine
        ));
    }
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(format!(
            "ELF: kiểu 0x{:04X} không hỗ trợ (chỉ ET_EXEC/ET_DYN)",
            e_type
        ));
    }
    let entry = rd64(bytes, 24).ok_or("ELF: đọc e_entry")?;
    let phoff = rd64(bytes, 32).ok_or("ELF: đọc e_phoff")?;
    let shoff = rd64(bytes, 40).ok_or("ELF: đọc e_shoff")?;
    let phentsize = rd16(bytes, 54).ok_or("ELF: đọc e_phentsize")?;
    let phnum = rd16(bytes, 56).ok_or("ELF: đọc e_phnum")?;
    let shentsize = rd16(bytes, 58).ok_or("ELF: đọc e_shentsize")?;
    let shnum = rd16(bytes, 60).ok_or("ELF: đọc e_shnum")?;
    if phentsize < 56 {
        return Err("ELF: e_phentsize quá nhỏ".into());
    }
    let mut sections = Vec::new();
    let mut preferred_base: Option<u64> = None;
    let mut max_end: Option<u64> = None;
    for i in 0..phnum as usize {
        let p = phoff
            .checked_add((i * phentsize as usize) as u64)
            .ok_or("ELF: tràn bảng chương trình")?;
        let p_type = rd32(bytes, p as usize).ok_or("ELF: đọc p_type")?;
        if p_type != PT_LOAD {
            continue;
        }
        let flags = rd32(bytes, p as usize + 4).ok_or("ELF: đọc p_flags")?;
        let offset = rd64(bytes, p as usize + 8).ok_or("ELF: đọc p_offset")?;
        let vaddr = rd64(bytes, p as usize + 16).ok_or("ELF: đọc p_vaddr")?;
        let filesz = rd64(bytes, p as usize + 32).ok_or("ELF: đọc p_filesz")?;
        let memsz = rd64(bytes, p as usize + 40).ok_or("ELF: đọc p_memsz")?;
        let _align = rd64(bytes, p as usize + 48).ok_or("ELF: đọc p_align")?.max(1);
        if offset.checked_add(filesz).ok_or("ELF: tràn segment")? > bytes.len() as u64 {
            return Err(format!("ELF: segment tại 0x{:016X} vượt quá tệp", vaddr));
        }
        let perms = perms_of((flags & PF_R) != 0, (flags & PF_W) != 0, (flags & PF_X) != 0);
        let end = vaddr.checked_add(memsz).ok_or("ELF: tràn vaddr + memsz")?;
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
    let preferred_base = preferred_base.ok_or("ELF: không có segment PT_LOAD")?;
    let image_size = align_up(max_end.unwrap_or(preferred_base) - preferred_base, 4096);
    if image_size == 0 {
        return Err("ELF: image_size bằng 0".into());
    }
    let image_end = preferred_base.checked_add(image_size).ok_or("ELF: tràn image_size")?;
    if entry < preferred_base || entry >= image_end {
        return Err("ELF: điểm vào nằm ngoài image".into());
    }
    if !sections.iter().any(|s| {
        s.perms & perms::EXEC != 0
            && entry >= s.vaddr
            && entry < s.vaddr.checked_add(s.vsize).unwrap_or(0)
    }) {
        return Err("ELF: điểm vào nằm ngoài segment có quyền thực thi".into());
    }
    let mut relocs = Vec::new();
    if shoff != 0 && shnum > 0 && shentsize >= 64 {
        for i in 0..shnum as usize {
            let s =
                shoff.checked_add((i * shentsize as usize) as u64).ok_or("ELF: tràn bảng section")?
                    as usize;
            let sh_type = rd32(bytes, s + 4).ok_or("ELF: đọc sh_type")?;
            if sh_type != SHT_RELA {
                continue;
            }
            let sh_offset = rd64(bytes, s + 24).ok_or("ELF: đọc sh_offset")?;
            let sh_size = rd64(bytes, s + 32).ok_or("ELF: đọc sh_size")?;
            let sh_entsize = rd64(bytes, s + 56).ok_or("ELF: đọc sh_entsize")?.max(24);
            let mut o = sh_offset;
            let rela_end = sh_offset.checked_add(sh_size).ok_or("ELF: tràn section rela")?;
            while o.checked_add(24).unwrap_or(0) <= rela_end {
                let r_offset = rd64(bytes, o as usize).ok_or("ELF: đọc r_offset")?;
                let r_info = rd64(bytes, o as usize + 8).ok_or("ELF: đọc r_info")?;
                if r_info & 0xFFFFFFFF == R_X86_64_64 {
                    if r_offset >= preferred_base {
                        relocs.push(ExeReloc {
                            offset: r_offset.checked_sub(preferred_base).ok_or("ELF: tràn RVA reloc")?,
                            ty: reloc::ABS64,
                        });
                    }
                }
                o = o.checked_add(sh_entsize).ok_or("ELF: tràn offset rela")?;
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
            let s =
                shoff.checked_add((i * shentsize as usize) as u64).ok_or("ELF: tràn bảng section")?
                    as usize;
            if rd32(bytes, s + 4).ok_or("ELF: đọc sh_type")? != SHT_SYMTAB {
                continue;
            }
            let link = rd32(bytes, s + 40).ok_or("ELF: đọc sh_link")? as usize;
            symtab_offset = Some(rd64(bytes, s + 24).ok_or("ELF: đọc sh_offset")?);
            symtab_size = rd64(bytes, s + 32).ok_or("ELF: đọc sh_size")?;
            symtab_entsize = rd64(bytes, s + 56).ok_or("ELF: đọc sh_entsize")?.max(24);
            if link < shnum as usize {
                strtab_offset = Some(
                    rd64(
                        bytes,
                        shoff.checked_add((link * shentsize as usize) as u64)
                            .ok_or("ELF: tràn")? as usize
                            + 24,
                    )
                    .ok_or("ELF: đọc strtab offset")?,
                );
            }
        }
        if let (Some(symtab_offset), Some(strtab_offset)) = (symtab_offset, strtab_offset) {
            let mut o = symtab_offset;
            let sym_end = symtab_offset.checked_add(symtab_size).ok_or("ELF: tràn symtab")?;
            while o.checked_add(symtab_entsize).unwrap_or(0) <= sym_end {
                let st_name = rd32(bytes, o as usize).ok_or("ELF: đọc st_name")? as u64;
                let st_info = bytes.get(o as usize + 16).copied().unwrap_or(0);
                let st_shndx = rd16(bytes, o as usize + 18).ok_or("ELF: đọc st_shndx")?;
                let binding = st_info >> 4;
                if st_shndx == SHN_UNDEF
                    && (binding == STB_GLOBAL || binding == STB_WEAK)
                    && st_name != 0
                {
                    let name = cstr_nul(
                        bytes,
                        strtab_offset.checked_add(st_name).ok_or("ELF: tràn tên biểu tượng")? as usize,
                    )
                    .ok_or_else(|| {
                        format!("ELF: tên biểu tượng tại 0x{:X} không hợp lệ", st_name)
                    })?;
                    imports.push(ExeImport {
                        dll: String::new(),
                        name,
                        patch_vaddr: 0,
                        call_conv: call_conv::SYSV64,
                    });
                }
                o = o.checked_add(symtab_entsize).ok_or("ELF: tràn offset biểu tượng")?;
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
