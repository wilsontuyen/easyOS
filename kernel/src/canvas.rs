use alloc::vec::Vec;
use bootloader_api::info::{FrameBufferInfo, PixelFormat};

/// Kích thước tối đa cho back buffer (2160p @ 32 bpp). Chỉ dùng làm giới hạn
/// an toàn khi cấp phát động — BACK_BUFFER không còn là mảng tĩnh trong `.bss`.
/// 4096 * 2160 * 4 = 35.389.440 byte, chia het boi 4096 (8640 trang).
pub const MAX_BUFFER_SIZE: usize = 4096 * 2160 * 4;

type Rgb = crate::theme::Rgb;

/// Window corner radius used by `save_corners` / `round_corners`.
pub const CORNER_R: usize = crate::theme::RADIUS_WINDOW;
pub const CORNER_PIXELS: usize = 4 * CORNER_R * CORNER_R;

/// Integer square root (floor).
pub fn isqrt(n: u32) -> u32 {
    if n < 2 {
        return n;
    }
    let mut op = n;
    let mut res = 0u32;
    let mut one = 1u32 << 30;
    while one > op {
        one >>= 2;
    }
    while one != 0 {
        if op >= res + one {
            op -= res + one;
            res = (res >> 1) + one;
        } else {
            res >>= 1;
        }
        one >>= 2;
    }
    res
}

pub const CURSOR_W: usize = 12;
pub const CURSOR_H: usize = 19;

pub const CURSOR_BITMAP: [[u8; CURSOR_W]; CURSOR_H] = [
    [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 1, 0, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 1, 0, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 1, 0, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 1, 0, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 2, 1, 0, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 2, 2, 1, 0, 0],
    [1, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 0],
    [1, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1],
    [1, 2, 2, 2, 1, 2, 2, 1, 0, 0, 0, 0],
    [1, 2, 2, 1, 1, 2, 2, 1, 0, 0, 0, 0],
    [1, 2, 1, 0, 0, 1, 2, 2, 1, 0, 0, 0],
    [1, 1, 0, 0, 0, 1, 2, 2, 1, 0, 0, 0],
    [1, 0, 0, 0, 0, 0, 1, 2, 2, 1, 0, 0],
    [0, 0, 0, 0, 0, 0, 1, 2, 2, 1, 0, 0],
    [0, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 0],
];

/// Buffer tĩnh 1 dòng dùng để escala nearest-neighbor trong `present_full`/`present_rect`.
/// Kích thước 4096 × 4 = 16 KiB: đủ cho một dòng vật lý tối đa 4096 px @ 32 bpp
/// (stride chan le 4096 o che do UEFI GOP 4K).
/// KHÔNG được đặt trên stack — GUI chạy trên stack syscall 16 KiB, mot mang 16 KiB
/// tu dong se tran stack. Chi duoc truy cap tu chuoi GUI don luong.
const SCALE_ROW_SIZE: usize = 4096 * 4; // 16 KiB: mot dong vat ly toi da 4096 px @ 32 bpp
static mut SCALE_ROW: [u8; SCALE_ROW_SIZE] = [0; SCALE_ROW_SIZE];

/// Nội suy 8-bit: `lerp8(a, b, t) = (a*(255-t) + b*t + 127) / 255`, làm tròn nearest.
#[inline(always)]
fn lerp8(a: u8, b: u8, t: u32) -> u8 {
    ((a as u32 * (255u32 - t) + b as u32 * t + 127) / 255) as u8
}

/// Scale một dòng nguồn vào `scale_row` (trỏ vào `SCALE_ROW`).
/// - `dx0..dx1`: cột vật lý đích, kết quả ghi vào `scale_row[(dx-dx0)*bpp ..]`.
/// - Fixed-point 16.16: `acc_x += step_x`, pixel nguồn = `acc_x >> 16`.
/// - Khi `bilinear = true`: nội suy Bilinear 2 chiều (4 pixel lân cận, clamp vào
///   [0, lw-1] x [0, lh-1]) dùng `acc_y_fixed` cho phần thập phân dọc.
/// - Đọc/ghi theo `u32` (4 byte) khi `bpp == 4`, fallback 3 byte khi `bpp == 3`.
/// KHÔNG cấp phát stack: caller truyền `&mut SCALE_ROW[..]`.
fn scale_row_into(
    back_buf: &[u8],
    scale_row: &mut [u8],
    src_y: usize,
    src_stride: usize,
    dx0: usize,
    dx1: usize,
    lw: usize,
    lh: usize,
    bpp: usize,
    acc_x_start: u64,
    step_x: u64,
    bilinear: bool,
    acc_y_fixed: u64,
) {
    let src_y = src_y.min(lh.saturating_sub(1));
    let src_row_byte = src_y * src_stride * bpp;
    // Hàng bên dưới cho Bilinear (clamp vào lh-1).
    let src_y_next = (src_y + 1).min(lh.saturating_sub(1));
    let src_row_byte_next = src_y_next * src_stride * bpp;
    let fy = ((acc_y_fixed >> 8) & 0xFF) as u32;
    let mut acc_x = acc_x_start;
    if bpp == 4 {
        for dx in dx0..dx1 {
            let rel = dx - dx0;
            let dst_off = rel * 4;
            if bilinear {
                let sx = (acc_x >> 16) as usize;
                let fx = ((acc_x >> 8) & 0xFF) as u32;
                let sx0 = sx.min(lw.saturating_sub(1));
                let sx1 = (sx + 1).min(lw.saturating_sub(1));
                let o00 = src_row_byte + sx0 * 4;
                let o01 = src_row_byte + sx1 * 4;
                let o10 = src_row_byte_next + sx0 * 4;
                let o11 = src_row_byte_next + sx1 * 4;
                let r = lerp8(
                    lerp8(back_buf[o00], back_buf[o01], fx),
                    lerp8(back_buf[o10], back_buf[o11], fx),
                    fy,
                );
                let g = lerp8(
                    lerp8(back_buf[o00 + 1], back_buf[o01 + 1], fx),
                    lerp8(back_buf[o10 + 1], back_buf[o11 + 1], fx),
                    fy,
                );
                let b = lerp8(
                    lerp8(back_buf[o00 + 2], back_buf[o01 + 2], fx),
                    lerp8(back_buf[o10 + 2], back_buf[o11 + 2], fx),
                    fy,
                );
                scale_row[dst_off] = r;
                scale_row[dst_off + 1] = g;
                scale_row[dst_off + 2] = b;
                scale_row[dst_off + 3] = back_buf[o00 + 3];
            } else {
                let sx = (acc_x >> 16) as usize;
                let src_off = src_row_byte + sx * 4;
                scale_row[dst_off..dst_off + 4]
                    .copy_from_slice(&back_buf[src_off..src_off + 4]);
            }
            acc_x += step_x;
        }
    } else {
        // bpp == 3
        for dx in dx0..dx1 {
            let rel = dx - dx0;
            let dst_off = rel * 3;
            if bilinear {
                let sx = (acc_x >> 16) as usize;
                let fx = ((acc_x >> 8) & 0xFF) as u32;
                let sx0 = sx.min(lw.saturating_sub(1));
                let sx1 = (sx + 1).min(lw.saturating_sub(1));
                let o00 = src_row_byte + sx0 * 3;
                let o01 = src_row_byte + sx1 * 3;
                let o10 = src_row_byte_next + sx0 * 3;
                let o11 = src_row_byte_next + sx1 * 3;
                let r = lerp8(
                    lerp8(back_buf[o00], back_buf[o01], fx),
                    lerp8(back_buf[o10], back_buf[o11], fx),
                    fy,
                );
                let g = lerp8(
                    lerp8(back_buf[o00 + 1], back_buf[o01 + 1], fx),
                    lerp8(back_buf[o10 + 1], back_buf[o11 + 1], fx),
                    fy,
                );
                let b = lerp8(
                    lerp8(back_buf[o00 + 2], back_buf[o01 + 2], fx),
                    lerp8(back_buf[o10 + 2], back_buf[o11 + 2], fx),
                    fy,
                );
                scale_row[dst_off] = r;
                scale_row[dst_off + 1] = g;
                scale_row[dst_off + 2] = b;
            } else {
                let sx = (acc_x >> 16) as usize;
                let src_off = src_row_byte + sx * 3;
                scale_row[dst_off] = back_buf[src_off];
                scale_row[dst_off + 1] = back_buf[src_off + 1];
                scale_row[dst_off + 2] = back_buf[src_off + 2];
            }
            acc_x += step_x;
        }
    }
}

pub struct GuiCanvas {
    pub vram: &'static mut [u8],
    pub back_buf: &'static mut [u8],
    pub info: FrameBufferInfo,
    pub active_len: usize,
    /// Độ phân giải vật lý của màn hình (khung bootloader / native output), giữ nguyên
    /// sau khi tạo canvas. Khi `info` (logic) nhỏ hơn vật lý, `present_full`/`present_rect`
    /// phóng to gần nhất láng giềng để khung hình luôn phủ đầy màn hình thật.
    pub phys_w: usize,
    pub phys_h: usize,
    /// Stride tính bằng pixel của khung vật lý (có thể lớn hơn `info.width` do đệm phần cứng).
    pub phys_stride: usize,
    /// Direct Physical Rendering: vẽ trực tiếp hình học, bóng, chữ ở độ phân giải vật lý
    /// (`phys_w × phys_h`, `phys_stride`) rồi chép 1:1 sang `vram`. Bật khi `phys_w > info.width
    /// || phys_h > info.height` (màn hình thật chạy dưới native, ví dụ 4K→1440/1080). Khi
    /// `direct_phys == false`, `back_buf` và `vram` cùng độ phân giải → chép 1:1 thông thường.
    pub direct_phys: bool,
    /// Nền dưới con trỏ khi Direct Physical Rendering (kích thước vật lý thực). Đặt trên heap
    /// (Vec) để không chiếm stack GUI 16 KiB, tái dùng buffer giữa các lần vẽ.
    pub saved_under_phys: Vec<Rgb>,
    pub saved_phys_pos: Option<(usize, usize)>,
    pub saved_phys_size: Option<(usize, usize)>,
    /// Giữ nền dưới con trỏ chế độ 1:1 (stack-an toàn, kích thước cố định).
    pub saved_under: [[(u8, u8, u8); CURSOR_W]; CURSOR_H],
    pub saved_pos: Option<(usize, usize)>,

    /// Buffer chụp toàn bộ nền tĩnh phía sau cửa sổ đang kéo (không đặt trên stack).
    pub drag_bg_buf: Option<&'static mut [u8]>,
    /// Buffer chụp bitmap cửa sổ đang kéo, lưu liên tiếp theo hàng (không stack).
    pub drag_win_buf: Option<&'static mut [u8]>,
    /// Kích thước vật lý (pixel) của vùng cửa sổ đã chụp lần cuối.
    pub drag_win_phys_w: usize,
    pub drag_win_phys_h: usize,
    /// Số byte mỗi hàng trong `drag_win_buf`.
    pub drag_win_row_bytes: usize,
    /// bytes_per_pixel của lần chụp cửa sổ lần cuối.
    pub drag_win_bpp: usize,
    /// Vị trí vật lý (topleft) của lần chụp/restore cuối, dùng sửa sai 1px HiDPI tỷ lệ lẻ.
    pub drag_last_phys_pos: Option<(usize, usize)>,

    /// Buffer cache toàn bộ hình nền tĩnh (không đặt trên stack), dùng để không vẽ lại
    /// tông màuGradient wallpaper mỗi khung khi kéo cửa sổ.
    pub wallpaper_buf: Option<&'static mut [u8]>,
    /// `true` sau khi `wallpaper_buf` đã được dựng toàn màn hình với độ phân giải/stride hiện tại.
    pub wallpaper_cached: bool,
}

/// Pha 1 pixel `fg` lên `bg` với độ đục `alpha` (0..=255), dùng phép dịch bit
/// thay vì chia để nhanh hơn trên CPU thuần.
#[inline(always)]
pub fn blend_rgb(bg: u32, fg: u32, alpha: u8) -> u32 {
    let a = alpha as u32;
    let inv = 255 - a;
    let r = (((bg >> 16) & 0xFF) * inv + ((fg >> 16) & 0xFF) * a) >> 8;
    let g = (((bg >> 8) & 0xFF) * inv + ((fg >> 8) & 0xFF) * a) >> 8;
    let b = ((bg & 0xFF) * inv + (fg & 0xFF) * a) >> 8;
    (r << 16) | (g << 8) | b
}

impl GuiCanvas {
    pub fn new(
        vram: &'static mut [u8],
        back_buf: &'static mut [u8],
        mut info: FrameBufferInfo,
        direct_phys: bool,
        drag_bg_buf: Option<&'static mut [u8]>,
        drag_win_buf: Option<&'static mut [u8]>,
        wallpaper_buf: Option<&'static mut [u8]>,
    ) -> Self {
        // Thông số màn hình vật lý (bootloader / native output) — không đổi sau khi tạo,
        // ngay cả khi `info` sau này được gộp xuống thành một viewport logic nhỏ hơn.
        let phys_w = info.width;
        let phys_h = info.height;
        let phys_stride = info.stride;
        let phys_byte_len = phys_h.saturating_mul(phys_stride).saturating_mul(info.bytes_per_pixel);
        let active_len = vram.len().min(back_buf.len()).min(phys_byte_len);
        let row_bytes = info.stride.saturating_mul(info.bytes_per_pixel);
        if row_bytes > 0 {
            let drawable_h = (active_len / row_bytes).max(1);
            if drawable_h < info.height {
                info.height = drawable_h;
            }
        }
        Self {
            vram,
            back_buf,
            info,
            active_len,
            phys_w,
            phys_h,
            phys_stride,
            direct_phys,
            saved_under_phys: Vec::new(),
            saved_phys_pos: None,
            saved_phys_size: None,
            saved_under: [[(0, 0, 0); CURSOR_W]; CURSOR_H],
            saved_pos: None,
            drag_bg_buf,
            drag_win_buf,
            drag_win_phys_w: 0,
            drag_win_phys_h: 0,
            drag_win_row_bytes: 0,
            drag_win_bpp: info.bytes_per_pixel,
            drag_last_phys_pos: None,
            wallpaper_buf,
            wallpaper_cached: false,
        }
    }

    /// Bỏ cache hình nền (gọi khi đổi độ phân giải để hình nền được dựng lại khớp mới).
    pub fn invalidate_wallpaper_cache(&mut self) {
        self.wallpaper_cached = false;
    }

    /// Ánh xạ tọa độ logic X sang vật lý.
    #[inline(always)]
    pub fn map_x(&self, x: usize) -> usize {
        (x * self.phys_w) / self.info.width
    }

    /// Ánh xạ tọa độ logic Y sang vật lý.
    #[inline(always)]
    pub fn map_y(&self, y: usize) -> usize {
        (y * self.phys_h) / self.info.height
    }

    /// Ánh xạ hình chữ nhật logic `(x, y, w, h)` sang vùng vật lý `[sx..ex) × [sy..ey)`.
    /// Quy tắc 2 đầu mút: các ô/đường liền kề luôn khép kín, không hở khe 1 px ở tỷ lệ lẻ
    /// (ví dụ 2560×1440 → 3840×2160 là 1.5×).
    #[inline(always)]
    pub fn map_rect(&self, x: usize, y: usize, w: usize, h: usize) -> Option<(usize, usize, usize, usize)> {
        if w == 0 || h == 0 {
            return None;
        }
        let sx = self.map_x(x);
        let ex = self.map_x(x + w).max(sx + 1).min(self.phys_w);
        let sy = self.map_y(y);
        let ey = self.map_y(y + h).max(sy + 1).min(self.phys_h);
        if sx >= ex || sy >= ey {
            return None;
        }
        Some((sx, ex, sy, ey))
    }

    #[inline(always)]
    pub fn put_pixel(&mut self, x: usize, y: usize, color: (u8, u8, u8)) {
        if x >= self.info.width || y >= self.info.height {
            return;
        }
        let (r, g, b) = color;
        if self.direct_phys {
            // Direct Physical Rendering: tô toàn bộ vùng vật lý mà pixel logic (x,y) ánh xạ
            // sang (có thể >1 px vật lý khi escala >1), kiểm tra chặt biên vật lý.
            let bpp = self.info.bytes_per_pixel;
            let is_rgb = matches!(self.info.pixel_format, PixelFormat::Rgb);
            let (c0, c1, c2) = if is_rgb { (r, g, b) } else { (b, g, r) };
            let sx = self.map_x(x);
            let ex = self.map_x(x + 1).max(sx + 1).min(self.phys_w);
            let sy = self.map_y(y);
            let ey = self.map_y(y + 1).max(sy + 1).min(self.phys_h);
            for py in sy..ey {
                if py >= self.phys_h {
                    continue;
                }
                for px in sx..ex {
                    if px >= self.phys_w {
                        continue;
                    }
                    let byte_offset = (py * self.phys_stride + px) * bpp;
                    if byte_offset + bpp > self.active_len {
                        continue;
                    }
                    self.back_buf[byte_offset] = c0;
                    self.back_buf[byte_offset + 1] = c1;
                    self.back_buf[byte_offset + 2] = c2;
                    if bpp == 4 {
                        self.back_buf[byte_offset + 3] = 0xFF;
                    }
                }
            }
            return;
        }
        let byte_offset = (y * self.info.stride + x) * self.info.bytes_per_pixel;
        if byte_offset + 3 <= self.active_len {
            match self.info.pixel_format {
                PixelFormat::Rgb => {
                    self.back_buf[byte_offset] = r;
                    self.back_buf[byte_offset + 1] = g;
                    self.back_buf[byte_offset + 2] = b;
                }
                _ => {
                    self.back_buf[byte_offset] = b;
                    self.back_buf[byte_offset + 1] = g;
                    self.back_buf[byte_offset + 2] = r;
                }
            }
        }
    }

    #[inline(always)]
    pub fn get_pixel(&self, x: usize, y: usize) -> (u8, u8, u8) {
        if x >= self.info.width || y >= self.info.height {
            return (0, 0, 0);
        }
        if self.direct_phys {
            let px = self.map_x(x);
            let py = self.map_y(y);
            if px >= self.phys_w || py >= self.phys_h {
                return (0, 0, 0);
            }
            let byte_offset = (py * self.phys_stride + px) * self.info.bytes_per_pixel;
            if byte_offset + 3 <= self.active_len {
                let b0 = self.back_buf[byte_offset];
                let b1 = self.back_buf[byte_offset + 1];
                let b2 = self.back_buf[byte_offset + 2];
                match self.info.pixel_format {
                    PixelFormat::Rgb => (b0, b1, b2),
                    _ => (b2, b1, b0),
                }
            } else {
                (0, 0, 0)
            }
        } else {
            let byte_offset = (y * self.info.stride + x) * self.info.bytes_per_pixel;
            if byte_offset + 3 <= self.active_len {
                let b0 = self.back_buf[byte_offset];
                let b1 = self.back_buf[byte_offset + 1];
                let b2 = self.back_buf[byte_offset + 2];
                match self.info.pixel_format {
                    PixelFormat::Rgb => (b0, b1, b2),
                    _ => (b2, b1, b0),
                }
            } else {
                (0, 0, 0)
            }
        }
    }

    pub fn restore_cursor_bg(&mut self) -> Option<(usize, usize)> {
        if self.direct_phys {
            if let Some(((old_x, old_y), (cw, ch))) = self.saved_phys_pos.zip(self.saved_phys_size) {
                let bpp = self.info.bytes_per_pixel;
                let stride = self.phys_stride;
                let sx = self.map_x(old_x);
                let sy = self.map_y(old_y);
                let mut idx = 0usize;
                for r in 0..ch {
                    for c in 0..cw {
                        let px = sx + c;
                        let py = sy + r;
                        if px >= self.phys_w || py >= self.phys_h {
                            idx += 1;
                            continue;
                        }
                        let byte_offset = (py * stride + px) * bpp;
                        if byte_offset + bpp > self.active_len {
                            idx += 1;
                            continue;
                        }
                        let (cr, cg, cb) = self.saved_under_phys[idx];
                        idx += 1;
                        match self.info.pixel_format {
                            PixelFormat::Rgb => {
                                self.back_buf[byte_offset] = cr;
                                self.back_buf[byte_offset + 1] = cg;
                                self.back_buf[byte_offset + 2] = cb;
                            }
                            _ => {
                                self.back_buf[byte_offset] = cb;
                                self.back_buf[byte_offset + 1] = cg;
                                self.back_buf[byte_offset + 2] = cr;
                            }
                        }
                        if bpp == 4 {
                            self.back_buf[byte_offset + 3] = 0xFF;
                        }
                    }
                }
                self.saved_phys_pos = None;
                self.saved_phys_size = None;
                Some((old_x, old_y))
            } else {
                None
            }
        } else if let Some((old_x, old_y)) = self.saved_pos.take() {
            for r in 0..CURSOR_H {
                for c in 0..CURSOR_W {
                    self.put_pixel(old_x + c, old_y + r, self.saved_under[r][c]);
                }
            }
            Some((old_x, old_y))
        } else {
            None
        }
    }

    pub fn draw_cursor(&mut self, mx: usize, my: usize) {
        if self.direct_phys {
            // Direct Physical Rendering: con trỏ chiếm vùng vật lý
            // [map_x(mx)..map_x(mx+CURSOR_W)) × [map_y(my)..map_y(my+CURSOR_H)).
            // Lưu nền nguyên vẹn vào saved_under_phys (heap, tái dùng) rồi vẽ nét đen/trắng
            // theo CURSOR_BITMAP. Không dùng put_pixel/get_pixel (tránh scale nhòe).
            let bpp = self.info.bytes_per_pixel;
            let stride = self.phys_stride;
            let sx = self.map_x(mx);
            let ex = self.map_x(mx + CURSOR_W).max(sx + 1).min(self.phys_w);
            let sy = self.map_y(my);
            let ey = self.map_y(my + CURSOR_H).max(sy + 1).min(self.phys_h);
            let cw = ex - sx;
            let ch = ey - sy;
            if cw == 0 || ch == 0 {
                self.saved_phys_pos = None;
                self.saved_phys_size = None;
                return;
            }
            self.saved_under_phys.resize(cw * ch, (0, 0, 0));
            let mut idx = 0usize;
            for r in 0..ch {
                for c in 0..cw {
                    let px = sx + c;
                    let py = sy + r;
                    let byte_offset = (py * stride + px) * bpp;
                    let in_bounds = px < self.phys_w && py < self.phys_h && byte_offset + bpp <= self.active_len;
                    let (r0, g0, b0) = if in_bounds {
                        match self.info.pixel_format {
                            PixelFormat::Rgb => (
                                self.back_buf[byte_offset],
                                self.back_buf[byte_offset + 1],
                                self.back_buf[byte_offset + 2],
                            ),
                            _ => (
                                self.back_buf[byte_offset + 2],
                                self.back_buf[byte_offset + 1],
                                self.back_buf[byte_offset],
                            ),
                        }
                    } else {
                        (0, 0, 0)
                    };
                    self.saved_under_phys[idx] = (r0, g0, b0);
                    idx += 1;
                    if !in_bounds {
                        continue;
                    }
                    // Ánh xạ pixel vật lý (r, c) về ô bitmap CURSOR_BITMAP.
                    let br = r * CURSOR_H / ch;
                    let bc = c * CURSOR_W / cw;
                    match CURSOR_BITMAP[br][bc] {
                        1 => {
                            self.back_buf[byte_offset] = 0x00;
                            self.back_buf[byte_offset + 1] = 0x00;
                            self.back_buf[byte_offset + 2] = 0x00;
                            if bpp == 4 {
                                self.back_buf[byte_offset + 3] = 0xFF;
                            }
                        }
                        2 => {
                            self.back_buf[byte_offset] = 0xFF;
                            self.back_buf[byte_offset + 1] = 0xFF;
                            self.back_buf[byte_offset + 2] = 0xFF;
                            if bpp == 4 {
                                self.back_buf[byte_offset + 3] = 0xFF;
                            }
                        }
                        _ => {}
                    }
                }
            }
            self.saved_phys_pos = Some((mx, my));
            self.saved_phys_size = Some((cw, ch));
            return;
        }
        for r in 0..CURSOR_H {
            for c in 0..CURSOR_W {
                self.saved_under[r][c] = self.get_pixel(mx + c, my + r);
                match CURSOR_BITMAP[r][c] {
                    1 => self.put_pixel(mx + c, my + r, (0x00, 0x00, 0x00)),
                    2 => self.put_pixel(mx + c, my + r, (0xFF, 0xFF, 0xFF)),
                    _ => {}
                }
            }
        }
        self.saved_pos = Some((mx, my));
    }
    pub fn fill_rect(&mut self, x: usize, y: usize, w: usize, h: usize, color: (u8, u8, u8)) {
        let max_x = (x + w).min(self.info.width);
        let max_y = (y + h).min(self.info.height);
        if x >= max_x || y >= max_y {
            return;
        }
        let bpp = self.info.bytes_per_pixel;
        let (c0, c1, c2) = match self.info.pixel_format {
            PixelFormat::Rgb => (color.0, color.1, color.2),
            _ => (color.2, color.1, color.0),
        };

        if self.direct_phys {
            // Direct Physical Rendering: vẽ trực tiếp vùng vật lý [sx..ex) × [sy..ey).
            if let Some((sx, ex, sy, ey)) = self.map_rect(x, y, w, h) {
                let stride = self.phys_stride;
                for py in sy..ey {
                    let row_start = (py * stride + sx) * bpp;
                    let row_end = (py * stride + ex) * bpp;
                    if row_end > self.active_len {
                        break;
                    }
                    let mut off = row_start;
                    while off + 2 < row_end {
                        self.back_buf[off] = c0;
                        self.back_buf[off + 1] = c1;
                        self.back_buf[off + 2] = c2;
                        if bpp == 4 {
                            self.back_buf[off + 3] = 0xFF;
                        }
                        off += bpp;
                    }
                }
            }
        } else {
            let stride = self.info.stride;
            for py in y..max_y {
                let row_start = (py * stride + x) * bpp;
                let row_end = (py * stride + max_x) * bpp;
                if row_end <= self.active_len {
                    let mut off = row_start;
                    while off + 2 < row_end {
                        self.back_buf[off] = c0;
                        self.back_buf[off + 1] = c1;
                        self.back_buf[off + 2] = c2;
                        off += bpp;
                    }
                }
            }
        }
    }

    /// 1px hairline border (Fluent style). Use  for 2px.
    pub fn draw_border(&mut self, x: usize, y: usize, w: usize, h: usize, color: (u8, u8, u8)) {
        self.fill_rect(x, y, w, 1, color);
        self.fill_rect(x, y + h.saturating_sub(1), w, 1, color);
        self.fill_rect(x, y, 1, h, color);
        self.fill_rect(x + w.saturating_sub(1), y, 1, h, color);
    }

    pub fn draw_border_thick(&mut self, x: usize, y: usize, w: usize, h: usize, color: (u8, u8, u8)) {
        self.fill_rect(x, y, w, 2, color);
        self.fill_rect(x, y + h.saturating_sub(2), w, 2, color);
        self.fill_rect(x, y, 2, h, color);
        self.fill_rect(x + w.saturating_sub(2), y, 2, h, color);
    }

    // ------------------------------------------------------------------
    // Fluent drawing primitives: alpha, rounded corners, shadows, wallpaper
    // ------------------------------------------------------------------

    #[inline(always)]
    pub fn blend_pixel(&mut self, x: usize, y: usize, color: Rgb, alpha: u8) {
        if alpha == 0 || x >= self.info.width || y >= self.info.height {
            return;
        }
        if alpha == 255 {
            self.put_pixel(x, y, color);
            return;
        }
        let base = self.get_pixel(x, y);
        // Dùng blend_rgb (dịch bit >> 8) thay theme::blend (3 phép chia / 255)
        // để nhanh hơn trên CPU thuần, đặc biệt là soft_shadow / drop_shadow vẽ nhiều pixel.
        let base_u32 = ((base.0 as u32) << 16) | ((base.1 as u32) << 8) | (base.2 as u32);
        let fg_u32 = ((color.0 as u32) << 16) | ((color.1 as u32) << 8) | (color.2 as u32);
        let out = blend_rgb(base_u32, fg_u32, alpha);
        self.put_pixel(
            x,
            y,
            ((out >> 16) as u8, ((out >> 8) & 0xFF) as u8, (out & 0xFF) as u8),
        );
    }

    /// Blend a solid translucent rectangle directly onto , one row at a
    /// time, instead of calling  →  + 
    /// per pixel (which re-checks bounds and pixel format 2 million times for a
    /// full-screen wallpaper tint).
    pub fn fill_rect_alpha(&mut self, x: usize, y: usize, w: usize, h: usize, color: Rgb, alpha: u8) {
        if alpha == 0 {
            return;
        }
        if alpha == 255 {
            self.fill_rect(x, y, w, h, (color.0, color.1, color.2));
            return;
        }
        let max_x = (x + w).min(self.info.width);
        let max_y = (y + h).min(self.info.height);
        if x >= max_x || y >= max_y {
            return;
        }
        let bpp = self.info.bytes_per_pixel;
        let fg_u32 = ((color.0 as u32) << 16) | ((color.1 as u32) << 8) | (color.2 as u32);

        if self.direct_phys {
            // Direct Physical Rendering: scale tọa độ logic sang vật lý, dùng phys_stride.
            if let Some((sx, ex, sy, ey)) = self.map_rect(x, y, w, h) {
                let stride = self.phys_stride;
                let is_rgb = matches!(self.info.pixel_format, PixelFormat::Rgb);
                for py in sy..ey {
                    let row_start = (py * stride + sx) * bpp;
                    let row_end = (py * stride + ex) * bpp;
                    if row_end > self.active_len {
                        break;
                    }
                    let mut off = row_start;
                    while off + 2 < row_end {
                        let base_u32 = if is_rgb {
                            ((self.back_buf[off] as u32) << 16)
                                | ((self.back_buf[off + 1] as u32) << 8)
                                | (self.back_buf[off + 2] as u32)
                        } else {
                            ((self.back_buf[off + 2] as u32) << 16)
                                | ((self.back_buf[off + 1] as u32) << 8)
                                | (self.back_buf[off] as u32)
                        };
                        let out = blend_rgb(base_u32, fg_u32, alpha);
                        if is_rgb {
                            self.back_buf[off] = (out >> 16) as u8;
                            self.back_buf[off + 1] = ((out >> 8) & 0xFF) as u8;
                            self.back_buf[off + 2] = (out & 0xFF) as u8;
                        } else {
                            self.back_buf[off + 2] = (out >> 16) as u8;
                            self.back_buf[off + 1] = ((out >> 8) & 0xFF) as u8;
                            self.back_buf[off] = (out & 0xFF) as u8;
                        }
                        off += bpp;
                    }
                }
            }
        } else {
            let stride = self.info.stride;
            let is_rgb = matches!(self.info.pixel_format, PixelFormat::Rgb);
            for py in y..max_y {
                let row_start = (py * stride + x) * bpp;
                let row_end = (py * stride + max_x) * bpp;
                if row_end > self.active_len {
                    break;
                }
                let mut off = row_start;
                while off + 2 < row_end {
                    let base_u32 = if is_rgb {
                        ((self.back_buf[off] as u32) << 16)
                            | ((self.back_buf[off + 1] as u32) << 8)
                            | (self.back_buf[off + 2] as u32)
                    } else {
                        ((self.back_buf[off + 2] as u32) << 16)
                            | ((self.back_buf[off + 1] as u32) << 8)
                            | (self.back_buf[off] as u32)
                    };
                    let out = blend_rgb(base_u32, fg_u32, alpha);
                    if is_rgb {
                        self.back_buf[off] = (out >> 16) as u8;
                        self.back_buf[off + 1] = ((out >> 8) & 0xFF) as u8;
                        self.back_buf[off + 2] = (out & 0xFF) as u8;
                    } else {
                        self.back_buf[off + 2] = (out >> 16) as u8;
                        self.back_buf[off + 1] = ((out >> 8) & 0xFF) as u8;
                        self.back_buf[off] = (out & 0xFF) as u8;
                    }
                    off += bpp;
                }
            }
        }
    }

    /// Paint any region with a per-pixel colour function of absolute position.
    fn fill_with(&mut self, x: usize, y: usize, w: usize, h: usize, f: impl Fn(usize, usize) -> Rgb) {
        let max_x = (x + w).min(self.info.width);
        let max_y = (y + h).min(self.info.height);
        if x >= max_x || y >= max_y {
            return;
        }
        let bpp = self.info.bytes_per_pixel;
        let is_rgb = matches!(self.info.pixel_format, PixelFormat::Rgb);

        if self.direct_phys {
            // Direct Physical Rendering: vẽ trực tiếp vùng vật lý [sx..ex) × [sy..ey).
            if let Some((sx, ex, sy, ey)) = self.map_rect(x, y, w, h) {
                let stride = self.phys_stride;
                for py in sy..ey {
                    let row_start = (py * stride + sx) * bpp;
                    let row_end = (py * stride + ex) * bpp;
                    if row_end > self.active_len {
                        break;
                    }
                    let mut off = row_start;
                    let mut px = sx;
                    while off + 2 < row_end {
                        let (r, g, b) = f(px, py);
                        if is_rgb {
                            self.back_buf[off] = r;
                            self.back_buf[off + 1] = g;
                            self.back_buf[off + 2] = b;
                        } else {
                            self.back_buf[off] = b;
                            self.back_buf[off + 1] = g;
                            self.back_buf[off + 2] = r;
                        }
                        off += bpp;
                        px += 1;
                    }
                }
            }
        } else {
            let stride = self.info.stride;
            for py in y..max_y {
                let row_end = (py * stride + max_x) * bpp;
                if row_end > self.active_len {
                    break;
                }
                let mut off = (py * stride + x) * bpp;
                for px in x..max_x {
                    let (r, g, b) = f(px, py);
                    if is_rgb {
                        self.back_buf[off] = r;
                        self.back_buf[off + 2] = b;
                    } else {
                        self.back_buf[off] = b;
                        self.back_buf[off + 2] = r;
                    }
                    self.back_buf[off + 1] = g;
                    off += bpp;
                }
            }
        }
    }

    /// Desktop wallpaper (deterministic; any sub-rectangle can be repainted).
    /// Vẽ vùng `(x, y, w, h)` của hình nền tĩnh vào `back_buf`. Khi `wallpaper_buf` có sẵn,
    /// toàn màn hình hình nền chỉ được tính toán MỘT LẦN DUY NHẤT vào `wallpaper_buf`
    /// (lưu `wallpaper_cached = true`), các lần sau chỉ `copy_from_slice` vùng cần thiết.
    /// Nếu thiếu RAM (`wallpaper_buf == None`), giữ fallback tính toán trực tiếp qua
    /// `fill_with` như cũ.
    pub fn fill_wallpaper(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let bpp = self.info.bytes_per_pixel;
        let is_rgb = matches!(self.info.pixel_format, PixelFormat::Rgb);
        let (sw, sh, stride): (usize, usize, usize) = if self.direct_phys {
            (self.phys_w, self.phys_h, self.phys_stride)
        } else {
            (self.info.width, self.info.height, self.info.stride)
        };
        let active_len = self.active_len;
        let full_screen = x == 0 && y == 0 && w >= self.info.width && h >= self.info.height;
        // Tinh toan vuc dich (vat lý neu direct_phys) vao locals TRUOC khi muon wallpaper_buf,
        // de tranh borow conflict (map_rect muon self khong the cung luc voi wp muon self.wallpaper_buf).
        let region: Option<(usize, usize, usize, usize)> = if full_screen {
            Some((0, 0, sw, sh))
        } else if self.direct_phys {
            self.map_rect(x, y, w, h)
        } else {
            let x1 = (x + w).min(self.info.width);
            let y1 = (y + h).min(self.info.height);
            if x >= x1 || y >= y1 {
                None
            } else {
                Some((x, x1, y, y1))
            }
        };
        let Some((bx0, bx1, by0, by1)) = region else {
            return;
        };
        let row_bytes = (bx1 - bx0) * bpp;
        let dst_stride = if self.direct_phys {
            self.phys_stride
        } else {
            self.info.stride
        };

        let Some(wp) = self.wallpaper_buf.as_deref_mut() else {
            // Thieu RAM: tinh toan truc tiep moi lan goi.
            self.fill_with(x, y, w, h, |px, py| crate::theme::wallpaper_pixel(px, py, sw, sh));
            return;
        };
        // Dựng toàn bộ hình nền một lần duy nhất khi chưa cache (hoặc sau invalidate_wallpaper_cache).
        if !self.wallpaper_cached {
            for py in 0..sh {
                let row_start = py * stride * bpp;
                if row_start >= wp.len() {
                    break;
                }
                let mut off = row_start;
                for px in 0..sw {
                    if off + 3 > wp.len() {
                        break;
                    }
                    let (r, g, b) = crate::theme::wallpaper_pixel(px, py, sw, sh);
                    if is_rgb {
                        wp[off] = r;
                        wp[off + 1] = g;
                        wp[off + 2] = b;
                    } else {
                        wp[off] = b;
                        wp[off + 1] = g;
                        wp[off + 2] = r;
                    }
                    if bpp == 4 {
                        wp[off + 3] = 0xFF;
                    }
                    off += bpp;
                }
            }
            self.wallpaper_cached = true;
        }
        // Neu yeu cau ve trọn toàn man hinh: chep mot khoi lien tuoc.
        if full_screen {
            self.back_buf[..active_len].copy_from_slice(&wp[..active_len]);
            return;
        }
        // Ngược lại: chep tung hang tu wallpaper_buf sang back_buf.
        for r in 0..(by1 - by0) {
            let row = by0 + r;
            let src_start = row * dst_stride * bpp + bx0 * bpp;
            if src_start >= wp.len() {
                break;
            }
            let dst_start = row * dst_stride * bpp + bx0 * bpp;
            if dst_start >= active_len {
                break;
            }
            let n = row_bytes.min(wp.len() - src_start).min(active_len - dst_start);
            self.back_buf[dst_start..dst_start + n]
                .copy_from_slice(&wp[src_start..src_start + n]);
        }
    }

    /// Taskbar acrylic: wallpaper seen through a dark tint.
    pub fn fill_taskbar(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let (sw, sh) = if self.direct_phys {
            (self.phys_w, self.phys_h)
        } else {
            (self.info.width, self.info.height)
        };
        self.fill_with(x, y, w, h, |px, py| crate::theme::taskbar_pixel(px, py, sw, sh));
    }

    /// Vertical gradient.
    pub fn fill_gradient_v(&mut self, x: usize, y: usize, w: usize, h: usize, top: Rgb, bottom: Rgb) {
        let span = h.max(2) - 1;
        for row in 0..h {
            let a = ((row * 255) / span) as u8;
            self.fill_rect(x, y + row, w, 1, crate::theme::blend(top, bottom, a));
        }
    }

    /// Coverage (0..=255) of pixel (col,row) of a w x h rounded rect with radius r.
    /// `inset` > 0 gives coverage of the shape shrunk by that many pixels.
    pub fn round_coverage(col: usize, row: usize, w: usize, h: usize, r: usize) -> u8 {
        if r == 0 || col >= w || row >= h {
            return if col < w && row < h { 255 } else { 0 };
        }
        let i = if col < r { col } else if col >= w.saturating_sub(r) { w - 1 - col } else { return 255 };
        let j = if row < r { row } else if row >= h.saturating_sub(r) { h - 1 - row } else { return 255 };
        Self::quarter_coverage(i, j, r, r)
    }

    /// 4x4 supersampled coverage of pixel (i,j) inside a quarter disc of
    /// radius `rad` centred at (c, c) (corner box coordinates).
    fn quarter_coverage(i: usize, j: usize, c: usize, rad: usize) -> u8 {
        let c8 = (c * 8) as i32;
        let r8 = (rad * 8) as i32;
        let r2 = r8 * r8;
        let mut count = 0u32;
        for sy in 0..4i32 {
            let dy = c8 - (j as i32 * 8 + sy * 2 + 1);
            for sx in 0..4i32 {
                let dx = c8 - (i as i32 * 8 + sx * 2 + 1);
                if dx <= 0 && dy <= 0 {
                    count += 1;
                } else {
                    let ex = dx.max(0);
                    let ey = dy.max(0);
                    if ex * ex + ey * ey <= r2 {
                        count += 1;
                    }
                }
            }
        }
        ((count * 255 + 8) / 16) as u8
    }

    /// Filled rounded rectangle with anti-aliased corners.
    pub fn fill_round_rect(&mut self, x: usize, y: usize, w: usize, h: usize, r: usize, color: Rgb) {
        self.fill_round_rect_alpha(x, y, w, h, r, color, 255);
    }

    pub fn fill_round_rect_alpha(&mut self, x: usize, y: usize, w: usize, h: usize, r: usize, color: Rgb, alpha: u8) {
        if w == 0 || h == 0 {
            return;
        }
        let r = r.min(w / 2).min(h / 2);
        for row in 0..h {
            let corner_row = row < r || row >= h - r;
            if !corner_row {
                self.fill_rect_alpha(x, y + row, w, 1, color, alpha);
                continue;
            }
            for col in 0..w {
                let cov = Self::round_coverage(col, row, w, h, r) as u16;
                let a = ((cov * alpha as u16 + 127) / 255) as u8;
                self.blend_pixel(x + col, y + row, color, a);
            }
        }
    }

    /// 1px anti-aliased rounded outline.
    pub fn stroke_round_rect(&mut self, x: usize, y: usize, w: usize, h: usize, r: usize, color: Rgb) {
        self.stroke_round_rect_alpha(x, y, w, h, r, color, 255);
    }

    pub fn stroke_round_rect_alpha(&mut self, x: usize, y: usize, w: usize, h: usize, r: usize, color: Rgb, alpha: u8) {
        if w < 2 || h < 2 {
            return;
        }
        let r = r.min(w / 2).min(h / 2);
        // Straight edges.
        self.fill_rect_alpha(x + r, y, w - 2 * r, 1, color, alpha);
        self.fill_rect_alpha(x + r, y + h - 1, w - 2 * r, 1, color, alpha);
        self.fill_rect_alpha(x, y + r, 1, h - 2 * r, color, alpha);
        self.fill_rect_alpha(x + w - 1, y + r, 1, h - 2 * r, color, alpha);
        if r == 0 {
            return;
        }
        // Corners: outer disc minus inner disc (radius r-1, same centre).
        for j in 0..r {
            for i in 0..r {
                let outer = Self::quarter_coverage(i, j, r, r) as u16;
                let inner = Self::quarter_coverage(i, j, r, r - 1) as u16;
                let cov = outer.saturating_sub(inner);
                if cov == 0 {
                    continue;
                }
                let a = ((cov * alpha as u16 + 127) / 255) as u8;
                self.blend_pixel(x + i, y + j, color, a);
                self.blend_pixel(x + w - 1 - i, y + j, color, a);
                self.blend_pixel(x + i, y + h - 1 - j, color, a);
                self.blend_pixel(x + w - 1 - i, y + h - 1 - j, color, a);
            }
        }
    }

    /// Soft drop shadow around (and slightly below) a rounded rectangle.
    /// Pixels fully inside the rectangle are left alone (the caller paints them).
    pub fn soft_shadow(&mut self, x: usize, y: usize, w: usize, h: usize, r: usize, blur: usize, max_alpha: u8) {
        if w == 0 || h == 0 || blur == 0 {
            return;
        }
        let oy = (blur / 3) as isize;
        let b = blur as isize;
        let ri = r as isize;
        let (x0, y0) = (x as isize, y as isize + oy);
        let (x1, y1) = (x0 + w as isize, y0 + h as isize);
        let sw = self.info.width as isize;
        let sh = self.info.height as isize;
        let py_start = (y0 - b).max(0);
        let py_end = (y1 + b).min(sh);
        let px_start = (x0 - b).max(0);
        let px_end = (x1 + b).min(sw);
        let (wx0, wy0) = (x as isize, y as isize);
        let (wx1, wy1) = (wx0 + w as isize, wy0 + h as isize);
        for py in py_start..py_end {
            for px in px_start..px_end {
                // Skip the window interior, except its rounded corner boxes.
                if px >= wx0 && px < wx1 && py >= wy0 && py < wy1 {
                    let in_cx = px < wx0 + ri || px >= wx1 - ri;
                    let in_cy = py < wy0 + ri || py >= wy1 - ri;
                    if !(in_cx && in_cy) {
                        continue;
                    }
                }
                // Distance (x16) to the rounded shadow rectangle.
                let dx = (x0 + ri - px).max(px - (x1 - 1 - ri)).max(0);
                let dy = (y0 + ri - py).max(py - (y1 - 1 - ri)).max(0);
                let d16 = isqrt((dx * dx + dy * dy) as u32 * 256) as isize - ri * 16;
                let a = if d16 <= 0 {
                    max_alpha as isize
                } else if d16 >= b * 16 {
                    0
                } else {
                    let t = b * 16 - d16; // 0..b*16
                    (max_alpha as isize * t * t) / (b * b * 256)
                };
                if a > 0 {
                    self.blend_pixel(px as usize, py as usize, crate::theme::BLACK, a as u8);
                }
            }
        }
    }

    /// Popup/dialog drop shadow (replacement for the old solid offset block).
    pub fn drop_shadow(&mut self, x: usize, y: usize, w: usize, h: usize) {
        self.soft_shadow(
            x,
            y,
            w,
            h,
            crate::theme::RADIUS_CONTROL,
            crate::theme::POPUP_SHADOW_BLUR,
            crate::theme::POPUP_SHADOW_ALPHA,
        );
    }

    /// Text with a transparent background (blends with what is already there).
    pub fn draw_text_blend(&mut self, x: usize, y: usize, text: &str, fg: Rgb) {
        if self.direct_phys {
            // Direct Physical Rendering: vẽ glyph động theo ô cố định map_x(x + i*FONT_WIDTH),
            // căn baseline vật lý, không làm tròn dồn cho từng ký tự.
            let bpp = self.info.bytes_per_pixel;
            let stride = self.phys_stride;
            let is_rgb = matches!(self.info.pixel_format, PixelFormat::Rgb);
            let mut cur_x = x;
            for c in crate::text::cells(text) {
                if cur_x >= self.info.width {
                    break;
                }
                let cell_left = self.map_x(cur_x);
                let cell_top = self.map_y(y);
                crate::text::with_scaled_glyph(c, |g| {
                    let gx = cell_left as i32 + g.offset_x;
                    let gy = cell_top as i32 + g.offset_y;
                    for row in 0..g.height {
                        let py = gy + row as i32;
                        if py as usize >= self.phys_h { continue; }
                        let base_off = (py as usize * stride) * bpp;
                        for col in 0..g.width {
                            let px = gx + col as i32;
                            if px as usize >= self.phys_w { continue; }
                            let intensity = g.bitmap[row * g.width + col];
                            if intensity == 0 { continue; }
                            let byte_offset = base_off + (px as usize) * bpp;
                            if byte_offset + bpp > self.active_len { continue; }
                            let alpha = intensity as u16;
                            let inv = 255 - alpha;
                            let b0 = self.back_buf[byte_offset];
                            let b1 = self.back_buf[byte_offset + 1];
                            let b2 = self.back_buf[byte_offset + 2];
                            let (r, g2, b) = if is_rgb {
                                (
                                    ((fg.0 as u16 * alpha + b0 as u16 * inv) / 255) as u8,
                                    ((fg.1 as u16 * alpha + b1 as u16 * inv) / 255) as u8,
                                    ((fg.2 as u16 * alpha + b2 as u16 * inv) / 255) as u8,
                                )
                            } else {
                                (
                                    ((fg.0 as u16 * alpha + b2 as u16 * inv) / 255) as u8,
                                    ((fg.1 as u16 * alpha + b1 as u16 * inv) / 255) as u8,
                                    ((fg.2 as u16 * alpha + b0 as u16 * inv) / 255) as u8,
                                )
                            };
                            if is_rgb {
                                self.back_buf[byte_offset] = r;
                                self.back_buf[byte_offset + 1] = g2;
                                self.back_buf[byte_offset + 2] = b;
                            } else {
                                self.back_buf[byte_offset] = b;
                                self.back_buf[byte_offset + 1] = g2;
                                self.back_buf[byte_offset + 2] = r;
                            }
                        }
                    }
                });
                cur_x += crate::text::FONT_WIDTH;
            }
            return;

        } else {
            let mut cur_x = x;
            let char_w = crate::text::FONT_WIDTH;
            for c in crate::text::cells(text) {
                let glyph = crate::text::glyph_or_fallback(c);
                if cur_x + char_w > self.info.width {
                    break;
                }
                for (row_y, row) in glyph.chunks_exact(char_w).enumerate() {
                    for (col_x, &intensity) in row.iter().enumerate() {
                        if intensity > 0 {
                            self.blend_pixel(cur_x + col_x, y + row_y, fg, intensity);
                        }
                    }
                }
                cur_x += char_w;
            }
        }
    }

    /// Transparent text with a soft dark shadow (desktop icon labels).
    pub fn draw_text_shadowed(&mut self, x: usize, y: usize, text: &str, fg: Rgb) {
        if self.direct_phys {
            // Direct Physical Rendering: vẽ bóng bằng glyph động dịch ra bên phải/dưới,
            // rồi vẽ chữ chính qua draw_text_blend.
            let bpp = self.info.bytes_per_pixel;
            let stride = self.phys_stride;
            let is_rgb = matches!(self.info.pixel_format, PixelFormat::Rgb);
            let shadow_dx = (self.phys_w / self.info.width).max(1);
            let shadow_dy = (self.phys_h / self.info.height).max(1);
            let mut cur_x = x;
            for c in crate::text::cells(text) {
                if cur_x >= self.info.width { break; }
                let cell_left = self.map_x(cur_x);
                let cell_top = self.map_y(y);
                crate::text::with_scaled_glyph(c, |g| {
                    let gx = cell_left as i32 + g.offset_x + shadow_dx as i32;
                    let gy = cell_top as i32 + g.offset_y + shadow_dy as i32;
                    for row in 0..g.height {
                        let py = gy + row as i32;
                        if py as usize >= self.phys_h { continue; }
                        let base_off = (py as usize * stride) * bpp;
                        for col in 0..g.width {
                            let px = gx + col as i32;
                            if px as usize >= self.phys_w { continue; }
                            let intensity = g.bitmap[row * g.width + col];
                            if intensity == 0 { continue; }
                            let byte_offset = base_off + (px as usize) * bpp;
                            if byte_offset + bpp > self.active_len { continue; }
                            let a = (intensity as u16 * 150 / 255) as u8;
                            let b0 = self.back_buf[byte_offset];
                            let b1 = self.back_buf[byte_offset + 1];
                            let b2 = self.back_buf[byte_offset + 2];
                            let (br, bg, bb) = if is_rgb { (b0,b1,b2) } else { (b2,b1,b0) };
                            let base_u32 = ((br as u32)<<16) | ((bg as u32)<<8) | (bb as u32);
                            let out = blend_rgb(base_u32, 0x000000, a);
                            if is_rgb {
                                self.back_buf[byte_offset] = (out>>16) as u8;
                                self.back_buf[byte_offset+1] = ((out>>8)&0xFF) as u8;
                                self.back_buf[byte_offset+2] = (out&0xFF) as u8;
                            } else {
                                self.back_buf[byte_offset] = (out&0xFF) as u8;
                                self.back_buf[byte_offset+1] = ((out>>8)&0xFF) as u8;
                                self.back_buf[byte_offset+2] = (out>>16) as u8;
                            }
                        }
                    }
                });
                cur_x += crate::text::FONT_WIDTH;
            }
            self.draw_text_blend(x, y, text, fg);
            return;
        }
        let char_w = crate::text::FONT_WIDTH;
        let mut cur_x = x;
        for c in crate::text::cells(text) {
            let glyph = crate::text::glyph_or_fallback(c);
            for (row_y, row) in glyph.chunks_exact(char_w).enumerate() {
                for (col_x, &intensity) in row.iter().enumerate() {
                    if intensity > 0 {
                        let a = (intensity as u16 * 150 / 255) as u8;
                        self.blend_pixel(cur_x + col_x + 1, y + row_y + 1, crate::theme::BLACK, a);
                    }
                }
            }
            cur_x += char_w;
        }
        self.draw_text_blend(x, y, text, fg);
    }

    /// Save the pixels of the four r x r corner boxes of a rectangle.
    pub fn save_corners(&self, x: usize, y: usize, w: usize, h: usize, out: &mut [Rgb; CORNER_PIXELS]) {
        let r = CORNER_R;
        for j in 0..r {
            for i in 0..r {
                let k = j * r + i;
                out[k] = self.get_pixel(x + i, y + j);
                out[r * r + k] = self.get_pixel((x + w).saturating_sub(1 + i), y + j);
                out[2 * r * r + k] = self.get_pixel(x + i, (y + h).saturating_sub(1 + j));
                out[3 * r * r + k] = self.get_pixel((x + w).saturating_sub(1 + i), (y + h).saturating_sub(1 + j));
            }
        }
    }

    /// Re-composite saved background into the area outside a rounded shape,
    /// giving the (square-painted) rectangle anti-aliased rounded corners.
    pub fn round_corners(&mut self, x: usize, y: usize, w: usize, h: usize, saved: &[Rgb; CORNER_PIXELS]) {
        let r = CORNER_R;
        if w < 2 * r || h < 2 * r {
            return;
        }
        for j in 0..r {
            for i in 0..r {
                let cov = Self::quarter_coverage(i, j, r, r);
                if cov == 255 {
                    continue;
                }
                let k = j * r + i;
                let spots = [
                    (x + i, y + j, saved[k]),
                    (x + w - 1 - i, y + j, saved[r * r + k]),
                    (x + i, y + h - 1 - j, saved[2 * r * r + k]),
                    (x + w - 1 - i, y + h - 1 - j, saved[3 * r * r + k]),
                ];
                for (px, py, bg) in spots {
                    let fg = self.get_pixel(px, py);
                    self.put_pixel(px, py, crate::theme::blend(bg, fg, cov));
                }
            }
        }
    }

    /// Paint a Fluent dialog card with soft drop shadow, rounded header bar,
    /// rounded body, hairline border, title text and clean close glyph.
    pub fn draw_dialog_card(
        &mut self,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        header_bg: Rgb,
        header_fg: Rgb,
        body_bg: Rgb,
        stroke: Rgb,
        title: &str,
        show_close: bool,
    ) {
        self.drop_shadow(x, y, w, h);
        let mut saved = [(0u8, 0u8, 0u8); CORNER_PIXELS];
        self.save_corners(x, y, w, h, &mut saved);
        self.fill_rect(x, y, w, h, body_bg);
        let hdr_h = 34.min(h);
        self.fill_rect(x, y, w, hdr_h, header_bg);
        if body_bg != header_bg && h > hdr_h {
            self.fill_rect(x, y + hdr_h, w, 1, crate::theme::NEUTRAL_300);
        }
        let title_max = if show_close { w.saturating_sub(54) } else { w.saturating_sub(28) };
        self.draw_text_clipped(x + 16, y + 9, title, header_fg, header_bg, title_max);
        if show_close && w >= 40 {
            self.draw_close_glyph(x + w - 28, y + 5, 22, header_fg);
        }
        self.round_corners(x, y, w, h, &saved);
        self.stroke_round_rect(x, y, w, h, CORNER_R, stroke);
    }

    /// Vẽ khung hộp thoại kiểu Windows 11 Fluent Dark:
    /// phủ tối nền + bóng đổ 4 lớp + thân liền tiêu đề + khay đáy + viền kính 1px.
    pub fn draw_win11_dialog_card(
        &mut self,
        screen_w: usize,
        screen_h: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
        footer_h: usize,
        title: &str,
        close_hovered: bool,
    ) {
        const R: usize = 10;

        // 1. Phủ tối nền sau hộp thoại (backdrop dim ~38%).
        self.fill_rect_alpha(0, 0, screen_w, screen_h, crate::theme::BLACK, 96);

        // 2. Bóng đổ mềm 4 lớp dịch xuống dưới (không cần blur).
        for &(pad, dy, alpha) in &[(14, 8, 12u8), (9, 6, 22), (5, 4, 38), (2, 2, 58)] {
            self.fill_round_rect_alpha(
                x.saturating_sub(pad),
                y.saturating_add(dy).saturating_sub(pad / 2),
                w.saturating_add(pad * 2),
                h.saturating_add(pad + pad / 2),
                R.saturating_add(pad / 2),
                crate::theme::BLACK,
                alpha,
            );
        }

        // 3. Thân chính liền mạch (bo góc 10px).
        self.fill_round_rect(x, y, w, h, R, crate::theme::DLG_SURFACE);

        // 4. Khay nút bấm ở đáy (tối hơn thân) + đường kẻ mảnh 1px.
        let footer_y = y + h.saturating_sub(footer_h);
        self.fill_round_rect(x, footer_y, w, footer_h, R, crate::theme::DLG_FOOTER);
        self.fill_rect(x, footer_y, w, R.min(footer_h), crate::theme::DLG_FOOTER);
        self.fill_rect(x + 1, footer_y, w.saturating_sub(2), 1, crate::theme::DLG_DIVIDER);

        // 5. Viền ngoài 1px + đường sáng kính 1px dọc cạnh trên.
        self.stroke_round_rect(x, y, w, h, R, crate::theme::DLG_BORDER);
        self.fill_rect(
            x + R,
            y + 1,
            w.saturating_sub(2 * R),
            1,
            crate::theme::DLG_HIGHLIGHT,
        );

        // 6. Tiêu đề đặt trực tiếp trên thân (không kẻ khung header nặng nề),
        // clip để không đè nút × góc phải.
        let title_w = w.saturating_sub(24).saturating_sub(40).saturating_sub(16);
        self.draw_text_clipped(x + 24, y + 18, title, crate::theme::WHITE, crate::theme::DLG_SURFACE, title_w);

        // 7. Nút đóng × mảnh ở góc trên phải (hover sáng đỏ kiểu Win11).
        let cx = x + w.saturating_sub(40);
        let cy = y + 10;
        if close_hovered {
            self.fill_round_rect(cx, cy, 28, 26, 6, crate::theme::BTN_DANGER);
        }
        let gx = cx + 28usize.saturating_sub(Self::text_width("x")) / 2;
        let gy = cy + 26usize.saturating_sub(crate::text::FONT_HEIGHT) / 2;
        let close_fg = if close_hovered {
            crate::theme::WHITE
        } else {
            crate::theme::DLG_MUTED
        };
        self.draw_text_blend(gx, gy, "x", close_fg);
    }

    /// Flat rounded card with soft drop shadow and hairline border — same look
    /// as `draw_dialog_card` but without the header bar/title (progress
    /// overlays that show only a centered line of text).
    pub fn draw_flat_card(&mut self, x: usize, y: usize, w: usize, h: usize, body_bg: Rgb, stroke: Rgb) {
        self.drop_shadow(x, y, w, h);
        let mut saved = [(0u8, 0u8, 0u8); CORNER_PIXELS];
        self.save_corners(x, y, w, h, &mut saved);
        self.fill_rect(x, y, w, h, body_bg);
        self.round_corners(x, y, w, h, &saved);
        self.stroke_round_rect(x, y, w, h, CORNER_R, stroke);
    }

    /// Anti-aliased 10x10 diagonal cross centered inside a `size x size` button box.
    pub fn draw_close_glyph(&mut self, bx: usize, by: usize, size: usize, fg: Rgb) {
        let cx = (bx + size / 2) as isize;
        let cy = (by + size / 2) as isize;
        for d in -4isize..=4 {
            for (px, py) in [(cx + d, cy + d), (cx + d, cy - d)] {
                if px >= 0 && py >= 0 {
                    self.put_pixel(px as usize, py as usize, fg);
                    self.blend_pixel((px + 1) as usize, py as usize, fg, 110);
                }
            }
        }
    }

    /// Primary accent button (rounded, subtle bottom border, centered text).
    pub fn draw_primary_button(&mut self, x: usize, y: usize, w: usize, h: usize, label: &str) {
        let bg = crate::theme::ACCENT;
        self.fill_round_rect(x, y, w, h, crate::theme::RADIUS_CONTROL, bg);
        self.stroke_round_rect(x, y, w, h, crate::theme::RADIUS_CONTROL, crate::theme::ACCENT_STRONG);
        let txt = crate::i18n::tr(label);
        let tw = Self::text_width(txt);
        let tx = x + w.saturating_sub(tw) / 2;
        let ty = y + h.saturating_sub(crate::text::FONT_HEIGHT) / 2;
        self.draw_text_clipped(tx, ty, txt, crate::theme::WHITE, bg, w.saturating_sub(12));
    }

    pub fn text_width(text: &str) -> usize {
        crate::text::cells(text).count() * crate::text::FONT_WIDTH
    }

    pub fn draw_text_clipped(&mut self, x: usize, y: usize, text: &str, fg: (u8,u8,u8), bg: (u8,u8,u8), width: usize) {
        let cell = crate::text::FONT_WIDTH;
        let end = crate::text::cell_end(text, width / cell);
        self.draw_text(x, y, &text[..end], fg, bg);
    }

    pub fn draw_text(&mut self, x: usize, y: usize, text: &str, fg: (u8, u8, u8), bg: (u8, u8, u8)) {
        if self.direct_phys {
            // Direct Physical Rendering: tô nền theo cell cố định rồi blend glyph động.
            let bpp = self.info.bytes_per_pixel;
            let stride = self.phys_stride;
            let is_rgb = matches!(self.info.pixel_format, PixelFormat::Rgb);
            let cell_count = crate::text::cells(text).count();
            let text_w_logic = cell_count * crate::text::FONT_WIDTH;
            if text_w_logic > 0 {
                // Tô nền bg theo vùng vật lý [map_x(x)..map_x(x+text_w_logic)) × [map_y(y)..map_y(y+FONT_HEIGHT)).
                if let Some((sx, ex, sy, ey)) = self.map_rect(x, y, text_w_logic, crate::text::FONT_HEIGHT) {
                    let (c0, c1, c2) = if is_rgb { (bg.0, bg.1, bg.2) } else { (bg.2, bg.1, bg.0) };
                    for py in sy..ey {
                        let row_start = (py * stride + sx) * bpp;
                        let row_end = (py * stride + ex) * bpp;
                        if row_end > self.active_len { break; }
                        let mut off = row_start;
                        while off + 2 < row_end {
                            self.back_buf[off] = c0;
                            self.back_buf[off + 1] = c1;
                            self.back_buf[off + 2] = c2;
                            if bpp == 4 { self.back_buf[off + 3] = 0xFF; }
                            off += bpp;
                        }
                    }
                }
            }
            // Vẽ từng ký tự theo ô cố định map_x(x + i*FONT_WIDTH).
            let mut cur_x = x;
            for c in crate::text::cells(text) {
                if cur_x >= self.info.width { break; }
                let cell_left = self.map_x(cur_x);
                let cell_top = self.map_y(y);
                crate::text::with_scaled_glyph(c, |g| {
                    let gx = cell_left as i32 + g.offset_x;
                    let gy = cell_top as i32 + g.offset_y;
                    for row in 0..g.height {
                        let py = gy + row as i32;
                        if py as usize >= self.phys_h { continue; }
                        let base_off = (py as usize * stride) * bpp;
                        for col in 0..g.width {
                            let px = gx + col as i32;
                            if px as usize >= self.phys_w { continue; }
                            let intensity = g.bitmap[row * g.width + col];
                            if intensity == 0 { continue; }
                            let byte_offset = base_off + (px as usize) * bpp;
                            if byte_offset + bpp > self.active_len { continue; }
                            let alpha = intensity as u16;
                            let inv = 255 - alpha;
                            let (r, g2, b) = (
                                ((fg.0 as u16 * alpha + bg.0 as u16 * inv) / 255) as u8,
                                ((fg.1 as u16 * alpha + bg.1 as u16 * inv) / 255) as u8,
                                ((fg.2 as u16 * alpha + bg.2 as u16 * inv) / 255) as u8,
                            );
                            if is_rgb {
                                self.back_buf[byte_offset] = r;
                                self.back_buf[byte_offset + 1] = g2;
                                self.back_buf[byte_offset + 2] = b;
                            } else {
                                self.back_buf[byte_offset] = b;
                                self.back_buf[byte_offset + 1] = g2;
                                self.back_buf[byte_offset + 2] = r;
                            }
                        }
                    }
                });
                cur_x += crate::text::FONT_WIDTH;
            }
            return;

        } else {
            let bpp = self.info.bytes_per_pixel;
            let stride = self.info.stride;
            let screen_w = self.info.width;
            let screen_h = self.info.height;
            let is_rgb = matches!(self.info.pixel_format, PixelFormat::Rgb);

            let mut cur_x = x;
            for c in crate::text::cells(text) {
                let glyph = crate::text::glyph_or_fallback(c);
                let char_w = crate::text::FONT_WIDTH;
                if cur_x + char_w > screen_w {
                    break;
                }

                for (row_y, row) in glyph.chunks_exact(char_w).enumerate() {
                    let py = y + row_y;
                    if py >= screen_h {
                        break;
                    }
                    let row_base = py * stride * bpp;

                    for (col_x, &intensity) in row.iter().enumerate() {
                        let px = cur_x + col_x;
                        let byte_offset = row_base + px * bpp;
                        if byte_offset + 3 <= self.active_len {
                            let (r, g, b) = if intensity > 0 {
                                let alpha = intensity as u16;
                                let inv = 255 - alpha;
                                (
                                    ((fg.0 as u16 * alpha + bg.0 as u16 * inv) / 255) as u8,
                                    ((fg.1 as u16 * alpha + bg.1 as u16 * inv) / 255) as u8,
                                    ((fg.2 as u16 * alpha + bg.2 as u16 * inv) / 255) as u8,
                                )
                            } else {
                                bg
                            };

                            if is_rgb {
                                self.back_buf[byte_offset] = r;
                                self.back_buf[byte_offset + 1] = g;
                                self.back_buf[byte_offset + 2] = b;
                            } else {
                                self.back_buf[byte_offset] = b;
                                self.back_buf[byte_offset + 1] = g;
                                self.back_buf[byte_offset + 2] = r;
                            }
                        }
                    }
                }
                cur_x += char_w;
            }
        }
    }

    /// Có cả hai buffer chụp kéo cửa sổ hay không.
    pub fn has_drag_cache(&self) -> bool {
        self.drag_bg_buf.is_some() && self.drag_win_buf.is_some()
    }

    /// Chụp phần đang dùng (`active_len`) của `back_buf` vào `drag_bg_buf`
    /// (toàn bộ nền tĩnh, copy một khối qua `copy_from_slice`).
    pub fn capture_drag_bg(&mut self) {
        let Some(dst) = self.drag_bg_buf.as_mut() else { return; };
        let src = &self.back_buf[..self.active_len];
        if src.len() <= dst.len() {
            dst[..src.len()].copy_from_slice(src);
        }
    }

    /// Chụp vùng `(x, y, w, h)` (tọa độ logic; quy đổi sang vật lý khi
    /// `direct_phys`) vào `drag_win_buf`, lưu liên tiếp theo hàng. Lưu lại
    /// kích thước vật lý `drag_win_phys_w/h`, `drag_win_row_bytes`, `drag_win_bpp`.
    pub fn capture_drag_window(&mut self, x: usize, y: usize, w: usize, h: usize) {
        if w == 0 || h == 0 {
            return;
        }
        let bpp = self.info.bytes_per_pixel;
        let (bx0, bx1, by0, by1): (usize, usize, usize, usize) = if self.direct_phys {
            match self.map_rect(x, y, w, h) {
                Some(r) => r,
                None => return,
            }
        } else {
            let x1 = (x + w).min(self.info.width);
            let y1 = (y + h).min(self.info.height);
            if x >= x1 || y >= y1 {
                return;
            }
            (x, x1, y, y1)
        };
        let pw = bx1 - bx0;
        let ph = by1 - by0;
        if pw == 0 || ph == 0 {
            return;
        }
        let row_bytes = pw * bpp;
        let stride = if self.direct_phys {
            self.phys_stride
        } else {
            self.info.stride
        };
        let Some(dst) = self.drag_win_buf.as_mut() else { return; };
        self.drag_win_phys_w = pw;
        self.drag_win_phys_h = ph;
        self.drag_win_row_bytes = row_bytes;
        self.drag_win_bpp = bpp;
        self.drag_last_phys_pos = Some((bx0, by0));
        for r in 0..ph {
            let row = by0 + r;
            let src_start = (row * stride + bx0) * bpp;
            if src_start >= self.active_len {
                break;
            }
            let n = row_bytes.min(self.active_len - src_start);
            let dst_start = r * row_bytes;
            if dst_start + n > dst.len() {
                break;
            }
            dst[dst_start..dst_start + n]
                .copy_from_slice(&self.back_buf[src_start..src_start + n]);
        }
    }

    /// Phục hồi vùng `(x, y, w, h)` từ `drag_bg_buf` đè lại vào `back_buf`
    /// (clamp biên cẩn thận). `drag_bg_buf` là bản chụp đầy đủ của `back_buf`,
    /// nên cùng một khu buffer dùng cho nguồn và đích.
    pub fn restore_drag_bg_rect(&mut self, x: usize, y: usize, w: usize, h: usize) {
        if w == 0 || h == 0 {
            return;
        }
        let bpp = self.info.bytes_per_pixel;
        // Khi direct_phys: dùng vị trí vật lý đã lưu (drag_last_phys_pos) để tránh
        // sai 1px do map_rect tính lại ở tỷ lệ lẻ; ngược lại tính lại từ (x,y,w,h).
        let (bx0, bx1, by0, by1): (usize, usize, usize, usize) =
            if self.direct_phys {
                if let Some((px0, py0)) = self.drag_last_phys_pos {
                    let px1 = (px0 + self.drag_win_phys_w).min(self.phys_w);
                    let py1 = (py0 + self.drag_win_phys_h).min(self.phys_h);
                    (px0, px1, py0, py1)
                } else {
                    match self.map_rect(x, y, w, h) {
                        Some(r) => r,
                        None => return,
                    }
                }
            } else {
                let x1 = (x + w).min(self.info.width);
                let y1 = (y + h).min(self.info.height);
                if x >= x1 || y >= y1 {
                    return;
                }
                (x, x1, y, y1)
            };
        let row_bytes = (bx1 - bx0) * bpp;
        let stride = if self.direct_phys {
            self.phys_stride
        } else {
            self.info.stride
        };
        let Some(src) = self.drag_bg_buf.as_ref() else { return; };
        for r in 0..(by1 - by0) {
            let row = by0 + r;
            let start = (row * stride + bx0) * bpp;
            if start >= self.active_len {
                break;
            }
            let n = row_bytes.min(self.active_len - start);
            self.back_buf[start..start + n].copy_from_slice(&src[start..start + n]);
        }
    }

    /// Vẽ bitmap cửa sổ đã chụp (`drag_win_buf`) vào `back_buf` tại vị trí mới
    /// `(x, y)` (tọa độ logic, quy đổi vật lý khi `direct_phys`), dùng đúng
    /// `drag_win_phys_w/h` đã chụp và clamp biên màn hình.
    pub fn blit_drag_window(&mut self, x: usize, y: usize) {
        if self.drag_win_phys_w == 0 || self.drag_win_phys_h == 0 {
            return;
        }
        let bpp = self.drag_win_bpp;
        let row_bytes = self.drag_win_row_bytes;
        if bpp == 0 || row_bytes == 0 {
            return;
        }
        let (bx0, by0): (usize, usize) = if self.direct_phys {
            (self.map_x(x), self.map_y(y))
        } else {
            (x, y)
        };
        let Some(src) = self.drag_win_buf.as_ref() else { return; };
        let pw = self.drag_win_phys_w;
        let ph = self.drag_win_phys_h;
        let stride = if self.direct_phys {
            self.phys_stride
        } else {
            self.info.stride
        };
        let max_x = if self.direct_phys { self.phys_w } else { self.info.width };
        let max_y = if self.direct_phys { self.phys_h } else { self.info.height };
        let avail_x = max_x.saturating_sub(bx0);
        let copy_w = pw.min(avail_x);
        if copy_w == 0 || bx0 >= max_x || by0 >= max_y {
            return;
        }
        self.drag_last_phys_pos = Some((bx0, by0));
        let copy_bytes = copy_w * bpp;
        for r in 0..ph {
            let row = by0 + r;
            if row >= max_y {
                break;
            }
            let start = (row * stride + bx0) * bpp;
            if start >= self.active_len {
                break;
            }
            let n = copy_bytes.min(self.active_len - start);
            let src_start = r * row_bytes;
            if src_start + n > src.len() {
                break;
            }
            self.back_buf[start..start + n]
                .copy_from_slice(&src[src_start..src_start + n]);
        }
    }

    // Copy toàn màn hình logic (back_buf) lên VRAM vật lý. Khi độ phân giải logic nhỏ hơn
    // vật lý (máy thật VBE/GOP đổi sang chế độ nhỏ hơn native), phóng to bằng
    // nearest-neighbor fixed-point 16.16 để khung hình luôn đầy màn hình thật thay vì chỉ
    // vẽ một khung nhỏ ở góc trên bên trái.
    pub fn present_full(&mut self) {
        let (lw, lh) = (self.info.width, self.info.height);
        let (pw, ph) = (self.phys_w, self.phys_h);
        // HiDPI 2×: back_buf và vram đều ở độ phân giải vật lý → copy 1:1, không scale ảnh.
        if self.direct_phys {
            self.vram[..self.active_len].copy_from_slice(&self.back_buf[..self.active_len]);
            crate::display::flush_rect(0, 0, pw, ph);
            return;
        }
        if lw == pw && lh == ph {
            // 1:1, cùng layout: copy khối liên tục.
            self.vram[..self.active_len].copy_from_slice(&self.back_buf[..self.active_len]);
            crate::display::flush_rect(0, 0, pw, ph);
            return;
        }
        if pw == 0 || ph == 0 || lw == 0 || lh == 0 {
            return;
        }
        let bpp = self.info.bytes_per_pixel;
        if bpp != 3 && bpp != 4 {
            // Định dạng pixel không hỗ trợ escala: vét chừng copy 1:1.
            let dw = lw.min(pw);
            let dh = lh.min(ph);
            self.present_rect(0, 0, dw, dh);
            return;
        }
        let src_stride = self.info.stride;
        let dst_stride = self.phys_stride;
        let row_bytes = pw * bpp;
        // Tỷ lệ nguyên (ví dụ 1920x1080 -> 3840x2160 là 2x) giữ nearest-neighbor để
        // nét sắc, không nhòe; tỷ lệ không nguyên (ví dụ 2560x1440 -> 3840x2160)
        // dùng nội suy Bilinear fixed-point 16.16 để chữ không bị nét dày nét mỏng.
        let integer_scale = pw % lw == 0 && ph % lh == 0;
        if row_bytes > SCALE_ROW_SIZE {
            // SCALE_ROW quá nhỏ: fallback per-pixel.
            let mut src_y = 0usize;
            for py in 0..ph {
                while (src_y + 1) * ph <= py * lh {
                    src_y += 1;
                }
                let src_row = src_y * src_stride;
                let dst_row = py * dst_stride;
                let mut src_x = 0usize;
                for px in 0..pw {
                    while (src_x + 1) * pw <= px * lw {
                        src_x += 1;
                    }
                    let src_off = (src_row + src_x) * bpp;
                    let dst_off = (dst_row + px) * bpp;
                    if dst_off + 3 > self.vram.len() {
                        break;
                    }
                    self.vram[dst_off] = self.back_buf[src_off];
                    self.vram[dst_off + 1] = self.back_buf[src_off + 1];
                    self.vram[dst_off + 2] = self.back_buf[src_off + 2];
                }
            }
            crate::display::flush_rect(0, 0, pw, ph);
            return;
        }
        let scale_row = unsafe { &mut SCALE_ROW[..row_bytes] };
        let step_x = ((lw as u64) << 16) / (pw as u64);
        let step_y = ((lh as u64) << 16) / (ph as u64);
        let mut acc_y = 0u64;
        let mut last_src_y: Option<usize> = None;
        for py in 0..ph {
            let mut src_y = (acc_y >> 16) as usize;
            if src_y >= lh {
                src_y = lh - 1;
            }
            if !integer_scale || last_src_y != Some(src_y) {
                scale_row_into(
                    &self.back_buf[..], scale_row, src_y, src_stride,
                    0, pw, lw, lh, bpp, 0, step_x, !integer_scale, acc_y,
                );
                last_src_y = Some(src_y);
            }
            let dst_start = py * dst_stride * bpp;
            let dst_end = dst_start + row_bytes;
            if dst_end > self.vram.len() {
                break;
            }
            self.vram[dst_start..dst_end].copy_from_slice(scale_row);
            acc_y += step_y;
        }
        crate::display::flush_rect(0, 0, pw, ph);
    }

    // Copy CHỈ MỘT VÙNG HÌNH CHỮ NHẬT logic (back_buf) lên VRAM vật lý (Dirty-Rect).
    // Khi logic < phys (máy thật VBE/GOP), vùng được phóng to bằng nearest-neighbor số
    // nguyên và `flush_rect` được gọi theo tọa độ vật lý, nên tọa độ chuột/dirty-rect
    // (luôn tính theo logic) vẫn khớp chính xác sau khi đổi mode.
    pub fn present_rect(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let (lw, lh) = (self.info.width, self.info.height);
        let (pw, ph) = (self.phys_w, self.phys_h);
        let max_x = (x + w).min(lw);
        let max_y = (y + h).min(lh);
        if x >= max_x || y >= max_y {
            return;
        }
        // Direct Physical Rendering: back_buf và vram đều ở độ phân giải vật lý → copy 1:1.
        // Mở rộng 2 px mỗi phía (clamp) để không sót mép glyph/bóng quanh dirty-rect.
        if self.direct_phys {
            let bpp = self.info.bytes_per_pixel;
            let sx0 = x.saturating_sub(2);
            let sy0 = y.saturating_sub(2);
            let ex0 = (x + w + 2).min(self.info.width);
            let ey0 = (y + h + 2).min(self.info.height);
            if let Some((sx, ex, sy, ey)) = self.map_rect(sx0, sy0, ex0 - sx0, ey0 - sy0) {
                for py in sy..ey {
                    let src_start = (py * self.phys_stride + sx) * bpp;
                    let src_end = (py * self.phys_stride + ex) * bpp;
                    if src_end > self.back_buf.len() { break; }
                    let dst_start = src_start;
                    let dst_end = dst_start + (src_end - src_start);
                    if dst_end > self.vram.len() { break; }
                    self.vram[dst_start..dst_end]
                        .copy_from_slice(&self.back_buf[src_start..src_end]);
                }
                crate::display::flush_rect(sx, sy, ex - sx, ey - sy);
            }
            return;
}
        if lw == pw && lh == ph {
            // 1:1: tọa độ logic == tọa độ vật lý, copy nguyên khối.
            let bpp = self.info.bytes_per_pixel;
            let stride = self.info.stride;
            let first_start = (y * stride + x) * bpp;
            let last_end = ((max_y - 1) * stride + max_x) * bpp;
            if last_end > self.active_len {
                return;
            }
            if stride == self.info.width && x == 0 && max_x == self.info.width {
                // Vùng phủ trọn vẹn từng dòng và stride trùng width → toàn khối liên tục,
                // copy một lần thay vì lặp từng dòng.
                self.vram[first_start..last_end]
                    .copy_from_slice(&self.back_buf[first_start..last_end]);
            } else {
                for row in y..max_y {
                    let start_byte = (row * stride + x) * bpp;
                    let end_byte = (row * stride + max_x) * bpp;
                    self.vram[start_byte..end_byte]
                        .copy_from_slice(&self.back_buf[start_byte..end_byte]);
                }
            }
            crate::display::flush_rect(x, y, max_x - x, max_y - y);
            return;
        }
        let sx = pw / lw.max(1);
        let sy = ph / lh.max(1);
        if sx == 0 || sy == 0 {
            // Logic lớn hơn màn hình vật lý: vét chừng, copy 1:1 vào vùng giao top-left.
            let mx = max_x.min(pw);
            let my = max_y.min(ph);
            let dx0 = x.min(pw);
            let dy0 = y.min(ph);
            if dx0 >= mx || dy0 >= my {
                return;
            }
            let bpp = self.info.bytes_per_pixel;
            let src_stride = self.info.stride;
            let dst_stride = self.phys_stride;
            for row in dy0..my {
                let src_start = (row * src_stride + dx0) * bpp;
                let src_end = (row * src_stride + mx) * bpp;
                if src_end > self.active_len {
                    return;
                }
                let dst_start = (row * dst_stride + dx0) * bpp;
                let dst_end = dst_start + (src_end - src_start);
                if dst_end > self.vram.len() {
                    return;
                }
                self.vram[dst_start..dst_end]
                    .copy_from_slice(&self.back_buf[src_start..src_end]);
            }
            crate::display::flush_rect(dx0, dy0, mx - dx0, my - dy0);
            return;
        }
        // Nearest-neighbor dạng fixed-point 16.16: mỗi pixel vật lý trong vùng được tô từ
        // pixel logic tương ứng (px*lw/pw, py*lh/ph). Vùng vật lý là ảnh của vùng dirty logic,
        // nên mỗi pixel logic bị đổi đều được hiện và không có pixel vật lý nào bị bỏ trống
        // hay tô hai lần. Scale từng dòng vào SCALE_ROW rồi copy một lần cho cả dòng.
        let bpp = self.info.bytes_per_pixel;
        if bpp != 3 && bpp != 4 {
            // Định dạng pixel không hỗ trợ escala: vét chừng copy 1:1 vào vùng giao.
            let mx = max_x.min(pw);
            let my = max_y.min(ph);
            let dx0 = x.min(pw);
            let dy0 = y.min(ph);
            if dx0 >= mx || dy0 >= my {
                return;
            }
            let src_stride = self.info.stride;
            let dst_stride = self.phys_stride;
            for row in dy0..my {
                let src_start = (row * src_stride + dx0) * bpp;
                let src_end = (row * src_stride + mx) * bpp;
                if src_end > self.active_len {
                    return;
                }
                let dst_start = (row * dst_stride + dx0) * bpp;
                let dst_end = dst_start + (src_end - src_start);
                if dst_end > self.vram.len() {
                    return;
                }
                self.vram[dst_start..dst_end]
                    .copy_from_slice(&self.back_buf[src_start..src_end]);
            }
            crate::display::flush_rect(dx0, dy0, mx - dx0, my - dy0);
            return;
        }
        let src_stride = self.info.stride;
        let dst_stride = self.phys_stride;
        let step_x = ((lw as u64) << 16) / (pw as u64);
        let step_y = ((lh as u64) << 16) / (ph as u64);
        // Tỷ lệ nguyên giữ nearest-neighbor; tỷ lệ không nguyên dùng Bilinear.
        let integer_scale = pw % lw == 0 && ph % lh == 0;
        // Ranh giới vật lý của vùng dirty logic. Làm tròn xuống trái/trên để không
        // bỏ sót cột/dòng đầu; làm tròn lên phải/dưới (và mở rộng 1 px khi Bilinear
        // để lọc mút 2x2 không sót vệt), clamp vào pw/ph.
        let mut px0 = (x * pw) / lw;
        let px1 = ((max_x * pw) + lw - 1) / lw;
        let mut py0 = (y * ph) / lh;
        let py1 = ((max_y * ph) + lh - 1) / lh;
        let mut px1 = px1.min(pw);
        let mut py1 = py1.min(ph);
        if !integer_scale {
            // Mở rộng 1 px trên cả 4 biên để lọc mút 2x2 không sót vệt quanh
            // con trỏ chuột / dirty-rect, clamp vào pw/ph.
            if px1 < pw {
                px1 += 1;
            }
            if py1 < ph {
                py1 += 1;
            }
            px0 = px0.saturating_sub(1);
            py0 = py0.saturating_sub(1);
        }
        if px0 >= px1 || py0 >= py1 {
            return;
        }
        // Tính row_bytes SAU khi đã mở rộng cả 4 biên.
        let row_bytes = (px1 - px0) * bpp;
        if row_bytes > SCALE_ROW_SIZE {
            // SCALE_ROW quá nhỏ: fallback copy 1:1 vào vùng giao.
            let mx = max_x.min(pw);
            let my = max_y.min(ph);
            let dx0 = x.min(pw);
            let dy0 = y.min(ph);
            if dx0 >= mx || dy0 >= my {
                return;
            }
            for row in dy0..my {
                let src_start = (row * src_stride + dx0) * bpp;
                let src_end = (row * src_stride + mx) * bpp;
                if src_end > self.active_len {
                    return;
                }
                let dst_start = (row * dst_stride + dx0) * bpp;
                let dst_end = dst_start + (src_end - src_start);
                if dst_end > self.vram.len() {
                    return;
                }
                self.vram[dst_start..dst_end]
                    .copy_from_slice(&self.back_buf[src_start..src_end]);
            }
            crate::display::flush_rect(dx0, dy0, mx - dx0, my - dy0);
            return;
        }
        let scale_row = unsafe { &mut SCALE_ROW[..row_bytes] };
        // Bắt đầu acc_y tại py0 để không phải lặp từ 0.
        let mut acc_y = (py0 as u64) * step_y;
        let mut last_src_y: Option<usize> = None;
        for py in py0..py1 {
            let mut src_y = (acc_y >> 16) as usize;
            if src_y >= lh {
                src_y = lh - 1;
            }
            if !integer_scale || last_src_y != Some(src_y) {
                let acc_x_start = (px0 as u64) * step_x;
                scale_row_into(
                    &self.back_buf[..], scale_row, src_y, src_stride,
                    px0, px1, lw, lh, bpp, acc_x_start, step_x, !integer_scale, acc_y,
                );
                last_src_y = Some(src_y);
            }
            let dst_start = (py * dst_stride + px0) * bpp;
            let dst_end = dst_start + row_bytes;
            if dst_end > self.vram.len() {
                break;
            }
            self.vram[dst_start..dst_end].copy_from_slice(&scale_row[..row_bytes]);
            acc_y += step_y;
        }
        crate::display::flush_rect(px0, py0, px1 - px0, py1 - py0);
    }
}
