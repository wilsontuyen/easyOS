//! Các lớp nổi (overlay) quản lý tập trung bởi WindowManager:
//! `InputDialog`, `Toast`, `ProgressDialog`.
//!
//! Các app gọi chúng thông qua `AppContext` (sau này) thay vì vẽ/l manages
//! sự kiện tự ý.

#![allow(dead_code)]

pub mod input_dialog;
pub mod toast;
pub mod progress_dialog;

pub use input_dialog::{InputDialog, InputDialogResult};
pub use toast::Toast;
pub use progress_dialog::ProgressDialog;
