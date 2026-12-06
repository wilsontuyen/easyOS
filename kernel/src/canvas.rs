use bootloader_api::info::{FrameBufferInfo, PixelFormat};
use noto_sans_mono_bitmap::{get_raster, get_raster_width, FontWeight, RasterHeight};

pub const MAX_BUFFER_SIZE: usize = 1920 * 1080 * 4;
pub static mut BACK_BUFFER: [u8; MAX_BUFFER_SIZE] = [0; MAX_BUFFER_SIZE];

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

pub struct GuiCanvas {
    pub vram: &'static mut [u8],
    pub back_buf: &'static mut [u8],
    pub info: FrameBufferInfo,
    pub active_len: usize,
    pub saved_under: [[(u8, u8, u8); CURSOR_W]; CURSOR_H],
    pub saved_pos: Option<(usize, usize)>,
}

impl GuiCanvas {
    pub fn new(vram: &'static mut [u8], back_buf: &'static mut [u8], info: FrameBufferInfo) -> Self {
        let active_len = vram.len().min(back_buf.len()).min(info.byte_len);
        Self {
            vram,
            back_buf,
            info,
            active_len,
            saved_under: [[(0, 0, 0); CURSOR_W]; CURSOR_H],
            saved_pos: None,
        }
    }

    #[inline(always)]
    pub fn put_pixel(&mut self, x: usize, y: usize, color: (u8, u8, u8)) {
        if x >= self.info.width || y >= self.info.height {
            return;
        }
        let byte_offset = (y * self.info.stride + x) * self.info.bytes_per_pixel;
        let (r, g, b) = color;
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

    pub fn restore_cursor_bg(&mut self) -> Option<(usize, usize)> {
        if let Some((old_x, old_y)) = self.saved_pos.take() {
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
        let stride = self.info.stride;
        let (c0, c1, c2) = match self.info.pixel_format {
            PixelFormat::Rgb => (color.0, color.1, color.2),
            _ => (color.2, color.1, color.0),
        };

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

    pub fn draw_border(&mut self, x: usize, y: usize, w: usize, h: usize, color: (u8, u8, u8)) {
        self.fill_rect(x, y, w, 2, color);
        self.fill_rect(x, y + h.saturating_sub(2), w, 2, color);
        self.fill_rect(x, y, 2, h, color);
        self.fill_rect(x + w.saturating_sub(2), y, 2, h, color);
    }

    pub fn text_width(text: &str) -> usize {
        text.chars().count() * get_raster_width(FontWeight::Regular, RasterHeight::Size16)
    }

    pub fn draw_text_clipped(&mut self, x: usize, y: usize, text: &str, fg: (u8,u8,u8), bg: (u8,u8,u8), width: usize) {
        let cell = get_raster_width(FontWeight::Regular, RasterHeight::Size16);
        let end = text.char_indices().nth(width / cell).map_or(text.len(), |(i, _)| i);
        self.draw_text(x, y, &text[..end], fg, bg);
    }

    pub fn draw_text(&mut self, x: usize, y: usize, text: &str, fg: (u8, u8, u8), bg: (u8, u8, u8)) {
        let bpp = self.info.bytes_per_pixel;
        let stride = self.info.stride;
        let screen_w = self.info.width;
        let screen_h = self.info.height;
        let is_rgb = matches!(self.info.pixel_format, PixelFormat::Rgb);

        let mut cur_x = x;
        for c in text.chars() {
            // Latin Extended Additional is absent from the bitmap crate. Compose
            // Vietnamese menu glyphs from its Latin-1 letters, in the same 7x16 cell.
            let base = match c {
                'Ệ' => 'Ê',
                'Ố' => 'Ô',
                'ệ' => 'ê',
                'ố' => 'ô',
                _ => c,
            };
            let raster = get_raster(base, FontWeight::Regular, RasterHeight::Size16)
                .or_else(|| get_raster('?', FontWeight::Regular, RasterHeight::Size16))
                .unwrap();

            let char_w = raster.width();
            if cur_x + char_w > screen_w {
                break;
            }

            for (row_y, row) in raster.raster().iter().enumerate() {
                let py = y + row_y;
                if py >= screen_h {
                    break;
                }
                let row_base = py * stride * bpp;

                for (col_x, &intensity) in row.iter().enumerate() {
                    let mark = match (c, row_y, col_x) {
                        // Dot below the baseline of E-circumflex.
                        ('Ệ' | 'ệ', 13, 3) => 220,
                        ('Ệ' | 'ệ', 14, 3) => 160,
                        // Acute to the upper right of O-circumflex.
                        ('Ố', 0, 5) => 160,
                        ('Ố', 0, 6) => 80,
                        ('Ố', 1, 5) => 190,
                        ('Ố', 2, 4) => 100,
                        ('ố', 0, 5) => 160,
                        ('ố', 0, 6) => 80,
                        ('ố', 1, 4) => 190,
                        _ => 0,
                    };
                    let intensity = intensity.max(mark);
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

    // Copy toàn màn hình (chỉ dùng khi khởi động)
    pub fn present_full(&mut self) {
        self.vram[..self.active_len].copy_from_slice(&self.back_buf[..self.active_len]);
    }

    // Copy CHỈ MỘT VÙNG HÌNH CHỮ NHẬT từ RAM lên VRAM (Dirty-Rect)
    pub fn present_rect(&mut self, x: usize, y: usize, w: usize, h: usize) {
        let max_x = (x + w).min(self.info.width);
        let max_y = (y + h).min(self.info.height);
        if x >= max_x || y >= max_y {
            return;
        }
        let bpp = self.info.bytes_per_pixel;
        let stride = self.info.stride;

        for row in y..max_y {
            let start_byte = (row * stride + x) * bpp;
            let end_byte = (row * stride + max_x) * bpp;
            if end_byte <= self.active_len {
                self.vram[start_byte..end_byte]
                    .copy_from_slice(&self.back_buf[start_byte..end_byte]);
            }
        }
    }
}
