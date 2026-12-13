//! Bộ widget cơ bản (src/ui/widgets/) — phong cách Windows 11 Fluent Dark.
//!
//! Hiện tại: `Button`, `ListView`, `TextInput`, `Checkbox`, `ToggleSwitch`, `Dropdown`.

#![allow(dead_code)]

pub mod button;
pub mod list_view;
pub mod text_input;
pub mod checkbox;
pub mod dropdown;
pub mod panel;

pub use button::{Button, ButtonEvent, ButtonKind, ButtonState};
pub use list_view::{ListView, ListViewEvent, NavDir};
pub use text_input::{TextInput, TextInputEvent};
pub use checkbox::{Checkbox, ToggleSwitch, ToggleEvent};
pub use dropdown::{Dropdown, DropdownEvent};
pub use panel::{draw_panel, draw_status_pill, draw_readonly_field};
