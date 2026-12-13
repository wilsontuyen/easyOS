//! Thư viện giao diện dùng chung của Easy OS.
//!
//! Mục tiêu: các app (Easy Explorer, System Log, Settings, Notepad, Terminal…)
//! không vẽ tay và viết lại logic chuột/phím từ đầu. Tất cả UI chung được đặt
//! ở đây thay vì rải rác trong `kernel/src/`.
//!
//! Hiện tại:
//! - `geom`: `Point`, `Rect` — kiểu nền tảng chia bố cục.
//! - `input`: sự kiện đầu vào chuẩn hóa (re-export từ `crate::ps2`).
//! - `fixed_str`: chuỗi UTF-8 cố định (không heap).
//! - `widgets`: Button, ListView, TextInput, Checkbox, ToggleSwitch, Dropdown.
//! - `dialogs`: InputDialog, Toast, ProgressDialog.
//! - `window_frame`: khung cửa sổ chuẩn dùng chung (thanh tiêu đề + nút
//!   Đóng/Thu nhỏ/Phóng to + vùng kéo thả).
//! - `menu`: menu bật lên (popup / context menu) dùng chung.
//! - `app`: App trait + AppContext.

#![allow(dead_code)]

pub mod fixed_str;
// pub mod geom; — geom đã được tách ra crate `ui_core` để chạy test trên host.
pub mod input;
pub mod widgets;
pub mod dialogs;
pub mod window_frame;
pub mod menu;
pub mod app;

pub use fixed_str::FixedStr;
pub use ui_core::geom;
pub use geom::{Point, Rect};
pub use widgets::{Button, ButtonEvent, ButtonKind, ButtonState, ListView, ListViewEvent, NavDir, TextInput, TextInputEvent, Checkbox, ToggleSwitch, ToggleEvent, Dropdown, DropdownEvent, draw_panel, draw_status_pill, draw_readonly_field};
pub use dialogs::{InputDialog, InputDialogResult, Toast, ProgressDialog};
pub use app::{App, AppContext};
pub use window_frame::{
    TITLE_BAR_H, WindowChromeButton, WindowChromeFlags, WindowFrame, WindowFrameEvent,
    WindowFrameLayout, WindowFrameState,
};
pub use menu::{
    MenuBar, MenuBarEntry, MenuBarEvent, MenuBarResult, MenuBarState, MenuItem, MENU_BAR_H,
    PopupMenu, PopupMenuEvent, PopupMenuResult, PopupMenuState,
};

/// Kết quả chuẩn hóa của mọi widget khi xử lý một sự kiện đầu vào.
/// - `redraw`: caller cần vẽ lại màn hình/cửa sổ sau sự kiện này.
/// - `consumed`: sự kiện đã bị widget “ăn” (không lan truyền xuống widget/lớp dưới).
/// - `event`: sự kiện nghiệp vụ widget phát ra (nếu có), caller tự ánh xạ hành động.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct EventOutcome<E = ()> {
    pub redraw: bool,
    pub consumed: bool,
    pub event: Option<E>,
}

impl<E> EventOutcome<E> {
    pub fn event(ev: E) -> Self {
        Self { redraw: true, consumed: true, event: Some(ev) }
    }
    pub fn redraw_only() -> Self {
        Self { redraw: true, consumed: false, event: None }
    }
    /// Sự kiện đã bị dùng (consumed) và cần vẽ lại, nhưng không kèm event nghiệp vụ.
    pub fn consumed() -> Self {
        Self { redraw: true, consumed: true, event: None }
    }
    pub fn none() -> Self {
        Self { redraw: false, consumed: false, event: None }
    }
}

/// Giai bề mặt của widget: Light (Mica) hay Dark (Fluent Dark).
/// Dùng để cùng 1 widget hiển thị hài hòa cả trên cửa sổ Light lẫn hộp thoại Dark.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SurfaceTone {
    #[default]
    Light,
    Dark,
}
