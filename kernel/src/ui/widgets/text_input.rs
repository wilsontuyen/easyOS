//! Ô nhập văn bản một dòng (`TextInput`) dùng chung cho các app.
//! Không cấp phát heap: nội dung nhập vào bộ đệm cố định.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::ps2::{InputEvent, KeyEvent};
use crate::text;
use crate::theme;
use crate::ui::geom::Rect;

/// Chuỗi UTF-8 cố định cho nội dung ô nhập.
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

    /// Chèn ký tự `c` tại vị trí con trỏ. Trả `false` nếu buffer đầy.
    fn insert_char(&mut self, cursor: &mut usize, c: char) -> bool {
        let mut bytes = [0u8; 4];
        let b = c.encode_utf8(&mut bytes).as_bytes();
        if self.len + b.len() > N {
            return false;
        }
        self.bytes.copy_within(*cursor..self.len, *cursor + b.len());
        self.bytes[*cursor..*cursor + b.len()].copy_from_slice(b);
        self.len += b.len();
        *cursor += b.len();
        true
    }

    /// Xóa ký tự trước con trỏ (Backspace).
    fn backspace(&mut self, cursor: &mut usize) {
        if *cursor == 0 || self.len == 0 {
            return;
        }
        let text = core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("");
        let mut cut = *cursor;
        while cut > 0 && !text.is_char_boundary(cut) {
            cut -= 1;
        }
        if cut == *cursor {
            return;
        }
        let drop = *cursor - cut;
        self.bytes.copy_within(*cursor..self.len, cut);
        self.len -= drop;
        *cursor = cut;
    }

    /// Xóa ký tự tại con trỏ (Delete).
    fn delete(&mut self, cursor: &mut usize) {
        if *cursor >= self.len || self.len == 0 {
            return;
        }
        let text = core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("");
        let mut cut = *cursor;
        while cut < self.len && !text.is_char_boundary(cut) {
            cut += 1;
        }
        if cut == *cursor {
            return;
        }
        let drop = cut - *cursor;
        self.bytes.copy_within(cut..self.len, *cursor);
        self.len -= drop;
    }
}

/// Sự kiện từ TextInput.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TextInputEvent {
    /// Nội dung đã thay đổi (người dùng đang nhập).
    Changed,
    /// Nhấn Enter → xác nhận nội dung.
    Submitted,
}

/// Ô nhập 1 dòng văn bản.
pub struct TextInput<const N: usize = 64> {
    buf: FixedStr<N>,
    cursor: usize,
    /// Placeholder hiện khi ô trống và không focus.
    placeholder: &'static str,
    /// Có focus không.
    focused: bool,
}

impl<const N: usize> TextInput<N> {
    pub const fn new() -> Self {
        Self {
            buf: FixedStr::new(),
            cursor: 0,
            placeholder: "",
            focused: false,
        }
    }

    /// Đặt placeholder (hiện khi ô chưa nhập).
    pub const fn with_placeholder(mut self, placeholder: &'static str) -> Self {
        self.placeholder = placeholder;
        self
    }

    /// Nội dung hiện tại.
    pub fn text(&self) -> &str {
        self.buf.text()
    }

    /// Đặt nội dung (dùng khi khởi tạo từ giá trị đã có).
    pub fn set_text(&mut self, s: &str) {
        self.buf.set(s);
        self.cursor = self.buf.len;
    }

    /// Xóa nội dung.
    pub fn clear(&mut self) {
        self.buf.clear();
        self.cursor = 0;
    }

    /// Có focus không.
    pub fn set_focused(&mut self, focused: bool) {
        self.focused = focused;
    }

    /// Xử lý sự kiện nhập. Trả `Some(TextInputEvent)` nếu nội dung thay đổi
    /// hoặc người dùng nhấn Enter. Trả `true` nếu cần vẽ lại.
    pub fn on_event(&mut self, event: InputEvent) -> Option<TextInputEvent> {
        match event {
            InputEvent::Key(KeyEvent::Left) => {
                let text = self.buf.text();
                let mut cut = self.cursor;
                while cut > 0 && !text.is_char_boundary(cut) {
                    cut -= 1;
                }
                if cut < self.cursor {
                    self.cursor = cut;
                }
                return None;
            }
            InputEvent::Key(KeyEvent::Right) => {
                let text = self.buf.text();
                let mut cut = self.cursor;
                while cut < self.buf.len && !text.is_char_boundary(cut) {
                    cut += 1;
                }
                if cut > self.cursor {
                    self.cursor = cut;
                }
                return None;
            }
            InputEvent::Key(KeyEvent::Home | KeyEvent::CtrlHome) => {
                self.cursor = 0;
                return None;
            }
            InputEvent::Key(KeyEvent::End | KeyEvent::CtrlEnd) => {
                self.cursor = self.buf.len;
                return None;
            }
            InputEvent::Key(KeyEvent::Backspace) => {
                self.buf.backspace(&mut self.cursor);
                return Some(TextInputEvent::Changed);
            }
            InputEvent::Key(KeyEvent::Delete) => {
                self.buf.delete(&mut self.cursor);
                return Some(TextInputEvent::Changed);
            }
            InputEvent::Key(KeyEvent::Char(c)) if !c.is_control() => {
                self.buf.insert_char(&mut self.cursor, c);
                return Some(TextInputEvent::Changed);
            }
            InputEvent::Key(KeyEvent::Enter) => {
                return Some(TextInputEvent::Submitted);
            }
            InputEvent::Key(KeyEvent::Char('\t')) => {
                // Tab: bỏ focus (caller xử lý chuyển focus).
                return None;
            }
            _ => {}
        }
        None
    }

    /// Vẽ ô nhập. `rect` là toàn bộ vùng (viền + nền).
    pub fn render(&self, canvas: &mut GuiCanvas, rect: Rect) {
        let bg = if self.focused {
            theme::NEUTRAL_100
        } else {
            theme::NEUTRAL_200
        };
        let stroke = if self.focused {
            theme::ACCENT
        } else {
            theme::CONTROL_STROKE
        };

        canvas.fill_rect(rect.x, rect.y, rect.w, rect.h, bg);
        canvas.draw_border(rect.x, rect.y, rect.w, rect.h, stroke);

        let text = self.buf.text();
        let display = if text.is_empty() && !self.focused {
            self.placeholder
        } else {
            text
        };
        let fg = if text.is_empty() && !self.focused {
            theme::NEUTRAL_500
        } else {
            theme::NEUTRAL_900
        };

        let pad = 6;
        let text_x = rect.x.saturating_add(pad);
        let text_y = rect.y.saturating_add(rect.h.saturating_sub(text::FONT_HEIGHT) / 2);
        let avail = rect.w.saturating_sub(pad * 2).saturating_sub(4);
        canvas.draw_text_clipped(text_x, text_y, display, fg, bg, avail);

        // Con trỏ nháy khi focus.
        if self.focused && !text.is_empty() {
            let cursor_x = text_x.saturating_add(GuiCanvas::text_width(&text[..self.cursor]));
            if cursor_x < rect.x.saturating_add(rect.w).saturating_sub(4) {
                let cy = rect.y.saturating_add(4);
                let ch = rect.h.saturating_sub(8);
                canvas.fill_rect(cursor_x, cy, 1, ch, theme::ACCENT);
            }
        }
    }
}
