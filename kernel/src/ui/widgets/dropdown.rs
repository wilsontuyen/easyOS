//! Menu thả xuống (Dropdown) dùng chung cho các app — chọn 1 giá trị trong danh sách.
//! Không cấp phát heap: danh sách tuỳ chọn là mảng `&'static str` cố định.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::theme;
use crate::text;
use crate::ui::geom::Rect;
use crate::ui::EventOutcome;
use crate::ui::input::{InputEvent, KeyEvent};

const MAX_ITEMS: usize = 8;
const DROPDOWN_H: usize = 28;
const ITEM_H: usize = 26;
const VISIBLE_ITEMS: usize = 4;

/// Sự kiện từ Dropdown: `id` và chỉ số mục được chọn mới.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DropdownEvent {
    pub id: u32,
    pub selected: usize,
}

/// Menu thả xuống.
pub struct Dropdown<'a> {
    pub id: u32,
    /// Nhãn hiển thị bên trái (có thể rỗng).
    pub label: &'a str,
    /// Danh sách tuỳ chọn (tối đa MAX_ITEMS).
    pub items: [&'a str; MAX_ITEMS],
    pub item_count: usize,
    /// Chỉ số mục đang chọn.
    pub selected: usize,
    /// Có đang mở danh sách không.
    pub open: bool,
    /// Chỉ số mục đang nhô (hover) trong danh sách.
    pub hover: Option<usize>,
    /// Cuộn trong danh sách (chỉ số mục đầu tiên hiển thị).
    pub scroll_start: usize,
    /// Giá trị `selected` trước khi bắt đầu chỉnh sửa (để Esc hoàn tác).
    pre_edit: usize,
}

impl<'a> Dropdown<'a> {
    pub fn new(id: u32, label: &'a str, items: [&'a str; MAX_ITEMS], item_count: usize, selected: usize) -> Self {
        let item_count = item_count.min(MAX_ITEMS);
        Self {
            id,
            label,
            items,
            item_count,
            selected: if item_count > 0 { selected.min(item_count - 1) } else { 0 },
            open: false,
            hover: None,
            scroll_start: 0,
            pre_edit: 0,
        }
    }

    /// Nhãn của mục đang chọn (đã dịch i18n khi đóng).
    pub fn selected_text(&self) -> &'a str {
        if self.item_count == 0 {
            ""
        } else {
            self.items[self.selected]
        }
    }

    /// Xử lý sự kiện. Trả `EventOutcome<DropdownEvent>` khi trạng thái thay đổi
    /// (mở/đóng/hover/chọn); `selected` trong event là chỉ số mục hiện tại.
    pub fn on_event(&mut self, event: InputEvent, rect: Rect) -> EventOutcome<DropdownEvent> {
        if !self.open {
            // Đóng: click vào vùng bấm mở danh sách.
            match event {
                InputEvent::MouseLeftClick(mx, my) => {
                    if rect.contains(mx, my) {
                        self.open = true;
                        self.pre_edit = self.selected;
                        self.hover = Some(self.selected);
                        return EventOutcome::consumed();
                    }
                    EventOutcome::none()
                }
                _ => EventOutcome::none(),
            }
        } else {
            // Mở: xử lý click chọn mục, click ngoài đóng, phím.
            match event {
                InputEvent::MouseLeftClick(mx, my) => {
                    // Click bên ngoài danh sách (dưới nút bấm) → đóng không chọn.
                    let list_y = rect.y.saturating_add(DROPDOWN_H);
                    let list_h = ITEM_H.saturating_mul(VISIBLE_ITEMS);
                    if mx >= rect.x && mx < rect.x.saturating_add(rect.w)
                        && my >= list_y && my < list_y.saturating_add(list_h)
                    {
                        let row = (my.saturating_sub(list_y)) / ITEM_H;
                        let index = self.scroll_start.saturating_add(row);
                        if index < self.item_count {
                            self.selected = index;
                            self.open = false;
                            self.hover = None;
                            self.scroll_start = 0;
                            return EventOutcome::event(DropdownEvent { id: self.id, selected: self.selected });
                        }
                    }
                    self.open = false;
                    self.hover = None;
                    self.scroll_start = 0;
                    EventOutcome::consumed()
                }
                InputEvent::MouseMove(mx, my) => {
                    let list_y = rect.y.saturating_add(DROPDOWN_H);
                    let list_h = ITEM_H.saturating_mul(VISIBLE_ITEMS);
                    let mut changed = false;
                    if mx >= rect.x && mx < rect.x.saturating_add(rect.w)
                        && my >= list_y && my < list_y.saturating_add(list_h)
                    {
                        let row = (my.saturating_sub(list_y)) / ITEM_H;
                        let index = self.scroll_start.saturating_add(row);
                        if index < self.item_count {
                            if self.hover != Some(index) {
                                self.hover = Some(index);
                                changed = true;
                            }
                        } else if self.hover.is_some() {
                            self.hover = None;
                            changed = true;
                        }
                    } else if self.hover.is_some() {
                        self.hover = None;
                        changed = true;
                    }
                    if changed {
                        EventOutcome::redraw_only()
                    } else {
                        EventOutcome::none()
                    }
                }
                InputEvent::Key(KeyEvent::Esc) => {
                    // Hoàn tác giá trị trước khi mở danh sách.
                    self.selected = self.pre_edit;
                    self.open = false;
                    self.hover = None;
                    self.scroll_start = 0;
                    EventOutcome::consumed()
                }
                InputEvent::Key(KeyEvent::Up) => {
                    if self.selected > 0 {
                        self.selected -= 1;
                    }
                    self.hover = Some(self.selected);
                    self.ensure_visible();
                    EventOutcome::consumed()
                }
                InputEvent::Key(KeyEvent::Down) => {
                    if self.selected + 1 < self.item_count {
                        self.selected += 1;
                    }
                    self.hover = Some(self.selected);
                    self.ensure_visible();
                    EventOutcome::consumed()
                }
                InputEvent::Key(KeyEvent::Enter) => {
                    self.open = false;
                    self.hover = None;
                    self.scroll_start = 0;
                    if self.item_count > 0 {
                        EventOutcome::event(DropdownEvent { id: self.id, selected: self.selected })
                    } else {
                        EventOutcome::consumed()
                    }
                }
                _ => EventOutcome::none(),
            }
        }
    }

    /// Đảm bảo mục chọn nằm trong vùng hiển thị.
    fn ensure_visible(&mut self) {
        if self.selected < self.scroll_start {
            self.scroll_start = self.selected;
        } else if self.selected >= self.scroll_start.saturating_add(VISIBLE_ITEMS) {
            self.scroll_start = self.selected.saturating_sub(VISIBLE_ITEMS).saturating_add(1);
        }
    }

    /// Vẽ dropdown. Khi `open`, vẽ danh sách tuỳ chọn dưới nút bấm.
    pub fn render(&self, canvas: &mut GuiCanvas, rect: Rect) {
        // Vùng nút bấm chính.
        let selected_text = if self.item_count == 0 {
            crate::i18n::tr("(trống)")
        } else {
            crate::i18n::tr(self.items[self.selected])
        };

        canvas.fill_rect(rect.x, rect.y, rect.w, DROPDOWN_H, theme::NEUTRAL_100);
        canvas.draw_border(rect.x, rect.y, rect.w, DROPDOWN_H, theme::CONTROL_STROKE);

        // Nhãn (nếu có), đã dịch i18n.
        if !self.label.is_empty() {
            let label = crate::i18n::tr(self.label);
            canvas.draw_text(
                rect.x.saturating_add(6),
                rect.y.saturating_add(DROPDOWN_H.saturating_sub(text::FONT_HEIGHT) / 2),
                label,
                theme::NEUTRAL_700,
                theme::NEUTRAL_100,
            );
        }

        // Giá trị đang chọn: clip theo không gian còn lại (trừ nhãn + mũi tên).
        let label_w = if self.label.is_empty() { 0 } else { 120 };
        let value_x = rect.x.saturating_add(6).saturating_add(label_w);
        let clip_w = rect
            .w
            .saturating_sub(6)
            .saturating_sub(label_w)
            .saturating_sub(26);
        canvas.draw_text_clipped(
            value_x,
            rect.y.saturating_add(DROPDOWN_H.saturating_sub(text::FONT_HEIGHT) / 2),
            selected_text,
            theme::NEUTRAL_900,
            theme::NEUTRAL_100,
            clip_w,
        );

        // Mũi tên mở/đóng góc phải.
        let arrow_x = rect.x.saturating_add(rect.w).saturating_sub(20);
        let arrow_y = rect.y.saturating_add(10);
        canvas.fill_rect(arrow_x, arrow_y, 3, 1, theme::NEUTRAL_600);
        canvas.fill_rect(arrow_x.saturating_sub(1), arrow_y.saturating_add(1), 5, 1, theme::NEUTRAL_600);
        canvas.fill_rect(arrow_x.saturating_sub(2), arrow_y.saturating_add(2), 7, 1, theme::NEUTRAL_600);

        if self.open {
            self.render_list(canvas, rect);
        }
    }

    fn render_list(&self, canvas: &mut GuiCanvas, rect: Rect) {
        let list_x = rect.x;
        let list_y = rect.y.saturating_add(DROPDOWN_H);
        let list_w = rect.w;
        let list_h = ITEM_H.saturating_mul(VISIBLE_ITEMS);

        // Nền + viền danh sách.
        canvas.fill_rect(list_x, list_y, list_w, list_h, theme::WHITE);
        canvas.draw_border(list_x, list_y, list_w, list_h, theme::CONTROL_STROKE);

        let end = (self.scroll_start.saturating_add(VISIBLE_ITEMS)).min(self.item_count);
        for i in self.scroll_start..end {
            let row_y = list_y.saturating_add(i.saturating_sub(self.scroll_start).saturating_mul(ITEM_H));
            let is_selected = i == self.selected;
            let is_hover = self.hover == Some(i);

            let row_bg = if is_selected {
                theme::ACCENT
            } else if is_hover {
                theme::ACCENT_SUBTLE
            } else {
                theme::WHITE
            };
            let text_fg = if is_selected { theme::WHITE } else { theme::NEUTRAL_900 };

            canvas.fill_rect(list_x + 2, row_y, list_w.saturating_sub(4), ITEM_H.saturating_sub(2), row_bg);
            canvas.draw_text_clipped(
                list_x + 8,
                row_y.saturating_add(ITEM_H.saturating_sub(text::FONT_HEIGHT) / 2),
                crate::i18n::tr(self.items[i]),
                text_fg,
                row_bg,
                list_w.saturating_sub(12),
            );
        }
    }
}
