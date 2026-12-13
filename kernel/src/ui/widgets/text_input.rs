//! Ô nhập văn bản một dòng (`TextInput`) dùng chung cho các app.
//! Không cấp phát heap: nội dung nhập vào bộ đệm cố định.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::text;
use crate::theme;
use crate::ui::fixed_str::FixedStr;
use crate::ui::geom::Rect;
use crate::ui::EventOutcome;
use crate::ui::SurfaceTone;
use crate::ui::input::{InputEvent, KeyEvent};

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
    /// Giai bề mặt: Dark dùng nền dialog tối, chữ DLG_TEXT; Light giữ neutrale.
    tone: SurfaceTone,
}

impl<const N: usize> TextInput<N> {
    pub const fn new() -> Self {
        Self {
            buf: FixedStr::new(),
            cursor: 0,
            placeholder: "",
            focused: false,
            tone: SurfaceTone::Light,
        }
    }

    /// Đặt placeholder (hiện khi ô chưa nhập).
    pub const fn with_placeholder(mut self, placeholder: &'static str) -> Self {
        self.placeholder = placeholder;
        self
    }

    /// Đặt giai bề mặt (Light / Dark) để phù hợp với cửa sổ hoặc hộp thoại chứa.
    pub const fn with_tone(mut self, tone: SurfaceTone) -> Self {
        self.tone = tone;
        self
    }

    /// Nội dung hiện tại.
    pub fn text(&self) -> &str {
        self.buf.text()
    }

    /// Đặt nội dung (dùng khi khởi tạo từ giá trị đã có).
    pub fn set_text(&mut self, s: &str) {
        self.buf.set(s);
        self.cursor = self.buf.len();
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

    /// Xử lý sự kiện nhập. `rect` là toàn bộ vùng ô nhập (dùng hit-test click
    /// focus). Trả `EventOutcome<TextInputEvent>` với `event` nếu nội dung
    /// thay đổi hoặc người dùng nhấn Enter; `redraw` nếu cần vẽ lại con trỏ.
    pub fn on_event(&mut self, event: InputEvent, rect: Rect) -> EventOutcome<TextInputEvent> {
        match event {
            InputEvent::MouseLeftClick(mx, my) => {
                if rect.contains(mx, my) {
                    if !self.focused {
                        self.focused = true;
                        self.cursor = self.buf.len();
                        EventOutcome::consumed()
                    } else {
                        EventOutcome::consumed()
                    }
                } else if self.focused {
                    self.focused = false;
                    EventOutcome::redraw_only()
                } else {
                    EventOutcome::none()
                }
            }
            InputEvent::Key(KeyEvent::Left) => {
                if !self.focused {
                    return EventOutcome::none();
                }
                let cut = self.buf.prev_cursor(self.cursor);
                if cut < self.cursor {
                    self.cursor = cut;
                }
                EventOutcome::consumed()
            }
            InputEvent::Key(KeyEvent::Right) => {
                if !self.focused {
                    return EventOutcome::none();
                }
                let cut = self.buf.next_cursor(self.cursor);
                if cut > self.cursor {
                    self.cursor = cut;
                }
                EventOutcome::consumed()
            }
            InputEvent::Key(KeyEvent::Home | KeyEvent::CtrlHome) => {
                if !self.focused {
                    return EventOutcome::none();
                }
                self.cursor = 0;
                EventOutcome::consumed()
            }
            InputEvent::Key(KeyEvent::End | KeyEvent::CtrlEnd) => {
                if !self.focused {
                    return EventOutcome::none();
                }
                self.cursor = self.buf.len();
                EventOutcome::consumed()
            }
            InputEvent::Key(KeyEvent::Backspace) => {
                if !self.focused {
                    return EventOutcome::none();
                }
                self.buf.backspace(&mut self.cursor);
                EventOutcome::event(TextInputEvent::Changed)
            }
            InputEvent::Key(KeyEvent::Delete) => {
                if !self.focused {
                    return EventOutcome::none();
                }
                self.buf.delete(&mut self.cursor);
                EventOutcome::event(TextInputEvent::Changed)
            }
            InputEvent::Key(KeyEvent::Char(c)) if !c.is_control() => {
                if !self.focused {
                    return EventOutcome::none();
                }
                self.buf.insert_char(&mut self.cursor, c);
                EventOutcome::event(TextInputEvent::Changed)
            }
            InputEvent::Key(KeyEvent::Enter) => {
                if !self.focused {
                    return EventOutcome::none();
                }
                EventOutcome::event(TextInputEvent::Submitted)
            }
            InputEvent::Key(KeyEvent::Char('\t')) => {
                // Tab: bỏ focus (caller xử lý chuyển focus).
                if self.focused {
                    self.focused = false;
                    EventOutcome::redraw_only()
                } else {
                    EventOutcome::none()
                }
            }
            _ => EventOutcome::none(),
        }
    }

    /// Vẽ ô nhập. `rect` là toàn bộ vùng (viền + nền).
    pub fn render(&self, canvas: &mut GuiCanvas, rect: Rect) {
        let (bg, stroke, fg) = match self.tone {
            SurfaceTone::Dark => {
                let bg = theme::DLG_FOOTER;
                let stroke = if self.focused {
                    theme::ACCENT
                } else {
                    theme::DLG_BORDER
                };
                let fg = theme::DLG_TEXT;
                (bg, stroke, fg)
            }
            SurfaceTone::Light => {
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
                let fg = theme::NEUTRAL_900;
                (bg, stroke, fg)
            }
        };

        let r = theme::RADIUS_CONTROL;
        canvas.fill_round_rect(rect.x, rect.y, rect.w, rect.h, r, bg);
        canvas.stroke_round_rect(rect.x, rect.y, rect.w, rect.h, r, stroke);

        let text = self.buf.text();
        let display = if text.is_empty() && !self.focused {
            self.placeholder
        } else {
            text
        };
        let fg = if text.is_empty() && !self.focused {
            theme::NEUTRAL_500
        } else {
            fg
        };

        let pad = 6;
        let text_x = rect.x.saturating_add(pad);
        let text_y = rect.y.saturating_add(rect.h.saturating_sub(text::FONT_HEIGHT) / 2);
        let avail = rect.w.saturating_sub(pad * 2).saturating_sub(4);
        canvas.draw_text_clipped(text_x, text_y, display, fg, bg, avail);

        // Con trỏ nháy khi focus (hiện cả khi ô chưa có ký tự).
        if self.focused {
            let cursor_x = text_x.saturating_add(GuiCanvas::text_width(&text[..self.cursor]));
            if cursor_x < rect.x.saturating_add(rect.w).saturating_sub(4) {
                let cy = rect.y.saturating_add(4);
                let ch = rect.h.saturating_sub(8);
                canvas.fill_rect(cursor_x, cy, 1, ch, theme::ACCENT);
            }
        }
    }
}
