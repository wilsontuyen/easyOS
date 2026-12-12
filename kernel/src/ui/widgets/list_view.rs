//! Danh sách nhiều dòng (ListView / TableView) — ruột chính của Easy Explorer
//! (danh sách tệp) và System Log (danh sách log).
//!
//! `ListView` chỉ quản lý trạng thái (chọn dòng, cuộn, thanh cuộn); chi tiết vẽ
//! mỗi dòng được giao cho caller qua closure `draw_row` của `render`, để widget
//! không bị coupled với dữ liệu tệp / log / cài đặt. Không cấp phát heap.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::scrollbar::{self, ScrollState};
use crate::theme;
use crate::timer;
use crate::ui::geom::Rect;
use crate::ui::input::{InputEvent, KeyEvent};
use crate::ui::EventOutcome;

/// Hướng di chuyển chọn dùng phím bàn.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum NavDir {
    Up,
    Down,
    PageUp,
    PageDown,
    Home,
    End,
}

/// Sự kiện ListView phát ra; caller quyết định làm gì với từng sự kiện.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ListViewEvent {
    /// Người dùng chọn dòng `index` (nhấn / Enter / click đơn).
    Selected(usize),
    /// Nhấn đúp vào dòng `index` trong khoảng thời gian ngả.
    DoubleClicked(usize),
    /// Vị trí cuộn thay đổi → cần vẽ lại toàn bộ danh sách.
    Scrolled,
}

/// Ngưỡng (ticks) giữa hai nhấn cùng dòng để tính là nhấn đúp (~240 ms tại 100 Hz).
const DOUBLE_CLICK_TICKS: u64 = 24;

/// Chiều rộng thanh cuộn (dùng chung hằng với `crate::scrollbar::WIDTH`).
const SCROLL_W: usize = crate::scrollbar::WIDTH;

/// Một danh sách nhiều dòng có chọn dòng, cuộn mượt và thanh cuộn chuẩn.
pub struct ListView {
    /// Tổng số dòng.
    pub total: usize,
    /// Chỉ số dòng đang chọn (kẹp trong [0, total)).
    pub selected: usize,
    /// Chỉ số dòng đầu tiên hiển thị.
    pub scroll_start: usize,
    /// Chiều cao một dòng (pixel).
    pub row_h: usize,
    /// Trạng thái thanh cuộn.
    scroll: ScrollState,
    /// Khi `false` không tô highlight dòng chọn (dùng cho danh sách chỉ đọc
    /// như System Log, không có khái niệm chọn dòng).
    selectable: bool,
    /// Dòng và thời điểm nhấn gần nhất (dùng phát hiện nhấn đúp).
    last_click: Option<(usize, u64)>,
}

impl Default for ListView {
    fn default() -> Self {
        Self::new()
    }
}

impl ListView {
    pub const fn new() -> Self {
        Self {
            total: 0,
            selected: 0,
            scroll_start: 0,
            row_h: 28,
            scroll: ScrollState::new(),
            selectable: true,
            last_click: None,
        }
    }

    /// Cập nhật tổng số dòng và kẹp `selected` / `scroll_start` về hợp lệ.
    pub fn set_total(&mut self, total: usize) {
        self.total = total;
        if self.total == 0 {
            self.selected = 0;
            self.scroll_start = 0;
        } else {
            self.selected = self.selected.min(self.total - 1);
            self.scroll_start = self.scroll_start.min(self.total.saturating_sub(1));
        }
    }

    /// Số dòng hiển thị được trong vùng cao `h`.
    pub fn visible_rows(&self, h: usize) -> usize {
        (h / self.row_h.max(1)).max(1)
    }

    /// Tắt/bật highlight dòng chọn (System Log dùng `false` cho danh sách chỉ đọc).
    pub const fn with_selectable(mut self, selectable: bool) -> Self {
        self.selectable = selectable;
        self
    }

    /// Đảm bảo dòng `index` nằm trong vùng hiển thị (cuộn đến nếu cần).
    pub fn ensure_visible(&mut self, index: usize, rows: usize) {
        if index >= self.total {
            return;
        }
        if index < self.scroll_start {
            self.scroll_start = index;
        } else if index >= self.scroll_start.saturating_add(rows) {
            self.scroll_start = index.saturating_sub(rows).saturating_add(1);
        }
        let max_start = self.total.saturating_sub(rows);
        self.scroll_start = self.scroll_start.min(max_start);
    }

    /// Cuộn một bước theo hướng `delta` (dùng cho rê chuột giữ nút lên/xuống thanh cuộn).
    /// Trả `true` nếu vị trí cuộn thay đổi.
    pub fn poll_hover(&mut self, delta: isize, total: usize, rows: usize) -> bool {
        let next = scrollbar::wheel(self.scroll_start, delta as i8, total, rows);
        if next != self.scroll_start {
            self.scroll_start = next;
            true
        } else {
            false
        }
    }

    /// Điều hướng bằng phím. Trả về sự kiện nếu chọn (và do đó cuộn) thay đổi.
    pub fn navigate(&mut self, dir: NavDir, rows: usize) -> EventOutcome<ListViewEvent> {
        if self.total == 0 {
            return EventOutcome::none();
        }
        let mut changed = false;
        match dir {
            NavDir::Up => {
                if self.selected > 0 {
                    self.selected -= 1;
                    changed = true;
                }
            }
            NavDir::Down => {
                if self.selected < self.total - 1 {
                    self.selected += 1;
                    changed = true;
                }
            }
            NavDir::Home => {
                if self.selected != 0 {
                    self.selected = 0;
                    changed = true;
                }
            }
            NavDir::End => {
                let last = self.total - 1;
                if self.selected != last {
                    self.selected = last;
                    changed = true;
                }
            }
            NavDir::PageUp => {
                let step = rows.saturating_sub(1).max(1);
                self.selected = self.selected.saturating_sub(step);
                changed = true;
            }
            NavDir::PageDown => {
                let step = rows.saturating_sub(1).max(1);
                self.selected = (self.selected + step).min(self.total - 1);
                changed = true;
            }
        }
        if changed {
            self.ensure_visible(self.selected, rows);
            EventOutcome::event(ListViewEvent::Selected(self.selected))
        } else {
            EventOutcome::none()
        }
    }

    /// Xử lý sự kiện chuột (move / click / up / wheel) trên vùng danh sách.
    /// `rect` là toàn bộ vùng ListView (bao gồm thanh cuộn bên phải).
    /// `content_h` là chiều cao phần nội dung dùng để tính số dòng hiển thị.
    pub fn on_event(
        &mut self,
        event: InputEvent,
        rect: Rect,
        content_h: usize,
    ) -> EventOutcome<ListViewEvent> {
        let rows = self.visible_rows(content_h);
        let sb_x = rect.x.saturating_add(rect.w.saturating_sub(SCROLL_W));

        match event {
            InputEvent::MouseMove(mx, my) => {
                let (moved, hover_changed) = self.scroll.on_move(
                    mx, my, sb_x, rect.y, rect.h, self.scroll_start, self.total, rows,
                );
                if let Some(next) = moved {
                    self.scroll_start = next;
                    return EventOutcome::event(ListViewEvent::Scrolled);
                }
                if hover_changed {
                    return EventOutcome::redraw_only();
                }
                EventOutcome::none()
            }
            InputEvent::MouseLeftClick(mx, my) => {
                // Thanh cuộn có ưu tiên.
                if let Some(next) = self.scroll.on_click(
                    mx, my, sb_x, rect.y, rect.h, self.scroll_start, self.total, rows,
                ) {
                    self.scroll_start = next;
                    return EventOutcome::event(ListViewEvent::Scrolled);
                }
                // Nhấn vào một dòng (vùng bên trái thanh cuộn, trong rect).
                if mx >= rect.x && mx < sb_x && self.total > 0 && my >= rect.y && my < rect.y.saturating_add(rect.h) {
                    let row = (my.saturating_sub(rect.y)) / self.row_h.max(1);
                    let index = self.scroll_start.saturating_add(row);
                    if index < self.total {
                        let now = timer::ticks();
                        let dbl = self.last_click.map_or(false, |(last_row, last_tick)| {
                            last_row == index && now.saturating_sub(last_tick) <= DOUBLE_CLICK_TICKS
                        });
                        self.last_click = Some((index, now));
                        self.selected = index;
                        self.ensure_visible(index, rows);
                        return if dbl {
                            EventOutcome::event(ListViewEvent::DoubleClicked(index))
                        } else {
                            EventOutcome::event(ListViewEvent::Selected(index))
                        };
                    }
                }
                EventOutcome::none()
            }
            InputEvent::MouseLeftUp(_, _) => {
                self.scroll.on_up();
                EventOutcome::none()
            }
            InputEvent::MouseWheel(mx, my, delta) => {
                // Chỉ cuộn nếu con trỏ đang nằm trong vùng danh sách.
                if !rect.contains(mx, my) {
                    return EventOutcome::none();
                }
                if delta == 0 {
                    return EventOutcome::none();
                }
                let step = if delta > 0 { 1i8 } else { -1i8 };
                let next = scrollbar::wheel(self.scroll_start, step, self.total, rows);
                if next != self.scroll_start {
                    self.scroll_start = next;
                    EventOutcome::event(ListViewEvent::Scrolled)
                } else {
                    EventOutcome::none()
                }
            }
            InputEvent::Key(key) => match key {
                KeyEvent::Up => self.navigate(NavDir::Up, rows),
                KeyEvent::Down => self.navigate(NavDir::Down, rows),
                KeyEvent::Home | KeyEvent::CtrlHome => self.navigate(NavDir::Home, rows),
                KeyEvent::End | KeyEvent::CtrlEnd => self.navigate(NavDir::End, rows),
                KeyEvent::PageUp => self.navigate(NavDir::PageUp, rows),
                KeyEvent::PageDown => self.navigate(NavDir::PageDown, rows),
                KeyEvent::Enter => {
                    if self.total > 0 {
                        EventOutcome::event(ListViewEvent::Selected(self.selected))
                    } else {
                        EventOutcome::none()
                    }
                }
                _ => EventOutcome::none(),
            },
            _ => EventOutcome::none(),
        }
    }

    /// Vẽ danh sách: nền, highlight dòng chọn (và zebra nhẹ), vẽ từng dòng qua
    /// `draw_row`, rồi vẽ thanh cuộn bên phải.
    /// `draw_row(canvas, index, row_rect, is_selected)` được gọi cho mỗi dòng
    /// nằm trong khoảng hiển thị và vẽ nội dung dòng đó (văn bản, biểu tượng…).
    pub fn render<F>(&self, canvas: &mut GuiCanvas, rect: Rect, mut draw_row: F)
    where
        F: FnMut(&mut GuiCanvas, usize, Rect, bool),
    {
        let content_w = rect.w.saturating_sub(SCROLL_W);
        // Nền toàn vùng danh sách.
        canvas.fill_rect(rect.x, rect.y, content_w, rect.h, theme::NEUTRAL_100);

        let rows = self.visible_rows(rect.h);
        if self.total == 0 {
            scrollbar::draw(canvas, Self::sb_x(rect), rect.y, rect.h, 0, 0, rows);
            return;
        }

        for i in 0..rows {
            let index = self.scroll_start.saturating_add(i);
            if index >= self.total {
                break;
            }
            let row_y = rect.y.saturating_add(i.saturating_mul(self.row_h));
            let row_rect = Rect::new(rect.x, row_y, content_w, self.row_h);
            let selected = index == self.selected;

            if selected && self.selectable {
                canvas.fill_rect(row_rect.x, row_rect.y, row_rect.w, row_rect.h, theme::SELECTION_SOFT);
                canvas.fill_rect(row_rect.x, row_rect.y, row_rect.w, 1, theme::ACCENT);
            } else if i % 2 == 1 {
                canvas.fill_rect(row_rect.x, row_rect.y, row_rect.w, row_rect.h, theme::NEUTRAL_50);
            }
            draw_row(canvas, index, row_rect, selected);
        }

        scrollbar::draw_with_state(
            canvas,
            Self::sb_x(rect),
            rect.y,
            rect.h,
            self.scroll_start,
            self.total,
            rows,
            self.scroll.hover,
        );
    }

    /// Vùng nhấn của thanh cuộn (trái của vùng thanh cuộn).
    fn sb_x(rect: Rect) -> usize {
        rect.x.saturating_add(rect.w.saturating_sub(SCROLL_W))
    }
}
