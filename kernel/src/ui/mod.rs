//! Thư viện giao diện dùng chung của Easy OS.
//!
//! Mục tiêu: các app (Easy Explorer, System Log, Settings, Notepad, Terminal…)
//! không vẽ tay và viết lại logic chuột/phím từ đầu. Tất cả UI chung được đặt
//! ở đây thay vì rải rác trong `kernel/src/`.
//!
//! Hiện tại:
//! - `geom`: `Point`, `Rect` — kiểu nền tảng chia bố cục.
//! - `input`: sự kiện đầu vào chuẩn hóa (re-export từ `crate::ps2`).
//!
//! Các bước tới (theo kế hoạch): `widgets` (Scrollbar, ListView, TextInput,
//! Button…), `dialogs` (InputDialog, Toast, ProgressDialog), `app` (App trait +
//! AppContext).

#![allow(dead_code)]

pub mod geom;
pub mod input;
pub mod widgets;
pub mod dialogs;
pub mod app;

pub use geom::{Point, Rect};
pub use widgets::{Button, ButtonEvent, ButtonKind, ButtonState, ListView, ListViewEvent, NavDir, TextInput, Checkbox, ToggleSwitch, ToggleEvent, Dropdown, DropdownEvent};
pub use dialogs::{InputDialog, InputDialogResult, Toast, ProgressDialog};
pub use app::{App, AppContext};
