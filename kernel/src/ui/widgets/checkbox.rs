//! Ô chọn (Checkbox) và công tрук (ToggleSwitch) dùng chung cho các app.
//! Không cấp phát heap.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::ps2::{InputEvent, KeyEvent};
use crate::text;
use crate::theme;
use crate::ui::geom::Rect;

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
}

impl Checkbox {
    pub const fn new(id: u32, label: &'static str) -> Self {
        Self { id, label, checked: false }
    }

    pub const fn with_state(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    pub fn on_event(&mut self, event: InputEvent, rect: Rect) -> Option<ToggleEvent> {
        match event {
            InputEvent::MouseLeftClick(mx, my) => {
                if rect.contains(mx, my) {
                    self.checked = !self.checked;
                    return Some(ToggleEvent { id: self.id, checked: self.checked });
                }
                None
            }
            InputEvent::Key(KeyEvent::Enter | KeyEvent::Char(' ')) => {
                self.checked = !self.checked;
                return Some(ToggleEvent { id: self.id, checked: self.checked });
            }
            _ => None,
        }
    }

    pub fn render(&self, canvas: &mut GuiCanvas, rect: Rect) {
        let size = 20;
        let box_x = rect.x;
        let box_y = rect.y.saturating_add(rect.h.saturating_sub(size) / 2);
        let checked = self.checked;

        canvas.fill_rect(box_x, box_y, size, size, theme::NEUTRAL_100);
        canvas.draw_border(box_x, box_y, size, size, theme::CONTROL_STROKE);
        if checked {
            canvas.fill_rect(box_x + 4, box_y + 4, size.saturating_sub(8), size.saturating_sub(8), theme::ACCENT);
            canvas.fill_rect(box_x + 7, box_y + 7, size.saturating_sub(14), size.saturating_sub(14), theme::WHITE);
        }

        let label = crate::i18n::tr(self.label);
        let tw = GuiCanvas::text_width(label);
        canvas.draw_text(
            box_x.saturating_add(size).saturating_add(8),
            rect.y.saturating_add(rect.h.saturating_sub(text::FONT_HEIGHT) / 2),
            label,
            theme::NEUTRAL_900,
            theme::NEUTRAL_100,
        );
        let _ = tw;
    }
}

/// Công tрук (toggle switch) trượt.
pub struct ToggleSwitch {
    pub id: u32,
    pub label: &'static str,
    pub checked: bool,
}

impl ToggleSwitch {
    pub const fn new(id: u32, label: &'static str) -> Self {
        Self { id, label, checked: false }
    }

    pub const fn with_state(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    pub fn on_event(&mut self, event: InputEvent, rect: Rect) -> Option<ToggleEvent> {
        match event {
            InputEvent::MouseLeftClick(mx, my) => {
                if rect.contains(mx, my) {
                    self.checked = !self.checked;
                    return Some(ToggleEvent { id: self.id, checked: self.checked });
                }
                None
            }
            InputEvent::Key(KeyEvent::Enter | KeyEvent::Char(' ')) => {
                self.checked = !self.checked;
                return Some(ToggleEvent { id: self.id, checked: self.checked });
            }
            _ => None,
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
        canvas.draw_border(track_x, track_y, track_w, track_h, theme::NEUTRAL_600);

        let knob_size = 16;
        let knob_x = if checked {
            track_x.saturating_add(track_w).saturating_sub(knob_size).saturating_sub(4)
        } else {
            track_x.saturating_add(4)
        };
        let knob_y = track_y.saturating_add((track_h.saturating_sub(knob_size)) / 2);
        canvas.fill_rect(knob_x, knob_y, knob_size, knob_size, theme::WHITE);
        canvas.draw_border(knob_x, knob_y, knob_size, knob_size, theme::NEUTRAL_600);

        let label = crate::i18n::tr(self.label);
        canvas.draw_text(
            track_x.saturating_add(track_w).saturating_add(10),
            rect.y.saturating_add(rect.h.saturating_sub(text::FONT_HEIGHT) / 2),
            label,
            theme::NEUTRAL_900,
            theme::NEUTRAL_100,
        );
    }
}
