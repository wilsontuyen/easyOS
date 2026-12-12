//! Thanh tiến trình + nút Hủy cho thao tác I/O chậm (sao chép tệp lớn,
// định dạng ổ, quét thiết bị…).
//!
//! Cửa sổ này chặn tác vụ hiện tại cho đến khi xong hoặc người dùng bấm Hủy.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::ps2::{InputEvent, KeyEvent};
use crate::text;
use crate::theme;
use crate::ui::geom::Rect;

const CAP: usize = 160;
const W: usize = 420;
const H: usize = 160;
const PAD: usize = 24;
const BTN_H: usize = 32;
const RADIUS: usize = theme::RADIUS_CONTROL;

/// Chuỗi UTF-8 cố định cho tiêu đề / thông báo tiến trình.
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

/// Hộp thoại tiến trình.
pub struct ProgressDialog {
    pub open: bool,
    pub cancelled: bool,
    title: FixedStr<CAP>,
    message: FixedStr<CAP>,
    /// Tiến trình 0..=100.
    pub progress: u32,
}

impl ProgressDialog {
    pub const fn new() -> Self {
        Self {
            open: false,
            cancelled: false,
            title: FixedStr::new(),
            message: FixedStr::new(),
            progress: 0,
        }
    }

    /// Bắt đầu hiển thị tiến trình.
    pub fn start(&mut self, title: &str, message: &str) {
        self.title.set(title);
        self.message.set(message);
        self.progress = 0;
        self.cancelled = false;
        self.open = true;
    }

    /// Cập nhật tiến trình (0..=100).
    pub fn set_progress(&mut self, value: u32) {
        self.progress = value.min(100);
    }

    /// Đóng hộp thoại.
    pub fn close(&mut self) {
        self.open = false;
        self.cancelled = false;
    }

    /// Nút Hủy đã được bấm?
    pub fn is_cancelled(&self) -> bool {
        self.cancelled
    }

    /// Xử lý sự kiện chuột (nút Hủy). Trả `true` nếu cần vẽ lại.
    pub fn handle(&mut self, event: InputEvent, screen_w: usize, screen_h: usize) -> bool {
        if !self.open {
            return false;
        }
        let w = W.min(screen_w.saturating_sub(32));
        let h = H.min(screen_h.saturating_sub(32));
        let x = screen_w.saturating_sub(w) / 2;
        let y = screen_h.saturating_sub(h) / 2;
        let bar_y = y + 108;
        let bar_h = 20;
        let bar_w = w.saturating_sub(2 * PAD);
        let btn_w = 120usize.min(bar_w);
        let bx = x + w.saturating_sub(PAD).saturating_sub(btn_w);
        let by = bar_y.saturating_add(bar_h).saturating_add(14);
        let cancel_rect = Rect::new(bx, by, btn_w, BTN_H);

        match event {
            InputEvent::MouseLeftClick(mx, my) => {
                if cancel_rect.contains(mx, my) {
                    self.cancelled = true;
                    self.open = false;
                    return true;
                }
            }
            InputEvent::Key(KeyEvent::Esc) => {
                self.cancelled = true;
                self.open = false;
                return true;
            }
            _ => {}
        }
        false
    }

    /// Vẽ hộp thoại tiến trình giữa màn hình.
    pub fn render(&mut self, canvas: &mut GuiCanvas, screen_w: usize, screen_h: usize) {
        if !self.open {
            return;
        }
        let w = W.min(screen_w.saturating_sub(32));
        let h = H.min(screen_h.saturating_sub(32));
        let x = screen_w.saturating_sub(w) / 2;
        let y = screen_h.saturating_sub(h) / 2;
        let rect = Rect::new(x, y, w, h);

        canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, theme::DLG_SURFACE);
        canvas.draw_border(rect.x, rect.y, rect.w, rect.h, theme::DLG_BORDER);
        canvas.fill_rect(rect.x, rect.y, rect.w, 46, theme::DLG_FOOTER);
        canvas.draw_text(rect.x + PAD, rect.y + 12, self.title.text(), theme::DLG_TEXT, theme::DLG_FOOTER);

        canvas.draw_text(rect.x + PAD, rect.y + 72, self.message.text(), theme::DLG_MUTED, theme::DLG_SURFACE);

        // Thanh nền tiến trình.
        let bar_y = rect.y + 108;
        let bar_h = 20;
        let bar_w = rect.w.saturating_sub(2 * PAD);
        canvas.fill_rect(rect.x + PAD, bar_y, bar_w, bar_h, theme::NEUTRAL_300);
        let fill_w = bar_w.saturating_mul(self.progress as usize).saturating_div(100);
        if fill_w > 0 {
            canvas.fill_rect(rect.x + PAD, bar_y, fill_w, bar_h, theme::ACCENT);
        }

        // Phần trăm (viết thủ công để tránh `format!`, cần alloc).
        let mut pct_buf = [0u8; 8];
        let mut n = self.progress;
        let mut pos = 0;
        if n == 0 {
            pct_buf[pos] = b'0';
            pos += 1;
        } else {
            let mut tmp = [0u8; 4];
            let mut tlen = 0;
            while n > 0 {
                tmp[tlen] = b'0' + (n % 10) as u8;
                n /= 10;
                tlen += 1;
            }
            while tlen > 0 {
                tlen -= 1;
                pct_buf[pos] = tmp[tlen];
                pos += 1;
            }
        }
        pct_buf[pos] = b'%';
        pos += 1;
        let pct = core::str::from_utf8(&pct_buf[..pos]).unwrap_or("");
        let tw = GuiCanvas::text_width(pct);
        canvas.draw_text(
            rect.x + rect.w.saturating_sub(PAD).saturating_sub(tw),
            bar_y.saturating_sub(24),
            pct,
            theme::NEUTRAL_700,
            theme::DLG_SURFACE,
        );

        // Nút Hủy.
        let btn_w = 120usize.min(bar_w);
        let bx = rect.x + rect.w.saturating_sub(PAD).saturating_sub(btn_w);
        let by = bar_y.saturating_add(bar_h).saturating_add(14);
        canvas.fill_round_rect(bx, by, btn_w, BTN_H, RADIUS, theme::BTN_SECONDARY);
        canvas.stroke_round_rect(bx, by, btn_w, BTN_H, RADIUS, theme::NEUTRAL_600);
        let label = crate::i18n::tr("Hủy");
        let tw = GuiCanvas::text_width(label);
        canvas.draw_text(
            bx + (btn_w.saturating_sub(tw)) / 2,
            by + BTN_H.saturating_sub(text::FONT_HEIGHT) / 2,
            label,
            theme::DLG_TEXT,
            theme::BTN_SECONDARY,
        );
    }
}

impl Default for ProgressDialog {
    fn default() -> Self {
        Self::new()
    }
}
