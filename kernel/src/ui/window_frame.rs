//! Khung cửa sổ chuẩn dùng chung (`WindowFrame`) cho `crate::ui`.
//!
//! Cung cấp thanh tiêu đề + cụm nút Điều khiển (Thu nhỏ / Phóng to / Đóng)
//! và vùng kéo thả, dùng bởi các cửa sổ overlay (ví dụ: "Hỗ trợ từ xa")
//! thay vì mỗi app vẽ lại khung theo cách riêng.
//!
//! Ràng buộc của kernel: `no_std`, không heap, không giữ `spin::Mutex` khi
//! vẽ UI — trạng thái nút (hover/pressed) được caller giữ bên ngoài trong
//! `WindowFrameState` (Copy), widget này chỉ là pure function của `(frame,
//! flags, state, event)`.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::ps2::InputEvent;
use crate::theme;
use crate::ui::{Rect, SurfaceTone};

/// Chiều cao thanh tiêu đề, đồng bộ với `theme::TITLE_BAR_H` (34px) của
/// `EasyExplorer` / `EasyNotepad`.
pub const TITLE_BAR_H: usize = theme::TITLE_BAR_H;

const BORDER: usize = 1;
const CAPTION_BTN: usize = 26; // kích thước mỗi nút điều khiển
const CAPTION_RIGHT_PAD: usize = 4; // lề phải từ ranh phải cửa sổ đến nút đầu tiên
const CAPTION_BTN_GAP: usize = 2; // khoảng cách giữa hai nút liền nhau
const CAPTION_BTN_Y: usize = 3;

/// Cờ hiển thị các nút điều khiển trên thanh tiêu đề.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct WindowChromeFlags {
    pub closable: bool,
    pub minimizable: bool,
    pub maximizable: bool,
}

impl WindowChromeFlags {
    /// Cửa sổ chuẩn: toàn bộ nút Đóng / Thu nhỏ / Phóng to.
    pub const fn standard() -> Self {
        Self {
            closable: true,
            minimizable: true,
            maximizable: true,
        }
    }

    /// Hộp thoại: chỉ nút Đóng.
    pub const fn dialog() -> Self {
        Self {
            closable: true,
            minimizable: false,
            maximizable: false,
        }
    }

    /// Cửa sổ công cụ: Đóng + Thu nhỏ, không Phóng to.
    pub const fn tool_window() -> Self {
        Self {
            closable: true,
            minimizable: true,
            maximizable: false,
        }
    }
}

/// Một nút điều khiển trên thanh tiêu đề.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowChromeButton {
    Close,
    Maximize,
    Minimize,
}

/// Sự kiện mà khung cửa sổ phát ra sau một sự kiện đầu vào.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WindowFrameEvent {
    /// Không có sự kiện nghiệp vụ.
    None,
    /// Người dùng nhấn vào vùng kéo thanh tiêu đề: `(offset_x, offset_y)`
/// là khoảng cách từ con trỏ đến góc trên-trái của khung (để caller dịch
	/// cửa sổ theo con trỏ).
    StartDrag(usize, usize),
    /// Nhấn nút Đóng.
    Close,
    /// Nhấn nút Thu nhỏ.
    Minimize,
    /// Nhấn nút Phóng to / khôi phục.
    MaximizeToggle,
}

/// Kết quả bộ chia bố cục của một khung cửa sổ.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct WindowFrameLayout {
    /// Khung cửa sổ toàn bộ (bao gồm viền và thanh tiêu đề).
    pub frame: Rect,
    /// Thanh tiêu đề (cao `TITLE_BAR_H`, nằm ngay bên trong viền trên).
    pub title_bar: Rect,
    /// Vùng nội dung sạch bên dưới thanh tiêu đề (đã trừ viền).
    pub content: Rect,
    /// Vùng phép kéo cửa sổ (phần còn lại của thanh tiêu đề bên trái cụm nút).
    pub drag_area: Rect,
    pub btn_close: Option<Rect>,
    pub btn_maximize: Option<Rect>,
    pub btn_minimize: Option<Rect>,
}

/// Trạng thái trực quan của các nút điều khiển (giao diện, không phải dữ liệu
/// phiên) — caller giữ và truyền vào `render` / `on_event` mỗi khung hình.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct WindowFrameState {
    pub hovered: Option<WindowChromeButton>,
    pub pressed: Option<WindowChromeButton>,
    pub maximized: bool,
}

/// Namespace cho khung cửa sổ dùng chung (không có dữ liệu mỗi instance).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct WindowFrame;

impl WindowFrame {
    /// Chia bố cục `frame` thành thanh tiêu đề, vùng nội dung, vùng kéo và
	/// các rect nút điều khiển theo `flags`. Deterministic: cùng `(frame,
    /// flags)` luôn cho cùng kết quả, nên `render` và `on_event` có thể gọi
    /// riêng lẻ mà vẫn tương tác trên các vùng giống hệt nhau.
    pub fn layout(frame: Rect, flags: WindowChromeFlags) -> WindowFrameLayout {
        let inner = frame.inset(BORDER);
        let (title_bar, content) = inner.split_top(TITLE_BAR_H);

        let btn_y = title_bar.y.saturating_add(CAPTION_BTN_Y);
        let right = frame.x.saturating_add(frame.w);

        // Xếp nút từ phải sang trái: Close → Maximize → Minimize.
        // Mỗi nút rộng 26px, cách nhau 2px, lề phải 4px từ ranh cửa sổ.
        let mut next_x = right.saturating_sub(CAPTION_RIGHT_PAD);
        let btn_close = if flags.closable {
            let x = next_x.saturating_sub(CAPTION_BTN);
            next_x = x.saturating_sub(CAPTION_BTN_GAP);
            Some(Rect::new(x, btn_y, CAPTION_BTN, CAPTION_BTN))
        } else {
            None
        };
        let btn_maximize = if flags.maximizable {
            let x = next_x.saturating_sub(CAPTION_BTN);
            next_x = x.saturating_sub(CAPTION_BTN_GAP);
            Some(Rect::new(x, btn_y, CAPTION_BTN, CAPTION_BTN))
        } else {
            None
        };
        let btn_minimize = if flags.minimizable {
            let x = next_x.saturating_sub(CAPTION_BTN);
            next_x = x.saturating_sub(CAPTION_BTN_GAP);
            Some(Rect::new(x, btn_y, CAPTION_BTN, CAPTION_BTN))
        } else {
            None
        };

        // Vùng kéo: từ lề trái thanh tiêu đề đến cạnh trái của nút ngoài cùng
        // bên trái đang bật. Nếu không bật nút nào, kéo phủ toàn bộ thanh tiêu đề.
        let first_button_x = btn_minimize
            .map(|b| b.x)
            .or(btn_maximize.map(|b| b.x))
            .or(btn_close.map(|b| b.x))
            .unwrap_or(title_bar.x.saturating_add(title_bar.w));
        let drag_area = Rect::new(
            title_bar.x,
            title_bar.y,
            first_button_x.saturating_sub(title_bar.x),
            title_bar.h,
        );

        WindowFrameLayout {
            frame,
            title_bar,
            content,
            drag_area,
            btn_close,
            btn_maximize,
            btn_minimize,
        }
    }

    /// Vẽ khung cửa sổ hoàn chỉnh (viền bo góc, thanh tiêu đề, chữ tiêu đề
	/// cắt ngắt, cụm nút hiệu ứng hover/pressed). Trả về `WindowFrameLayout`
	/// để caller vẽ ruột cửa sổ vào `layout.content`.
    pub fn render(
        canvas: &mut GuiCanvas,
        frame: Rect,
        title: &str,
        flags: WindowChromeFlags,
        state: &WindowFrameState,
        tone: SurfaceTone,
        active: bool,
    ) -> WindowFrameLayout {
        let layout = Self::layout(frame, flags);
        let title_bar = layout.title_bar;

        let surface = match tone {
            SurfaceTone::Light => theme::WINDOW_BG,
            SurfaceTone::Dark => theme::DLG_SURFACE,
        };
        let title_bg = if active {
            theme::TITLE_BG_ACTIVE
        } else {
            theme::TITLE_BG_INACTIVE
        };
        let title_fg = if active {
            theme::TITLE_TEXT
        } else {
            theme::TITLE_TEXT_INACTIVE
        };
        let divider = match tone {
            SurfaceTone::Light => theme::NEUTRAL_200,
            SurfaceTone::Dark => theme::DLG_DIVIDER,
        };
        let stroke = if active {
            theme::WINDOW_STROKE_ACTIVE
        } else {
            theme::WINDOW_STROKE
        };

        // Vùng cửa sổ bo góc + viền ngoài.
        canvas.fill_round_rect(
            frame.x,
            frame.y,
            frame.w,
            frame.h,
            theme::RADIUS_WINDOW,
            surface,
        );

        // Thanh tiêu đề + đường phân cách dưới.
        canvas.fill_rect(title_bar.x, title_bar.y, title_bar.w, title_bar.h, title_bg);
        canvas.fill_rect(
            title_bar.x,
            title_bar.y.saturating_add(title_bar.h.saturating_sub(1)),
            title_bar.w,
            1,
            divider,
        );

        // Ký hiệu ứng dụng bên trái thanh tiêu đề.
        let glyph_fg = if active {
            theme::NEUTRAL_400
        } else {
            theme::NEUTRAL_500
        };
        canvas.fill_round_rect(
            title_bar.x.saturating_add(12),
            title_bar.y.saturating_add(9),
            16,
            12,
            2,
            glyph_fg,
        );

        // Chữ tiêu đề cắt ngắt trước khu vực kéo/cụm nút (không bao giờ đè
        // lên nút điều khiển).
        let text_x = title_bar.x.saturating_add(34);
        let avail = layout
            .drag_area
            .x
            .saturating_add(layout.drag_area.w)
            .saturating_sub(text_x);
        canvas.draw_text_clipped(text_x, title_bar.y.saturating_add(9), title, title_fg, title_bg, avail);

        // Cụm nút điều khiển (chỉ tô nền khi tương tác).
        Self::render_caption_button(
            canvas,
            layout.btn_close,
            WindowChromeButton::Close,
            state,
            title_bg,
            title_fg,
        );
        Self::render_caption_button(
            canvas,
            layout.btn_maximize,
            WindowChromeButton::Maximize,
            state,
            title_bg,
            title_fg,
        );
        Self::render_caption_button(
            canvas,
            layout.btn_minimize,
            WindowChromeButton::Minimize,
            state,
            title_bg,
            title_fg,
        );

        // Viền bo góc cửa sổ vẽ CUỐI CÙNG (sau thanh tiêu đề và divider) để
        // thanh tiêu đề không đè lên viền bo góc trên.
        canvas.stroke_round_rect(
            frame.x,
            frame.y,
            frame.w,
            frame.h,
            theme::RADIUS_WINDOW,
            stroke,
        );

        layout
    }

    /// Xử lý một sự kiện đầu vào đối với thanh tiêu đề/cụm nút. Cập nhật
    /// `state` (hover/pressed) và trả về sự kiện khung cửa sổ kèm cờ cần vẽ
	/// lại. Các nhấn vào vùng nội dung (ngoài thanh tiêu đề và nút) trả về
	/// `None` để caller tự xử lý nội dung của mình.
    pub fn on_event(
        event: InputEvent,
        frame: Rect,
        flags: WindowChromeFlags,
        state: &mut WindowFrameState,
    ) -> (WindowFrameEvent, bool) {
        let layout = Self::layout(frame, flags);
        match event {
            InputEvent::MouseMove(mx, my) => {
                let hovered = Self::button_at(mx, my, &layout);
                if hovered != state.hovered {
                    state.hovered = hovered;
                    (WindowFrameEvent::None, true)
                } else {
                    (WindowFrameEvent::None, false)
                }
            }
            InputEvent::MouseLeftClick(mx, my) => {
                if let Some(kind) = Self::button_at(mx, my, &layout) {
                    state.pressed = Some(kind);
                    return (
                        match kind {
                            WindowChromeButton::Close => WindowFrameEvent::Close,
                            WindowChromeButton::Maximize => WindowFrameEvent::MaximizeToggle,
                            WindowChromeButton::Minimize => WindowFrameEvent::Minimize,
                        },
                        true,
                    );
                }
                if layout.drag_area.contains(mx, my) {
                    let offset_x = mx.saturating_sub(frame.x);
                    let offset_y = my.saturating_sub(frame.y);
                    (WindowFrameEvent::StartDrag(offset_x, offset_y), true)
                } else {
                    (WindowFrameEvent::None, false)
                }
            }
            InputEvent::MouseLeftUp(_, _) => {
                if state.pressed.is_some() {
                    state.pressed = None;
                    (WindowFrameEvent::None, true)
                } else {
                    (WindowFrameEvent::None, false)
                }
            }
            _ => (WindowFrameEvent::None, false),
        }
    }

    /// Nút điều khiển nào đang nằm dưới con trỏ `(mx, my)` (chỉ trong dải
	///Vertical của thanh tiêu đề), hoặc `None`.
    fn button_at(
        mx: usize,
        my: usize,
        layout: &WindowFrameLayout,
    ) -> Option<WindowChromeButton> {
        let title_bar = layout.title_bar;
        if my < title_bar.y || my >= title_bar.y.saturating_add(title_bar.h) {
            return None;
        }
        if layout
            .btn_close
            .is_some_and(|r| r.contains(mx, my))
        {
            return Some(WindowChromeButton::Close);
        }
        if layout
            .btn_maximize
            .is_some_and(|r| r.contains(mx, my))
        {
            return Some(WindowChromeButton::Maximize);
        }
        if layout
            .btn_minimize
            .is_some_and(|r| r.contains(mx, my))
        {
            return Some(WindowChromeButton::Minimize);
        }
        None
    }

    /// Vẽ một nút điều khiển.
    /// - Bình thường (`!hovered && !pressed`): KHÔNG tô nền nút (hòa vào màu
    ///   thanh tiêu đề), nhưng VẪN vẽ ký hiệu bằng `title_fg` để nút luôn
    ///   nhìn thấy.
    /// - Hovered / pressed: tô nền + màu chữ tương ứng.
    fn render_caption_button(
        canvas: &mut GuiCanvas,
        rect: Option<Rect>,
        kind: WindowChromeButton,
        state: &WindowFrameState,
        title_bg: theme::Rgb,
        title_fg: theme::Rgb,
    ) {
        let Some(rect) = rect else {
            return;
        };
        let hovered = state.hovered == Some(kind);
        let pressed = state.pressed == Some(kind);

        // Vẽ ký hiệu nút luôn (màu title_fg khi bình thường).
        let glyph_fg = if hovered || pressed {
            match kind {
                WindowChromeButton::Close => {
                    if pressed {
                        theme::WHITE
                    } else {
                        theme::WHITE
                    }
                }
                _ => {
                    if pressed {
                        theme::TITLE_TEXT
                    } else {
                        theme::TITLE_TEXT
                    }
                }
            }
        } else {
            title_fg
        };

        match kind {
            WindowChromeButton::Close => {
                canvas.draw_close_glyph(rect.x, rect.y, CAPTION_BTN, glyph_fg);
            }
            WindowChromeButton::Minimize => {
                canvas.fill_rect(
                    rect.x.saturating_add(8),
                    rect.y.saturating_add(13),
                    10,
                    1,
                    glyph_fg,
                );
            }
            WindowChromeButton::Maximize => {
                if state.maximized {
                    // Đã phóng to: hình hai lớp liền kề.
                    canvas.fill_rect(
                        rect.x.saturating_add(10),
                        rect.y.saturating_add(7),
                        9,
                        9,
                        glyph_fg,
                    );
                    canvas.stroke_round_rect(
                        rect.x.saturating_add(7),
                        rect.y.saturating_add(10),
                        9,
                        9,
                        2,
                        glyph_fg,
                    );
                } else {
                    // Chưa phóng to: hình tròn đơn.
                    canvas.stroke_round_rect(
                        rect.x.saturating_add(8),
                        rect.y.saturating_add(8),
                        10,
                        10,
                        2,
                        glyph_fg,
                    );
                }
            }
        }

        // Chỉ tô nền nút khi tương tác (hover / pressed).
        if hovered || pressed {
            let (bg, _fg) = match kind {
                WindowChromeButton::Close => {
                    if pressed {
                        (theme::CRITICAL_DARK, theme::WHITE)
                    } else {
                        (theme::CAPTION_CLOSE_HOVER, theme::WHITE)
                    }
                }
                _ => {
                    if pressed {
                        (theme::NEUTRAL_300, theme::TITLE_TEXT)
                    } else {
                        (theme::CAPTION_HOVER, theme::TITLE_TEXT)
                    }
                }
            };
            canvas.fill_round_rect(rect.x, rect.y, rect.w, rect.h, theme::RADIUS_CONTROL, bg);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_frame() -> Rect {
        Rect::new(100, 100, 400, 300)
    }

    #[test]
    fn layout_standard_flags() {
        let frame = test_frame();
        let layout = WindowFrame::layout(frame, WindowChromeFlags::standard());

        assert_eq!(layout.frame, frame);
        // Thanh tiêu đề nằm ngay trong viền 1px.
        assert_eq!(layout.title_bar, Rect::new(101, 101, 398, TITLE_BAR_H));
        // Nội dung nằm dưới thanh tiêu đề, không chồng lấn.
        assert_eq!(layout.content.y, layout.title_bar.y.saturating_add(layout.title_bar.h));
        assert!(layout.content.h > 0);
        // Toàn bộ 3 nút có rect.
        assert!(layout.btn_close.is_some());
        assert!(layout.btn_maximize.is_some());
        assert!(layout.btn_minimize.is_some());
        // Thứ tự trái → phải: Minimize, Maximize, Đóng (xếp động từ phải sang trái).
        let min = layout.btn_minimize.unwrap();
        let max = layout.btn_maximize.unwrap();
        let close = layout.btn_close.unwrap();
        let right = frame.x.saturating_add(frame.w);
        assert_eq!(close.x, right.saturating_sub(CAPTION_RIGHT_PAD).saturating_sub(CAPTION_BTN));
        assert_eq!(
            max.x,
            close.x.saturating_sub(CAPTION_BTN_GAP).saturating_sub(CAPTION_BTN)
        );
        assert_eq!(
            min.x,
            max.x.saturating_sub(CAPTION_BTN_GAP).saturating_sub(CAPTION_BTN)
        );
        assert!(min.x < max.x && max.x < close.x);
        // Vùng kéo kéo dài đến cạnh trái của nút ngoài cùng bên trái (Minimize).
        assert_eq!(layout.drag_area.y, layout.title_bar.y);
        assert_eq!(layout.drag_area.x, layout.title_bar.x);
        assert_eq!(
            layout.drag_area.x.saturating_add(layout.drag_area.w),
            min.x
        );
    }

    #[test]
    fn layout_tool_window_has_no_maximize() {
        let layout = WindowFrame::layout(
            Rect::new(0, 0, 360, 220),
            WindowChromeFlags::tool_window(),
        );
        assert!(layout.btn_maximize.is_none());
        assert!(layout.btn_close.is_some());
        assert!(layout.btn_minimize.is_some());
        // tool_window: Close ở right - 4 - 26, Minimize sát bên trái Close (khoảng 2px).
        let close = layout.btn_close.unwrap();
        let min = layout.btn_minimize.unwrap();
        assert_eq!(close.x, 360 - CAPTION_RIGHT_PAD - CAPTION_BTN);
        assert_eq!(min.x, close.x - CAPTION_BTN_GAP - CAPTION_BTN);
        // Vùng kéo kéo dài đến cạnh trái của nút Minimize.
        assert_eq!(
            layout.drag_area.x.saturating_add(layout.drag_area.w),
            min.x
        );
    }

    #[test]
    fn layout_dialog_only_close() {
        let layout = WindowFrame::layout(
            Rect::new(0, 0, 200, 200),
            WindowChromeFlags::dialog(),
        );
        assert!(layout.btn_close.is_some());
        assert!(layout.btn_maximize.is_none());
        assert!(layout.btn_minimize.is_none());
        // Chỉ có nút Đóng → vùng kéo dừng ngay trước nút đó (phần còn lại bên trái
        // cụm nút), không phủ toàn bộ thanh tiêu đề.
        let close = layout.btn_close.unwrap();
        assert_eq!(close.x, 200 - CAPTION_RIGHT_PAD - CAPTION_BTN);
        // Vùng kéo dừng ngay cạnh trái nút Đóng (nút duy nhất đang bật).
        assert_eq!(
            layout.drag_area.x.saturating_add(layout.drag_area.w),
            close.x
        );
    }

    #[test]
    fn layout_no_flags_no_buttons() {
        let flags = WindowChromeFlags {
            closable: false,
            minimizable: false,
            maximizable: false,
        };
        let layout = WindowFrame::layout(Rect::new(0, 0, 200, 200), flags);
        assert!(layout.btn_close.is_none());
        assert!(layout.btn_maximize.is_none());
        assert!(layout.btn_minimize.is_none());
        assert_eq!(layout.drag_area.w, layout.title_bar.w);
    }

    #[test]
    fn content_does_not_overlap_title_bar() {
        let layout = WindowFrame::layout(test_frame(), WindowChromeFlags::standard());
        assert!(layout.content.y >= layout.title_bar.y.saturating_add(layout.title_bar.h));
        assert!(layout.content.x >= layout.frame.x);
        assert!(layout.content.x.saturating_add(layout.content.w)
            <= layout.frame.x.saturating_add(layout.frame.w));
    }

    #[test]
    fn on_event_hit_buttons() {
        let frame = test_frame();
        let flags = WindowChromeFlags::standard();
        let mut state = WindowFrameState::default();
        let layout = WindowFrame::layout(frame, flags);

        // Nhấn nút Đóng.
        let close = layout.btn_close.unwrap();
        let (event, redraw) = WindowFrame::on_event(
            InputEvent::MouseLeftClick(close.x + 13, close.y + 13),
            frame,
            flags,
            &mut state,
        );
        assert_eq!(event, WindowFrameEvent::Close);
        assert_eq!(state.pressed, Some(WindowChromeButton::Close));
        assert!(redraw);

        // Thả nút -> pressed xóa, cần vẽ lại.
        let (event, redraw) = WindowFrame::on_event(
            InputEvent::MouseLeftUp(close.x + 13, close.y + 13),
            frame,
            flags,
            &mut state,
        );
        assert_eq!(event, WindowFrameEvent::None);
        assert_eq!(state.pressed, None);
        assert!(redraw);

        // Nhấn nút Thu nhỏ.
        let (event, _redraw) = WindowFrame::on_event(
            InputEvent::MouseLeftClick(layout.btn_minimize.unwrap().x + 13, layout.btn_minimize.unwrap().y + 13),
            frame,
            flags,
            &mut state,
        );
        assert_eq!(event, WindowFrameEvent::Minimize);

        // Nhấn nút Phóng to.
        let (event, _redraw) = WindowFrame::on_event(
            InputEvent::MouseLeftClick(layout.btn_maximize.unwrap().x + 13, layout.btn_maximize.unwrap().y + 13),
            frame,
            flags,
            &mut state,
        );
        assert_eq!(event, WindowFrameEvent::MaximizeToggle);
    }

    #[test]
    fn on_event_drag_and_content() {
        let frame = test_frame();
        let flags = WindowChromeFlags::standard();
        let mut state = WindowFrameState::default();
        let layout = WindowFrame::layout(frame, flags);

        // Nhấn vào vùng kéo -> StartDrag với offset từ góc trên-trái khung.
        let drag_point = (
            layout.drag_area.x.saturating_add(10),
            layout.drag_area.y.saturating_add(10),
        );
        let (event, _redraw) = WindowFrame::on_event(
            InputEvent::MouseLeftClick(drag_point.0, drag_point.1),
            frame,
            flags,
            &mut state,
        );
        assert_eq!(
            event,
            WindowFrameEvent::StartDrag(
                drag_point.0.saturating_sub(frame.x),
                drag_point.1.saturating_sub(frame.y)
            )
        );

        // Nhấn vào vùng nội dung -> không sự kiện khung (caller tự xử lý).
        let (event, _redraw) = WindowFrame::on_event(
            InputEvent::MouseLeftClick(
                layout.content.x.saturating_add(5),
                layout.content.y.saturating_add(5),
            ),
            frame,
            flags,
            &mut state,
        );
        assert_eq!(event, WindowFrameEvent::None);
    }

    #[test]
    fn on_event_hover() {
        let frame = test_frame();
        let flags = WindowChromeFlags::standard();
        let mut state = WindowFrameState::default();
        let layout = WindowFrame::layout(frame, flags);
        let close = layout.btn_close.unwrap();

        // Rê chuột vào nút Đóng.
        let (_event, redraw) = WindowFrame::on_event(
            InputEvent::MouseMove(close.x + 13, close.y + 13),
            frame,
            flags,
            &mut state,
        );
        assert!(redraw);
        assert_eq!(state.hovered, Some(WindowChromeButton::Close));

        // Rê chuột ra ngoài thanh tiêu đề.
        let (_event, redraw) = WindowFrame::on_event(
            InputEvent::MouseMove(frame.x.saturating_add(200), frame.y.saturating_add(200)),
            frame,
            flags,
            &mut state,
        );
        assert!(redraw);
        assert_eq!(state.hovered, None);

        // Rê lại cùng vị trí (không thay đổi) -> không cần vẽ lại.
        let (_event, redraw) = WindowFrame::on_event(
            InputEvent::MouseMove(frame.x.saturating_add(200), frame.y.saturating_add(200)),
            frame,
            flags,
            &mut state,
        );
        assert!(!redraw);
        assert_eq!(state.hovered, None);
    }
}
