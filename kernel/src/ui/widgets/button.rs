//! Nút bấm Fluent (Primary / Secondary / Danger) — dùng chung cho thanh công
//! cụ của Explorer, System Log và các app sau ini.
//!
//! Nút không chứa hành động: caller ánh xạ `id` của `ButtonEvent` mà nó muốn.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::i18n;
use crate::text;
use crate::theme;
use crate::ui::geom::Rect;
use crate::ui::input::InputEvent;
use crate::ui::EventOutcome;

/// Biến thể màu của nút.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ButtonKind {
    /// Nút nhấn chính (xanh dương).
    #[default]
    Primary,
    /// Nút thường (xám).
    Secondary,
    /// Nút nguy hiểm (xóa / định dạng — đỏ).
    Danger,
}

/// Trạng thái trực quan của nút.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum ButtonState {
    #[default]
    Normal,
    Hover,
    Pressed,
    Disabled,
}

/// Kết quả khi người dùng kích hoạt nút.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ButtonEvent {
    pub id: u32,
}

/// Một nút bấm Fluent Dark. Caller tự quy positioning (`rect`) và ánh xạ
/// `id` của sự kiện trả về.
pub struct Button<'a> {
    pub id: u32,
    pub label: &'a str,
    pub kind: ButtonKind,
    pub state: ButtonState,
}

impl<'a> Button<'a> {
    pub fn new(id: u32, label: &'a str, kind: ButtonKind) -> Self {
        Self {
            id,
            label,
            kind,
            state: ButtonState::Normal,
        }
    }

    pub fn with_state(mut self, state: ButtonState) -> Self {
        self.state = state;
        self
    }

    pub fn set_state(&mut self, state: ButtonState) {
        self.state = state;
    }

    /// Xử lý sự kiện chuột. Trả về `EventOutcome<ButtonEvent>` khi nút được kích hoạt
    /// (nhấn trong vùng nút). Cập nhật `state` sang Hover/Pressed để render
    /// hiển thị hiệu ứng tương ứng.
    pub fn on_event(&mut self, event: InputEvent, rect: Rect) -> EventOutcome<ButtonEvent> {
        if matches!(self.state, ButtonState::Disabled) {
            return EventOutcome::none();
        }
        match event {
            InputEvent::MouseMove(mx, my) => {
                let inside = rect.contains(mx, my);
                if self.state == ButtonState::Pressed {
                    // Giữ nguyên Pressed khi rê chuột trong nút (không nhảy về Hover).
                    if inside {
                        EventOutcome::none()
                    } else {
                        self.state = ButtonState::Normal;
                        EventOutcome::redraw_only()
                    }
                } else {
                    let was_hover = matches!(self.state, ButtonState::Hover);
                    if inside && !was_hover {
                        self.state = ButtonState::Hover;
                        EventOutcome::redraw_only()
                    } else if !inside && was_hover {
                        self.state = ButtonState::Normal;
                        EventOutcome::redraw_only()
                    } else {
                        EventOutcome::none()
                    }
                }
            }
            InputEvent::MouseLeftClick(mx, my) => {
                if rect.contains(mx, my) {
                    self.state = ButtonState::Pressed;
                    EventOutcome::event(ButtonEvent { id: self.id })
                } else {
                    EventOutcome::none()
                }
            }
            InputEvent::MouseLeftUp(mx, my) => {
                if self.state == ButtonState::Pressed {
                    if rect.contains(mx, my) {
                        self.state = ButtonState::Hover;
                    } else {
                        self.state = ButtonState::Normal;
                    }
                    EventOutcome::redraw_only()
                } else {
                    EventOutcome::none()
                }
            }
            _ => EventOutcome::none(),
        }
    }

    /// Vẽ nút lên `canvas` trong vùng `rect`.
    pub fn render(&self, canvas: &mut GuiCanvas, rect: Rect) {
        let (base, top_hl, text) = match (self.kind, self.state) {
            (_, ButtonState::Disabled) => (
                theme::NEUTRAL_400,
                theme::NEUTRAL_500,
                theme::NEUTRAL_700,
            ),
            (ButtonKind::Primary, ButtonState::Pressed) => {
                (theme::ACCENT_DEEP, theme::ACCENT_MID, theme::WHITE)
            }
            (ButtonKind::Primary, ButtonState::Hover) => {
                (theme::ACCENT_MID, theme::ACCENT_LIGHT, theme::WHITE)
            }
            (ButtonKind::Primary, _) => {
                (theme::BTN_PRIMARY, theme::BTN_PRIMARY_TOP, theme::WHITE)
            }
            (ButtonKind::Secondary, ButtonState::Pressed) => {
                (theme::NEUTRAL_700, theme::NEUTRAL_800, theme::WHITE)
            }
            (ButtonKind::Secondary, ButtonState::Hover) => {
                (theme::NEUTRAL_500, theme::NEUTRAL_600, theme::WHITE)
            }
            (ButtonKind::Secondary, _) => {
                (theme::BTN_SECONDARY, theme::BTN_SECONDARY_TOP, theme::DLG_TEXT)
            }
            (ButtonKind::Danger, ButtonState::Pressed) => {
                (theme::CRITICAL_DARK, theme::CRITICAL, theme::WHITE)
            }
            (ButtonKind::Danger, ButtonState::Hover) => {
                (theme::CRITICAL_LIGHT, theme::ROSE_400, theme::WHITE)
            }
            (ButtonKind::Danger, _) => (theme::BTN_DANGER, theme::BTN_DANGER_TOP, theme::WHITE),
        };

        let r = theme::RADIUS_CONTROL;
        canvas.fill_round_rect(rect.x, rect.y, rect.w, rect.h, r, base);
        canvas.stroke_round_rect(rect.x, rect.y, rect.w, rect.h, r, theme::NEUTRAL_600);
        // Viền sáng kính 1px ở cạnh trên (hiệu ứng nổi Fluent).
        if self.state != ButtonState::Disabled {
            canvas.fill_rect(
                rect.x.saturating_add(r),
                rect.y.saturating_add(1),
                rect.w.saturating_sub(2 * r),
                1,
                top_hl,
            );
        }
        if self.state == ButtonState::Pressed {
            canvas.fill_rect_alpha(rect.x, rect.y, rect.w, rect.h, theme::BLACK, 30);
        }

        let txt = i18n::tr(self.label);
        let tw = GuiCanvas::text_width(txt);
        let pad = if tw + 10 <= rect.w { (rect.w - tw) / 2 } else { 6 };
        // Khi văn bản vừa khung (tw + 10 <= rect.w), `pad` đã để lề đều hai bên,
        // nên `avail` phải bằng `tw` để vẽ hết chữ. Trước đây `avail` bị trừ thêm 4
        // px (`rect.w - 2*pad - 4 = tw - 4`), làm `draw_text_clipped` mất một cell
        // cuối cùng (ví dụ "Sao chép" → "Sao ché") dù khung nút vẫn còn trống.
        let avail = if tw + 10 <= rect.w {
            tw
        } else {
            rect.w.saturating_sub(pad.saturating_mul(2)).saturating_sub(4)
        };
        let text_x = rect.x.saturating_add(pad);
        let text_y = rect
            .y
            .saturating_add(rect.h.saturating_sub(text::FONT_HEIGHT) / 2);
        canvas.draw_text_clipped(text_x, text_y, txt, text, base, avail);
    }
}
