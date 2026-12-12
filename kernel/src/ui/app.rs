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
use crate::ps2::InputEvent;
use crate::ui::dialogs::InputDialogResult;
use crate::vfs::{Vfs, NAME_CAPACITY as MAX_NAME_LEN, PATH_CAPACITY};

const TOAST_MSG_CAP: usize = 160;
const PROGRESS_TITLE_CAP: usize = 96;
const PROGRESS_MSG_CAP: usize = 160;
const INPUT_TITLE_CAP: usize = 96;
const INPUT_PROMPT_CAP: usize = 256;
const INPUT_INITIAL_CAP: usize = MAX_NAME_LEN;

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
            clipboard_set: None,
        }
    }

    /// Hiển thị thông báo thoáng qua ở góc dưới bên phải.
    pub fn show_toast(&mut self, message: &str, seconds: u64) {
        let bytes = message.as_bytes();
        let n = bytes.len().min(TOAST_MSG_CAP);
        let mut buf = [0u8; TOAST_MSG_CAP];
        buf[..n].copy_from_slice(&bytes[..n]);
        self.toast = Some(ToastRequest { msg: buf, msg_len: n, seconds });
    }

    /// Hiển thị hộp thoại tiến trình (modal).
    pub fn show_progress(&mut self, title: &str, message: &str) {
        let title_bytes = title.as_bytes();
        let title_len = title_bytes.len().min(PROGRESS_TITLE_CAP);
        let msg_bytes = message.as_bytes();
        let msg_len = msg_bytes.len().min(PROGRESS_MSG_CAP);
        let mut title_buf = [0u8; PROGRESS_TITLE_CAP];
        let mut msg_buf = [0u8; PROGRESS_MSG_CAP];
        title_buf[..title_len].copy_from_slice(&title_bytes[..title_len]);
        msg_buf[..msg_len].copy_from_slice(&msg_bytes[..msg_len]);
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
        let title_bytes = title.as_bytes();
        let title_len = title_bytes.len().min(INPUT_TITLE_CAP);
        let prompt_bytes = prompt.as_bytes();
        let prompt_len = prompt_bytes.len().min(INPUT_PROMPT_CAP);
        let initial_bytes = initial.as_bytes();
        let initial_len = initial_bytes.len().min(INPUT_INITIAL_CAP);
        let mut title_buf = [0u8; INPUT_TITLE_CAP];
        let mut prompt_buf = [0u8; INPUT_PROMPT_CAP];
        let mut initial_buf = [0u8; INPUT_INITIAL_CAP];
        title_buf[..title_len].copy_from_slice(&title_bytes[..title_len]);
        prompt_buf[..prompt_len].copy_from_slice(&prompt_bytes[..prompt_len]);
        initial_buf[..initial_len].copy_from_slice(&initial_bytes[..initial_len]);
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

    /// Ghi dữ liệu vào clipboard.
    pub fn clipboard_set(&mut self, value: &str) {
        let bytes = value.as_bytes();
        let n = bytes.len().min(PATH_CAPACITY);
        let mut buf = [0u8; PATH_CAPACITY];
        buf[..n].copy_from_slice(&bytes[..n]);
        self.clipboard_set = Some((buf, n));
    }

    /// Đọc nội dung clipboard vào `buf`, trả về số byte đã sao chép.
    pub fn clipboard_get(&self, buf: &mut [u8]) -> usize {
        clipboard::with_text(|text| {
            let bytes = text.as_bytes();
            let n = bytes.len().min(buf.len());
            buf[..n].copy_from_slice(&bytes[..n]);
            n
        })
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

    /// Lắng nghe nền mỗi khung hình (trả true nếu cần vẽ lại).
    fn poll_background(&mut self, _fs: &mut Vfs) -> bool {
        false
    }
}
