//! Hộp thoại nhập một dòng văn bản (OK / Hủy).
//!
//! Dùng cho Đổi tên (Rename) và Tạo thư mục mới (New Folder) trong Easy Explorer.
//! Không cấp phát heap: tiêu đề, nhãn và nội dung nhập vào bộ đệm cố định.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::i18n;
use crate::ps2::{InputEvent, KeyEvent};
use crate::text;
use crate::theme;
use crate::ui::geom::Rect;

const TITLE_CAP: usize = 96;
const PROMPT_CAP: usize = 256;
const INPUT_CAP: usize = 256;
const PAD: usize = 24;
const BTN_H: usize = 32;
const BTN_GAP: usize = 10;
const BTN_MIN_W: usize = 96;

/// Chuỗi UTF-8 cố định, cắt ở ranh giới ký tự nếu quá dài.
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

    fn clear(&mut self) {
        self.len = 0;
    }

    /// Chèn ký tự `c` tại vị trí con trỏ. Trả `false` nếu-buffer đầy.
    fn insert_char(&mut self, cursor: &mut usize, c: char) -> bool {
        let mut bytes = [0u8; 4];
        let b = c.encode_utf8(&mut bytes).as_bytes();
        if self.len + b.len() > N {
            return false;
        }
        // Dịch phần đuôi sang phải để chừa chỗ tại con trỏ (xử lý đúng vùng chồng lấp).
        self.bytes.copy_within(*cursor..self.len, *cursor + b.len());
        self.bytes[*cursor..*cursor + b.len()].copy_from_slice(b);
        self.len += b.len();
        *cursor += b.len();
        true
    }

    /// Xóa ký tự trước con trỏ (Backspace). Dùng `text::previous` để lùi về
    /// ranh giới UTF-8 trước con trỏ (xử lý đúng dấu tổ hợp tiếng Việt).
    fn backspace(&mut self, cursor: &mut usize) {
        if *cursor == 0 || self.len == 0 {
            return;
        }
        let cut = text::previous(&self.bytes[..self.len], *cursor);
        if cut < *cursor {
            let drop = *cursor - cut;
            self.bytes.copy_within(*cursor..self.len, cut);
            self.len -= drop;
            *cursor = cut;
        }
    }

    /// Xóa ký tự tại con trỏ (Delete). Dùng `text::next` để tiến đến ranh
    /// giới UTF-8 sau con trỏ.
    fn delete(&mut self, cursor: &mut usize) {
        if *cursor >= self.len || self.len == 0 {
            return;
        }
        let cut = text::next(&self.bytes[..self.len], *cursor);
        if cut > *cursor {
            let drop = cut - *cursor;
            self.bytes.copy_within(cut..self.len, *cursor);
            self.len -= drop;
        }
    }
}

/// Kết quả khi đóng hộp thoại nhập.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum InputDialogResult {
    Ok,
    Cancel,
}

/// Hộp thoại nhập 1 dòng văn bản.
pub struct InputDialog {
    pub open: bool,
    pub confirmed: bool,
    pub cancelled: bool,
    title: FixedStr<TITLE_CAP>,
    prompt: FixedStr<PROMPT_CAP>,
    buf: FixedStr<INPUT_CAP>,
    cursor: usize,
    /// 0 = OK, 1 = Hủy.
    selected: usize,
}

impl InputDialog {
    pub const fn new() -> Self {
        Self {
            open: false,
            confirmed: false,
            cancelled: false,
            title: FixedStr::new(),
            prompt: FixedStr::new(),
            buf: FixedStr::new(),
            cursor: 0,
            selected: 0,
        }
    }

    /// Mở hộp thoại. `initial` là văn bản đã có trong ô (có thể rỗng).
    pub fn open(&mut self, title: &str, prompt: &str, initial: &str) {
        self.title.set(title);
        self.prompt.set(prompt);
        self.buf.set(initial);
        self.cursor = self.buf.len;
        self.selected = 0;
        self.confirmed = false;
        self.cancelled = false;
        self.open = true;
    }

    /// Đóng và reset trạng thái.
    pub fn close(&mut self) {
        self.open = false;
        self.confirmed = false;
        self.cancelled = false;
        self.selected = 0;
    }

    /// Văn bản hiện đang nhập.
    pub fn text(&self) -> &str {
        self.buf.text()
    }

    /// Sao chép văn bản nhập vào `out`, trả về số byte đã sao chép. Cắt đúng
    /// ranh giới UTF-8 và không ghi vượt quá `out`.
    pub fn copy_text(&self, out: &mut [u8]) -> usize {
        text::copy(self.buf.text(), out)
    }

    /// Khung cửa sổ trên màn hình kích thước `screen_w`/`screen_h`.
    fn layout(&self, screen_w: usize, screen_h: usize) -> Rect {
        let w = 520usize.min(screen_w.saturating_sub(32));
        let h = 220usize.min(screen_h.saturating_sub(32));
        let x = screen_w.saturating_sub(w) / 2;
        let y = screen_h.saturating_sub(h) / 2;
        Rect::new(x, y, w, h)
    }

    /// Xử lý sự kiện. Trả `true` nếu cần vẽ lại.
    pub fn handle(&mut self, event: InputEvent, screen_w: usize, screen_h: usize) -> bool {
        if !self.open {
            return false;
        }
        match event {
            InputEvent::Key(KeyEvent::Esc) => {
                self.cancelled = true;
                self.open = false;
                return true;
            }
            InputEvent::Key(KeyEvent::Enter) => {
                self.confirmed = true;
                self.open = false;
                return true;
            }
            InputEvent::Key(KeyEvent::Left) => {
                let cut = text::previous(&self.buf.bytes[..self.buf.len], self.cursor);
                if cut < self.cursor {
                    self.cursor = cut;
                }
                return true;
            }
            InputEvent::Key(KeyEvent::Right) => {
                let cut = text::next(&self.buf.bytes[..self.buf.len], self.cursor);
                if cut > self.cursor {
                    self.cursor = cut;
                }
                return true;
            }
            InputEvent::Key(KeyEvent::Home | KeyEvent::CtrlHome) => {
                self.cursor = 0;
                return true;
            }
            InputEvent::Key(KeyEvent::End | KeyEvent::CtrlEnd) => {
                self.cursor = self.buf.len;
                return true;
            }
            InputEvent::Key(KeyEvent::Backspace) => {
                self.buf.backspace(&mut self.cursor);
                return true;
            }
            InputEvent::Key(KeyEvent::Delete) => {
                self.buf.delete(&mut self.cursor);
                return true;
            }
            InputEvent::Key(KeyEvent::Char(c)) if !c.is_control() => {
                self.buf.insert_char(&mut self.cursor, c);
                return true;
            }
            InputEvent::Key(KeyEvent::Char('\t')) => {
                self.selected = 1 - self.selected;
                return true;
            }
            InputEvent::Key(KeyEvent::Char(' ')) => {
                if self.selected == 0 {
                    self.confirmed = true;
                    self.open = false;
                } else {
                    self.cancelled = true;
                    self.open = false;
                }
                return true;
            }
            InputEvent::MouseLeftClick(mx, my) => {
                let rect = Self::layout(self, screen_w, screen_h);
                // Click bên ngoài toàn bộ hộp thoại → hủy.
                if !rect.contains(mx, my) {
                    self.open = false;
                    self.cancelled = true;
                    return true;
                }
                // Hit-test hai nút OK / Hủy ở đáy hộp thoại.
                let btn_w = BTN_MIN_W;
                let total_w = btn_w * 2 + BTN_GAP;
                let start_x = rect.x + rect.w.saturating_sub(PAD).saturating_sub(total_w);
                let btn_y = rect.y + rect.h.saturating_sub(PAD).saturating_sub(BTN_H);
                let ok_rect = Rect::new(start_x, btn_y, btn_w, BTN_H);
                let cancel_rect =
                    Rect::new(start_x + btn_w + BTN_GAP, btn_y, btn_w, BTN_H);
                if ok_rect.contains(mx, my) {
                    self.confirmed = true;
                    self.open = false;
                    return true;
                }
                if cancel_rect.contains(mx, my) {
                    self.cancelled = true;
                    self.open = false;
                    return true;
                }
                return true;
            }
            _ => {}
        }
        false
    }

    /// Vẽ hộp thoại lên giữa màn hình.
    pub fn render(&mut self, canvas: &mut GuiCanvas, screen_w: usize, screen_h: usize) {
        if !self.open {
            return;
        }
        let rect = Self::layout(self, screen_w, screen_h);
        let (x, y, w, h) = (rect.x, rect.y, rect.w, rect.h);

        canvas.fill_rect(x, y, w, h, theme::DLG_SURFACE);
        canvas.draw_border(x, y, w, h, theme::DLG_BORDER);
        canvas.fill_rect(x, y, w, 46, theme::DLG_FOOTER);
        canvas.draw_text(x + PAD, y + 12, self.title.text(), theme::DLG_TEXT, theme::DLG_FOOTER);

        // Nhãn hướng dẫn.
        canvas.draw_text(x + PAD, y + 72, self.prompt.text(), theme::DLG_MUTED, theme::DLG_SURFACE);

        // Ô nhập.
        let box_y = y + 108;
        let box_h = 30;
        let box_w = w.saturating_sub(2 * PAD);
        canvas.fill_rect(x + PAD, box_y, box_w, box_h, theme::NEUTRAL_100);
        canvas.draw_border(x + PAD, box_y, box_w, box_h, theme::CONTROL_STROKE);
        let text = self.buf.text();
        canvas.draw_text(x + PAD + 8, box_y + 7, text, theme::NEUTRAL_900, theme::NEUTRAL_100);
        // Con trỏ nháy: self.cursor là byte offset luôn nằm đúng ranh giới UTF-8.
        let cursor_x = x + PAD + 8 + GuiCanvas::text_width(&text[..self.cursor]);
        if cursor_x < x + PAD + box_w - 4 {
            canvas.fill_rect(cursor_x, box_y + 6, 1, 18, theme::ACCENT);
        }

        // Nút OK / Hủy.
        let btn_w = BTN_MIN_W;
        let total_w = btn_w * 2 + BTN_GAP;
        let start_x = x + w.saturating_sub(PAD).saturating_sub(total_w);
        let btn_y = y + h.saturating_sub(PAD).saturating_sub(BTN_H);
        for (i, label) in [i18n::tr("OK"), i18n::tr("Hủy")].into_iter().enumerate() {
            let focused = self.selected == i;
            let bg = if focused { theme::BTN_PRIMARY } else { theme::BTN_SECONDARY };
            let fg = if focused { theme::WHITE } else { theme::DLG_TEXT };
            let bx = start_x + i * (btn_w + BTN_GAP);
            canvas.fill_round_rect(bx, btn_y, btn_w, BTN_H, theme::RADIUS_CONTROL, bg);
            canvas.stroke_round_rect(bx, btn_y, btn_w, BTN_H, theme::RADIUS_CONTROL, theme::NEUTRAL_600);
            let tw = GuiCanvas::text_width(label);
            canvas.draw_text(
                bx + (btn_w.saturating_sub(tw)) / 2,
                btn_y + BTN_H.saturating_sub(text::FONT_HEIGHT) / 2,
                label,
                fg,
                bg,
            );
        }
    }

}

impl Default for InputDialog {
    fn default() -> Self {
        Self::new()
    }
}
