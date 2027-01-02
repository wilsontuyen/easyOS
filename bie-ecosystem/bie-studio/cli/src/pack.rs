//! Đóng gói `.BIE` v1 và tự xác thực bằng `bie_format::parse_bie()`.
//! Các quy tắc đóng gói: W^X bắt buộc, payload căn 4 KiB trong tệp,
//! `BieReloc.offset` là RVA tính từ `preferred_base`,
//! `payload_sha256` băm nối payload các section theo thứ tự bảng section.

use crate::model::{align_up, ExeFile, resolve_abi};
use bie_format::{self, cap_mask, perms, ParsedBie, MAX_IMPORTS, MAX_RELOCS, BIE_ICON_MAGIC};

const BIE_HEADER_SIZE: usize = 160;

/// Xây dựng bytes tệp `.BIE` v1 từ mô hình đã trích xuất, rồi tự xác thực lại
/// toàn bộ bằng `bie_format::parse_bie()` (cùng quy tắc loader nhân áp dụng).
/// Đóng gói `.BIE` v1 khi tất cả import đều có ánh xạ Native ABI (chặt chẽ,
/// mặc định): hàm chưa có ánh xạ -> từ chối và liệt kê toàn bộ, thay vì sinh
/// `.BIE` mà nhân kernel không thể nạp.
pub fn build_bie(exe: &ExeFile, caps: u32) -> Result<Vec<u8>, String> {
    // adaptive=false ⇒ build_bie_inner đã trả Err khi có import chưa ánh xạ,
    // nên fallbacks luôn rỗng ở đây; không cần kiểm tra lại.
    let (bie, _) = build_bie_inner(exe, caps, false)?;
    Ok(bie)
}

/// Tương tự `build_bie`, nhưng cho phép đóng gói thử khi còn import chưa có
/// ánh xạ (Adaptive Fallback): hàm chưa rõ được gán tạm `service_id = 0x00FF`,
/// `fn_id = 1, 2, ...` tăng dần và tên hàm trả về kèm trong `Vec<String>` để
/// người dùng theo dõi / học bổ sung. Tại runtime, nhân Easy OS trả
/// `E_UNSUPPORTED` sạch về Ring 3 và ghi Nhật ký hệ thống (`[BIE-FALLBACK]`)
/// thay vì từ chối gói `.BIE`.
pub fn build_bie_adaptive(exe: &ExeFile, caps: u32) -> Result<(Vec<u8>, Vec<String>), String> {
    build_bie_inner(exe, caps, true)
}

/// Xây dựng bytes `.BIE` v1 và tự xác thực bằng `bie_format::parse_bie()`.
/// Nếu `adaptive` thì import chưa ánh xạ được gán `service_id = 0x00FF` và trả
/// về danh sách các hàm như vậy, thay vì lỗi.
fn build_bie_inner(
    exe: &ExeFile,
    caps: u32,
    adaptive: bool,
) -> Result<(Vec<u8>, Vec<String>), String> {
    if caps & !cap_mask::ALL != 0 {
        return Err(format!(
            "cap_mask 0x{:08X} chứa bit không xác định (v1: VFS=1, UI=2, Net=4)",
            caps
        ));
    }
    if exe.sections.is_empty() {
        return Err("không có section nào để đóng gói".into());
    }
    if exe.imports.len() > MAX_IMPORTS {
        return Err(format!(
            "quá nhiều mục nhập ({} > giới hạn {}) trong .BIE v1",
            exe.imports.len(),
            MAX_IMPORTS
        ));
    }
    if exe.relocs.len() > MAX_RELOCS {
        return Err(format!(
            "quá nhiều mục reloc ({} > giới hạn {}) trong .BIE v1",
            exe.relocs.len(),
            MAX_RELOCS
        ));
    }
    for sec in &exe.sections {
        if sec.perms & perms::WRITE != 0 && sec.perms & perms::EXEC != 0 {
            return Err(format!(
                "Lỗi W^X: section '{}' (perms=0x{:X}) vừa ghi vừa thực thi; hãy tách thành section R|X và section R|W trước khi đóng gói",
                sec.name, sec.perms
            ));
        }
        if sec.vaddr & 0xFFF != 0 {
            return Err(format!(
                "section '{}' có vaddr 0x{:016X} không căn 4 KiB",
                sec.name, sec.vaddr
            ));
        }
    }
    let image_size = align_up(exe.image_size, 4096);
    if image_size == 0 {
        return Err("image_size bằng 0".into());
    }
    let image_end = exe
        .preferred_base
        .checked_add(image_size)
        .ok_or("tràn số preferred_base + image_size")?;
    if exe.entry_vaddr < exe.preferred_base || exe.entry_vaddr >= image_end {
        return Err("điểm vào nằm ngoài khoảng image_size".into());
    }
    let entry_in_exec = exe.sections.iter().any(|s| {
        s.perms & perms::EXEC != 0
            && exe.entry_vaddr >= s.vaddr
            && exe.entry_vaddr < s.vaddr.checked_add(s.vsize).unwrap_or(0)
    });
    if !entry_in_exec {
        return Err("điểm vào nằm ngoài section có quyền EXEC".into());
    }

    // Vị trí payload trong tệp (mỗi payload căn 4 KiB).
    let mut payload_offsets = Vec::with_capacity(exe.sections.len());
    let mut cursor = BIE_HEADER_SIZE
        .checked_add(exe.sections.len() * 40)
        .and_then(|x| x.checked_add(exe.imports.len() * 16))
        .and_then(|x| x.checked_add(exe.relocs.len() * 16))
        .ok_or("tràn số kích thước bảng")?;
    for sec in &exe.sections {
        cursor = align_up(cursor as u64, 4096) as usize;
        let data = sec
            .data
            .get(..sec.file_size as usize)
            .ok_or_else(|| format!("section '{}' data ngắn hơn file_size", sec.name))?;
        payload_offsets.push(cursor as u64);
        cursor += data.len();
    }

    let mut out = Vec::with_capacity(cursor);
    out.resize(cursor, 0);

    // Header.
    out[0..4].copy_from_slice(b"BIE\0");
    out[4..8].copy_from_slice(&1u32.to_le_bytes());
    out[8..12].copy_from_slice(&exe.arch.as_u32().to_le_bytes());
    out[12..16].copy_from_slice(&0u32.to_le_bytes()); // flags
    out[16..20].copy_from_slice(&caps.to_le_bytes());
    out[20..28].copy_from_slice(&exe.entry_vaddr.to_le_bytes());
    out[28..36].copy_from_slice(&exe.preferred_base.to_le_bytes());
    out[36..44].copy_from_slice(&image_size.to_le_bytes());
    out[44..48].copy_from_slice(&(exe.sections.len() as u32).to_le_bytes());
    out[48..52].copy_from_slice(&(exe.imports.len() as u32).to_le_bytes());
    out[52..56].copy_from_slice(&(exe.relocs.len() as u32).to_le_bytes());
    // 56..64 reserved (toàn 0); 64..96 payload_sha256 (điền dưới); 96..160 chữ ký (toàn 0).

    // Bảng section.
    for (i, sec) in exe.sections.iter().enumerate() {
        let b = BIE_HEADER_SIZE + i * 40;
        out[b..b + 8].copy_from_slice(&sec.vaddr.to_le_bytes());
        out[b + 8..b + 16].copy_from_slice(&sec.vsize.to_le_bytes());
        out[b + 16..b + 24].copy_from_slice(&payload_offsets[i].to_le_bytes());
        out[b + 24..b + 32].copy_from_slice(&sec.file_size.to_le_bytes());
        out[b + 32..b + 40].copy_from_slice(&sec.perms.to_le_bytes());
    }

    // Bảng import: ánh xạ từng hàm sang (service_id, fn_id) của Easy OS Native ABI
    // (kernel/src/bie_abi.rs, xem crate::model::resolve_abi).
    let import_base = BIE_HEADER_SIZE + exe.sections.len() * 40;
    let mut mappings: Vec<(u16, u16)> = Vec::with_capacity(exe.imports.len());
    let mut fallbacks: Vec<String> = Vec::new();
    let mut fallback_fn_id: u16 = 1;
    for imp in &exe.imports {
        match resolve_abi(&imp.dll, &imp.name) {
            Some(m) => mappings.push((m.service_id, m.fn_id)),
            None => {
                let entry = format!("{}!{}", imp.dll, imp.name);
                if adaptive {
                    fallbacks.push(entry.clone());
                    mappings.push((0x00FF, fallback_fn_id));
                    fallback_fn_id += 1;
                } else {
                    fallbacks.push(entry);
                }
            }
        }
    }
    if !adaptive && !fallbacks.is_empty() {
        return Err(format!(
            "Các hàm nhập chưa có ánh xạ Native ABI Easy OS (xem kernel/src/bie_abi.rs): {}\n\
             Bổ sung bản ánh xạ trong resolve_abi() (bie-studio/cli/src/model.rs) trước khi pack.",
            fallbacks.join(", ")
        ));
    }
    for (i, imp) in exe.imports.iter().enumerate() {
        let (service_id, fn_id) = mappings[i];
        let b = import_base + i * 16;
        out[b..b + 2].copy_from_slice(&service_id.to_le_bytes());
        out[b + 2..b + 4].copy_from_slice(&fn_id.to_le_bytes());
        out[b + 4..b + 12].copy_from_slice(&imp.patch_vaddr.to_le_bytes());
        out[b + 12] = imp.call_conv;
    }
    // Bảng relocation.
    let reloc_base = import_base + exe.imports.len() * 16;
    for (i, rel) in exe.relocs.iter().enumerate() {
        let b = reloc_base + i * 16;
        out[b..b + 8].copy_from_slice(&rel.offset.to_le_bytes());
        out[b + 8..b + 10].copy_from_slice(&rel.ty.to_le_bytes());
    }

    // Payload các section.
    for (i, sec) in exe.sections.iter().enumerate() {
        let data = sec
            .data
            .get(..sec.file_size as usize)
            .ok_or_else(|| format!("section '{}' data ngắn hơn file_size", sec.name))?;
        out[payload_offsets[i] as usize..][..data.len()].copy_from_slice(data);
    }

    // Mã băm SHA-256 nối payload các section (theo thứ tự bảng section).
    let mut hasher = bie_format::Sha256::new();
    for sec in &exe.sections {
        let data = sec.data.get(..sec.file_size as usize).ok_or_else(|| {
            format!("section '{}' data ngắn hơn file_size", sec.name)
        })?;
        hasher.update(data);
    }
    out[64..96].copy_from_slice(&hasher.finalize());

    // Tự xác thực theo cùng quy tắc loader nhân sẽ áp dụng.
    bie_format::parse_bie(&out)
        .map_err(|e| format!("tự xác thực .BIE thất bại: {:?}", e))?;

    // Nhúng metadata icon tùy chọn ở cuối tệp (sau toàn bộ payload section,
    // không ảnh hưởng BieHeader 160 byte và payload_sha256).
    if let Some(rgba) = &exe.icon_rgba {
        let width: u16 = 32;
        let height: u16 = 32;
        let data_len = rgba.len() as u32;
        let crc = bie_format::crc32(rgba);
        out.extend_from_slice(rgba);
        out.extend_from_slice(&BIE_ICON_MAGIC);
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend_from_slice(&crc.to_le_bytes());
    }

    Ok((out, fallbacks))
}

/// Ký tệp `.BIE` v1 (Ed25519 RFC 8032, thuần `bie_format`): ký 96 byte đầu
/// (`bie[0..96]`, chứa magic...payload_sha256) và ghi 64 byte chữ ký vào
/// `bie[96..160]`. Sau khi ký, tự xác thực bằng khóa công khai suy ra từ
/// `secret_key`.
pub fn sign_bie(bie: &mut [u8], secret_key: &[u8; 32]) -> Result<(), String> {
    if bie.len() < BIE_HEADER_SIZE {
        return Err("tệp .BIE quá ngắn để ký".into());
    }
    let pubkey = bie_format::ed25519::secret_to_public(secret_key);
    let sig = bie_format::ed25519::sign_message(secret_key, &bie[0..96]);
    bie[96..160].copy_from_slice(&sig);
    // Tự xác thực theo quy tắc loader nhân sẽ áp dụng (chữ ký đối với 96 byte đầu).
    bie_format::ed25519::verify_signature(&pubkey, &bie[0..96], &sig)
        .map_err(|e| format!("tự xác thực chữ ký sau khi ký thất bại: {:?}", e))?;
    Ok(())
}

pub fn perms_str(perms: u64) -> String {
    let mut s = String::with_capacity(3);
    s.push(if perms & perms::READ != 0 { 'R' } else { '-' });
    s.push(if perms & perms::WRITE != 0 { 'W' } else { '-' });
    s.push(if perms & perms::EXEC != 0 { 'X' } else { '-' });
    s
}

pub fn validate_summary(p: &ParsedBie, file: &[u8]) -> Result<String, String> {
    let h = &p.header;
    let mut caps = String::new();
    for (bit, name) in [
        (cap_mask::VFS, "VFS"),
        (cap_mask::UI, "UI"),
        (cap_mask::NET, "Net"),
    ] {
        if h.cap_mask & bit != 0 {
            if !caps.is_empty() {
                caps.push(',');
            }
            caps.push_str(name);
        }
    }
    if caps.is_empty() {
        caps = "(không)".into();
    }
    let signed = bie_format::ed25519::is_signed(&h.signature_ed25519);
    let mut s = String::new();
    s.push_str(&format!(".BIE v{} hợp lệ\n", h.version));
    s.push_str(&format!(
        "  arch: {}   entry_vaddr: 0x{:016X}   preferred_base: 0x{:016X}\n",
        h.arch, h.entry_vaddr, h.preferred_base
    ));
    s.push_str(&format!(
        "  image_size: {} ({} byte)   sections: {}   imports: {}   relocs: {}\n",
        h.image_size,
        h.image_size,
        p.section_count,
        p.import_count,
        p.reloc_count
    ));
    s.push_str(&format!(
        "  cap_mask: 0x{:08X} ({})   payload_sha256: {:02x}{:02x}…   Ed25519: {}\n",
        h.cap_mask,
        caps,
        h.payload_sha256[0],
        h.payload_sha256[1],
        if signed {
            "đã ký"
        } else {
            "chưa ký"
        }
    ));
    // Thông tin icon nếu có
    if let Some((w, h, _data)) = bie_format::extract_icon_rgba(file) {
        s.push_str(&format!(
            "  icon: {}x{} RGBA (nhúng trong tệp .BIE)\n",
            w, h
        ));
    }
    for i in 0..p.section_count {
        let sec = p.section_at(file, i).map_err(|e| format!("đọc section [{i}]: {:?}", e))?;
        s.push_str(&format!(
            "  sec[{i}] vaddr=0x{:016X} vsize={} file_offset={} file_size={} perms={}\n",
            sec.vaddr,
            sec.vsize,
            sec.file_offset,
            sec.file_size,
            perms_str(sec.perms)
        ));
    }
    for i in 0..p.import_count {
        let imp = p.import_at(file, i).map_err(|e| format!("đọc import [{i}]: {:?}", e))?;
        s.push_str(&format!(
            "  imp[{i}] service_id=0x{:04X} fn_id=0x{:04X} patch_vaddr=0x{:016X} call_conv={}\n",
            imp.service_id, imp.fn_id, imp.patch_vaddr, imp.call_conv
        ));
    }
    for i in 0..p.reloc_count {
        let rel = p.reloc_at(file, i).map_err(|e| format!("đọc reloc [{i}]: {:?}", e))?;
        s.push_str(&format!(
            "  rel[{i}] offset(RVA)=0x{:016X} ty={}\n",
            rel.offset, rel.ty
        ));
    }
    Ok(s)
}

pub fn inspect_report(exe: &ExeFile) -> String {
    let mut s = String::new();
    s.push_str("KẾT QUẢ PHÂN TÍCH (bie-studio)\n");
    s.push_str(&format!("  Định dạng: {}\n", exe.format.name()));
    s.push_str(&format!("  Kiến trúc: {}\n", exe.arch));
    s.push_str(&format!("  Điểm vào: 0x{:016X}\n", exe.entry_vaddr));
    s.push_str(&format!(
        "  Cơ sở (preferred_base): 0x{:016X}\n",
        exe.preferred_base
    ));
    s.push_str(&format!(
        "  Kích thước image: {} ({} byte)\n",
        exe.image_size, exe.image_size
    ));
    s.push_str(&format!("  Sections ({}):\n", exe.sections.len()));
    let mut wx = false;
    for (i, sec) in exe.sections.iter().enumerate() {
        let is_wx = sec.perms & perms::WRITE != 0 && sec.perms & perms::EXEC != 0;
        if is_wx {
            wx = true;
        }
        s.push_str(&format!(
            "  [{i}] {}  vaddr=0x{:016X} vsize={} file_offset={} file_size={} perms={}{}\n",
            sec.name,
            sec.vaddr,
            sec.vsize,
            sec.file_offset,
            sec.file_size,
            perms_str(sec.perms),
            if is_wx { "  ⚠ W^X" } else { "" }
        ));
    }
    s.push_str(&format!("  Nhập/import ({}):\n", exe.imports.len()));
    for (i, imp) in exe.imports.iter().enumerate() {
        match resolve_abi(&imp.dll, &imp.name) {
            Some(m) => s.push_str(&format!(
                "  [{i}] {}!{}  patch_vaddr=0x{:016X}  -> ĐÃ ÁNH XÁ service_id=0x{:04X} ({}) fn_id=0x{:04X}\n",
                imp.dll, imp.name, imp.patch_vaddr, m.service_id, m.service_name, m.fn_id
            )),
            None => s.push_str(&format!(
                "  [{i}] {}!{}  patch_vaddr=0x{:016X}  -> CHƯA HỖ TRỢ (chưa có ánh xạ Native ABI; pack sẽ từ chối)\n",
                imp.dll, imp.name, imp.patch_vaddr
            )),
        }
    }
    if exe.imports.is_empty() {
        s.push_str("  (không)\n");
    }
    s.push_str(&format!("  Di dẫn/reloc ({}):\n", exe.relocs.len()));
    for (i, rel) in exe.relocs.iter().enumerate() {
        s.push_str(&format!(
            "  [{i}] offset(RVA)=0x{:016X} ty={}\n",
            rel.offset, rel.ty
        ));
    }
    if exe.relocs.is_empty() {
        s.push_str("  (không)\n");
    }
    s.push_str("  Đánh giá tương thích Easy OS (.BIE v1):\n");
    let align_ok = exe.sections.iter().all(|s| s.vaddr & 0xFFF == 0);
    let entry_ok = exe.sections.iter().any(|s| {
        s.perms & perms::EXEC != 0
            && exe.entry_vaddr >= s.vaddr
            && exe.entry_vaddr < s.vaddr.checked_add(s.vsize).unwrap_or(0)
    });
    let counts_ok = exe.sections.len() <= bie_format::MAX_SECTIONS
        && exe.imports.len() <= bie_format::MAX_IMPORTS
        && exe.relocs.len() <= bie_format::MAX_RELOCS;
    s.push_str(&format!(
        "    - Toàn bộ section có vaddr căn 4 KiB: {}\n",
        if align_ok { "OK" } else { "KHÔNG (bị pack từ chối)" }
    ));
    s.push_str(&format!(
        "    - W^X: {}\n",
        if wx {
            "KHÔNG tuân thủ (có section vừa ghi vừa thực thi — phải tách R|X/R|W trước khi pack)"
        } else {
            "OK"
        }
    ));
    s.push_str(&format!(
        "    - Điểm vào trong section EXEC: {}\n",
        if entry_ok { "OK" } else { "KHÔNG" }
    ));
    s.push_str(&format!(
        "    - Số lượng bảng trong giới hạn v1: {}\n",
        if counts_ok { "OK" } else { "KHÔNG" }
    ));
    let ready = align_ok && !wx && entry_ok && counts_ok;
    s.push_str(&format!(
        "  Kết luận: {}\n",
        if ready {
            "SẴN SÀNG đóng gói .BIE"
        } else {
            "CHƯA SẴN SÀNG — sửa các lỗi trên trước khi pack"
        }
    ));
    s
}
