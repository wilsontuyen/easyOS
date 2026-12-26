//! UTF-8 buffers contain no encoding signature. Never cut a Unicode scalar in half.
pub fn prefix_len(text: &str, limit: usize) -> usize {
    let mut end = limit.min(text.len());
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    end
}
pub fn copy(text: &str, output: &mut [u8]) -> usize {
    let n = prefix_len(text, output.len());
    output[..n].copy_from_slice(&text.as_bytes()[..n]);
    n
}
pub fn without_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

#[path = "vietnamese_font_data.rs"]
mod data;
pub const FONT_WIDTH: usize = data::WIDTH;
pub const FONT_HEIGHT: usize = data::HEIGHT;
pub const FONT_BASELINE: usize = data::BASELINE;

/// Kích thước font HiDPI 2× (2× của FONT_WIDTH/FONT_HEIGHT thực tế).
pub const FONT_WIDTH_2X: usize = data::WIDTH * 2;   // 14
pub const FONT_HEIGHT_2X: usize = data::HEIGHT * 2; // 32
pub const FONT_BASELINE_2X: usize = data::BASELINE * 2; // 24

/// Thu phóng một glyph 1× (`[u8; WIDTH*HEIGHT]`) thành glyph 2× (`[u8; WIDTH_2X*HEIGHT_2X]`)
/// bằng cách thay mỗi pixel bằng khối 2×2 (nét sắc, không mờ).
#[inline(always)]
const fn scale_glyph_2x(glyph: &[u8; 112]) -> [u8; 448] {
    let mut result = [0u8; 448];
    let mut gy = 0;
    while gy < data::HEIGHT {
        let mut gx = 0;
        while gx < data::WIDTH {
            let val = glyph[gy * data::WIDTH + gx];
            let base = (gy * 2) * FONT_WIDTH_2X + gx * 2;
            result[base] = val;
            result[base + 1] = val;
            result[base + FONT_WIDTH_2X] = val;
            result[base + FONT_WIDTH_2X + 1] = val;
            gx += 1;
        }
        gy += 1;
    }
    result
}

/// Bảng glyph HiDPI 2× (14×32 = 448 byte mỗi ký tự) được sinh từ bảng 1× bằng
/// `scale_glyph_2x` khi cần (không thể tạo const vì Rust chưa hỗ trợ mutate array
/// trong const eval).
pub fn glyph_2x_or_fallback(c: char) -> [u8; 448] {
    let idx = data::GLYPHS
        .binary_search_by_key(&c, |&(ch, _)| ch)
        .unwrap_or_else(|_| {
            data::GLYPHS
                .binary_search_by_key(&'?', |&(ch, _)| ch)
                .expect("UI font must contain '?'")
        });
    scale_glyph_2x(&data::GLYPHS[idx].1)
}

/// One screen cell per base letter, including Vietnamese decomposed accent sequences.
pub struct Cells<'a> {
    remaining: &'a str,
}
pub fn cells(text: &str) -> Cells<'_> {
    Cells {
        remaining: without_bom(text),
    }
}
pub fn cell_indices(text: &str) -> impl Iterator<Item = (usize, char)> + '_ {
    let mut iter = cells(text);
    let mut offset = text.len() - iter.remaining.len();
    core::iter::from_fn(move || {
        let start = offset;
        let c = iter.next()?;
        offset = text.len() - iter.remaining.len();
        Some((start, c))
    })
}
impl Iterator for Cells<'_> {
    type Item = char;
    fn next(&mut self) -> Option<char> {
        let mut base = self.remaining.chars().next()?;
        self.remaining = &self.remaining[base.len_utf8()..];
        while let Some(mark) = self.remaining.chars().next() {
            if !matches!(mark, '\u{300}'..='\u{36f}') {
                break;
            }
            let Some(&(_, _, composed)) = data::COMPOSE
                .iter()
                .find(|&&(a, b, _)| a == base && b == mark)
            else {
                break;
            };
            self.remaining = &self.remaining[mark.len_utf8()..];
            base = composed;
        }
        Some(base)
    }
}
pub fn font_glyph(c: char) -> Option<&'static [u8; 112]> {
    data::GLYPHS
        .binary_search_by_key(&c, |&(ch, _)| ch)
        .ok()
        .map(|i| &data::GLYPHS[i].1)
}
pub fn glyph_or_fallback(c: char) -> &'static [u8; 112] {
    font_glyph(c).unwrap_or_else(|| font_glyph('?').expect("UI font must contain '?'"))
}
pub fn previous(bytes: &[u8], index: usize) -> usize {
    let text = core::str::from_utf8(bytes).unwrap_or("");
    cell_indices(text)
        .take_while(|&(i, _)| i < index)
        .last()
        .map_or(0, |(i, _)| i)
}
pub fn next(bytes: &[u8], index: usize) -> usize {
    let text = core::str::from_utf8(bytes).unwrap_or("");
    cell_indices(text)
        .find(|&(i, _)| i > index)
        .map_or(text.len(), |(i, _)| i)
}
/// Byte boundary after at most `count` displayed letters (not UTF-8 bytes).
pub fn cell_end(text: &str, count: usize) -> usize {
    let mut iter = cells(text);
    for _ in 0..count {
        if iter.next().is_none() {
            break;
        }
    }
    text.len() - iter.remaining.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_count_ignores_utf8_bytes() {
        // "Sao chép": 8 ký tự (cells), nhưng 9 byte vì 'é' là 2 byte UTF-8.
        assert_eq!(cells("Sao chép").count(), 8);
        assert_eq!("Sao chép".len(), 9);
    }

    #[test]
    fn cell_end_all_cells_returns_full_len() {
        // cell_end với count >= số cells phải trả về độ dài toàn bộ chuỗi (byte),
        // không cắt bớt ký tự cuối.
        let text = "Sao chép";
        assert_eq!(cell_end(text, 8), text.len());
        assert_eq!(cell_end(text, 100), text.len());
    }

    #[test]
    fn cell_end_clips_to_requested_cells() {
        let text = "Sao chép";
        // 7 cells → cắt trước ký tự cuối ('p'), byte offset < text.len(),
        // và phải dừng ranh giới ký tự (không cắt giữa byte UTF-8 của 'é').
        let end7 = cell_end(text, 7);
        assert!(end7 < text.len());
        assert!(text.is_char_boundary(end7));
        // 8 cells → toàn bộ.
        assert_eq!(cell_end(text, 8), text.len());
    }

    #[test]
    fn cell_end_ascii_still_works() {
        assert_eq!(cell_end("Copy", 2), "Co".len());
        assert_eq!(cell_end("Copy", 100), "Copy".len());
    }

    #[test]
    fn button_avail_fits_vietnamese_label() {
        // Mô phỏng logic Button::render: với nút rộng 78 px và nhãn "Sao chép"
        // (8 cells × FONT_WIDTH), khi vừa khung thì avail phải bằng tw (không
        // trừ thêm 4px) để draw_text_clipped không cắt ký tự cuối.
        let font_w = FONT_WIDTH;
        let label = "Sao chép";
        let tw = cells(label).count() * font_w;
        let rect_w: usize = 78;
        let pad = if tw + 10 <= rect_w { (rect_w - tw) / 2 } else { 6 };
        let avail = if tw + 10 <= rect_w { tw } else { rect_w - 2 * pad - 4 };
        let cells_fit = avail / font_w;
        assert_eq!(cells_fit, cells(label).count(), "avail phải vẽ đủ toàn bộ nhãn tiếng Việt");
    }
}
