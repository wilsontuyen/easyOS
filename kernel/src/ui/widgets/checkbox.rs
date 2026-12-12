//! Ô chọn (Checkbox) và công tắc (ToggleSwitch) dùng chung cho các app.
//! Không cấp phát heap.
//!
//! Mỗi điều khiển có cờ `focused`: phím Enter/Space chỉ tác dụng khi
//! `focused == true` (đặt bằng `set_focus` từ app khi click vào rect),
//! tránh việc nhiều checkbox cùng màn hình bật/tắt đồng loạt.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::text;
use crate::theme;
use crate::ui::geom::Rect;
use crate::ui::EventOutcome;
use crate::ui::input::{InputEvent, KeyEvent};

/// Sự kiện từ Checkbox/ToggleSwitch: `id` của điều khiển và trạng thái mới.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ToggleEvent {
    pub id: u32,
    pub checked: bool,
}

/// Ô chọn đánh dấu (checkbox vuông).
pub struct Checkbox {
    pub id: u32,
    pub label: &'static str,
    pub checked: bool,
    /// Chỉ phím Enter/Space khi `focused` mới bật/tắt.
    pub focused: bool,
}

impl Checkbox {
    pub const fn new(id: u32, label: &'static str) -> Self {
        Self { id, label, checked: false, focused: false }
    }

    pub const fn with_state(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    /// Bật/tắt focus bằng phím (app gọi khi điều hướng bàn phím).
    pub fn set_focus(&mut self, focused: bool) {
        self.focused = focused;
    }

    pub fn on_event(&mut self, event: InputEvent, rect: Rect) -> EventOutcome<ToggleEvent> {
        match event {
            InputEvent::MouseLeftClick(mx, my) => {
                if rect.contains(mx, my) {
                    self.focused = true;
                    self.checked = !self.checked;
                    return EventOutcome::event(ToggleEvent { id: self.id, checked: self.checked });
                }
                if self.focused {
                    self.focused = false;
                    EventOutcome::redraw_only()
                } else {
                    EventOutcome::none()
                }
            }
            InputEvent::Key(KeyEvent::Enter | KeyEvent::Char(' ')) if self.focused => {
                self.checked = !self.checked;
                EventOutcome::event(ToggleEvent { id: self.id, checked: self.checked })
            }
            _ => EventOutcome::none(),
        }
    }

    pub fn render(&self, canvas: &mut GuiCanvas, rect: Rect) {
        let size = 20;
        let box_x = rect.x;
        let box_y = rect.y.saturating_add(rect.h.saturating_sub(size) / 2);
        let checked = self.checked;

        canvas.fill_rect(box_x, box_y, size, size, theme::NEUTRAL_100);
        let stroke = if self.focused { theme::ACCENT } else { theme::CONTROL_STROKE };
        canvas.draw_border(box_x, box_y, size, size, stroke);
        if checked {
            canvas.fill_rect(box_x + 4, box_y + 4, size.saturating_sub(8), size.saturating_sub(8), theme::ACCENT);
            canvas.fill_rect(box_x + 7, box_y + 7, size.saturating_sub(14), size.saturating_sub(14), theme::WHITE);
        }

        // Nhãn được clip theo chiều rộng còn lại của rect (không tràn viền).
        let label = crate::i18n::tr(self.label);
        let label_x = box_x.saturating_add(size).saturating_add(8);
        let avail_w = rect.w.saturating_sub(size.saturating_add(8));
        if avail_w > 0 {
            canvas.draw_text_clipped(
                label_x,
                rect.y.saturating_add(rect.h.saturating_sub(text::FONT_HEIGHT) / 2),
                label,
                theme::NEUTRAL_900,
                theme::NEUTRAL_100,
                avail_w,
            );
        }
    }
}

/// Công tắc (toggle switch) trượt.
pub struct ToggleSwitch {
    pub id: u32,
    pub label: &'static str,
    pub checked: bool,
    /// Chỉ phím Enter/Space khi `focused` mới bật/tắt.
    pub focused: bool,
}

impl ToggleSwitch {
    pub const fn new(id: u32, label: &'static str) -> Self {
        Self { id, label, checked: false, focused: false }
    }

    pub const fn with_state(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    /// Bật/tắt focus bằng phím (app gọi khi điều hướng bàn phím).
    pub fn set_focus(&mut self, focused: bool) {
        self.focused = focused;
    }

    pub fn on_event(&mut self, event: InputEvent, rect: Rect) -> EventOutcome<ToggleEvent> {
        match event {
            InputEvent::MouseLeftClick(mx, my) => {
                if rect.contains(mx, my) {
                    self.focused = true;
                    self.checked = !self.checked;
                    return EventOutcome::event(ToggleEvent { id: self.id, checked: self.checked });
                }
                if self.focused {
                    self.focused = false;
                    EventOutcome::redraw_only()
                } else {
                    EventOutcome::none()
                }
            }
            InputEvent::Key(KeyEvent::Enter | KeyEvent::Char(' ')) if self.focused => {
                self.checked = !self.checked;
                EventOutcome::event(ToggleEvent { id: self.id, checked: self.checked })
            }
            _ => EventOutcome::none(),
        }
    }

    pub fn render(&self, canvas: &mut GuiCanvas, rect: Rect) {
        let track_w = 44;
        let track_h = 22;
        let track_x = rect.x;
        let track_y = rect.y.saturating_add(rect.h.saturating_sub(track_h) / 2);
        let checked = self.checked;

        let track_bg = if checked { theme::ACCENT } else { theme::NEUTRAL_300 };
        canvas.fill_rect(track_x, track_y, track_w, track_h, track_bg);
        let stroke = if self.focused { theme::ACCENT } else { theme::NEUTRAL_600 };
        canvas.draw_border(track_x, track_y, track_w, track_h, stroke);

        let knob_size = 16;
        let knob_x = if checked {
            track_x.saturating_add(track_w).saturating_sub(knob_size).saturating_sub(4)
        } else {
            track_x.saturating_add(4)
        };
        let knob_y = track_y.saturating_add((track_h.saturating_sub(knob_size)) / 2);
        canvas.fill_rect(knob_x, knob_y, knob_size, knob_size, theme::WHITE);
        canvas.draw_border(knob_x, knob_y, knob_size, knob_size, theme::NEUTRAL_600);

        // Nhãn được clip theo chiều rộng còn lại của rect.
        let label = crate::i18n::tr(self.label);
        let label_x = track_x.saturating_add(track_w).saturating_add(10);
        let avail_w = rect.w.saturating_sub(track_w.saturating_add(10));
        if avail_w > 0 {
            canvas.draw_text_clipped(
                label_x,
                rect.y.saturating_add(rect.h.saturating_sub(text::FONT_HEIGHT) / 2),
                label,
                theme::NEUTRAL_900,
                theme::NEUTRAL_100,
                avail_w,
            );
        }
    }
}
