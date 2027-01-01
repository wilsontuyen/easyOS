//! Trích xuất icon từ section `.rsrc` của PE32/PE32+.
//! Hỗ trợ icon dạng PNG (Windows Vista+) và DIB/BMP (cũ hơn, có AND mask).
//! Chuẩn hóa về RGBA 32x32 (4096 byte).
//! Không phụ thuộc crate ngoài `bie-format` + `image` (để decode PNG).

const RT_ICON: u16 = 3;
const ICON_TARGET_SIZE: u32 = 32;

fn rd16(b: &[u8], o: usize) -> Option<u16> {
    let s = b.get(o..o + 2)?;
    Some(u16::from_le_bytes([s[0], s[1]]))
}

fn rd32(b: &[u8], o: usize) -> Option<u32> {
    let s = b.get(o..o + 4)?;
    Some(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Một mục trong bảng tài nguyên PE.
#[derive(Debug, Clone, Copy)]
struct ResDirEntry {
    name_or_id: u32,
    offset: u32,
    is_subdir: bool,
}

/// Parse một `IMAGE_RESOURCE_DIRECTORY` tại offset `base`.
fn parse_resource_dir(bytes: &[u8], base: usize) -> Option<Vec<ResDirEntry>> {
    let _characteristics = rd32(bytes, base)?;
    let _timestamp = rd32(bytes, base + 4)?;
    let _major = rd16(bytes, base + 8)?;
    let _minor = rd16(bytes, base + 10)?;
    let named = rd16(bytes, base + 12)? as usize;
    let id_entries = rd16(bytes, base + 14)? as usize;
    let total = named + id_entries;
    let mut entries = Vec::with_capacity(total);
    let entry_start = base + 16;
    for i in 0..total {
        let e = entry_start + i * 8;
        let name_or_id = rd32(bytes, e)?;
        let offset = rd32(bytes, e + 4)?;
        entries.push(ResDirEntry {
            name_or_id,
            offset,
            is_subdir: (offset & 0x8000_0000) != 0,
        });
    }
    Some(entries)
}

/// Truyền qua cây tài nguyên để tìm dữ liệu của một loại resource.
/// `type_id` là loại resource (ví dụ RT_ICON = 3, RT_GROUP_ICON = 14).
/// Trả về các (entry_offset, data_rva) cho từng mục lá.
fn find_resource_data(
    bytes: &[u8],
    dir_offset: usize,
    type_id: u16,
) -> Option<Vec<(usize, u32)>> {
    let entries = parse_resource_dir(bytes, dir_offset)?;
    let mut results = Vec::new();

    for entry in &entries {
        if entry.name_or_id != type_id as u32 {
            continue;
        }
        if !entry.is_subdir {
            continue;
        }
        let subdir_offset = (entry.offset & 0x7FFF_FFFF) as usize;
        let sub_entries = parse_resource_dir(bytes, subdir_offset)?;
        for sub_entry in &sub_entries {
            if sub_entry.is_subdir {
                // Sub-subdirectory (language) - đi sâu vào
                let lang_offset = (sub_entry.offset & 0x7FFF_FFFF) as usize;
                let lang_entries = parse_resource_dir(bytes, lang_offset)?;
                for lang_entry in &lang_entries {
                    if lang_entry.is_subdir {
                        continue;
                    }
                    let data_offset = (lang_entry.offset & 0x7FFF_FFFF) as usize;
                    // IMAGE_RESOURCE_DATA_ENTRY:
                    //   OffsetToData: u32 at +0
                    //   Size: u32 at +4
                    let data_rva = rd32(bytes, data_offset)?;
                    let _size = rd32(bytes, data_offset + 4)?;
                    results.push((data_offset, data_rva));
                }
            } else {
                let data_offset = (sub_entry.offset & 0x7FFF_FFFF) as usize;
                let data_rva = rd32(bytes, data_offset)?;
                let _size = rd32(bytes, data_offset + 4)?;
                results.push((data_offset, data_rva));
            }
        }
    }

    Some(results)
}
/// Chuyển RVA (tính từ image base) thành offset trong file qua bảng section.
/// `section_rva` là địa chỉ virtual của section tính từ image base (không phải tuyệt đối).
fn rva_to_file_offset(section_rva: u64, section_file_offset: u64, rva: u64) -> Option<u64> {
    if rva < section_rva {
        return None;
    }
    let rel = rva.checked_sub(section_rva)?;
    Some(section_file_offset.checked_add(rel)?)
}

/// Giải mã dữ liệu icon từ RT_ICON (có thể là PNG hoặc BMP/DIB).
/// Trả về pixel RGBA (không resize).
fn decode_icon_image(data: &[u8]) -> Option<Vec<u8>> {
    // Kiểm tra chữ ký PNG.
    if data.len() >= 8 && &data[0..8] == b"\x89PNG\r\n\x1a\n" {
        return decode_png_icon(data);
    }
    // Ngược lại coi như BMP/DIB.
    decode_bmp_icon(data)
}

/// Giải mã icon dạng PNG bằng crate `image`.
fn decode_png_icon(data: &[u8]) -> Option<Vec<u8>> {
    let img = image::load_from_memory(data).ok()?;
    let img = img.to_rgba8();
    let (width, height) = img.dimensions();
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for pixel in img.pixels() {
        rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], pixel[3]]);
    }
    Some(rgba)
}

/// Giải mã icon dạng BMP/DIB (BITMAPINFOHEADER + pixel data + AND mask).
/// Hỗ trợ 32-bit BGRA, 24-bit BGR, 8-bit palette.
fn decode_bmp_icon(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 14 + 40 {
        return None;
    }
    // BMP file header (14 byte)
    if &data[0..2] != b"BM" {
        return None;
    }
    let _file_size = rd32(data, 2)?;
    let _reserved = rd32(data, 6)?;
    let pixel_offset = rd32(data, 10)? as usize;

    // DIB header (BITMAPINFOHEADER, ít nhất 40 byte)
    let dib_size = rd32(data, 14)?;
    if dib_size < 40 {
        return None;
    }
    let width = rd32(data, 18)? as i32;
    let height = rd32(data, 22)? as i32;
    let _planes = rd16(data, 26)?;
    let bit_count = rd16(data, 28)? as u32;
    let compression = rd32(data, 30)?;
    let _image_size = rd32(data, 34)?;
    let _x_pels = rd32(data, 38)?;
    let _y_pels = rd32(data, 42)?;
    let _clr_used = rd32(data, 46)?;
    let _clr_important = rd32(data, 50)?;

    if compression != 0 && compression != 3 {
        // Chỉ hỗ trợ BI_RGB (0) và BI_BITFIELDS (3)
        return None;
    }

    // Đảm bảo chiều cao dương (top-down). BMP tiêu chuẩn là bottom-up nhưng
    // icon trong PE thường là top-down (height âm nghĩa là top-down).
    let height_abs = height.abs() as u32;
    let width_abs = width.abs() as u32;

    match bit_count {
        32 => decode_bmp_32(data, pixel_offset, width_abs, height_abs),
        24 => decode_bmp_24(data, pixel_offset, width_abs, height_abs),
        8 => decode_bmp_8(data, pixel_offset, width_abs, height_abs),
        _ => None,
    }
}

/// Giải mã BMP 32-bit BGRA (mỗi pixel 4 byte: B, G, R, A).
fn decode_bmp_32(data: &[u8], offset: usize, width: u32, height: u32) -> Option<Vec<u8>> {
    let stride = (width * 4 + 3) & !3;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let row = offset + (y * stride) as usize;
        for x in 0..width {
            let px = row + (x * 4) as usize;
            if px + 3 >= data.len() {
                return None;
            }
            let b = data[px];
            let g = data[px + 1];
            let r = data[px + 2];
            let a = data[px + 3];
            rgba.extend_from_slice(&[r, g, b, a]);
        }
    }
    Some(rgba)
}

/// Giải mã BMP 24-bit BGR (mỗi pixel 3 byte: B, G, R) + AND mask.
fn decode_bmp_24(data: &[u8], offset: usize, width: u32, height: u32) -> Option<Vec<u8>> {
    let stride = (width * 3 + 3) & !3;
    let pixel_data_len = (stride * height) as usize;
    let and_mask_offset = offset + pixel_data_len;
    let and_mask_stride = (width / 8 + 3) & !3;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let row = offset + (y * stride) as usize;
        let and_row = and_mask_offset + (y * and_mask_stride) as usize;
        for x in 0..width {
            let px = row + (x * 3) as usize;
            if px + 2 >= data.len() {
                return None;
            }
            let b = data[px];
            let g = data[px + 1];
            let r = data[px + 2];
            // AND mask: 1 bit = trong suốt, 0 bit = opaque
            let byte_idx = and_row + (x / 8) as usize;
            let bit_idx = 7 - (x % 8);
            let alpha = if byte_idx < data.len() && (data[byte_idx] & (1 << bit_idx)) != 0 {
                0
            } else {
                255
            };
            rgba.extend_from_slice(&[r, g, b, alpha]);
        }
    }
    Some(rgba)
}

/// Giải mã BMP 8-bit palette (mỗi pixel 1 byte là chỉ số bảng màu) + AND mask.
fn decode_bmp_8(data: &[u8], offset: usize, width: u32, height: u32) -> Option<Vec<u8>> {
    if offset + 1024 > data.len() {
        return None; // Cần ít nhất bảng màu 256*4 = 1024 byte
    }
    let stride = (width + 3) & !3;
    let pixel_data_len = (stride * height) as usize;
    let and_mask_offset = offset + pixel_data_len;
    let and_mask_stride = (width / 8 + 3) & !3;
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        let row = offset + (y * stride) as usize;
        let and_row = and_mask_offset + (y * and_mask_stride) as usize;
        for x in 0..width {
            let px = row + x as usize;
            if px >= data.len() {
                return None;
            }
            let idx = data[px] as usize;
            let pal_px = offset + 1024 + idx * 4; // BGRX palette
            if pal_px + 3 >= data.len() {
                return None;
            }
            let b = data[pal_px];
            let g = data[pal_px + 1];
            let r = data[pal_px + 2];
            // AND mask
            let byte_idx = and_row + (x / 8) as usize;
            let bit_idx = 7 - (x % 8);
            let alpha = if byte_idx < data.len() && (data[byte_idx] & (1 << bit_idx)) != 0 {
                0
            } else {
                255
            };
            rgba.extend_from_slice(&[r, g, b, alpha]);
        }
    }
    Some(rgba)
}

/// Resize pixel RGBA về kích thước mục tiêu bằng nearest-neighbor.
fn resize_nearest_neighbor(pixels: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity((dst_w * dst_h * 4) as usize);
    for dy in 0..dst_h {
        let sy = (dy * src_h) / dst_h;
        for dx in 0..dst_w {
            let sx = (dx * src_w) / dst_w;
            let src_idx = ((sy * src_w + sx) * 4) as usize;
            out.extend_from_slice(&[
                pixels[src_idx],
                pixels[src_idx + 1],
                pixels[src_idx + 2],
                pixels[src_idx + 3],
            ]);
        }
    }
    out
}

/// Trích xuất icon 32x32 RGBA từ section `.rsrc` của PE.
/// `rsrc_data` là toàn bộ nội dung section `.rsrc`.
/// `rsrc_vaddr` và `rsrc_file_offset` dùng để chuyển RVA sang file offset.
pub fn extract_icon_from_rsrc(
    rsrc_data: &[u8],
    rsrc_vaddr: u64,
    rsrc_file_offset: u64,
    full_pe: &[u8],
) -> Option<Vec<u8>> {
    // Root directory tại offset 0 của section .rsrc
    let root_entries = parse_resource_dir(rsrc_data, 0)?;

    // Tìm RT_GROUP_ICON (type 14) trong root
    let group_icon_entries: Vec<&ResDirEntry> = root_entries
        .iter()
        .filter(|e| e.name_or_id == 14u32 && e.is_subdir)
        .collect();

    // Thu thập tất cả (icon_id, width, height, bit_count) từ GRPICONDIR
    let mut icon_candidates: Vec<(u16, u8, u8, u16)> = Vec::new();

    for group_entry in &group_icon_entries {
        let group_subdir = (group_entry.offset & 0x7FFF_FFFF) as usize;
        let lang_entries = parse_resource_dir(rsrc_data, group_subdir)?;
        for lang_entry in &lang_entries {
            if !lang_entry.is_subdir {
                continue;
            }
            // Đi vào thư mục ngôn ngữ để đọc GRPICONDIR
            let lang_dir_offset = (lang_entry.offset & 0x7FFF_FFFF) as usize;
            let icon_entries = parse_resource_dir(rsrc_data, lang_dir_offset)?;
            for icon_entry in &icon_entries {
                if icon_entry.is_subdir {
                    continue;
                }
                let data_entry_offset = (icon_entry.offset & 0x7FFF_FFFF) as usize;
                // IMAGE_RESOURCE_DATA_ENTRY: OffsetToData(u32 at +0), Size(u32 at +4)
                let grp_rva = match rd32(rsrc_data, data_entry_offset) {
                    Some(r) => r,
                    None => continue,
                };
                let grp_file_offset = match rva_to_file_offset(rsrc_vaddr, rsrc_file_offset, grp_rva as u64) {
                    Some(o) => o as usize,
                    None => continue,
                };
                // Đọc GRPICONDIR từ grp_file_offset (chuyển về offset trong section)
                let grp_section_offset = grp_file_offset.checked_sub(rsrc_file_offset as usize).unwrap_or(0);
                if grp_section_offset + 6 > rsrc_data.len() {
                    continue;
                }
                let _reserved = rd16(rsrc_data, grp_section_offset)?;
                let _itype = rd16(rsrc_data, grp_section_offset + 2)?;
                let count = rd16(rsrc_data, grp_section_offset + 4)? as usize;
                let entry_start = grp_section_offset + 6;
                for i in 0..count {
                    let e = entry_start + i * 16;
                    if e + 16 > rsrc_data.len() {
                        break;
                    }
                    let _width = rsrc_data[e];
                    let _height = rsrc_data[e + 1];
                    let _color_count = rsrc_data[e + 2];
                    let _reserved = rsrc_data[e + 3];
                    let _planes = rd16(rsrc_data, e + 4)?;
                    let bit_count = rd16(rsrc_data, e + 6)?;
                    let _bytes_in_res = rd32(rsrc_data, e + 8)?;
                    let n_id = rd16(rsrc_data, e + 12)?;
                    icon_candidates.push((n_id, _width, _height, bit_count));
                }
            }
        }
    }

    if icon_candidates.is_empty() {
        return None;
    }

    // Chọn icon phù hợp nhất: ưu tiên 32x32 hoặc 48x48, bit_count cao nhất
    icon_candidates.sort_by(|a, b| {
        let size_a = (a.1 as u32 * a.2 as u32, a.3 as u32);
        let size_b = (b.1 as u32 * b.2 as u32, b.3 as u32);
        // Ưu tiên kích thước lớn hơn, sau đó bit_count cao hơn
        size_b.cmp(&size_a)
    });

    // Tìm RT_ICON (type 3) trong root directory, duyệt cây 3 cấp:
    // Root → RT_ICON(dir) → IconID(dir, name_or_id = nID) → LangID(dir) → Data entry
    let root_entries = parse_resource_dir(rsrc_data, 0)?;
    let rt_icon_entry = root_entries.iter().find(|e| e.name_or_id == RT_ICON as u32 && e.is_subdir);
    let Some(rt_icon_entry) = rt_icon_entry else {
        return None;
    };
    let rt_icon_dir = (rt_icon_entry.offset & 0x7FFF_FFFF) as usize;
    let icon_id_entries = parse_resource_dir(rsrc_data, rt_icon_dir)?;

    // Duyệt từng candidate (từ GRPICONDIR), tìm RT_ICON có nID khớp
    for (icon_id, _w, _h, _bc) in &icon_candidates {
        let Some(id_entry) = icon_id_entries.iter().find(|e| e.name_or_id == *icon_id as u32 && e.is_subdir) else {
            continue;
        };
        let id_dir = (id_entry.offset & 0x7FFF_FFFF) as usize;
        let lang_entries = match parse_resource_dir(rsrc_data, id_dir) {
            Some(e) => e,
            None => continue,
        };
        let mut found_data: Option<(usize, u32)> = None;
        for lang_entry in &lang_entries {
            if lang_entry.is_subdir {
                // Có thư mục ngôn ngữ (LangID) - đi sâu vào
                let lang_dir = (lang_entry.offset & 0x7FFF_FFFF) as usize;
                let data_entries = match parse_resource_dir(rsrc_data, lang_dir) {
                    Some(e) => e,
                    None => continue,
                };
                for data_entry in &data_entries {
                    if data_entry.is_subdir {
                        continue;
                    }
                    let data_entry_offset = (data_entry.offset & 0x7FFF_FFFF) as usize;
                    let data_rva = match rd32(rsrc_data, data_entry_offset) {
                        Some(r) => r,
                        None => continue,
                    };
                    found_data = Some((data_entry_offset, data_rva));
                    break;
                }
            } else {
                // Entry trực tiếp dưới IconID (không có thư mục ngôn ngữ)
                let data_entry_offset = (lang_entry.offset & 0x7FFF_FFFF) as usize;
                let data_rva = match rd32(rsrc_data, data_entry_offset) {
                    Some(r) => r,
                    None => continue,
                };
                found_data = Some((data_entry_offset, data_rva));
            }
            if found_data.is_some() {
                break;
            }
        }
        let Some((data_offset, data_rva)) = found_data else {
            continue;
        };
        // Chuyển data_rva sang file offset trong section .rsrc
        let file_offset = match rva_to_file_offset(rsrc_vaddr, rsrc_file_offset, data_rva as u64) {
            Some(o) => o,
            None => continue,
        };
        // Đọc kích thước dữ liệu icon từ IMAGE_RESOURCE_DATA_ENTRY (data_offset + 4)
        let icon_size = match rd32(rsrc_data, data_offset + 4) {
            Some(s) => s as usize,
            None => continue,
        };
        if file_offset as usize + icon_size > full_pe.len() {
            continue;
        }
        let icon_data = &full_pe[file_offset as usize..file_offset as usize + icon_size];
        let decoded = decode_icon_image(icon_data)?;
        if decoded.is_empty() {
            continue;
        }
        // Ước tính kích thước nguồn từ số pixel (giả định vuông)
        let total_pixels = decoded.len() / 4;
        let src_size = (total_pixels as f64).sqrt() as u32;
        if src_size == 0 || src_size * src_size != total_pixels as u32 {
            continue;
        }
        let resized = resize_nearest_neighbor(&decoded, src_size, src_size, ICON_TARGET_SIZE, ICON_TARGET_SIZE);
        return Some(resized);
    }

    None
}
