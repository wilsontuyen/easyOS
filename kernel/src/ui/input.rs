//! Sự kiện đầu vào chuẩn hóa cho các app Easy OS.
//!
//! `InputEvent` / `KeyEvent` được định nghĩa trong `crate::ps2` (điều khiển phần
//! cứng PS/2) và được xuất lại ở đây, để các app và widget import từ
//! `crate::ui::input` thay vì gắn liền với tên module phần cứng. Sau này khi có
//! USB HID, cả hai nguồn sự kiện đều đổ về cùng kiểu này.

#![allow(dead_code)]

pub use crate::ps2::{InputEvent, KeyEvent};

/// Cờ phím bổ trợ, dùng cho các phím kết hợp (Ctrl+C, Ctrl+V, Ctrl+F…).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
}

impl Modifiers {
    pub const fn none() -> Self {
        Self {
            ctrl: false,
            shift: false,
            alt: false,
        }
    }

    pub const fn all() -> Self {
        Self {
            ctrl: true,
            shift: true,
            alt: true,
        }
    }
}
