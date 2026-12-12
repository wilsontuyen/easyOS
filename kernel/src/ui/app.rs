//! App trait + AppContext: các app gọi overlay (toast, progress, input dialog,
//! clipboard…) qua một ngữ cảnh duy nhất, thay vì vẽ/quản lý sự kiện tự ý.
//!
//! Mô hình: WindowManager tạo `AppContext` (vay `fs` mutably), truyền vào
//! `app.handle_event(event, ctx, …)`. App ghi yêu cầu vào `ctx` (vd:
//! `ctx.show_toast("…")`). Sau khi `handle_event` trả về, WindowManager giải
//! mã các yêu cầu này và thực hiện (mở toast, progress dialog, input dialog…).
//! Tránh borrow conflict: app không giữ `&mut WindowManager` trong khi sự kiện
//! đang được xử lý.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::clipboard;
use crate::dialog::{DialogButtons, DialogIcon, DialogResult};
use crate::text;
use crate::ui::dialogs::InputDialogResult;
use crate::ui::fixed_str::FixedStr;
use crate::ui::input::InputEvent;
use crate::vfs::{Vfs, NAME_CAPACITY as MAX_NAME_LEN, PATH_CAPACITY};

const TOAST_MSG_CAP: usize = 160;
const PROGRESS_TITLE_CAP: usize = 96;
const PROGRESS_MSG_CAP: usize = 160;
const INPUT_TITLE_CAP: usize = 96;
const INPUT_PROMPT_CAP: usize = 256;
const INPUT_INITIAL_CAP: usize = MAX_NAME_LEN;
const MESSAGE_BOX_TITLE_CAP: usize = 96;
const MESSAGE_BOX_MSG_CAP: usize = 1024;

/// Yêu cầu hiển thị toast (app đặt, WM xử lý sau handle_event).
pub struct ToastRequest {
    pub msg: [u8; TOAST_MSG_CAP],
    pub msg_len: usize,
    /// Thời gian hiển thị (ticks, ~100 Hz).
    pub seconds: u64,
}

/// Yêu cầu hiển thị progress dialog.
pub struct ProgressRequest {
    pub title: [u8; PROGRESS_TITLE_CAP],
    pub title_len: usize,
    pub message: [u8; PROGRESS_MSG_CAP],
    pub message_len: usize,
}

/// Yêu cầu mở InputDialog. Kết quả quay về qua `App::on_input_result(tag, …)`.
pub struct InputRequest {
    pub tag: u32,
    pub title: [u8; INPUT_TITLE_CAP],
    pub title_len: usize,
    pub prompt: [u8; INPUT_PROMPT_CAP],
    pub prompt_len: usize,
    pub initial: [u8; INPUT_INITIAL_CAP],
    pub initial_len: usize,
}

/// Yêu cầu hiển thị hộp thoại thông báo/các nhắc (message box) modal.
pub struct MessageBoxRequest {
    pub tag: u32,
    pub title: FixedStr<MESSAGE_BOX_TITLE_CAP>,
    pub message: FixedStr<MESSAGE_BOX_MSG_CAP>,
    pub icon: DialogIcon,
    pub buttons: DialogButtons,
    pub default_button: usize,
    pub danger_button: Option<usize>,
}

/// Ngữ cảnh được truyền vào app mỗi khung sự kiện.
pub struct AppContext {
    /// Yêu cầu hiển thị toast.
    pub toast: Option<ToastRequest>,
    /// Yêu cầu hiển thị progress dialog.
    pub progress_show: Option<ProgressRequest>,
    /// Yêu cầu cập nhật giá trị tiến trình (0..=100).
    pub progress_set: Option<u32>,
    /// Yêu cầu đóng progress dialog.
    pub progress_close: bool,
    /// Yêu cầu mở InputDialog.
    pub input_open: Option<InputRequest>,
    /// Yêu cầu hiển thị hộp thoại thông báo (modal).
    pub message_box: Option<MessageBoxRequest>,
    /// Yêu cầu ghi clipboard.
    pub clipboard_set: Option<([u8; PATH_CAPACITY], usize)>,
}

impl AppContext {
    pub const fn new() -> Self {
        Self {
            toast: None,
            progress_show: None,
            progress_set: None,
            progress_close: false,
            input_open: None,
            message_box: None,
            clipboard_set: None,
        }
    }

    /// Reset tất cả yêu cầu overlay về None (gọi trước mỗi handle_event để
    /// tránh tái tạo toàn bộ struct trên stack syscall 16 KiB mỗi khung hình).
    pub fn clear(&mut self) {
        self.toast = None;
        self.progress_show = None;
        self.progress_set = None;
        self.progress_close = false;
        self.input_open = None;
        self.message_box = None;
        self.clipboard_set = None;
    }

    /// Hiển thị thông báo thoáng qua ở góc dưới bên phải.
    pub fn show_toast(&mut self, message: &str, seconds: u64) {
        let mut buf = [0u8; TOAST_MSG_CAP];
        let n = text::copy(message, &mut buf);
        self.toast = Some(ToastRequest { msg: buf, msg_len: n, seconds });
    }

    /// Hiển thị hộp thoại tiến trình (modal).
    pub fn show_progress(&mut self, title: &str, message: &str) {
        let mut title_buf = [0u8; PROGRESS_TITLE_CAP];
        let title_len = text::copy(title, &mut title_buf);
        let mut msg_buf = [0u8; PROGRESS_MSG_CAP];
        let msg_len = text::copy(message, &mut msg_buf);
        self.progress_show = Some(ProgressRequest {
            title: title_buf,
            title_len,
            message: msg_buf,
            message_len: msg_len,
        });
    }

    /// Cập nhật giá trị tiến trình (0..=100).
    pub fn set_progress(&mut self, value: u32) {
        self.progress_set = Some(value.min(100));
    }

    /// Đóng hộp thoại tiến trình nếu đang hiển thị.
    pub fn close_progress(&mut self) {
        self.progress_close = true;
    }

    /// Mở hộp thoại nhập 1 dòng (modal). `tag` dùng để phân biệt mục đích
    /// khi kết quả quay về qua `App::on_input_result`.
    pub fn open_input_dialog(&mut self, tag: u32, title: &str, prompt: &str, initial: &str) {
        let mut title_buf = [0u8; INPUT_TITLE_CAP];
        let title_len = text::copy(title, &mut title_buf);
        let mut prompt_buf = [0u8; INPUT_PROMPT_CAP];
        let prompt_len = text::copy(prompt, &mut prompt_buf);
        let mut initial_buf = [0u8; INPUT_INITIAL_CAP];
        let initial_len = text::copy(initial, &mut initial_buf);
        self.input_open = Some(InputRequest {
            tag,
            title: title_buf,
            title_len,
            prompt: prompt_buf,
            prompt_len,
            initial: initial_buf,
            initial_len,
        });
    }

    /// Mở hộp thoại thông báo / xác nhận (modal). `tag` dùng để phân biệt mục đích
    /// khi kết quả quay về qua `App::on_dialog_result`.
    pub fn open_message_box(
        &mut self,
        tag: u32,
        title: &str,
        message: &str,
        icon: DialogIcon,
        buttons: DialogButtons,
        default_button: usize,
        danger_button: Option<usize>,
    ) {
        let mut title_buf = FixedStr::new();
        title_buf.set(title);
        let mut msg_buf = FixedStr::new();
        msg_buf.set(message);
        self.message_box = Some(MessageBoxRequest {
            tag,
            title: title_buf,
            message: msg_buf,
            icon,
            buttons,
            default_button,
            danger_button,
        });
    }

    /// Ghi dữ liệu vào clipboard.
    pub fn clipboard_set(&mut self, value: &str) {
        let mut buf = [0u8; PATH_CAPACITY];
        let n = text::copy(value, &mut buf);
        self.clipboard_set = Some((buf, n));
    }

    /// Đọc nội dung clipboard vào `buf`, trả về số byte đã sao chép.
    pub fn clipboard_get(&self, buf: &mut [u8]) -> usize {
        clipboard::with_text(|text| text::copy(text, buf))
    }
}

/// Trait abstraction cho mọi app GUI (Explorer, Notepad, Log, Setup…).
pub trait App {
    /// Xử lý một sự kiện đầu vào. Ghi yêu cầu overlay vào `ctx` thay vì gọi
    /// WindowManager trực tiếp. `fs` là hệ thống tệp, dùng cho thao tác VFS.
    fn handle_event(
        &mut self,
        event: InputEvent,
        fs: &mut crate::vfs::Vfs,
        ctx: &mut AppContext,
        full: &mut bool,
        input: &mut bool,
        cursor: &mut bool,
    );

    /// Vẽ nội dung cửa sổ (không bao gồm khung tiêu đề — WM vẽ đó).
    fn render_window(&mut self, canvas: &mut GuiCanvas, fs: &mut Vfs);

    /// Cửa sổ có đang chặn sự kiện (modal) không?
    fn modal(&self) -> bool {
        false
    }

    /// Kết quả từ InputDialog (được WM gọi sau khi hộp thoại đóng).
    fn on_input_result(
        &mut self,
        _tag: u32,
        _result: InputDialogResult,
        _text: &str,
        _fs: &mut Vfs,
        _ctx: &mut AppContext,
    ) {
    }

    /// Kết quả từ MessageBox (được WM gọi sau khi hộp thoại đóng).
    fn on_dialog_result(
        &mut self,
        _tag: u32,
        _result: DialogResult,
        _ctx: &mut AppContext,
    ) {
    }

    /// Lắng nghe nền mỗi khung hình (trả true nếu cần vẽ lại).
    fn poll_background(&mut self, _fs: &mut Vfs) -> bool {
        false
    }
}
