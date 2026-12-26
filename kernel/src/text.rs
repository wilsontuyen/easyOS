//! UTF-8 buffers contain no encoding signature. Never cut a Unicode scalar in half.
use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicUsize, Ordering};
use fontdue::Font;
use spin::Mutex;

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

/// File font gốc JetBrains Mono Regular (SIL OFL 1.1), dùng raster động cho mọi tỷ lệ.
const FONT_TTF: &[u8] = include_bytes!("../../tools/fonts/JetBrainsMono-Regular.ttf");

/// Font đối tượng (nạp một lần, không giải phóng).
static FONT: Mutex<Option<Font>> = Mutex::new(None);

/// Cache glyph động: mỗi ký tự raster 1 lần rồi tái dùng. Đặt trên heap để không chiếm stack.
static FONT_CACHE: Mutex<BTreeMap<char, CachedGlyph>> = Mutex::new(BTreeMap::new());

/// Kích thước viewport logic / vật lý hiện tại (dùng để Detect thay đổi và xóa cache).
static LOGIC_W: AtomicUsize = AtomicUsize::new(0);
static LOGIC_H: AtomicUsize = AtomicUsize::new(0);
static PHYS_W: AtomicUsize = AtomicUsize::new(0);
static PHYS_H: AtomicUsize = AtomicUsize::new(0);
static PX_SIZE: AtomicUsize = AtomicUsize::new(0);
/// Ty le px da nhan 10 (giu do chinh xac 0.1 px cho ty le le nhu 1.5x).
static PX_SIZE_X10: AtomicUsize = AtomicUsize::new(0);

/// Glyph raster động đã lưu trong cache.
pub struct CachedGlyph {
    /// Chiều rộng bitmap (pixel vật lý).
    pub width: usize,
    /// Chiều cao bitmap (pixel vật lý).
    pub height: usize,
    /// Dịch ngang so với góc trên-trái của ô ký tự (có thể âm: bearing trái).
    pub offset_x: i32,
    /// Dịch dọc so với baseline của ô ký tự (âm = trên baseline).
    pub offset_y: i32,
    /// Bitmap alpha 8-bit, row stride = width, bắt đầu từ góc trên-trái.
    pub bitmap: Vec<u8>,
}

/// Cấu hình font động cho tỷ lệ logic → vật lý.
/// - Nếu logic == phys: tắt font động (dùng bảng 7×16 tĩnh, 1:1).
/// - Ngược lại: tính `cell_h_phys = (FONT_HEIGHT * phys_h) / logic_h`, chọn `px_size`
///   tương ứng, xóa cache cũ nếu thông số thay đổi.
pub fn configure_scaled_font(logic_w: usize, logic_h: usize, phys_w: usize, phys_h: usize) {
    let changed = LOGIC_W.load(Ordering::Relaxed) != logic_w
        || LOGIC_H.load(Ordering::Relaxed) != logic_h
        || PHYS_W.load(Ordering::Relaxed) != phys_w
        || PHYS_H.load(Ordering::Relaxed) != phys_h;
    LOGIC_W.store(logic_w, Ordering::Relaxed);
    LOGIC_H.store(logic_h, Ordering::Relaxed);
    PHYS_W.store(phys_w, Ordering::Relaxed);
    PHYS_H.store(phys_h, Ordering::Relaxed);

    if logic_w == phys_w && logic_h == phys_h {
        // Che do 1:1: tat font dong, xoa cache (giu font da nap trong FONT de
        // tranh giai phong/nap lai nhieu MiB moi lan doi do phan giai qua lai).
        FONT_CACHE.lock().clear();
        PX_SIZE.store(0, Ordering::Relaxed);
        PX_SIZE_X10.store(0, Ordering::Relaxed);
        return;
    }

    // Nap font mot lan.
    {
        let mut font_guard = FONT.lock();
        if font_guard.is_none() {
            *font_guard = Some(
                Font::from_bytes(FONT_TTF, fontdue::FontSettings::default())
                    .expect("Khong the nap font JetBrains Mono"),
            );
        }
    }

    // JetBrains Mono co advance ~0.6x px, chon px sao chu vua chieu ngang o
    // vat ly va khong tran chieu cao o. Luu px_x10 de raster chinh xac ty le le.
    let cell_w_phys = (FONT_WIDTH as f32 * phys_w as f32) / logic_w as f32;
    let cell_h_phys = (FONT_HEIGHT as f32 * phys_h as f32) / logic_h as f32;
    let px = (cell_w_phys / 0.6).min(cell_h_phys * 0.75).max(8.0);
    PX_SIZE.store(px as usize, Ordering::Relaxed);
    PX_SIZE_X10.store((px * 10.0) as usize, Ordering::Relaxed);

    if changed {
        FONT_CACHE.lock().clear();
    }
}

/// Tra true neu font dong dang bat (logic < phys).
pub fn scaled_font_active() -> bool {
    PX_SIZE_X10.load(Ordering::Relaxed) > 0
}

/// Chieu cao o ky tu vat ly hien tai (0 neu font dong tat).
pub fn scaled_cell_h() -> usize {
    let lw = LOGIC_W.load(Ordering::Relaxed);
    let lh = LOGIC_H.load(Ordering::Relaxed);
    let pw = PHYS_W.load(Ordering::Relaxed);
    let ph = PHYS_H.load(Ordering::Relaxed);
    if lw == pw && lh == ph {
        0
    } else {
        (FONT_HEIGHT * ph) / lh
    }
}

/// Chieu rong o ky tu vat ly hien tai (0 neu font dong tat).
pub fn scaled_cell_w() -> usize {
    let lw = LOGIC_W.load(Ordering::Relaxed);
    let lw_phys = PHYS_W.load(Ordering::Relaxed);
    let lh = LOGIC_H.load(Ordering::Relaxed);
    let ph = PHYS_H.load(Ordering::Relaxed);
    if lw == lw_phys && lh == ph {
        0
    } else {
        (FONT_WIDTH * lw_phys) / lw
    }
}

/// Baseline cua o ky tu tinh tu dinh o (pixel vat ly), 0 neu font dong tat.
pub fn scaled_baseline() -> usize {
    let lh = LOGIC_H.load(Ordering::Relaxed);
    let ph = PHYS_H.load(Ordering::Relaxed);
    if lh == ph {
        0
    } else {
        (FONT_BASELINE * ph) / lh
    }
}

/// Lay glyph dong theo ky tu, tao raster 1 lan neu chua co roi goi f.
/// Tranh clone Vec<u8> moi lan ve.
pub fn with_scaled_glyph<R>(c: char, f: impl FnOnce(&CachedGlyph) -> R) -> Option<R> {
    if !scaled_font_active() {
        return None;
    }
    // 1. Kiem tra cache TRUOC - neu da co thi tra ngay, khong cham FONT/rasterize.
    {
        let cache = FONT_CACHE.lock();
        if let Some(entry) = cache.get(&c) {
            return Some(f(entry));
        }
    }
    // 2. Cache miss: raster dung 1 lan, fallback sang '?' neu ky tu khong co trong font.
    let px = PX_SIZE_X10.load(Ordering::Relaxed) as f32 / 10.0;
    let font_guard = FONT.lock();
    let font = font_guard.as_ref()?;
    let actual_c = if font.lookup_glyph_index(c) == 0 { '?' } else { c };
    let (metrics, bitmap) = font.rasterize(actual_c, px);
    drop(font_guard);

    // Can baseline theo fontdue metrics: metrics.ymin la khoang cach tu baseline
    // den canh duoi bitmap (am neu net keo xuong nhu g, y, p).
    let baseline_phys = scaled_baseline() as i32;
    let offset_y = baseline_phys - metrics.ymin - metrics.height as i32;

    let mut cache = FONT_CACHE.lock();
    let entry = cache.entry(actual_c).or_insert_with(|| CachedGlyph {
        width: metrics.width,
        height: metrics.height,
        offset_x: metrics.xmin,
        offset_y,
        bitmap: Vec::new(),
    });
    if entry.width != metrics.width || entry.height != metrics.height {
        entry.width = metrics.width;
        entry.height = metrics.height;
        entry.offset_x = metrics.xmin;
        entry.offset_y = offset_y;
        entry.bitmap = bitmap;
    } else if entry.bitmap.is_empty() {
        entry.bitmap = bitmap;
    }
    Some(f(entry))
}

/// Thông tin glyph tĩnh 7×16 (fast-path chế độ 1:1, dùng trước khi GUI sẵn sàng).
pub fn font_glyph(c: char) -> Option<&'static [u8; 112]> {
    data::GLYPHS
        .binary_search_by_key(&c, |&(ch, _)| ch)
        .ok()
        .map(|i| &data::GLYPHS[i].1)
}
pub fn glyph_or_fallback(c: char) -> &'static [u8; 112] {
    font_glyph(c).unwrap_or_else(|| font_glyph('?').expect("UI font must contain '?'"))
}

/// One screen cell per base letter, including Vietnamese decomposed accent sequences.
pub struct Cells<'a> {
    remaining: &'a str,
}

/// Glyph raster TTF cho boot splash (không chạm FONT_CACHE / PX_SIZE_X10 /
/// configure_scaled_font của GUI, không làm sai lệch trạng thái font của Desktop).
pub struct TtfGlyph {
    /// Bitmap alpha 8-bit, row stride = width, bắt đầu từ góc trên-trái.
    pub bitmap: Vec<u8>,
    pub width: usize,
    pub height: usize,
    /// Dịch ngang so với góc trên-trái của ô ký tự (có thể âm).
    pub offset_x: i32,
    /// Dịch dọc từ top của dòng đến top của bitmap (âm = trên top dòng).
    pub offset_y: i32,
    /// Advance width theo px (dùng để dịch con trœur x giữa các glyph).
    pub advance: i32,
}

/// Rasterize `text` bằng font TTF nhúng (`JetBrainsMono-Regular.ttf`) tại
/// cỡ `px_size` (pixel). Nạp `FONT` một lần nếu chưa có, rasterize trực tiếp
/// mà không ghi vào `FONT_CACHE` và không đọc/ghi `PX_SIZE_X10` hay các trạng
/// thái `configure_scaled_font` — an toàn gọi trước khi GUI khởi tạo font động.
pub fn rasterize_ttf_text(text: &str, px_size: f32) -> Option<(usize, Vec<TtfGlyph>)> {
    let mut font_guard = FONT.lock();
    // Nạp font một lần nếu chưa có (không đụng FONT_CACHE / PX_SIZE_X10 / cấu hình GUI).
    if font_guard.is_none() {
        *font_guard = Font::from_bytes(FONT_TTF, fontdue::FontSettings::default()).ok();
    }
    let font = font_guard.as_ref()?;
    let mut metrics_list = Vec::new();
    let mut bitmaps = Vec::new();
    let mut cursor_x = 0i32;
    for c in text.chars() {
        let idx = font.lookup_glyph_index(c);
        let actual_c = if idx == 0 { '?' } else { c };
        let (metrics, bitmap) = font.rasterize(actual_c, px_size);
        metrics_list.push(metrics);
        bitmaps.push(bitmap);
        cursor_x += metrics.advance_width as i32;
    }
    drop(font_guard);

    // Chuẩn hóa offset_y >= 0 tính từ đỉnh dòng chữ, căn baseline cho mọi ký tự.
    // top_above_baseline = khoảng cách lớn nhất từ baseline đến đỉnh bitmap (ymin là âm).
    let top_above_baseline = metrics_list
        .iter()
        .filter(|m| m.height > 0)
        .map(|m| m.ymin + m.height as i32)
        .max()
        .unwrap_or(0);

    let mut glyphs = Vec::new();
    for (metrics, bitmap) in metrics_list.into_iter().zip(bitmaps.into_iter()) {
        let offset_y = (top_above_baseline - (metrics.ymin + metrics.height as i32)).max(0);
        glyphs.push(TtfGlyph {
            bitmap,
            width: metrics.width,
            height: metrics.height,
            offset_x: metrics.xmin,
            offset_y,
            advance: metrics.advance_width as i32,
        });
    }

    let total_w = cursor_x.max(0) as usize;
    Some((total_w, glyphs))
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
impl<'a> Iterator for Cells<'a> {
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
        let end7 = cell_end(text, 7);
        assert!(end7 < text.len());
        assert!(text.is_char_boundary(end7));
        assert_eq!(cell_end(text, 8), text.len());
    }

    #[test]
    fn cell_end_ascii_still_works() {
        assert_eq!(cell_end("Copy", 2), "Co".len());
        assert_eq!(cell_end("Copy", 100), "Copy".len());
    }

    #[test]
    fn button_avail_fits_vietnamese_label() {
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
