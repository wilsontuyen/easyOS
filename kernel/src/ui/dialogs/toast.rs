//! Thông báo thoáng qua (Toast) — tự tắt sau 2–3 giây, không chặn người dùng.
//!
//! WindowManager sở hữu một hàng đợi Toast nhỏ và vẽ chúng ở góc dưới bên phải.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::text;
use crate::theme;
use crate::timer;
use crate::ui::geom::Rect;

const CAP: usize = 160;
const W: usize = 300;
const H: usize = 56;
const RADIUS: usize = theme::RADIUS_CONTROL;
const TASKBAR_HEIGHT: usize = 32;

/// Chuỗi UTF-8 cố định cho nội dung toast.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FixedStr<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> FixedStr<N> {
    const fn new() -> Self {
        Self { bytes: [0; N], len: 0 }
    }

    fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }

    fn set(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let n = text::prefix_len(s, bytes.len().min(N));
        self.bytes[..n].copy_from_slice(&bytes[..n]);
        self.len = n;
    }
}

/// Một thông báo thoáng qua.
pub struct Toast {
    pub visible: bool,
    msg: FixedStr<CAP>,
    start_tick: u64,
    /// Thời gian hiển thị (ticks, ~100 Hz).
    ttl_ticks: u64,
}

impl Toast {
    pub const fn new() -> Self {
        Self {
            visible: false,
            msg: FixedStr::new(),
            start_tick: 0,
            ttl_ticks: 0,
        }
    }

    /// Hiển thị thông báo `message` trong `seconds` giây.
    pub fn show(&mut self, message: &str, seconds: u64) {
        self.msg.set(message);
        self.start_tick = timer::ticks();
        self.ttl_ticks = seconds.saturating_mul(100);
        self.visible = true;
    }

    /// Gọi mỗi khung hình: tự ẩn khi hết thời gian. Trả `true` nếu vừa tắt.
    pub fn tick(&mut self) -> bool {
        if self.visible
            && self.ttl_ticks > 0
            && timer::ticks().saturating_sub(self.start_tick) >= self.ttl_ticks
        {
            self.visible = false;
            true
        } else {
            false
        }
    }

    /// Vẽ toast ở góc dưới bên phải màn hình (nếu còn hiển thị).
    pub fn render(&self, canvas: &mut GuiCanvas, screen_w: usize, screen_h: usize) {
        if !self.visible {
            return;
        }
        let x = screen_w.saturating_sub(W).saturating_sub(16);
        // Đặt trên Taskbar (đáy màn hình) chứ không đè lên nó.
        let y = screen_h.saturating_sub(H).saturating_sub(16).saturating_sub(TASKBAR_HEIGHT);
        let rect = Rect::new(x, y, W, H);

        canvas.fill_round_rect(rect.x, rect.y, rect.w, rect.h, RADIUS, theme::NEUTRAL_800);
        canvas.stroke_round_rect(rect.x, rect.y, rect.w, rect.h, RADIUS, theme::NEUTRAL_600);

        let msg = self.msg.text();
        // Clip nội dung theo chiều rộng hộp (trừ padding 2 bên) để thông báo dài không tràn.
        let avail_w = rect.w.saturating_sub(20);
        let tx = rect.x.saturating_add(10);
        let ty = rect.y.saturating_add(rect.h.saturating_sub(text::FONT_HEIGHT) / 2);
        canvas.draw_text_clipped(tx, ty, msg, theme::WHITE, theme::NEUTRAL_800, avail_w);
    }
}

impl Default for Toast {
    fn default() -> Self {
        Self::new()
    }
}
