//! Bochs DISPI modes (QEMU standard VGA / VirtualBox VBoxVGA) and VMware SVGA II (`0x15AD:0x0405`).
//! Extends the bootloader's supervisor framebuffer mapping inside the VGA BAR and flushes
//! dirty rectangles through the VMware SVGA II command FIFO (`SVGA_CMD_UPDATE`).
use crate::block::{BlockDevice, Sector};
use crate::canvas::GuiCanvas;
use crate::install_disk::{crc32, FatLayout};
use crate::partitions::Partition;
use crate::text::{cells, font_glyph, FONT_HEIGHT, FONT_WIDTH};
use crate::theme::{blend, WHITE};
use bootloader_api::info::{FrameBufferInfo, PixelFormat};
use core::ptr::{read_volatile, write_volatile};
use core::sync::atomic::{fence, AtomicBool, AtomicU8, AtomicU16, AtomicU32, AtomicUsize, Ordering};
use spin::Mutex;
use x86_64::instructions::port::Port;
use x86_64::structures::paging::{Mapper, Page, PageTableFlags, PhysFrame, Size4KiB, Translate};
use x86_64::{PhysAddr, VirtAddr};

struct BootSplashFb {
    ptr: u64,
    byte_len: usize,
    info: FrameBufferInfo,
}

static BOOT_SPLASH_FB: Mutex<Option<BootSplashFb>> = Mutex::new(None);
static BOOT_LOADING_STEP: AtomicUsize = AtomicUsize::new(0);
static BOOT_LOADING_TICKS: AtomicUsize = AtomicUsize::new(0);

/// Logo boot: khung vuông tối đa 482 × 482 px (vòng tròn bán kính 240 + hoa mai) pre-render
/// một lần vào RAM đệm (.bss). KHÔNG được đặt trên stack — run_gui chạy trên stack syscall
/// 16 KiB, hai mảng lớn tự động sẽ tràn stack nếu đặt trên stack.
const MAX_LOGO_SIZE: usize = 482;
/// Kích thước thực tế đang dùng (cập nhật trong build_logo_cache), <= MAX_LOGO_SIZE.
static mut LOGO_CUR_SIZE: usize = 0;

/// Màu nền màn hình khởi động (boot logo): đen tuyền.
const BOOT_BG: (u8, u8, u8) = (0, 0, 0);

/// Lớp 1: nền BOOT_BG + vòng tròn gradient (RGB), kích thước tối đa MAX_LOGO_SIZE.
static mut HALO_CACHE: [u8; MAX_LOGO_SIZE * MAX_LOGO_SIZE * 3] = [0; MAX_LOGO_SIZE * MAX_LOGO_SIZE * 3];
/// Lớp 2: hoa mai pre-render thô (RGBA), không blend với nền.
static mut FLOWER_CACHE: [u8; MAX_LOGO_SIZE * MAX_LOGO_SIZE * 4] = [0; MAX_LOGO_SIZE * MAX_LOGO_SIZE * 4];
/// Row buffer tĩnh dùng để blit logo (tối đa MAX_LOGO_SIZE × 4 bpp ≈ 1,9 KiB).
/// KHÔNG đặt trên stack syscall 16 KiB.
static mut LOGO_ROW_BUF: [u8; MAX_LOGO_SIZE * 4] = [0; MAX_LOGO_SIZE * 4];

/// Công thức bố cục boot logo theo chiều cao màn hình, đồng bộ giữa UEFI GOP và kernel.
/// Logo luôn chiếm ~20–22% chiều cao; không bị giật cỡ khi chuyển từ UEFI sang kernel.
#[derive(Clone, Copy)]
struct BootLayout {
    flower_scale: usize,
    text_scale: usize,
    circle_radius: usize,
    logo_size: usize,
    logo_center: usize,
    circle_y: usize,
    text_y: usize,
    dot_spacing: isize,
}

impl BootLayout {
    fn for_height(height: usize) -> Self {
        let (flower_scale, text_scale) = if height >= 2000 {
            // 4K / 2160p
            (12, 4)
        } else if height >= 1300 {
            // 1440p
            (8, 3)
        } else if height >= 950 {
            // 1080p
            (6, 2)
        } else {
            // <= 900p
            (4, 1)
        };
        let s = flower_scale;
        let circle_radius = 20 * s;
        let logo_size = circle_radius * 2 + 2;
        let logo_center = circle_radius + 1;
        let circle_y = (height / 2).saturating_sub(30 * s / 4);
        let text_y = circle_y + circle_radius + (30 * s / 4);
        Self {
            flower_scale,
            text_scale,
            circle_radius,
            logo_size,
            logo_center,
            circle_y,
            text_y,
            dot_spacing: (24 * s / 4) as isize,
        }
    }

    /// Vị trí dọc của 3 chấm loading (dựa trên FONT_HEIGHT của kernel; UEFI dùng 14).
    fn dots_y(&self, font_height: usize) -> usize {
        self.text_y + (font_height * self.text_scale) + (24 * self.flower_scale / 4)
    }
}
static mut LOGO_READY: bool = false;
static mut LOGO_X0: usize = 0;
static mut LOGO_Y0: usize = 0;

/// Pha của hiệu ứng hô hấp logo (0..64), cập nhật từ timer IRQ.
static BOOT_LOGO_PHASE: AtomicUsize = AtomicUsize::new(0);
/// Alpha gần nhất của logo (dùng khi fade-out trong stop_boot_loading).
static BOOT_LOGO_ALPHA: AtomicU8 = AtomicU8::new(0);
/// Cho phép IRQ cập nhật animation logo; tắt trong stop_boot_loading.
static LOGO_ANIM_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Kích thước row buffer tĩnh dùng để tô nền boot splash (3840 × 4 = 15 KiB).
const SPLASH_BG_ROW_SIZE: usize = 3840 * 4;

/// Row buffer tĩnh dùng để tô nền boot splash. KHÔNG đặt trên stack.
static mut SPLASH_BG_ROW: [u8; SPLASH_BG_ROW_SIZE] = [0; SPLASH_BG_ROW_SIZE];

/// Row buffer tĩnh dùng để vẽ chữ boot (tối đa 512 px × 4 bpp = 2 KiB). KHÔNG đặt trên stack.
const TEXT_ROW_BUF_SIZE: usize = 512 * 4;

/// Row buffer tĩnh dùng để vẽ chữ boot. KHÔNG đặt trên stack.
static mut TEXT_ROW_BUF: [u8; TEXT_ROW_BUF_SIZE] = [0; TEXT_ROW_BUF_SIZE];

/// Vẽ logo Easy OS khi boot - hiển thị ngay sau khi framebuffer sẵn sàng.
/// Trả về true nếu vẽ thành công.
pub fn draw_boot_logo(fb: &mut bootloader_api::info::FrameBuffer) -> bool {
    let info = fb.info();
    let width = info.width;
    let height = info.height;
    let stride = info.stride;
    let bpp = info.bytes_per_pixel;
    let pixel_format = info.pixel_format;
    let buffer = fb.buffer_mut();
    let byte_len = buffer.len();

    let layout = BootLayout::for_height(height);

    // Màu sắc cho logo
    let bg_color: (u8, u8, u8) = BOOT_BG; // Nền đen tuyền
    let text_color: (u8, u8, u8) = WHITE; // Trắng

    // Tính toán vị trí giữa màn hình
    let center_x = width / 2;
    let circle_x = center_x;

    // 1. Fill nền toàn màn hình màu BOOT_BG bằng row buffer tĩnh (không vét từng pixel,
    //    tránh vệt quét từ trên xuống dưới khi màn hình lớn).
    let row_bytes = width * bpp;
    let is_rgb = matches!(pixel_format, PixelFormat::Rgb);
    if row_bytes <= SPLASH_BG_ROW_SIZE {
        unsafe {
            // Điền row buffer một lần với màu BOOT_BG, đảo kênh B/R nếu chế độ BGR.
            for i in (0..row_bytes).step_by(bpp) {
                if is_rgb {
                    SPLASH_BG_ROW[i] = BOOT_BG.0;
                    SPLASH_BG_ROW[i + 1] = BOOT_BG.1;
                    SPLASH_BG_ROW[i + 2] = BOOT_BG.2;
                } else {
                    SPLASH_BG_ROW[i] = BOOT_BG.2;
                    SPLASH_BG_ROW[i + 1] = BOOT_BG.1;
                    SPLASH_BG_ROW[i + 2] = BOOT_BG.0;
                }
                if bpp == 4 {
                    SPLASH_BG_ROW[i + 3] = 255;
                }
            }
            // Copy từng dòng ra framebuffer.
            for y in 0..height {
                let dst_start = y * stride * bpp;
                let dst_end = dst_start + row_bytes;
                if dst_end > byte_len {
                    break;
                }
                buffer[dst_start..dst_end].copy_from_slice(&SPLASH_BG_ROW[..row_bytes]);
            }
        }
    } else {
        // Fallback: vét từng pixel nếu độ phân giải vượt quá bộ đệm.
        for y in 0..height {
            for x in 0..width {
                put_pixel_direct(buffer, width, height, stride, bpp, byte_len, pixel_format, x, y, bg_color);
            }
        }
    }
    crate::display::flush_rect(0, 0, width, height);

    // 2. (Bỏ qua) Vòng tròn gradient + hoa mai được pre-render vào LOGO_CACHE một lần
    //    qua build_logo_cache() / build_flower_cache() bên dưới và hiện lên màn hình
    //    dần qua fade-in (không vẽ trực tiếp ở đây để tránh vẽ hai lần khi fade-in chạy).

    // 4. Vẽ text "Easy OS" dưới hình tròn bằng font TTF (anti-aliased, sắc nét mọi độ phân giải).
    //    Fallback sang draw_text_on_buffer (nearest-neighbor block) nếu TTF không raster được.
    let text = "Easy OS";
    let text_y = layout.text_y;
    let text_drawn = crate::text::rasterize_ttf_text(text, (FONT_HEIGHT * layout.text_scale) as f32)
        .map(|(text_w, glyphs)| {
            let text_x = center_x.saturating_sub(text_w / 2);
            (text_x, text_w, glyphs)
        });

    if let Some((text_x, text_w, glyphs)) = text_drawn {
        let text_row_bytes = text_w * bpp;
        if text_row_bytes <= TEXT_ROW_BUF_SIZE {
            // Tính chiều cao vùng chữ: mọi offset_y đã chuẩn hóa >= 0 từ đỉnh dòng.
            let text_h = glyphs
                .iter()
                .map(|g| (g.offset_y.max(0) as usize).saturating_add(g.height))
                .max()
                .unwrap_or(0);
            unsafe {
                let text_row_buf = &mut TEXT_ROW_BUF[..text_row_bytes];
                for dy in 0..text_h {
                    let py = text_y.saturating_add(dy);
                    if py >= height {
                        break;
                    }
                    // Điền row buffer bằng BOOT_BG.
                    let mut d = 0;
                    for _ in 0..text_w {
                        if is_rgb {
                            text_row_buf[d] = BOOT_BG.0;
                            text_row_buf[d + 1] = BOOT_BG.1;
                            text_row_buf[d + 2] = BOOT_BG.2;
                            if bpp == 4 {
                                text_row_buf[d + 3] = 255;
                            }
                        } else {
                            text_row_buf[d] = BOOT_BG.2;
                            text_row_buf[d + 1] = BOOT_BG.1;
                            text_row_buf[d + 2] = BOOT_BG.0;
                            if bpp == 4 {
                                text_row_buf[d + 3] = 255;
                            }
                        }
                        d += bpp;
                    }
                    // Vẽ các glyph vào row buffer (trộn alpha với BOOT_BG).
                    let mut cursor = 0i32;
                    for g in &glyphs {
                        let gx = cursor + g.offset_x;
                        let gy = g.offset_y;
                        let g_top = gy.max(0) as usize;
                        if dy >= g_top && dy < g_top.saturating_add(g.height) {
                            let dyr = dy - g_top;
                            let row_start = dyr * g.width;
                            let dx_end = g.width.min(text_w.saturating_sub(gx.max(0) as usize));
                            let gx_start = gx.max(0) as usize;
                            for dx in 0..dx_end {
                                let alpha = g.bitmap[row_start + dx];
                                if alpha > 0 {
                                    let px_ = gx_start + dx;
                                    let off = px_ * bpp;
                                    let inv = 255u32 - alpha as u32;
                                    let (cr, cg, cb) = text_color;
                                    let (br, bg, bb) = BOOT_BG;
                                    let r = ((cr as u32 * alpha as u32 + br as u32 * inv) / 255) as u8;
                                    let g_ = ((cg as u32 * alpha as u32 + bg as u32 * inv) / 255) as u8;
                                    let b = ((cb as u32 * alpha as u32 + bb as u32 * inv) / 255) as u8;
                                    if is_rgb {
                                        text_row_buf[off] = r;
                                        text_row_buf[off + 1] = g_;
                                        text_row_buf[off + 2] = b;
                                        if bpp == 4 {
                                            text_row_buf[off + 3] = 255;
                                        }
                                    } else {
                                        text_row_buf[off] = b;
                                        text_row_buf[off + 1] = g_;
                                        text_row_buf[off + 2] = r;
                                        if bpp == 4 {
                                            text_row_buf[off + 3] = 255;
                                        }
                                    }
                                }
                            }
                        }
                        cursor += g.advance;
                    }
                    // Copy hàng đã trộn ra VRAM.
                    let dst_start = (py * stride + text_x) * bpp;
                    let dst_end = dst_start + text_row_bytes;
                    if dst_end > byte_len {
                        break;
                    }
                    buffer[dst_start..dst_end].copy_from_slice(&text_row_buf[..text_row_bytes]);
                }
                crate::display::flush_rect(text_x, text_y, text_w, text_h);
            }
        } else {
            // Vùng chữ quá rộng cho TEXT_ROW_BUF: fallback nearest-neighbor block.
            draw_text_on_buffer(
                buffer, width, height, stride, bpp, byte_len, pixel_format,
                text_x, text_y, text, text_color, BOOT_BG, layout.text_scale,
            );
        }
    } else {
        // TTF không available: fallback nearest-neighbor block.
        let text_w = text.len() * FONT_WIDTH * layout.text_scale;
        let text_x = center_x.saturating_sub(text_w / 2);
        draw_text_on_buffer(
            buffer, width, height, stride, bpp, byte_len, pixel_format,
            text_x, text_y, text, text_color, BOOT_BG, layout.text_scale,
        );
    }

    // 5. Vẽ loading indicator (3 chấm tròn lớn hơn + hiệu ứng chuyển động)
    BOOT_LOADING_STEP.store(0, Ordering::Release);
    BOOT_LOADING_TICKS.store(0, Ordering::Release);
    let dots_y = layout.dots_y(FONT_HEIGHT);
    draw_loading_dots(
        buffer,
        width,
        height,
        stride,
        bpp,
        byte_len,
        pixel_format,
        center_x,
        dots_y,
        0,
        layout.flower_scale,
    );
    let scale_f = layout.flower_scale as f32 / 4.0;
    let max_radius = (6.0 * scale_f) as usize;
    let bounce_offset = (4.0 * scale_f) as usize;
    let flush_w = (layout.dot_spacing as usize + max_radius + 4) * 2 + 8;
    let flush_h = (max_radius + bounce_offset + 4) * 2 + 8;
    flush_rect(
        center_x.saturating_sub(flush_w / 2),
        dots_y.saturating_sub(flush_h / 2),
        flush_w,
        flush_h,
    );

    // Pre-render hai lớp riêng: vòng sáng vào HALO_CACHE, hoa mai vào FLOWER_CACHE.
    build_logo_cache(circle_x, layout.circle_y, layout);
    build_flower_cache(layout);

    // Khởi tạo thở phập phồng ở mức đỉnh (phase = 32, alpha = 255) để quầng hồng hiện
    // rõ liền mạch với UEFI, rồi bắt đầu nhịp thở (không bị chớp tắt đen khi chuyển cảnh).
    BOOT_LOGO_PHASE.store(32, Ordering::Relaxed);
    BOOT_LOGO_ALPHA.store(255, Ordering::Relaxed);
    LOGO_ANIM_ACTIVE.store(true, Ordering::Relaxed);

    // Gán BOOT_SPLASH_FB rồi blit ngay khung đầu tiên với halo_alpha = 255 (quầng hồng
    // sáng rõ, khớp với quầng đã vẽ ở UEFI).
    {
        let mut guard = BOOT_SPLASH_FB.lock();
        *guard = Some(BootSplashFb {
            ptr: buffer.as_mut_ptr() as u64,
            byte_len,
            info,
        });
        if let Some(splash) = guard.as_ref() {
            blit_boot_logo_inner(splash, 255, true);
        }
    }

    true
}

/// Cập nhật trạng thái chuyển động của 3 chấm loading qua `&mut FrameBuffer`.
pub fn update_boot_loading(fb: &mut bootloader_api::info::FrameBuffer) {
    let info = fb.info();
    let buffer = fb.buffer_mut();
    *BOOT_SPLASH_FB.lock() = Some(BootSplashFb {
        ptr: buffer.as_mut_ptr() as u64,
        byte_len: buffer.len(),
        info,
    });
    advance_boot_loading_step();
}

/// Dừng cập nhật boot splash (gọi trước khi khởi chạy Desktop GUI).
/// Tắt animation logo từ IRQ, rồi giảm dần halo_alpha từ giá trị hiện tại về 0
/// (bông mai vẫn giữ nguyên till Desktop vẽ đè lên) rồi mới gán BOOT_SPLASH_FB = None.
pub fn stop_boot_loading() {
    LOGO_ANIM_ACTIVE.store(false, Ordering::Relaxed);
    let logo_ready = unsafe { LOGO_READY };
    if logo_ready {
        let mut cur = BOOT_LOGO_ALPHA.load(Ordering::Relaxed);
        while cur > 0 {
            if let Some(guard) = BOOT_SPLASH_FB.try_lock() {
                if let Some(splash) = guard.as_ref() {
                    blit_boot_logo_inner(splash, cur, true);
                }
            }
            cur = cur.saturating_sub(8);
            wait_ticks(1);
        }
        if let Some(guard) = BOOT_SPLASH_FB.try_lock() {
            if let Some(splash) = guard.as_ref() {
                blit_boot_logo_inner(splash, 0, true);
            }
        }
        wait_ticks(5);
    }
    *BOOT_SPLASH_FB.lock() = None;
}

/// Chờ `ticks` tick PIT (100 Hz = 10 ms/tick), ngủ bằng `hlt` giữa các lần kiểm tra.
/// Gọi chỉ sau khi interrupts đã được bật (IF == 1) để tránh treo vĩnh viễn.
fn wait_ticks(ticks: u64) {
    let start = crate::timer::ticks();
    while crate::timer::ticks().wrapping_sub(start) < ticks {
        unsafe { x86_64::instructions::hlt(); }
    }
}

/// Trộn hai lớp `HALO_CACHE` (vòng sáng) và `FLOWER_CACHE` (hoa mai RGBA) rồi
/// ghi vào framebuffer theo hàng. Bông mai luôn hiện rõ 100% (alpha hoa không bị
/// ảnh hưởng bởi `halo_alpha`), chỉ vòng sáng bên ngoài mới fade in/out.
/// Không khóa `BOOT_SPLASH_FB` — caller đã tự khóa nếu cần.
/// Nếu `do_flush` thì gọi `flush_rect` vùng logo `cur_size × cur_size` sau khi ghi xong.
fn blit_boot_logo_inner(splash: &BootSplashFb, halo_alpha: u8, do_flush: bool) {
    let buffer = unsafe { core::slice::from_raw_parts_mut(splash.ptr as *mut u8, splash.byte_len) };
    let (x0, y0) = unsafe { (LOGO_X0, LOGO_Y0) };
    let cur_size = unsafe { LOGO_CUR_SIZE };
    let info = splash.info;
    let w = cur_size.min(info.width.saturating_sub(x0));
    let h = cur_size.min(info.height.saturating_sub(y0));
    if w == 0 || h == 0 {
        return;
    }
    let bpp = info.bytes_per_pixel;
    let stride = info.stride;
    let is_rgb = matches!(info.pixel_format, PixelFormat::Rgb);
    let bg = BOOT_BG;
    let ha = halo_alpha as u32;
    let hav = 255u32 - ha;
    // Row buffer 1 dòng (tối đa MAX_LOGO_SIZE px × 4 bpp ≈ 1,9 KiB), nằm trong .bss.
    let row_buf = unsafe { &mut LOGO_ROW_BUF[..w * bpp] };
    unsafe {
        for ly in 0..h {
            let gy = y0 + ly;
            let dst_base = (gy * stride + x0) * bpp;
            let row_bytes = w * bpp;
            if dst_base + row_bytes > splash.byte_len {
                break;
            }
            for lx in 0..w {
                let off = (ly * cur_size + lx) * 3;
                // Màu vòng sáng: blend(BOOT_BG, HALO_CACHE) theo halo_alpha.
                // Dùng chia 255 có làm tròn để (bg*255+bg*0+127)/255 = bg chính xác,
                // tránh hụt -1 ở 4 góc ngoài vòng tròn (sr == bg vẫn ra bg-1 với >> 8).
                let hr = HALO_CACHE[off];
                let hg = HALO_CACHE[off + 1];
                let hb = HALO_CACHE[off + 2];
                let sr = ((bg.0 as u32 * hav + hr as u32 * ha + 127) / 255) as u8;
                let sg = ((bg.1 as u32 * hav + hg as u32 * ha + 127) / 255) as u8;
                let sb = ((bg.2 as u32 * hav + hb as u32 * ha + 127) / 255) as u8;

                // Màu hoa: FLOWER_CACHE là RGBA thô, không blend với nền.
                let foff = (ly * cur_size + lx) * 4;
                let fr = FLOWER_CACHE[foff];
                let fg = FLOWER_CACHE[foff + 1];
                let fb_ = FLOWER_CACHE[foff + 2];
                let fa = FLOWER_CACHE[foff + 3];

                let (r, g, b) = if fa == 255 {
                    (fr, fg, fb_)
                } else if fa == 0 {
                    (sr, sg, sb)
                } else {
                    // 0 < fa < 255: trộn hoa lên trên màu vòng sáng (chia 255 làm tròn).
                    let fav = fa as u32;
                    let favi = 255u32 - fav;
                    (
                        ((sr as u32 * favi + fr as u32 * fav + 127) / 255) as u8,
                        ((sg as u32 * favi + fg as u32 * fav + 127) / 255) as u8,
                        ((sb as u32 * favi + fb_ as u32 * fav + 127) / 255) as u8,
                    )
                };

                let d = lx * bpp;
                if is_rgb {
                    row_buf[d] = r;
                    row_buf[d + 1] = g;
                    row_buf[d + 2] = b;
                    if bpp == 4 {
                        row_buf[d + 3] = 255;
                    }
                } else {
                    row_buf[d] = b;
                    row_buf[d + 1] = g;
                    row_buf[d + 2] = r;
                    if bpp == 4 {
                        row_buf[d + 3] = 255;
                    }
                }
            }
            buffer[dst_base..dst_base + row_bytes].copy_from_slice(&row_buf[..row_bytes]);
        }
    }
    if do_flush {
        crate::display::flush_rect(x0, y0, w, h);
    }
}

/// Blend từng pixel của `HALO_CACHE` + `FLOWER_CACHE` tại độ trong suốt `halo_alpha`
/// (0 = toàn nền, 255 = toàn vòng sáng). Khóa `BOOT_SPLASH_FB` rồi gọi
/// `blit_boot_logo_inner`. Bông mai luôn hiện rõ 100%.
pub fn blit_boot_logo_alpha(halo_alpha: u8) {
    if let Some(guard) = BOOT_SPLASH_FB.try_lock() {
        if let Some(splash) = guard.as_ref() {
            blit_boot_logo_inner(splash, halo_alpha, true);
        }
    }
}

/// Pre-render nền `BOOT_BG` + vòng tròn gradient vào `HALO_CACHE` (RGB).
/// Không vẽ hoa mai — hoa được pre-render riêng vào `FLOWER_CACHE`.
/// Chỉ xử lý đúng vùng `cur_size × cur_size` (stride = `cur_size`).
fn build_logo_cache(circle_x: usize, circle_y: usize, layout: BootLayout) {
    let cur_size = layout.logo_size;
    let center = layout.logo_center;
    let radius = layout.circle_radius;
    let x0 = circle_x.saturating_sub(center);
    let y0 = circle_y.saturating_sub(center);
    unsafe {
        LOGO_X0 = x0;
        LOGO_Y0 = y0;
        LOGO_CUR_SIZE = cur_size;
        // 1. Đặt toàn bộ khung màu BOOT_BG vào HALO_CACHE (vùng cur_size × cur_size).
        for i in (0..cur_size * cur_size * 3).step_by(3) {
            HALO_CACHE[i] = BOOT_BG.0;
            HALO_CACHE[i + 1] = BOOT_BG.1;
            HALO_CACHE[i + 2] = BOOT_BG.2;
        }
        // 2. Vẽ vòng tròn gradient lên HALO_CACHE (tọa độ local, tâm (center, center)).
        let radius_isize = radius as isize;
        let radius_sq = (radius_isize * radius_isize) as f32;
        for dy in -radius_isize..=radius_isize {
            for dx in -radius_isize..=radius_isize {
                let dist_sq = (dx * dx + dy * dy) as f32;
                if dist_sq <= radius_sq {
                    let lx = (center as isize + dx) as usize;
                    let ly = (center as isize + dy) as usize;
                    let t = dist_sq / radius_sq;
                    // Quầng sáng hồng-tím: tâm hồng sáng (0xFF, 0x5C, 0xA8), rìa tím hồng (0x78, 0x1E, 0x62).
                    let base_r = (0xFFu32 as f32 * (1.0 - t) + 0x78u32 as f32 * t) as u8;
                    let base_g = (0x5Cu32 as f32 * (1.0 - t) + 0x1Eu32 as f32 * t) as u8;
                    let base_b = (0xA8u32 as f32 * (1.0 - t) + 0x62u32 as f32 * t) as u8;
                    // Alpha giảm dần về 0 ở rìa (t=1.0) để quầng sáng tan mượt vào nền,
                    // không lộ mép tròn xung quanh logo.
                    let edge_alpha = ((1.0 - t) * (1.0 - t) * 220.0) as u8;
                    let blended = blend(BOOT_BG, (base_r, base_g, base_b), edge_alpha);
                    let off = (ly * cur_size + lx) * 3;
                    HALO_CACHE[off] = blended.0;
                    HALO_CACHE[off + 1] = blended.1;
                    HALO_CACHE[off + 2] = blended.2;
                }
            }
        }
    }
}

/// Pre-render hoa mai thô (RGBA) vào `FLOWER_CACHE` từ 4×4 supersampling của
/// `draw_flower_rgba`. Không blend với nền — chỉ ghi (out_r, out_g, out_b, out_a).
/// Chỉ xử lý đúng vùng `cur_size × cur_size` (stride = `cur_size`).
fn build_flower_cache(layout: BootLayout) {
    let cur_size = layout.logo_size;
    let center = layout.logo_center;
    let scale = layout.flower_scale as i32;
    unsafe {
        // 1. Đặt toàn bộ FLOWER_CACHE trong suốt (alpha = 0), vùng cur_size × cur_size.
        for i in (0..cur_size * cur_size * 4).step_by(4) {
            FLOWER_CACHE[i] = 0;
            FLOWER_CACHE[i + 1] = 0;
            FLOWER_CACHE[i + 2] = 0;
            FLOWER_CACHE[i + 3] = 0;
        }
        // 2. Vẽ hoa mai (tâm local (center, center)) thẳng vào FLOWER_CACHE (RGBA).
        draw_flower_rgba(
            &mut FLOWER_CACHE[..],
            cur_size,
            cur_size,
            cur_size,
            cur_size * cur_size * 4,
            center,
            center,
            scale,
        );
        LOGO_READY = true;
    }
}

/// Vẽ hoa mai (apricot blossom) kiểu Gemini tại vị trí (cx, cy) với tỷ lệ `scale`.
/// Ghi thô (out_r, out_g, out_b, out_a) từ 4×4 supersampling vào buffer RGBA,
/// không blend với nền. Tọa độ local, tâm (cx, cy).
fn draw_flower_rgba(
    buffer: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    byte_len: usize,
    cx: usize,
    cy: usize,
    scale: i32,
) {
    const BASE_RADIUS: i32 = 9; // -9..=9 = 19 pixels
    let radius = BASE_RADIUS * scale; // -36..=36 (scale=4) pixels
    let draw_radius = radius + 4 * scale; // thêm 16px (scale=4)

    for py in -draw_radius..=draw_radius {
        for px in -draw_radius..=draw_radius {
            let mut acc_r = 0u32;
            let mut acc_g = 0u32;
            let mut acc_b = 0u32;
            let mut acc_a = 0u32;

            // 4x4 supersampling
            for sy in 0..4i32 {
                let y = py * 8 + sy * 2 - 3;
                let ay = y.unsigned_abs() as i32;
                for sx in 0..4i32 {
                    let x = px * 8 + sx * 2 - 3;
                    let ax = x.unsigned_abs() as i32;
                    let r2 = ax * ax + ay * ay;

                    let (cr, cg, cb, ca) = if r2 <= (14 * scale) * (14 * scale) {
                        // Vòng tròn nhụy vàng tươi ở tâm
                        if r2 <= (8 * scale) * (8 * scale) {
                            (0xFFu32, 0xECu32, 0x70u32, 255u32) // Vàng nhạt giữa nhụy
                        } else {
                            (0xFFu32, 0xDFu32, 0x45u32, 255u32) // Vàng đậm vòng nhụy
                        }
                    } else if r2 <= (18 * scale) * (18 * scale) {
                        // Viền tách trong suốt giữa nhụy và cánh để lộ nền gradient
                        (0u32, 0u32, 0u32, 0u32)
                    } else {
                        // 4 cánh hoa - hình dạng đáy tim (cardioid-like)
                        let u_i = ax + ay;
                        let v_i = ax.abs_diff(ay) as i32;
                        let du = u_i - 57 * scale;
                        let in_petal = du * du + v_i * v_i <= (40 * scale) * (40 * scale)
                            || (u_i <= 57 * scale && v_i * 57 * scale <= u_i * 19 * scale);
                        if in_petal {
                            // Dải chuyển sắc Gemini: Xanh dương -> Tím -> Hồng cam
                            let num = (x * 65 - y * 75 + 7200 * scale).clamp(0, 14400 * scale) as u32;
                            if num <= (7200 * scale) as u32 {
                                let inv = (7200 * scale) as u32 - num;
                                (
                                    (0x38 * inv + 0x9B * num) / ((7200 * scale) as u32),
                                    (0x8E * inv + 0x72 * num) / ((7200 * scale) as u32),
                                    (0xFA * inv + 0xCB * num) / ((7200 * scale) as u32),
                                    255u32,
                                )
                            } else {
                                let u2 = num - (7200 * scale) as u32;
                                let inv = (7200 * scale) as u32 - u2;
                                (
                                    (0x9B * inv + 0xEC * u2) / ((7200 * scale) as u32),
                                    (0x72 * inv + 0x58 * u2) / ((7200 * scale) as u32),
                                    (0xCB * inv + 0x78 * u2) / ((7200 * scale) as u32),
                                    255u32,
                                )
                            }
                        } else {
                            // Ngoài cánh hoa: hoàn toàn trong suốt
                            (0u32, 0u32, 0u32, 0u32)
                        }
                    };

                    if ca > 0 {
                        acc_r += cr;
                        acc_g += cg;
                        acc_b += cb;
                        acc_a += ca;
                    }
                }
            }

            // Bỏ qua hoàn toàn nếu tất cả 16 mẫu đều trong suốt
            if acc_a == 0 {
                continue;
            }

            let samples = acc_a / 255;
            let out_r = ((acc_r + samples / 2) / samples) as u8;
            let out_g = ((acc_g + samples / 2) / samples) as u8;
            let out_b = ((acc_b + samples / 2) / samples) as u8;
            let out_a = ((acc_a + 8) / 16) as u8;

            let scr_x = (cx as i32 + px) as usize;
            let scr_y = (cy as i32 + py) as usize;

            if scr_x < width && scr_y < height {
                let off = (scr_y * stride + scr_x) * 4;
                if off + 3 < byte_len {
                    buffer[off] = out_r;
                    buffer[off + 1] = out_g;
                    buffer[off + 2] = out_b;
                    buffer[off + 3] = out_a;
                }
            }
        }
    }
}

/// Gọi từ timer IRQ (100 Hz) nếu đang ở màn hình boot.
/// - Hiệu ứng hô hấp logo: mỗi 4 ticks (~40 ms/frame), chu kỳ 96 bước (~3,84 s/chu kỳ),
///   smoothstep số nguyên để vòng sáng lên xuống chậm và đều.
/// - 3 chấm loading: mỗi 12 ticks (~120 ms).
pub fn tick_boot_loading_from_irq() {
    let ticks = BOOT_LOADING_TICKS.fetch_add(1, Ordering::Relaxed);

    // Hiệu ứng hô hấp logo: mỗi ~40 ms (ticks % 4 == 0), chu kỳ 64 bước (~2,56 s/chu kỳ)
    // (32 bước lên, 32 bước xuống) để thấy rõ nhịp phập phồng ngay khi boot nhanh.
    if ticks % 4 == 0 && LOGO_ANIM_ACTIVE.load(Ordering::Relaxed) {
        if let Some(guard) = BOOT_SPLASH_FB.try_lock() {
            if let Some(splash) = guard.as_ref() {
                let phase = BOOT_LOGO_PHASE.fetch_add(1, Ordering::Relaxed) % 64;
                // t: 0..32 tăng 0→255, 32..64 giảm 255→0
                let t = if phase < 32 {
                    (phase as u32 * 255) / 32
                } else {
                    ((64 - phase) as u32 * 255) / 32
                };
                // Smoothstep số nguyên: t*t*(765-2*t) / 65025 (t in 0..255)
                let raw = ((t as u32 * t as u32 * (765u32 - 2 * t as u32)) / 65025u32) as u8;
                // Giới hạn alpha dao động trong 45..=255 để quầng hồng luôn hiện nhẹ ở đáy nhịp.
                let alpha = 45u8 + ((raw as u32 * 210u32) / 255u32) as u8;
                BOOT_LOGO_ALPHA.store(alpha, Ordering::Relaxed);
                blit_boot_logo_inner(splash, alpha, true);
            }
        }
    }

    // 3 chấm loading: mỗi 12 ticks (~120 ms)
    if ticks % 12 != 0 {
        return;
    }
    let Some(guard) = BOOT_SPLASH_FB.try_lock() else {
        return;
    };
    let Some(splash) = guard.as_ref() else {
        return;
    };
    let step = BOOT_LOADING_STEP.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    let buffer = unsafe { core::slice::from_raw_parts_mut(splash.ptr as *mut u8, splash.byte_len) };
    let info = splash.info;
    let layout = BootLayout::for_height(info.height);
    let center_x = info.width / 2;
    let dots_y = layout.dots_y(FONT_HEIGHT);

    draw_loading_dots(
        buffer,
        info.width,
        info.height,
        info.stride,
        info.bytes_per_pixel,
        splash.byte_len,
        info.pixel_format,
        center_x,
        dots_y,
        step,
        layout.flower_scale,
    );
}

/// Nhích ngay 1 bước animation của 3 chấm loading (gọi giữa các mốc khởi tạo trong kernel_main).
pub fn advance_boot_loading_step() {
    let Some(guard) = BOOT_SPLASH_FB.try_lock() else {
        return;
    };
    let Some(splash) = guard.as_ref() else {
        return;
    };
    let step = BOOT_LOADING_STEP.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    let buffer = unsafe { core::slice::from_raw_parts_mut(splash.ptr as *mut u8, splash.byte_len) };
    let info = splash.info;
    let layout = BootLayout::for_height(info.height);
    let center_x = info.width / 2;
    let dots_y = layout.dots_y(FONT_HEIGHT);

    draw_loading_dots(
        buffer,
        info.width,
        info.height,
        info.stride,
        info.bytes_per_pixel,
        splash.byte_len,
        info.pixel_format,
        center_x,
        dots_y,
        step,
        layout.flower_scale,
    );
    let scale_f = layout.flower_scale as f32 / 4.0;
    let max_radius = (6.0 * scale_f) as usize;
    let bounce_offset = (4.0 * scale_f) as usize;
    let flush_w = (layout.dot_spacing as usize + max_radius + 4) * 2 + 8;
    let flush_h = (max_radius + bounce_offset + 4) * 2 + 8;
    flush_rect(
        center_x.saturating_sub(flush_w / 2),
        dots_y.saturating_sub(flush_h / 2),
        flush_w,
        flush_h,
    );
}

/// Vẽ 3 chấm tròn loading có hiệu ứng sáng & nảy theo `step`, scale theo `flower_scale`.
/// Màu tông vàng tươi giống nhụy cánh hoa mai.
fn draw_loading_dots(
    buffer: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    bpp: usize,
    byte_len: usize,
    pixel_format: PixelFormat,
    center_x: usize,
    center_y: usize,
    step: usize,
    flower_scale: usize,
) {
    let bg_color: (u8, u8, u8) = BOOT_BG;
    let active_dot: (u8, u8, u8) = (0xFF, 0xEC, 0x70); // Vàng sáng rực (tâm nhụy)
    let mid_dot: (u8, u8, u8) = (0xFF, 0xDF, 0x45);    // Vàng tươi đậm (vòng nhụy)
    let idle_dot: (u8, u8, u8) = (0xB8, 0x92, 0x28);   // Vàng trầm ấm (khi nghỉ)

    let scale_f = flower_scale as f32 / 4.0;
    let dot_spacing: isize = (24.0 * scale_f) as isize;
    let max_radius: isize = (6.0 * scale_f) as isize;
    let bounce_offset: isize = (4.0 * scale_f) as isize;
    let active_radius: f32 = 5.5 * scale_f;
    let mid_radius: f32 = 4.5 * scale_f;
    let idle_radius: f32 = 4.0 * scale_f;
    let active_dy: isize = (-3.0 * scale_f) as isize;
    let mid_dy: isize = (-1.0 * scale_f) as isize;
    let idle_dy: isize = 0;

    // Xóa sạch vùng chữ nhật chứa 3 chấm trước khi vẽ frame mới
    let clear_half_w = dot_spacing as usize + max_radius as usize + 4;
    let clear_half_h = max_radius as usize + bounce_offset as usize + 4;
    let x0 = center_x.saturating_sub(clear_half_w);
    let x1 = (center_x + clear_half_w).min(width);
    let y0 = center_y.saturating_sub(clear_half_h);
    let y1 = (center_y + clear_half_h).min(height);

    for y in y0..y1 {
        for x in x0..x1 {
            put_pixel_direct(buffer, width, height, stride, bpp, byte_len, pixel_format, x, y, bg_color);
        }
    }

    // Chu kỳ 4 pha để tạo sóng chuyển động mượt từ trái sang phải
    let phase = step % 4;
    for i in 0..3isize {
        let idx = i as usize;
        let (dot_color, radius, dy_shift, alpha) = if phase == idx {
            (active_dot, active_radius, active_dy, 255u8)
        } else if (phase + 3) % 4 == idx {
            (mid_dot, mid_radius, mid_dy, 200u8)
        } else {
            (idle_dot, idle_radius, idle_dy, 120u8)
        };

        let cx = center_x as isize + (i - 1) * dot_spacing;
        let cy = center_y as isize + dy_shift;
        let r_bound = (radius as isize) + 2;

        for dy in -r_bound..=r_bound {
            for dx in -r_bound..=r_bound {
                let dist_sq = (dx * dx + dy * dy) as f32;
                let r_outer = radius + 0.8;
                if dist_sq <= r_outer * r_outer {
                    let px = (cx + dx) as usize;
                    let py = (cy + dy) as usize;
                    if px < width && py < height {
                        // Khử răng cưa mượt ở viền chấm tròn
                        let r_inner = (radius - 0.8).max(0.0);
                        let edge_alpha = if dist_sq <= r_inner * r_inner {
                            alpha
                        } else {
                            let d = sqrt_approx(dist_sq);
                            let cov = ((r_outer - d) / 1.6).clamp(0.0, 1.0);
                            (alpha as f32 * cov) as u8
                        };
                        if edge_alpha > 0 {
                            let base = get_pixel_direct(
                                buffer, width, height, stride, bpp, byte_len, pixel_format, px, py,
                            );
                            let blended = blend(base, dot_color, edge_alpha);
                            put_pixel_direct(
                                buffer, width, height, stride, bpp, byte_len, pixel_format, px, py, blended,
                            );
                        }
                    }
                }
            }
        }
    }
}

#[inline]
fn sqrt_approx(x: f32) -> f32 {
    if x <= 0.0 {
        return 0.0;
    }
    let mut guess = x * 0.5;
    for _ in 0..5 {
        guess = 0.5 * (guess + x / guess);
    }
    guess
}

/// Vẽ hoa mai (apricot blossom) kiểu Gemini tại vị trí (cx, cy) với tỷ lệ scale.
/// Sử dụng kênh alpha riêng cho từng mẫu 4x4 supersampling để nền ngoài cánh hoa trong suốt hoàn toàn.
fn draw_flower(
    buffer: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    bpp: usize,
    byte_len: usize,
    pixel_format: PixelFormat,
    cx: usize,
    cy: usize,
) {
    // Kích thước hoa: scale 4x từ bản gốc 19x19 -> 76x76
    const SCALE: i32 = 4;
    const BASE_RADIUS: i32 = 9; // -9..=9 = 19 pixels
    let radius = BASE_RADIUS * SCALE; // -36..=36 = 73 pixels
    let draw_radius = radius + 4 * SCALE; // thêm 16px

    for py in -draw_radius..=draw_radius {
        for px in -draw_radius..=draw_radius {
            let mut acc_r = 0u32;
            let mut acc_g = 0u32;
            let mut acc_b = 0u32;
            let mut acc_a = 0u32;

            // 4x4 supersampling
            for sy in 0..4i32 {
                let y = py * 8 + sy * 2 - 3;
                let ay = y.unsigned_abs() as i32;
                for sx in 0..4i32 {
                    let x = px * 8 + sx * 2 - 3;
                    let ax = x.unsigned_abs() as i32;
                    let r2 = ax * ax + ay * ay;

                    let (cr, cg, cb, ca) = if r2 <= (14 * SCALE) * (14 * SCALE) {
                        // Vòng tròn nhụy vàng tươi ở tâm
                        if r2 <= (8 * SCALE) * (8 * SCALE) {
                            (0xFFu32, 0xECu32, 0x70u32, 255u32) // Vàng nhạt giữa nhụy
                        } else {
                            (0xFFu32, 0xDFu32, 0x45u32, 255u32) // Vàng đậm vòng nhụy
                        }
                    } else if r2 <= (18 * SCALE) * (18 * SCALE) {
                        // Viền tách trong suốt giữa nhụy và cánh để lộ nền gradient
                        (0u32, 0u32, 0u32, 0u32)
                    } else {
                        // 4 cánh hoa - hình dạng đáy tim (cardioid-like)
                        let u_i = ax + ay;
                        let v_i = ax.abs_diff(ay) as i32;
                        let du = u_i - 57 * SCALE;
                        let in_petal = du * du + v_i * v_i <= (40 * SCALE) * (40 * SCALE)
                            || (u_i <= 57 * SCALE && v_i * 57 * SCALE <= u_i * 19 * SCALE);
                        if in_petal {
                            // Dải chuyển sắc Gemini: Xanh dương -> Tím -> Hồng cam
                            let num = (x * 65 - y * 75 + 7200 * SCALE).clamp(0, 14400 * SCALE) as u32;
                            if num <= (7200 * SCALE) as u32 {
                                let inv = (7200 * SCALE) as u32 - num;
                                (
                                    (0x38 * inv + 0x9B * num) / ((7200 * SCALE) as u32),
                                    (0x8E * inv + 0x72 * num) / ((7200 * SCALE) as u32),
                                    (0xFA * inv + 0xCB * num) / ((7200 * SCALE) as u32),
                                    255u32,
                                )
                            } else {
                                let u2 = num - (7200 * SCALE) as u32;
                                let inv = (7200 * SCALE) as u32 - u2;
                                (
                                    (0x9B * inv + 0xEC * u2) / ((7200 * SCALE) as u32),
                                    (0x72 * inv + 0x58 * u2) / ((7200 * SCALE) as u32),
                                    (0xCB * inv + 0x78 * u2) / ((7200 * SCALE) as u32),
                                    255u32,
                                )
                            }
                        } else {
                            // Ngoài cánh hoa: hoàn toàn trong suốt
                            (0u32, 0u32, 0u32, 0u32)
                        }
                    };

                    if ca > 0 {
                        acc_r += cr;
                        acc_g += cg;
                        acc_b += cb;
                        acc_a += ca;
                    }
                }
            }

            // Bỏ qua hoàn toàn nếu tất cả 16 mẫu đều trong suốt
            if acc_a == 0 {
                continue;
            }

            let samples = acc_a / 255;
            let out_r = ((acc_r + samples / 2) / samples) as u8;
            let out_g = ((acc_g + samples / 2) / samples) as u8;
            let out_b = ((acc_b + samples / 2) / samples) as u8;
            let out_a = ((acc_a + 8) / 16) as u8;

            let scr_x = (cx as i32 + px) as usize;
            let scr_y = (cy as i32 + py) as usize;

            if scr_x < width && scr_y < height {
                let base = get_pixel_direct(buffer, width, height, stride, bpp, byte_len, pixel_format, scr_x, scr_y);
                let blended = blend(base, (out_r, out_g, out_b), out_a);
                put_pixel_direct(buffer, width, height, stride, bpp, byte_len, pixel_format, scr_x, scr_y, blended);
            }
        }
    }
}

/// Đặt pixel trực tiếp lên buffer (helper function)
fn put_pixel_direct(
    buffer: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    bpp: usize,
    byte_len: usize,
    pixel_format: PixelFormat,
    x: usize,
    y: usize,
    color: (u8, u8, u8),
) {
    if x >= width || y >= height {
        return;
    }
    let byte_offset = (y * stride + x) * bpp;
    if byte_offset + 3 >= byte_len {
        return;
    }
    let (r, g, b) = color;
    match pixel_format {
        PixelFormat::Rgb => {
            buffer[byte_offset] = r;
            buffer[byte_offset + 1] = g;
            buffer[byte_offset + 2] = b;
        }
        _ => {
            buffer[byte_offset] = b;
            buffer[byte_offset + 1] = g;
            buffer[byte_offset + 2] = r;
        }
    }
}

/// Lấy pixel trực tiếp từ buffer (helper function)
fn get_pixel_direct(
    buffer: &[u8],
    width: usize,
    height: usize,
    stride: usize,
    bpp: usize,
    byte_len: usize,
    pixel_format: PixelFormat,
    x: usize,
    y: usize,
) -> (u8, u8, u8) {
    if x >= width || y >= height {
        return (0, 0, 0);
    }
    let byte_offset = (y * stride + x) * bpp;
    if byte_offset + 3 >= byte_len {
        return (0, 0, 0);
    }
    let b0 = buffer[byte_offset];
    let b1 = buffer[byte_offset + 1];
    let b2 = buffer[byte_offset + 2];
    match pixel_format {
        PixelFormat::Rgb => (b0, b1, b2),
        _ => (b2, b1, b0),
    }
}

/// Vẽ text trực tiếp lên framebuffer buffer.
/// `base_color` là màu nền dùng để trộn thay vì đọc ngược từ VRAM (tránh `get_pixel_direct`).
/// Mỗi điểm ảnh glyph vẽ thành khối `scale × scale` có trộn alpha theo `intensity`
/// (tương tự cách `emergency_screen` vẽ). Ghi từng dòng ra VRAM bằng `copy_from_slice`.
fn draw_text_on_buffer(
    buffer: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    bpp: usize,
    byte_len: usize,
    pixel_format: PixelFormat,
    mut x: usize,
    y: usize,
    text: &str,
    color: (u8, u8, u8),
    base_color: (u8, u8, u8),
    scale: usize,
) {
    let char_w = FONT_WIDTH;
    let char_h = FONT_HEIGHT;
    let is_rgb = matches!(pixel_format, PixelFormat::Rgb);
    let text_len = text.len();
    let text_w = text_len * char_w * scale;
    let text_row_bytes = text_w * bpp;

    if text_w == 0 || text_row_bytes > TEXT_ROW_BUF_SIZE {
        return;
    }

    let text_row_buf = unsafe { &mut TEXT_ROW_BUF[..text_row_bytes] };

    for row_y in 0..char_h {
        let base_py = y + row_y * scale;
        if base_py >= height {
            break;
        }

        // Điền row buffer bằng base_color (trộn nền trong RAM, không đọc VRAM).
        let mut d = 0;
        for _ in 0..text_w {
            if is_rgb {
                text_row_buf[d] = base_color.0;
                text_row_buf[d + 1] = base_color.1;
                text_row_buf[d + 2] = base_color.2;
                if bpp == 4 {
                    text_row_buf[d + 3] = 255;
                }
            } else {
                text_row_buf[d] = base_color.2;
                text_row_buf[d + 1] = base_color.1;
                text_row_buf[d + 2] = base_color.0;
                if bpp == 4 {
                    text_row_buf[d + 3] = 255;
                }
            }
            d += bpp;
        }

        // Vẽ từng ký tự vào row buffer (mỗi điểm glyph = khối scale × scale).
        let mut cur_x = x;
        for c in cells(text) {
            let glyph = font_glyph(c).unwrap_or_else(|| font_glyph('?').expect("Font must contain '?'"));
            if cur_x + char_w * scale > width {
                break;
            }
            let row = &glyph[row_y * char_w..(row_y + 1) * char_w];
            let lx = cur_x.saturating_sub(x); // offset trong text_w
            for (col_x, &intensity) in row.iter().enumerate() {
                if intensity > 0 {
                    let alpha = intensity as u16;
                    let inv = 255 - alpha;
                    let (cr, cg, cb) = color;
                    let (br, bg, bb) = base_color;
                    let r = ((cr as u16 * alpha + br as u16 * inv) / 255) as u8;
                    let g = ((cg as u16 * alpha + bg as u16 * inv) / 255) as u8;
                    let b = ((cb as u16 * alpha + bb as u16 * inv) / 255) as u8;
                    // Tô khối scale × scale cùng màu đã trộn alpha.
                    for sx in 0..scale {
                        let px = lx + col_x * scale + sx;
                        if px < text_w {
                            let off = px * bpp;
                            if is_rgb {
                                text_row_buf[off] = r;
                                text_row_buf[off + 1] = g;
                                text_row_buf[off + 2] = b;
                                if bpp == 4 {
                                    text_row_buf[off + 3] = 255;
                                }
                            } else {
                                text_row_buf[off] = b;
                                text_row_buf[off + 1] = g;
                                text_row_buf[off + 2] = r;
                                if bpp == 4 {
                                    text_row_buf[off + 3] = 255;
                                }
                            }
                        }
                    }
                }
            }
            cur_x += char_w * scale;
        }

        // Copy hàng đã trộn ra VRAM (lặp `scale` lần theo chiều dọc).
        for sy in 0..scale {
            let py = base_py + sy;
            if py >= height {
                break;
            }
            let dst_start = (py * stride + x) * bpp;
            let dst_end = dst_start + text_row_bytes;
            if dst_end > byte_len {
                break;
            }
            buffer[dst_start..dst_end].copy_from_slice(&text_row_buf[..text_row_bytes]);
        }
    }
}

static MAPPED_LEN: AtomicUsize = AtomicUsize::new(0);
static PENDING_MODE: AtomicU32 = AtomicU32::new(0);
static BOOT_FB: Mutex<Option<FrameBufferInfo>> = Mutex::new(None);

// Dedicated higher-half MMIO window for VMware SVGA II BAR2 command FIFO
// (ahci=0xffff_c000_0000_0000, xhci=+0x0100_0000, realtek=+0x0200_0000,
// vmware_svga=+0x0300_0000, i2c_hid/virtio_gpu=+0x0400_0000, nvme=+0x0500_0000).
const VMWARE_FIFO_MMIO: u64 = 0xffff_c000_0300_0000;
const VMWARE_FIFO_MAP_LIMIT: usize = 64 * 1024;

const SVGA_ID_2: u32 = 0x9000_0002;
const SVGA_ID_1: u32 = 0x9000_0001;
const SVGA_ID_0: u32 = 0x9000_0000;

const SVGA_REG_ID: u32 = 0;
const SVGA_REG_ENABLE: u32 = 1;
const SVGA_REG_WIDTH: u32 = 2;
const SVGA_REG_HEIGHT: u32 = 3;
const SVGA_REG_MAX_WIDTH: u32 = 4;
const SVGA_REG_MAX_HEIGHT: u32 = 5;
const SVGA_REG_BITS_PER_PIXEL: u32 = 7;
const SVGA_REG_RED_MASK: u32 = 9;
const SVGA_REG_BLUE_MASK: u32 = 11;
const SVGA_REG_BYTES_PER_LINE: u32 = 12;
const SVGA_REG_FB_OFFSET: u32 = 14;
const SVGA_REG_VRAM_SIZE: u32 = 15;
const SVGA_REG_CAPABILITIES: u32 = 17;
const SVGA_REG_MEM_SIZE: u32 = 19;
const SVGA_REG_CONFIG_DONE: u32 = 20;
const SVGA_REG_SYNC: u32 = 21;
const SVGA_REG_BUSY: u32 = 22;
const SVGA_REG_MEM_REGS: u32 = 30;
const SVGA_REG_TRACES: u32 = 45;

const SVGA_CAP_EXTENDED_FIFO: u32 = 0x0000_8000;
const SVGA_CAP_TRACES: u32 = 0x0004_0000;
const SVGA_FIFO_CAP_RESERVE: u32 = 1 << 1;
const SVGA_CMD_UPDATE: u32 = 1;

// Byte offsets inside BAR2 command FIFO header (each register is a 32-bit dword).
const FIFO_MIN: u32 = 0;
const FIFO_MAX: u32 = 4;
const FIFO_NEXT_CMD: u32 = 8;
const FIFO_STOP: u32 = 12;
const FIFO_CAPABILITIES: u32 = 16;
const FIFO_RESERVED: u32 = 24;

static VMWARE_IO_BASE: AtomicU16 = AtomicU16::new(0);
static VMWARE_FIFO_READY: AtomicU32 = AtomicU32::new(0);
static VMWARE_FIFO_BOUNDS: Mutex<(u32, u32)> = Mutex::new((0, 0));

const CFG_MAGIC: &[u8; 8] = b"EASYCFG1";
const CFG_BASE_OFFSET: u64 = 8; // Reserved sectors 8..10 inside Easy OS FAT32 volumes

pub fn encode_config(b: &mut Sector, seq: u64, width: u16, height: u16) {
    b.fill(0);
    b[..8].copy_from_slice(CFG_MAGIC);
    b[8] = 1;
    b[16..24].copy_from_slice(&seq.to_le_bytes());
    b[24..26].copy_from_slice(&width.to_le_bytes());
    b[26..28].copy_from_slice(&height.to_le_bytes());
    let crc = crc32(&b[..508]);
    b[508..512].copy_from_slice(&crc.to_le_bytes());
}

pub fn decode_config(b: &Sector) -> Option<(u64, usize, usize)> {
    if &b[..8] != CFG_MAGIC || b[8] != 1 {
        return None;
    }
    let crc = u32::from_le_bytes(b[508..512].try_into().ok()?);
    if crc32(&b[..508]) != crc {
        return None;
    }
    let seq = u64::from_le_bytes(b[16..24].try_into().ok()?);
    let w = u16::from_le_bytes([b[24], b[25]]) as usize;
    let h = u16::from_le_bytes([b[26], b[27]]) as usize;
    if !(640..=3840).contains(&w) || !(480..=2160).contains(&h) || w % 8 != 0 {
        return None;
    }
    Some((seq, w, h))
}

fn eligible_easyos_volume(d: &mut impl BlockDevice, p: Partition, buf: &mut Sector) -> bool {
    if !matches!(p.kind, 0x0b | 0x0c) {
        return false;
    }
    // Phân vùng Easy OS luôn FAT32 ≤ 2 TiB (bảng MBR 32 bit).
    let Ok(layout) = FatLayout::new(p.start as u32, p.sectors as u32) else {
        return false;
    };
    if d.read(p.start as u64, buf).is_err() {
        return false;
    }
    let Ok(label) = buf[71..82].try_into() else {
        return false;
    };
    let id = u32::from_le_bytes([buf[67], buf[68], buf[69], buf[70]]);
    if *buf != layout.boot(&label, id) {
        return false;
    }
    for slot in 0..2u64 {
        if d.read(p.start as u64 + CFG_BASE_OFFSET + slot, buf).is_err() {
            return false;
        }
        if buf.iter().any(|&c| c != 0) && (&buf[..8] != CFG_MAGIC || buf[8] != 1) {
            return false;
        }
    }
    true
}

/// Read-only scan across IDE/SATA Easy OS FAT32 volumes for the newest saved screen resolution.
pub fn load_saved_mode() -> Option<(usize, usize)> {
    let mut best: Option<(u64, usize, usize)> = None;
    let mut buf = [0u8; 512];
    for mut disk in crate::ahci::scan_disks() {
        let _ = crate::partitions::visit(&mut disk, |d, p| {
            if eligible_easyos_volume(d, p, &mut buf) {
                for slot in 0..2u64 {
                    if d.read(p.start as u64 + CFG_BASE_OFFSET + slot, &mut buf).is_ok() {
                        if let Some((seq, w, h)) = decode_config(&buf) {
                            if best.is_none_or(|(old_seq, _, _)| seq > old_seq) {
                                best = Some((seq, w, h));
                            }
                        }
                    }
                }
            }
            Ok(())
        });
    }
    best.map(|(_, w, h)| (w, h))
}

/// Persist the chosen screen resolution into alternating CRC-protected reserved sectors
/// on the first eligible Easy OS FAT32 volume.
pub fn save_mode(width: usize, height: usize) -> bool {
    if !(640..=3840).contains(&width) || !(480..=2160).contains(&height) || width % 8 != 0 {
        return false;
    }
    PENDING_MODE.store(((width as u32) << 16) | (height as u32), Ordering::Release);
    write_mode_to_disk(width as u16, height as u16)
}

pub fn flush_pending_mode() {
    let packed = PENDING_MODE.load(Ordering::Acquire);
    if packed == 0 {
        return;
    }
    let w = (packed >> 16) as u16;
    let h = (packed & 0xffff) as u16;
    let _ = write_mode_to_disk(w, h);
}

fn write_mode_to_disk(width: u16, height: u16) -> bool {
    let mut buf = [0u8; 512];
    let mut max_seq = 0u64;
    let mut target: Option<(crate::ahci::DiskSource, Partition, u64)> = None;

    for mut disk in crate::ahci::scan_disks() {
        let _ = crate::partitions::visit(&mut disk, |d, p| {
            if eligible_easyos_volume(d, p, &mut buf) {
                let mut slot_seqs = [None, None];
                for slot in 0..2usize {
                    if d.read(p.start as u64 + CFG_BASE_OFFSET + slot as u64, &mut buf).is_ok() {
                        if let Some((seq, _, _)) = decode_config(&buf) {
                            slot_seqs[slot] = Some(seq);
                            if seq > max_seq {
                                max_seq = seq;
                            }
                        }
                    }
                }
                if target.is_none() {
                    let write_slot = match (slot_seqs[0], slot_seqs[1]) {
                        (None, _) => 0,
                        (_, None) => 1,
                        (Some(s0), Some(s1)) => if s0 <= s1 { 0 } else { 1 },
                    };
                    target = Some((*d, p, write_slot));
                }
            }
            Ok(())
        });
    }

    let Some((mut disk, part, slot)) = target else {
        return false;
    };
    let next_seq = max_seq.saturating_add(1);
    encode_config(&mut buf, next_seq, width, height);
    if disk
        .write(part.start as u64 + CFG_BASE_OFFSET + slot, &buf)
        .is_ok()
        && disk.flush().is_ok()
    {
        PENDING_MODE.store(0, Ordering::Release);
        crate::serial_println!(
            "[DISPLAY] saved mode {}x{} seq={} disk {} LBA {}",
            width,
            height,
            next_seq,
            disk.index(),
            part.start as u64 + CFG_BASE_OFFSET + slot
        );
        true
    } else {
        false
    }
}

fn extend_framebuffer_mapping(
    mapper: &mut x86_64::structures::paging::OffsetPageTable<'_>,
    virtual_start: VirtAddr,
    physical: u64,
    current_len: usize,
    video_bytes: usize,
) -> Option<usize> {
    let len = video_bytes.min(crate::canvas::MAX_BUFFER_SIZE);
    if len <= current_len {
        return Some(current_len);
    }
    let first = Page::<Size4KiB>::containing_address(virtual_start);
    let last = Page::containing_address(virtual_start + len as u64 - 1);
    let mut allocator = crate::memory::FRAME_ALLOCATOR.lock();
    for page in Page::range_inclusive(first, last) {
        let offset = page.start_address().as_u64() - first.start_address().as_u64();
        let addr = PhysAddr::new(physical + offset);
        if let Some(mapped) = mapper.translate_addr(page.start_address()) {
            if mapped != addr {
                return None;
            }
        } else {
            let flags =
                PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::NO_EXECUTE;
            match unsafe {
                mapper.map_to(
                    page,
                    PhysFrame::containing_address(addr),
                    flags,
                    &mut *allocator,
                )
            } {
                Ok(flush) => flush.flush(),
                Err(_) => return None,
            }
        }
    }
    MAPPED_LEN.store(len, Ordering::Release);
    Some(len)
}

#[inline]
unsafe fn svga_read(io_base: u16, reg: u32) -> u32 {
    unsafe {
        Port::<u32>::new(io_base).write(reg);
        Port::<u32>::new(io_base + 1).read()
    }
}

#[inline]
unsafe fn svga_write(io_base: u16, reg: u32, val: u32) {
    unsafe {
        Port::<u32>::new(io_base).write(reg);
        Port::<u32>::new(io_base + 1).write(val);
    }
}

#[inline]
unsafe fn fifo_read(byte_offset: u32) -> u32 {
    unsafe { read_volatile((VMWARE_FIFO_MMIO + byte_offset as u64) as *const u32) }
}

#[inline]
unsafe fn fifo_write(byte_offset: u32, val: u32) {
    unsafe { write_volatile((VMWARE_FIFO_MMIO + byte_offset as u64) as *mut u32, val) }
}

unsafe fn vmware_negotiate_id(io_base: u16) -> Option<u32> {
    for id in [SVGA_ID_2, SVGA_ID_1, SVGA_ID_0] {
        unsafe {
            svga_write(io_base, SVGA_REG_ID, id);
            if svga_read(io_base, SVGA_REG_ID) == id {
                return Some(id);
            }
        }
    }
    None
}

unsafe fn vmware_reset_fifo_ring(io_base: u16, fifo_min: u32, fifo_max: u32) {
    unsafe {
        let caps = svga_read(io_base, SVGA_REG_CAPABILITIES);
        let num_regs = if caps & SVGA_CAP_EXTENDED_FIFO != 0 {
            (svga_read(io_base, SVGA_REG_MEM_REGS) as usize).clamp(293, 2048)
        } else {
            293
        };
        fifo_write(FIFO_MIN, fifo_min);
        fifo_write(FIFO_MAX, fifo_max);
        fifo_write(FIFO_NEXT_CMD, fifo_min);
        fifo_write(FIFO_STOP, fifo_min);
        if num_regs > 6 && (fifo_read(FIFO_CAPABILITIES) & SVGA_FIFO_CAP_RESERVE) != 0 {
            fifo_write(FIFO_RESERVED, 0); // Classic unreserved ring submission
        }
        fence(Ordering::SeqCst);
        svga_write(io_base, SVGA_REG_CONFIG_DONE, 1);
        if caps & SVGA_CAP_TRACES != 0 {
            svga_write(io_base, SVGA_REG_TRACES, 0);
        }
    }
}

fn init_vmware(
    device: crate::pci::Device,
    fb: &mut bootloader_api::info::FrameBuffer,
    mapper: &mut x86_64::structures::paging::OffsetPageTable<'_>,
) -> bool {
    // Enable PCI I/O Space + Memory Space + Bus Master.
    device.command(device.read(4) as u16 | 0x07);
    let bar0 = device.read(0x10);
    let bar1 = device.read(0x14);
    let bar2 = device.read(0x18);
    if bar0 & 1 == 0 || (bar0 & !3) == 0 || bar1 & 7 != 0 || bar2 & 7 != 0 {
        return false;
    }
    let io_base = (bar0 & !3) as u16;
    let fb_phys = (bar1 & !15) as u64;
    let fifo_phys = (bar2 & !15) as u64;
    if fifo_phys == 0 || fifo_phys & 4095 != 0 {
        return false;
    }
    let virtual_start = VirtAddr::from_ptr(fb.buffer());
    if mapper.translate_addr(virtual_start) != Some(PhysAddr::new(fb_phys)) {
        return false;
    }

    let Some(svga_id) = x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        vmware_negotiate_id(io_base)
    }) else {
        return false;
    };

    let (vram_bytes, fifo_total, caps, num_regs) =
        x86_64::instructions::interrupts::without_interrupts(|| unsafe {
            let vram = svga_read(io_base, SVGA_REG_VRAM_SIZE) as usize;
            let mem = svga_read(io_base, SVGA_REG_MEM_SIZE) as usize;
            let caps = svga_read(io_base, SVGA_REG_CAPABILITIES);
            let regs = if caps & SVGA_CAP_EXTENDED_FIFO != 0 {
                (svga_read(io_base, SVGA_REG_MEM_REGS) as usize).clamp(293, 2048)
            } else {
                293
            };
            (vram, mem, caps, regs)
        });

    let fifo_mapped = (fifo_total.min(VMWARE_FIFO_MAP_LIMIT)) & !4095;
    // Align FIFO bounds to 20-byte multiples so 5-dword SVGA_CMD_UPDATE packets never split at wrap.
    let fifo_min = ((num_regs * 4 + 19) / 20 * 20) as u32;
    if fifo_mapped < fifo_min as usize + 400 {
        return false;
    }
    let fifo_max = ((fifo_mapped - fifo_min as usize) / 20 * 20 + fifo_min as usize) as u32;

    // Map BAR2 command FIFO into dedicated kernel MMIO space before process page tables are cloned.
    {
        let flags = PageTableFlags::PRESENT
            | PageTableFlags::WRITABLE
            | PageTableFlags::NO_CACHE
            | PageTableFlags::WRITE_THROUGH
            | PageTableFlags::NO_EXECUTE;
        let mut allocator = crate::memory::FRAME_ALLOCATOR.lock();
        for offset in (0..fifo_mapped as u64).step_by(4096) {
            let page = Page::<Size4KiB>::containing_address(VirtAddr::new(VMWARE_FIFO_MMIO + offset));
            let frame = PhysFrame::containing_address(PhysAddr::new(fifo_phys + offset));
            if let Some(existing) = mapper.translate_addr(page.start_address()) {
                if existing != frame.start_address() {
                    return false;
                }
                continue;
            }
            if unsafe { mapper.map_to(page, frame, flags, &mut *allocator) }
                .map(|flush| flush.flush())
                .is_err()
            {
                return false;
            }
        }
    }

    let mapped = extend_framebuffer_mapping(
        mapper,
        virtual_start,
        fb_phys,
        fb.buffer().len(),
        vram_bytes,
    )
    .unwrap_or(fb.buffer().len());

    // Switch out of the bootloader's banked VBE state into native 32-bpp Linear Framebuffer mode.
    let boot_w = fb.info().width;
    let boot_h = fb.info().height;
    let (pitch, fb_offset, pixel_format) =
        x86_64::instructions::interrupts::without_interrupts(|| unsafe {
            svga_write(io_base, SVGA_REG_CONFIG_DONE, 0);
            svga_write(io_base, SVGA_REG_ENABLE, 0);
            svga_write(io_base, SVGA_REG_WIDTH, boot_w as u32);
            svga_write(io_base, SVGA_REG_HEIGHT, boot_h as u32);
            svga_write(io_base, SVGA_REG_BITS_PER_PIXEL, 32);
            svga_write(io_base, SVGA_REG_ENABLE, 1);
            let pitch = svga_read(io_base, SVGA_REG_BYTES_PER_LINE) as usize;
            let fb_offset = svga_read(io_base, SVGA_REG_FB_OFFSET) as usize;
            let red_mask = svga_read(io_base, SVGA_REG_RED_MASK);
            let blue_mask = svga_read(io_base, SVGA_REG_BLUE_MASK);
            let fmt = if red_mask == 0xff && blue_mask == 0xff_0000 {
                PixelFormat::Rgb
            } else {
                PixelFormat::Bgr
            };
            vmware_reset_fifo_ring(io_base, fifo_min, fifo_max);
            (pitch, fb_offset, fmt)
        });

    if pitch >= boot_w * 4 && pitch % 4 == 0 && fb_offset == 0 && boot_h * pitch <= mapped {
        let mut updated = fb.info();
        updated.bytes_per_pixel = 4;
        updated.stride = pitch / 4;
        updated.byte_len = boot_h * pitch;
        updated.pixel_format = pixel_format;
        *BOOT_FB.lock() = Some(updated);
    }

    *VMWARE_FIFO_BOUNDS.lock() = (fifo_min, fifo_max);
    VMWARE_IO_BASE.store(io_base, Ordering::Release);
    VMWARE_FIFO_READY.store(1, Ordering::Release);

    crate::log_info!(
        "[DISPLAY] adapter=VMware SVGA II id={:#x} io={:#x} caps={:#x} vram={} mapped={} fifo={}..{} boot={}x{} pitch={} offset={}",
        svga_id,
        io_base,
        caps,
        vram_bytes,
        mapped,
        fifo_min,
        fifo_max,
        boot_w,
        boot_h,
        pitch,
        fb_offset
    );
    true
}

/// Push an `SVGA_CMD_UPDATE` dirty-rectangle notification when running on VMware SVGA II,
/// or `TRANSFER_TO_HOST_2D` + `RESOURCE_FLUSH` on virtio-gpu.
/// No-op on QEMU std VGA, VirtualBox VBoxVGA, and bare-metal VBE/GOP framebuffers
/// (writing the LFB displays immediately there).
pub fn flush_rect(x: usize, y: usize, w: usize, h: usize) {
    if w == 0 || h == 0 {
        return;
    }
    if crate::virtio_gpu::active() {
        crate::virtio_gpu::flush_rect(x, y, w, h);
        return;
    }
    if VMWARE_FIFO_READY.load(Ordering::Acquire) == 0 {
        return;
    }
    let io_base = VMWARE_IO_BASE.load(Ordering::Acquire);
    if io_base == 0 {
        return;
    }
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        let min = fifo_read(FIFO_MIN);
        let max = fifo_read(FIFO_MAX);
        let next = fifo_read(FIFO_NEXT_CMD);
        if min < 16 || max <= min + 20 || next < min || next + 20 > max || (next - min) % 4 != 0 {
            return;
        }
        let after = if next + 20 >= max { min } else { next + 20 };

        let mut spins = 0u32;
        loop {
            let stop = fifo_read(FIFO_STOP);
            let full = if next < stop {
                next + 20 >= stop
            } else if next > stop {
                after == stop
            } else {
                false
            };
            if !full {
                break;
            }
            svga_write(io_base, SVGA_REG_SYNC, 1);
            let _ = svga_read(io_base, SVGA_REG_BUSY);
            spins += 1;
            if spins > 100_000 {
                return;
            }
            core::hint::spin_loop();
        }

        fifo_write(next, SVGA_CMD_UPDATE);
        fifo_write(next + 4, x as u32);
        fifo_write(next + 8, y as u32);
        fifo_write(next + 12, w as u32);
        fifo_write(next + 16, h as u32);
        fence(Ordering::SeqCst);
        fifo_write(FIFO_NEXT_CMD, after);
        fence(Ordering::SeqCst);
        svga_write(io_base, SVGA_REG_SYNC, 1);
    });
}

/// Called before process page tables are cloned, using the existing kernel mapper.
/// `physical_memory_offset` là offset ánh xạ toàn bộ bộ nhớ vật lý (từ boot_info),
/// dùng để duyệt bảng trang khi bật Write-Combining (PAT) cho framebuffer.
pub fn init(
    boot: &mut bootloader_api::BootInfo,
    mapper: &mut x86_64::structures::paging::OffsetPageTable<'_>,
    physical_memory_offset: Option<u64>,
) {
    let Some(fb) = boot.framebuffer.as_mut() else {
        return;
    };
    *BOOT_FB.lock() = Some(fb.info());

    // Theo dõi xem framebuffer LFB thực tế đã được dùng chưa (bỏ qua virtio-gpu:
    // driver đó vẽ vào backing buffer riêng, không phải LFB VRAM).
    let mut lfb_used = false;

    // Lưu ý P2: VirtualBox VMSVGA mạo danh 15AD:0405 (VMware SVGA II) nên nhánh
    // dưới đây tự bao phủ cả VMSVGA; 80EE:CAFE là thiết bị Guest Service của VBox,
    // không phải GPU. I/O base của VMSVGA nằm ở 0xd010 (khác VMware Workstation).
    if let Some(vmware_dev) = crate::pci::find(0x15ad, 0x0405) {
        if init_vmware(vmware_dev, fb, mapper) {
            lfb_used = true;
        }
    }
    // virtio-gpu (P1): cần ở trước DISPI vì khi QEMU chạy `-vga std -device virtio-gpu-pci`
    // cả hai đều hiện diện; người dùng thêm virtio là muốn dùng virtio.
    if !lfb_used && crate::virtio_gpu::init(fb, mapper) {
        if let Some(info) = crate::virtio_gpu::boot_info() {
            *BOOT_FB.lock() = Some(info);
        }
        return; // virtio dùng backing buffer riêng -> không áp PAT vào LFB
    }
    if !lfb_used && !available() {
        crate::log_info!(
            "[DISPLAY] native VBE/GOP framebuffer={}x{} stride={} bpp={} byte_len={}",
            fb.info().width,
            fb.info().height,
            fb.info().stride,
            fb.info().bytes_per_pixel,
            fb.info().byte_len
        );
        lfb_used = true;
    }
    if !lfb_used {
        let Some(device) =
            crate::pci::find(0x1234, 0x1111).or_else(|| crate::pci::find(0x80ee, 0xbeef))
        else {
            return;
        };
        let bar = device.read(0x10);
        if bar & 1 != 0 || bar & 6 != 0 {
            return;
        } // Current supported devices have a 32-bit memory BAR.
        let physical = (bar & !15) as u64;
        let virtual_start = VirtAddr::from_ptr(fb.buffer());
        if mapper.translate_addr(virtual_start) != Some(PhysAddr::new(physical)) {
            return;
        }
        // QEMU register 0xA is VIDEO_MEMORY_64K. On VBoxVGA that same 16-bit
        // register reports the monitor count (usually 1), NOT video memory.
        let is_vbox = device.read(0) == 0xbeef_80ee;
        let video_bytes = if is_vbox { vbox_video_bytes() } else { read(10) as usize * 65536 };
        crate::log_info!("[DISPLAY] adapter={} id={:04X} vram={} boot={}x{} mapped={}",
            if is_vbox {"VBoxVGA"} else {"QEMU VGA"}, read(0), video_bytes,
            fb.info().width, fb.info().height, fb.info().byte_len);
        if let Some(len) = extend_framebuffer_mapping(
            mapper,
            virtual_start,
            physical,
            fb.buffer().len(),
            video_bytes,
        ) {
            if len > fb.buffer().len() {
                crate::serial_println!(
                    "[DISPLAY] framebuffer mapped bytes={} id={:x}",
                    len,
                    read(0)
                );
            }
        }
        lfb_used = true;
    }

    // Bật Write-Combining (PAT) cho framebuffer VRAM trước khi vẽ logo boot,
    // giúp hết lằn quét từ trên xuống trên phần cứng thật.
    if lfb_used {
        if let Some(offset) = physical_memory_offset {
            let offset = VirtAddr::new(offset);
            unsafe {
                let _ = crate::memory::set_framebuffer_write_combining(
                    offset,
                    VirtAddr::from_ptr(fb.buffer()),
                    mapped_len(fb.buffer().len()),
                );
            }
        }
    }
}

pub fn mapped_len(original: usize) -> usize {
    original.max(MAPPED_LEN.load(Ordering::Acquire))
}

/// Slice VRAM cho `GuiCanvas`: khi virtio-gpu hoạt động, trả về backing buffer
/// tĩnh của driver (canvas vẽ vào đây rồi `flush_rect` DMA lên host);
/// ngược lại trả về LFB của bootloader như cũ.
pub fn canvas_vram(fb_buffer: *mut u8, fb_len: usize) -> &'static mut [u8] {
    if let Some(vram) = crate::virtio_gpu::canvas_vram() {
        return vram;
    }
    unsafe { core::slice::from_raw_parts_mut(fb_buffer, mapped_len(fb_len)) }
}

pub fn current_boot_info(fallback: FrameBufferInfo) -> FrameBufferInfo {
    BOOT_FB.lock().unwrap_or(fallback)
}

fn read(index: u16) -> u16 {
    unsafe {
        Port::<u16>::new(0x1ce).write(index);
        Port::<u16>::new(0x1cf).read()
    }
}
fn write(index: u16, value: u16) {
    unsafe {
        Port::<u16>::new(0x1ce).write(index);
        Port::<u16>::new(0x1cf).write(value);
    }
}
fn available() -> bool {
    (crate::pci::find(0x1234, 0x1111).is_some() || crate::pci::find(0x80ee, 0xbeef).is_some())
        && matches!(read(0), 0xb0c0..=0xb0c5 | 0xbe00..=0xbe03)
}

/// VBox's 32-bit read returns bytes (legacy interface); CFG returns a selected
/// configuration value instead. Restore both selectors after querying VRAM.
fn vbox_video_bytes() -> usize {
    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        if read(0) == 0xbe03 {
            let selection = read(12);
            write(12, 1); // VBE_DISPI_CFG_ID_VRAM_SIZE
            Port::<u16>::new(0x1ce).write(12);
            let bytes = Port::<u32>::new(0x1cf).read() as usize;
            write(12, selection);
            bytes
        } else {
            Port::<u32>::new(0x1cf).read() as usize
        }
    })
}

fn set_mode_vmware(
    io_base: u16,
    canvas: &mut GuiCanvas,
    width: usize,
    height: usize,
) -> Result<(), &'static str> {
    let base_len = match width
        .checked_mul(height)
        .and_then(|v| v.checked_mul(4))
    {
        Some(v) => v,
        None => {
            crate::log_warn!(
                "[DISPLAY] set_mode VMware req={}x{}: vượt giới hạn bộ đệm (overflow)",
                width,
                height
            );
            return Err("Độ phân giải vượt giới hạn bộ đệm.");
        }
    };
    if base_len > canvas.vram.len() || base_len > canvas.back_buf.len() {
        crate::log_warn!(
            "[DISPLAY] set_mode VMware req={}x{}: vượt khả năng framebuffer (vram={} back_buf={} need={})",
            width,
            height,
            canvas.vram.len(),
            canvas.back_buf.len(),
            base_len
        );
        return Err("Chế độ này vượt khả năng framebuffer đã ánh xạ.");
    }
    let (fifo_min, fifo_max) = *VMWARE_FIFO_BOUNDS.lock();
    if fifo_min == 0 || fifo_max <= fifo_min {
        crate::log_warn!(
            "[DISPLAY] set_mode VMware req={}x{}: FIFO chưa sẵn sàng",
            width,
            height
        );
        return Err("VMware SVGA II FIFO chưa sẵn sàng.");
    }

    let vram_size = unsafe { svga_read(io_base, SVGA_REG_VRAM_SIZE) } as usize;
    if base_len > vram_size {
        crate::log_warn!(
            "[DISPLAY] set_mode VMware req={}x{}: VRAM không đủ (vram={} need={})",
            width,
            height,
            vram_size,
            base_len
        );
        return Err("VRAM của VMware SVGA II không đủ cho độ phân giải đã chọn.");
    }

    x86_64::instructions::interrupts::without_interrupts(|| unsafe {
        let max_w = svga_read(io_base, SVGA_REG_MAX_WIDTH) as usize;
        let max_h = svga_read(io_base, SVGA_REG_MAX_HEIGHT) as usize;
        if (max_w > 0 && width > max_w) || (max_h > 0 && height > max_h) {
            crate::log_warn!(
                "[DISPLAY] set_mode VMware req={}x{}: vượt MAX_WIDTH/MAX_HEIGHT (max={}x{})",
                width,
                height,
                max_w,
                max_h
            );
            return Err("Chế độ này vượt độ phân giải tối đa của VMware SVGA II.");
        }

        let old_w = svga_read(io_base, SVGA_REG_WIDTH);
        let old_h = svga_read(io_base, SVGA_REG_HEIGHT);
        let old_bpp = svga_read(io_base, SVGA_REG_BITS_PER_PIXEL);

        svga_write(io_base, SVGA_REG_SYNC, 1);
        for _ in 0..100_000 {
            if svga_read(io_base, SVGA_REG_BUSY) == 0 {
                break;
            }
            core::hint::spin_loop();
        }
        VMWARE_FIFO_READY.store(0, Ordering::Release);
        svga_write(io_base, SVGA_REG_CONFIG_DONE, 0);
        svga_write(io_base, SVGA_REG_ENABLE, 0);
        svga_write(io_base, SVGA_REG_WIDTH, width as u32);
        svga_write(io_base, SVGA_REG_HEIGHT, height as u32);
        svga_write(io_base, SVGA_REG_BITS_PER_PIXEL, 32);
        svga_write(io_base, SVGA_REG_ENABLE, 1);

        let actual_w = svga_read(io_base, SVGA_REG_WIDTH) as usize;
        let actual_h = svga_read(io_base, SVGA_REG_HEIGHT) as usize;
        let actual_bpp = svga_read(io_base, SVGA_REG_BITS_PER_PIXEL);
        let pitch = svga_read(io_base, SVGA_REG_BYTES_PER_LINE) as usize;
        let fb_offset = svga_read(io_base, SVGA_REG_FB_OFFSET) as usize;
        let total_bytes = height.saturating_mul(pitch);

        if actual_w != width
            || actual_h != height
            || actual_bpp != 32
            || fb_offset != 0
            || pitch < width * 4
            || pitch % 4 != 0
            || total_bytes > canvas.vram.len()
            || total_bytes > canvas.back_buf.len()
        {
            crate::log_warn!(
                "[DISPLAY] set_mode VMware req={}x{}: phần cứng từ chối (actual={}x{} pitch={} total={} vram={} back_buf={})",
                width,
                height,
                actual_w,
                actual_h,
                pitch,
                total_bytes,
                canvas.vram.len(),
                canvas.back_buf.len()
            );
            svga_write(io_base, SVGA_REG_ENABLE, 0);
            svga_write(io_base, SVGA_REG_WIDTH, old_w);
            svga_write(io_base, SVGA_REG_HEIGHT, old_h);
            svga_write(io_base, SVGA_REG_BITS_PER_PIXEL, old_bpp);
            svga_write(io_base, SVGA_REG_ENABLE, 1);
            vmware_reset_fifo_ring(io_base, fifo_min, fifo_max);
            VMWARE_FIFO_READY.store(1, Ordering::Release);
            return Err("Card màn hình VMware SVGA II từ chối độ phân giải đã chọn.");
        }

        let red_mask = svga_read(io_base, SVGA_REG_RED_MASK);
        let blue_mask = svga_read(io_base, SVGA_REG_BLUE_MASK);
        let pixel_format = if red_mask == 0xff && blue_mask == 0xff_0000 {
            PixelFormat::Rgb
        } else {
            PixelFormat::Bgr
        };

        vmware_reset_fifo_ring(io_base, fifo_min, fifo_max);
        VMWARE_FIFO_READY.store(1, Ordering::Release);

        canvas.saved_pos = None;
        canvas.saved_phys_pos = None;
        canvas.saved_phys_size = None;
        canvas.info.width = width;
        canvas.info.height = height;
        canvas.info.stride = pitch / 4;
        canvas.info.bytes_per_pixel = 4;
        canvas.info.pixel_format = pixel_format;
        canvas.info.byte_len = total_bytes;
        canvas.active_len = total_bytes;
        // VMware reprogram output résolution → vật lý == logic, không cần scale.
        canvas.phys_w = width;
        canvas.phys_h = height;
        canvas.phys_stride = pitch / 4;
        canvas.wallpaper_cached = false;
        Ok(())
    })
}

pub fn set_mode(canvas: &mut GuiCanvas, width: usize, height: usize) -> Result<(), &'static str> {
    let result = set_mode_inner(canvas, width, height);
    if result.is_ok() {
        // stride/width/height (và có thể cả base) đã đổi: cập nhật đường khẩn
        // để màn hình lỗi không tính địa chỉ dòng theo thông số cũ.
        sync_emergency_screen(canvas);
        // Direct Physical Rendering: nếu khung vật lý lớn hơn viewport logic (máy thật chạy
        // dưới native, ví dụ 4K→1440/1080), vẽ trực tiếp ở độ phân giải vật lý rồi chép 1:1.
        let is_direct = canvas.phys_w > canvas.info.width
            || canvas.phys_h > canvas.info.height;
        canvas.direct_phys = is_direct;
        // Đổi độ phân giải (và có thể bật/tắt direct_phys) làm hỏng cache hình nền:
        // wallpaper_buf phải được dựng lại khớp thông số mới.
        canvas.invalidate_wallpaper_cache();
        crate::text::configure_scaled_font(
            canvas.info.width,
            canvas.info.height,
            canvas.phys_w,
            canvas.phys_h,
        );
        if is_direct {
            crate::log_info!(
                "[DISPLAY] Direct physical render: logic {}x{} -> vật lý {}x{}, font TTF động",
                canvas.info.width,
                canvas.info.height,
                canvas.phys_w,
                canvas.phys_h
            );
        }
    }
    result
}

fn set_mode_inner(canvas: &mut GuiCanvas, width: usize, height: usize) -> Result<(), &'static str> {
    if width % 8 != 0 {
        crate::log_warn!(
            "[DISPLAY] set_mode req={}x{}: chiều rộng không chia hết cho 8",
            width,
            height
        );
        return Err("Chiều rộng phải chia hết cho 8.");
    }
    let vmware_io = VMWARE_IO_BASE.load(Ordering::Acquire);
    if vmware_io != 0 {
        return set_mode_vmware(vmware_io, canvas, width, height);
    }
    if crate::virtio_gpu::active() {
        return crate::virtio_gpu::set_mode(canvas, width, height);
    }
    if !available() {
        // Real PC GPU (Intel/AMD/NVIDIA VBE/GOP without Bochs DISPI ports):
        // allow switching to any preset viewport fitting inside the native boot framebuffer
        // (supports both 24bpp and 32bpp VBE/GOP modes as well as hardware stride padding).
        let Some(boot_fb) = *BOOT_FB.lock() else {
            crate::log_warn!(
                "[DISPLAY] set_mode req={}x{}: không hỗ trợ đổi độ phân giải (không có boot_fb)",
                width,
                height
            );
            return Err("Card màn hình chưa hỗ trợ đổi độ phân giải.");
        };
        if width > boot_fb.width || height > boot_fb.height {
            crate::log_warn!(
                "[DISPLAY] set_mode req={}x{}: lớn hơn khung VBE gốc (boot={}x{})",
                width,
                height,
                boot_fb.width,
                boot_fb.height
            );
            return Err("Chế độ này lớn hơn khung hình VBE gốc của máy thật.");
        }
        let hw_len = canvas
            .vram
            .len()
            .min(canvas.back_buf.len())
            .min(boot_fb.byte_len);
        let needed = height
            .saturating_sub(1)
            .saturating_mul(boot_fb.stride)
            .saturating_add(width)
            .saturating_mul(boot_fb.bytes_per_pixel);
        if needed > hw_len {
            crate::log_warn!(
                "[DISPLAY] set_mode req={}x{}: vượt khả năng khung hình (need={} hw_len={} boot={}x{} stride={} bpp={})",
                width,
                height,
                needed,
                hw_len,
                boot_fb.width,
                boot_fb.height,
                boot_fb.stride,
                boot_fb.bytes_per_pixel
            );
            return Err("Chế độ này vượt khả năng framebuffer đã ánh xạ.");
        }
        canvas.saved_pos = None;
        canvas.saved_phys_pos = None;
        canvas.saved_phys_size = None;
        canvas.back_buf[..hw_len].fill(0);
        canvas.vram[..hw_len].fill(0);
        canvas.info = boot_fb;
        canvas.info.width = width;
        canvas.info.height = height;
        // HiDPI 2×: info giữ kích thước logic, phys giữ kích thước vật lý của boot fb.
        canvas.phys_w = boot_fb.width;
        canvas.phys_h = boot_fb.height;
        canvas.phys_stride = boot_fb.stride;
        canvas.active_len = hw_len;
        return Ok(());
    }
    let len = match width.checked_mul(height).and_then(|v| v.checked_mul(4)) {
        Some(v) => v,
        None => {
            crate::log_warn!(
                "[DISPLAY] set_mode req={}x{}: vượt giới hạn bộ đệm (overflow)",
                width,
                height
            );
            return Err("Độ phân giải vượt giới hạn bộ đệm.");
        }
    };
    if len > canvas.vram.len() || len > canvas.back_buf.len() {
        crate::log_warn!(
            "[DISPLAY] set_mode req={}x{}: vượt khả năng framebuffer (mapped={} back_buf={} need={})",
            width,
            height,
            canvas.vram.len(),
            canvas.back_buf.len(),
            len
        );
        return Err("Chế độ này vượt khả năng framebuffer đã ánh xạ.");
    }
    x86_64::instructions::interrupts::without_interrupts(|| {
        let old = [
            read(1),
            read(2),
            read(3),
            read(4),
            read(6),
            read(8),
            read(9),
        ];
        write(4, 0);
        write(1, width as u16);
        write(2, height as u16);
        write(3, 32);
        write(6, width as u16);
        write(8, 0);
        write(9, 0);
        write(4, 0x41); // ENABLED | LFB_ENABLED
        if read(1) != width as u16
            || read(2) != height as u16
            || read(3) != 32
            || read(6) != width as u16
            || read(4) & 1 == 0
        {
            write(4, 0);
            for (index, value) in [1, 2, 3, 6, 8, 9]
                .into_iter()
                .zip([old[0], old[1], old[2], old[4], old[5], old[6]])
            {
                write(index, value);
            }
            write(4, old[3]);
            crate::log_warn!(
                "[DISPLAY] set_mode req={}x{}: bỏ chấp nhận độ phân giải (DISPI)",
                width,
                height
            );
            return Err("Card màn hình từ chối độ phân giải đã chọn.");
        }
        canvas.saved_pos = None;
        canvas.saved_phys_pos = None;
        canvas.saved_phys_size = None;
        canvas.info.width = width;
        canvas.info.height = height;
        canvas.info.stride = width;
        canvas.info.bytes_per_pixel = 4;
        canvas.info.pixel_format = PixelFormat::Bgr;
        canvas.info.byte_len = len;
        canvas.active_len = len;
        // Bochs DISPI reprogram output résolution → vật lý == logic, không cần scale.
        canvas.phys_w = width;
        canvas.phys_h = height;
        canvas.phys_stride = width;
        Ok(())
    })
}

// ---- Thông báo khẩn lên màn hình (panic / exception trên máy thật) --------
//
// Cổng serial thường không nối khi chạy ISO trên máy thật: mọi đường chết
// (panic, #DF, #GP, #PF...) in thêm vài dòng thẳng vào framebuffer để chụp
// lại được. Chỉ dùng font 8x14 của UI, vẽ đè lên khung hình cuối cùng.

use spin::Mutex as EmergencyMutex;

struct EmergencyFb {
    base: u64,
    /// Số PIXEL mỗi dòng (đơn vị `FrameBufferInfo::stride` của bootloader_api),
    /// KHÔNG phải byte và có thể lớn hơn `width` khi phần cứng đệm dòng.
    stride: usize,
    width: usize,
    height: usize,
    bpp: usize,
    /// Số byte tối đa được phép ghi từ `base` (chặn ghi tràn framebuffer).
    byte_len: usize,
    bgr: bool,
}

static EMERGENCY_FB: EmergencyMutex<Option<EmergencyFb>> = EmergencyMutex::new(None);

/// Ghi chú framebuffer cho đường khẩn — gọi sau khi canvas dựng xong và LẠI sau
/// mỗi lần đổi độ phân giải (stride/width/height thay đổi theo chế độ mới).
pub fn arm_emergency_screen(base: *const u8, info: FrameBufferInfo) {
    *EMERGENCY_FB.lock() = Some(EmergencyFb {
        base: base as u64,
        stride: info.stride.max(info.width),
        width: info.width,
        height: info.height,
        bpp: info.bytes_per_pixel,
        byte_len: info.byte_len,
        bgr: matches!(info.pixel_format, bootloader_api::info::PixelFormat::Bgr),
    });
}

/// Đồng bộ lại đường khẩn với canvas hiện hành (sau `set_mode`).
pub fn sync_emergency_screen(canvas: &GuiCanvas) {
    let mut info = canvas.info;
    info.byte_len = info.byte_len.min(canvas.vram.len());
    arm_emergency_screen(canvas.vram.as_ptr(), info);
}

/// Offset byte của pixel (x, y): `(y * stride + x) * bpp`, stride tính bằng
/// pixel. Trả `None` nếu ngoài biên hoặc tràn số hoặc vượt `byte_len`.
fn emergency_offset(fb: &EmergencyFb, x: usize, y: usize) -> Option<usize> {
    if x >= fb.width || y >= fb.height || fb.bpp < 3 {
        return None;
    }
    let offset = y
        .checked_mul(fb.stride)?
        .checked_add(x)?
        .checked_mul(fb.bpp)?;
    (offset.checked_add(fb.bpp)? <= fb.byte_len).then_some(offset)
}

fn emergency_pixel(fb: &EmergencyFb, x: usize, y: usize, r: u8, g: u8, b: u8) {
    let Some(offset) = emergency_offset(fb, x, y) else {
        return;
    };
    let ptr = (fb.base + offset as u64) as *mut u8;
    unsafe {
        if fb.bgr {
            ptr.write_volatile(b);
            ptr.add(1).write_volatile(g);
            ptr.add(2).write_volatile(r);
        } else {
            ptr.write_volatile(r);
            ptr.add(1).write_volatile(g);
            ptr.add(2).write_volatile(b);
        }
        if fb.bpp >= 4 {
            ptr.add(3).write_volatile(255);
        }
    }
}

/// Vẽ tối đa 4 dòng thông báo khẩn trong khung góc trái trên màn hình.
/// Mỗi điểm glyph vẽ thành khối 2x2 pixel có trộn alpha theo `intensity` để
/// giữ đúng nét gốc và rõ dấu tiếng Việt khi chụp ảnh máy thật. Nền khung màu
/// xanh đậm (#102A43) thay vì đen thuần để chống lóa. Dùng đúng `stride` (tính
/// bằng pixel) và `bytes_per_pixel` thật của framebuffer qua `emergency_pixel`.
pub fn emergency_screen(lines: [&str; 4]) {
    let Some(fb) = EMERGENCY_FB.try_lock() else { return };
    let Some(fb) = fb.as_ref() else { return };

    const SCALE: usize = 2;            // mỗi điểm glyph = khối 2x2 pixel
    const LETTER_SPACING: usize = 1;   // gọn hơn để các chữ dễ đọc liền mạch
    const LINE_SPACING: usize = 6;     // khoảng cách giữa các dòng (px)
    const BORDER: usize = 4;           // độ dày khung viền vàng (px)

    let cw = crate::text::FONT_WIDTH;  // 8
    let ch = crate::text::FONT_HEIGHT; // 14
    let cell_w = cw * SCALE + LETTER_SPACING;  // 17
    let cell_h = ch * SCALE + LINE_SPACING;    // 34

    let start_x = BORDER + 24;
    let start_y = BORDER + 20;

    let bg = (0x10u8, 0x2A, 0x43);     // xanh đậm #102A43
    let border = (0xE8u8, 0x8A, 0x3A); // vàng cam viền
    let fg = (0xF2u8, 0xF2, 0xF2);     // trắng chữ

    // Tô nền xanh toàn màn hình + viền vàng sát 4 mép (tự khớp mọi độ phân giải).
    for y in 0..fb.height {
        for x in 0..fb.width {
            let is_border = y < BORDER
                || y + BORDER >= fb.height
                || x < BORDER
                || x + BORDER >= fb.width;
            let (r, g, b) = if is_border { border } else { bg };
            emergency_pixel(fb, x, y, r, g, b);
        }
    }

    // Vẽ chữ có trộn alpha theo `intensity` để giữ đúng nét gốc và rõ dấu tiếng Việt.
    let max_cols = fb.width.saturating_sub(start_x + BORDER + 16) / cell_w;
    let max_rows = fb.height.saturating_sub(start_y + BORDER + 12) / cell_h;
    for (row, line) in lines.iter().take(max_rows).enumerate() {
        let base_y = start_y + row * cell_h;
        for (col, c) in crate::text::cells(line).take(max_cols).enumerate() {
            let glyph = crate::text::font_glyph(c).or_else(|| crate::text::font_glyph('?'));
            let Some(glyph) = glyph else { continue };
            let base_x = start_x + col * cell_w;
            for (glyph_row, pixels) in glyph.chunks_exact(cw).enumerate() {
                let y = base_y + glyph_row * SCALE;
                for (bit, &intensity) in pixels.iter().enumerate() {
                    if intensity == 0 {
                        continue;
                    }
                    let alpha = intensity as u16;
                    let inv = 255 - alpha;
                    let r = ((fg.0 as u16 * alpha + bg.0 as u16 * inv) / 255) as u8;
                    let g = ((fg.1 as u16 * alpha + bg.1 as u16 * inv) / 255) as u8;
                    let b = ((fg.2 as u16 * alpha + bg.2 as u16 * inv) / 255) as u8;

                    let x = base_x + bit * SCALE;
                    for sy in 0..SCALE {
                        for sx in 0..SCALE {
                            emergency_pixel(fb, x + sx, y + sy, r, g, b);
                        }
                    }
                }
            }
        }
    }
}