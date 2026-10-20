use bootloader_api::info::{FrameBufferInfo, PixelFormat};
use core::{fmt, ptr};
use noto_sans_mono_bitmap::{
    get_raster, get_raster_width, FontWeight, RasterHeight, RasterizedChar,
};
use spin::Mutex;

const LINE_SPACING: usize = 2;
const LETTER_SPACING: usize = 0;
const BORDER_PADDING: usize = 16;
const CHAR_RASTER_HEIGHT: RasterHeight = RasterHeight::Size16;
const CHAR_RASTER_WIDTH: usize = get_raster_width(FontWeight::Regular, CHAR_RASTER_HEIGHT);
const BACKUP_CHAR: char = '?';

pub static WRITER: Mutex<Option<FrameBufferWriter>> = Mutex::new(None);

pub struct FrameBufferWriter {
    framebuffer: &'static mut [u8],
    info: FrameBufferInfo,
    x_pos: usize,
    y_pos: usize,
    fg_color: (u8, u8, u8), // (R, G, B)
    bg_color: (u8, u8, u8), // (R, G, B)
}

impl FrameBufferWriter {
    pub fn new(framebuffer: &'static mut [u8], info: FrameBufferInfo) -> Self {
        let mut writer = Self {
            framebuffer,
            info,
            x_pos: BORDER_PADDING,
            y_pos: BORDER_PADDING,
            fg_color: (0x00, 0xFF, 0xCC), // Chữ màu xanh Cyan sáng
            bg_color: (0x10, 0x18, 0x20), // Nền xanh đen đậm
        };
        writer.clear();
        writer
    }

    pub fn set_color(&mut self, fg: (u8, u8, u8), bg: (u8, u8, u8)) {
        self.fg_color = fg;
        self.bg_color = bg;
    }

    pub fn clear(&mut self) {
        self.x_pos = BORDER_PADDING;
        self.y_pos = BORDER_PADDING;
        let (r, g, b) = self.bg_color;
        for y in 0..self.info.height {
            for x in 0..self.info.width {
                self.write_pixel(x, y, r, g, b);
            }
        }
    }

    fn newline(&mut self) {
        self.y_pos += CHAR_RASTER_HEIGHT.val() + LINE_SPACING;
        self.carriage_return();
        if self.y_pos + CHAR_RASTER_HEIGHT.val() >= self.info.height {
            self.clear();
        }
    }

    fn carriage_return(&mut self) {
        self.x_pos = BORDER_PADDING;
    }

    fn write_char(&mut self, c: char) {
        match c {
            '\n' => self.newline(),
            '\r' => self.carriage_return(),
            c => {
                let new_xpos = self.x_pos + CHAR_RASTER_WIDTH;
                if new_xpos >= self.info.width - BORDER_PADDING {
                    self.newline();
                }
                let rendered = get_raster(c, FontWeight::Regular, CHAR_RASTER_HEIGHT)
                    .unwrap_or_else(|| {
                        get_raster(BACKUP_CHAR, FontWeight::Regular, CHAR_RASTER_HEIGHT).unwrap()
                    });
                self.write_rendered_char(rendered);
            }
        }
    }

    fn write_rendered_char(&mut self, rendered_char: RasterizedChar) {
        for (y, row) in rendered_char.raster().iter().enumerate() {
            for (x, &intensity) in row.iter().enumerate() {
                if intensity > 0 {
                    // Pha trộn độ mịn (Anti-aliasing) của font chữ với màu nền
                    let alpha = intensity as u16;
                    let inv_alpha = 255 - alpha;
                    let r = ((self.fg_color.0 as u16 * alpha + self.bg_color.0 as u16 * inv_alpha) / 255) as u8;
                    let g = ((self.fg_color.1 as u16 * alpha + self.bg_color.1 as u16 * inv_alpha) / 255) as u8;
                    let b = ((self.fg_color.2 as u16 * alpha + self.bg_color.2 as u16 * inv_alpha) / 255) as u8;
                    self.write_pixel(self.x_pos + x, self.y_pos + y, r, g, b);
                } else {
                    self.write_pixel(
                        self.x_pos + x,
                        self.y_pos + y,
                        self.bg_color.0,
                        self.bg_color.1,
                        self.bg_color.2,
                    );
                }
            }
        }
        self.x_pos += rendered_char.width() + LETTER_SPACING;
    }

    fn write_pixel(&mut self, x: usize, y: usize, r: u8, g: u8, b: u8) {
        let pixel_offset = y * self.info.stride + x;
        let color = match self.info.pixel_format {
            PixelFormat::Rgb => [r, g, b, 0],
            PixelFormat::Bgr => [b, g, r, 0],
            PixelFormat::U8 => [if r > 128 || g > 128 || b > 128 { 0xff } else { 0 }, 0, 0, 0],
            _ => [b, g, r, 0],
        };
        let bytes_per_pixel = self.info.bytes_per_pixel;
        let byte_offset = pixel_offset * bytes_per_pixel;
        if byte_offset + bytes_per_pixel <= self.framebuffer.len() {
            self.framebuffer[byte_offset..(byte_offset + bytes_per_pixel)]
                .copy_from_slice(&color[..bytes_per_pixel]);
            unsafe {
                ptr::read_volatile(&self.framebuffer[byte_offset]);
            }
        }
    }
}

unsafe impl Send for FrameBufferWriter {}
unsafe impl Sync for FrameBufferWriter {}

impl fmt::Write for FrameBufferWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for c in s.chars() {
            self.write_char(c);
        }
        Ok(())
    }
}

pub fn init(framebuffer: &'static mut [u8], info: FrameBufferInfo) {
    let writer = FrameBufferWriter::new(framebuffer, info);
    *WRITER.lock() = Some(writer);
}

#[doc(hidden)]
pub fn _print(args: fmt::Arguments) {
    use fmt::Write;
    x86_64::instructions::interrupts::without_interrupts(|| {
        if let Some(writer) = WRITER.lock().as_mut() {
            writer.write_fmt(args).unwrap();
        }
    });
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => ($crate::framebuffer::_print(format_args!($($arg)*)));
}

#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}