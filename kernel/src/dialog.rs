//! Hộp thoại dùng chung cho Easy OS (thông báo / cảnh báo / lỗi /
//! xác nhận / hủy / giúp đỡ — giống Windows Message Box).
//!
//! Mô hình: người điều phối (WindowManager, trình cài đặt, …) sở hữu một
//! `Dialog`, đưa mọi sự kiện vào `handle` khi hộp thoại đang mở và vẽ qua
//! `render` trong khung hình đầy đủ. Không cấp phát bộ nhớ: tiêu đề và
//! nội dung sao chép vào bộ đệm cố định, bị cắt nếu vượt quá. Tất cả chuỗi
//! giao diện được dịch qua `crate::i18n` (Tiếng Việt / tiếng Anh).

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::i18n;
use crate::ps2::{InputEvent, KeyEvent};
use crate::theme;
use crate::text;

const TITLE_CAP: usize = 96;
const MESSAGE_CAP: usize = 1024;
const MAX_LINES: usize = 64;

const PAD: usize = 24;
const HEADER_H: usize = 46;
const FOOTER_H: usize = 60;
const BTN_H: usize = 32;
const BTN_GAP: usize = 10;
const BTN_MIN_W: usize = 96;
const BTN_MAX_W: usize = 220;
const LINE_H: usize = text::FONT_HEIGHT + 7;
const ICON_BADGE: usize = 36;
const RADIUS_BTN: usize = 6;

/// Chuỗi UTF-8 cố định, cắt ở ranh giới ký tự nếu quá dài.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct FixedStr<const N: usize> {
    bytes: [u8; N],
    len: usize,
}

impl<const N: usize> FixedStr<N> {
    const fn new() -> Self {
        Self { bytes: [0; N], len: 0 }
    }

    fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }

    /// Sao chép `s` vào bộ đệm, cắt ở ranh giới UTF-8 gần nhất nếu quá dài.
    fn set(&mut self, s: &str) {
        let bytes = s.as_bytes();
        let n = text::prefix_len(s, bytes.len().min(N));
        self.bytes[..n].copy_from_slice(&bytes[..n]);
        self.len = n;
    }
}

// ---------------------------------------------------------------------------
// Loại biểu tượng, nút bấm và kết quả
// ---------------------------------------------------------------------------

/// Biểu tượng bên trái nội dung.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DialogIcon {
    None,
    Info,
    Warning,
    Error,
    Question,
}

/// Bộ nút bấm ở đáy hộp thoại.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DialogButtons {
    Ok,
    OkCancel,
    YesNo,
    YesNoCancel,
    /// Nhãn tùy chỉnh cho các nút (tối đa 3 nút), kèm số nút thực tế.
    Custom([&'static str; 3], usize),
}

/// Kết quả khi người dùng đóng hộp thoại.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum DialogResult {
    #[default]
    None,
    Ok,
    Cancel,
    Yes,
    No,
    /// Bấm nút tùy chỉnh thứ `index` (dùng với `DialogButtons::Custom`).
    Button(usize),
}

/// Phong cách hộp thoại (bitmask, tương lai có thể mở rộng như MB_ICONQUESTION…).
#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DialogStyle(pub u32);

impl DialogStyle {
    pub const NONE: Self = Self(0);
}

/// Tham số gọi hộp thoại, độc lập với widget vẽ.
/// Dùng chung giữa kernel (WindowManager) và app user-space qua syscall sau này.
pub struct MessageBoxParams<'a> {
    pub owner: Option<u32>,          // Giống hWnd (None = toàn hệ thống)
    pub title: &'a str,
    pub message: &'a str,
    pub icon: DialogIcon,
    pub buttons: DialogButtons,
    pub default_button: usize,
    pub danger_button: Option<usize>, // Tô đỏ nút nguy hiểm (Xóa, Format…)
}

impl<'a> MessageBoxParams<'a> {
    pub fn simple(title: &'a str, message: &'a str) -> Self {
        Self {
            owner: None,
            title,
            message,
            icon: DialogIcon::None,
            buttons: DialogButtons::Ok,
            default_button: 0,
            danger_button: None,
        }
    }
}

// ---------------------------------------------------------------------------
// Loại hộp thoại (preset biểu-icon + nút bấm)
// ---------------------------------------------------------------------------

/// Bộ preset biểu-icon + nút bấm (loại hộp thoại thường dùng).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DialogKind {
    /// Thông báo: biểu tượng i, nút OK.
    Info,
    /// Cảnh báo: biểu tượng !, nút OK.
    Warning,
    /// Lỗi: biểu tượng x, nút OK.
    Error,
    /// Xác nhận: biểu tượng ?, nút Có / Không.
    Confirm,
    /// Xác nhận có thể hủy: nút Có / Không / Hủy.
    ConfirmCancel,
    /// Tuỳ chỉnh: biểu tượng và nút bấm do caller chỉ định.
    Custom { icon: DialogIcon, buttons: DialogButtons },
}

impl DialogKind {
    fn preset(self) -> (DialogIcon, DialogButtons) {
        match self {
            Self::Info => (DialogIcon::Info, DialogButtons::Ok),
            Self::Warning => (DialogIcon::Warning, DialogButtons::Ok),
            Self::Error => (DialogIcon::Error, DialogButtons::Ok),
            Self::Confirm => (DialogIcon::Question, DialogButtons::YesNo),
            Self::ConfirmCancel => (DialogIcon::Question, DialogButtons::YesNoCancel),
            Self::Custom { icon, buttons } => (icon, buttons),
        }
    }

    fn default_title(self) -> &'static str {
        match self {
            Self::Info | Self::Custom { .. } => i18n::tr("Thông báo"),
            Self::Warning => i18n::tr("Cảnh báo"),
            Self::Error => i18n::tr("Lỗi"),
            Self::Confirm | Self::ConfirmCancel => i18n::tr("Xác nhận"),
        }
    }
}

// ---------------------------------------------------------------------------
// Hộp thoại (widget vẽ)
// ---------------------------------------------------------------------------

pub struct Dialog {
    title: FixedStr<TITLE_CAP>,
    message: FixedStr<MESSAGE_CAP>,
    icon: DialogIcon,
    buttons: DialogButtons,
    danger_button: Option<usize>,
    selected: usize,
    result: DialogResult,
    help_shown: bool,
    close_hovered: bool,
    kind: DialogKind, // dùng để lấy tiêu đề mặc định khi đổi ngôn ngữ nóng
}

/// Khung vị trí của các thành phần trong hộp thoại (tính toán lại mỗi khung).
struct Layout {
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    text_x: usize,
    line_top: usize,
    hint_y: usize,
    btn_y: usize,
    btns: [ButtonRect; 3],
    btn_count: usize,
}

/// Vùng nhấn của một nút.
#[derive(Clone, Copy)]
struct ButtonRect {
    x: usize,
    w: usize,
}

/// Dòng kết quả của việc gói văn bản (mượn từ `message` của chính Dialog).
struct Lines<'a> {
    items: [&'a str; MAX_LINES],
    count: usize,
}

impl<'a> Lines<'a> {
    fn new() -> Self {
        Self {
            items: [""; MAX_LINES],
            count: 0,
        }
    }

    fn push(&mut self, s: &'a str) {
        if self.count < MAX_LINES {
            self.items[self.count] = s;
            self.count += 1;
        }
    }
}

impl Dialog {
    /// Tạo từ `MessageBoxParams` (dùng cho syscall / WindowManager sau này).
    pub fn from_params(params: MessageBoxParams<'_>) -> Self {
        let kind = Self::infer_kind(params.icon, params.buttons);
        let mut title_buf = FixedStr::new();
        title_buf.set(params.title);
        let mut message_buf = FixedStr::new();
        message_buf.set(params.message);
        let n = Self::button_count_for(params.buttons);
        let selected = params.default_button.min(n.saturating_sub(1));
        Self {
            title: title_buf,
            message: message_buf,
            icon: params.icon,
            buttons: params.buttons,
            danger_button: params.danger_button,
            selected,
            result: DialogResult::None,
            help_shown: false,
            close_hovered: false,
            kind,
        }
    }

    pub fn new(kind: DialogKind, title: &str, message: &str) -> Self {
        let (icon, buttons) = kind.preset();
        let mut title_buf = FixedStr::new();
        title_buf.set(title);
        let mut message_buf = FixedStr::new();
        message_buf.set(message);
        Self {
            title: title_buf,
            message: message_buf,
            icon,
            buttons,
            danger_button: None,
            selected: 0,
            result: DialogResult::None,
            help_shown: false,
            close_hovered: false,
            kind,
        }
    }

    fn infer_kind(icon: DialogIcon, buttons: DialogButtons) -> DialogKind {
        match (icon, buttons) {
            (DialogIcon::Info, DialogButtons::Ok) => DialogKind::Info,
            (DialogIcon::Warning, DialogButtons::Ok) => DialogKind::Warning,
            (DialogIcon::Error, DialogButtons::Ok) => DialogKind::Error,
            (DialogIcon::Question, DialogButtons::YesNo) => DialogKind::Confirm,
            (DialogIcon::Question, DialogButtons::YesNoCancel) => {
                DialogKind::ConfirmCancel
            }
            _ => DialogKind::Custom { icon, buttons },
        }
    }

    /// Số nút của một `DialogButtons` (dùng khi khởi tạo, không cần instance).
    fn button_count_for(buttons: DialogButtons) -> usize {
        match buttons {
            DialogButtons::Ok => 1,
            DialogButtons::OkCancel => 2,
            DialogButtons::YesNo => 2,
            DialogButtons::YesNoCancel => 3,
            DialogButtons::Custom(_, count) => count.min(3),
        }
    }

    /// Chuỗi tiêu đề hiển thị: dùng kind.default_title() nếu để trống
    /// (hỗ trợ đổi ngôn ngữ nóng mà không bị đóng cứng tại thời điểm tạo).
    fn title_text(&self) -> &str {
        if self.title.text().is_empty() {
            self.kind.default_title()
        } else {
            self.title.text()
        }
    }

    pub fn info(message: &str) -> Self {
        Self::new(DialogKind::Info, "", message)
    }

    pub fn warning(message: &str) -> Self {
        Self::new(DialogKind::Warning, "", message)
    }

    pub fn error(message: &str) -> Self {
        Self::new(DialogKind::Error, "", message)
    }

    pub fn confirm(title: &str, message: &str) -> Self {
        Self::new(DialogKind::Confirm, title, message)
    }

    pub fn confirm_cancel(title: &str, message: &str) -> Self {
        Self::new(DialogKind::ConfirmCancel, title, message)
    }

    pub fn custom(
        icon: DialogIcon,
        buttons: DialogButtons,
        title: &str,
        message: &str,
    ) -> Self {
        Self::new(DialogKind::Custom { icon, buttons }, title, message)
    }

    /// Kết quả lần gần nhất (None nếu hộp thoại chưa đóng).
    pub fn result(&self) -> DialogResult {
        self.result
    }

    /// Chỉ số nút bấm đang có focus.
    pub fn selected(&self) -> usize {
        self.selected
    }

    /// Đặt nút focus mặc định (ví dụ "Không" cho hộp thoại xóa dữ liệu).
    pub fn with_default_button(mut self, index: usize) -> Self {
        let n = self.button_count();
        if n > 0 {
            // Kẹp về nút cuối thay vì quay vòng, để caller không vô tình chọn
            // nút nguy hiểm khi truyền index vượt n.
            self.selected = index.min(n - 1);
        }
        self
    }

    /// Đánh dấu nút thứ `index` là nút nguy hiểm (Xóa, Format…) → tô đỏ.
    pub fn with_danger_button(mut self, index: usize) -> Self {
        let n = self.button_count();
        if index < n {
            self.danger_button = Some(index);
        }
        self
    }

    // ------------------------------------------------------------------
    // Layout
    // ------------------------------------------------------------------

    /// Gói `seg` thành nhiều dòng, mỗi dòng không quá `max_cells` ô ký tự.
    fn wrap_into<'a>(lines: &mut Lines<'a>, seg: &'a str, max_cells: usize) {
        if max_cells == 0 || seg.is_empty() {
            return;
        }
        let mut remaining = seg;
        while !remaining.is_empty() {
            if GuiCanvas::text_width(remaining) <= max_cells * text::FONT_WIDTH {
                lines.push(remaining);
                return;
            }
            let end = text::cell_end(remaining, max_cells);
            if end == 0 {
                // Không thể cắt thêm (ký tự đơn rộng hơn max_cells): dừng an toàn
                // để tránh vòng lặp vô hạn treo toàn bộ OS.
                break;
            }
            // Ưu tiên cắt ở dấu cách gần nhất để không đứt giữa từ tiếng Việt.
            let cut = remaining[..end]
                .rfind(' ')
                .filter(|&sp| sp > 0)
                .unwrap_or(end);
            lines.push(&remaining[..cut]);
            remaining = remaining[cut..].trim_start_matches(' ');
            if remaining.is_empty() {
                return;
            }
        }
    }

    /// Nhãn các nút theo thứ tự, cùng số lượng nút thực tế.
    fn button_labels(&self) -> ([&str; 3], usize) {
        let empty = "";
        match &self.buttons {
            DialogButtons::Ok => ([i18n::tr("OK"), empty, empty], 1),
            DialogButtons::OkCancel => ([i18n::tr("OK"), i18n::tr("Hủy"), empty], 2),
            DialogButtons::YesNo => ([i18n::tr("Có"), i18n::tr("Không"), empty], 2),
            DialogButtons::YesNoCancel => {
                ([i18n::tr("Có"), i18n::tr("Không"), i18n::tr("Hủy")], 3)
            }
            DialogButtons::Custom(labels, count) => {
                let mut out = [empty; 3];
                let n = (*count).min(3);
                for i in 0..n {
                    out[i] = labels[i];
                }
                (out, n)
            }
        }
    }

    fn button_count(&self) -> usize {
        self.button_labels().1
    }

    /// Kết quả khi kích hoạt nút thứ `index`.
    fn result_for_button(buttons: DialogButtons, index: usize) -> DialogResult {
        match buttons {
            DialogButtons::Custom(_, _) => DialogResult::Button(index),
            DialogButtons::Ok if index == 0 => DialogResult::Ok,
            DialogButtons::OkCancel if index == 0 => DialogResult::Ok,
            DialogButtons::OkCancel if index == 1 => DialogResult::Cancel,
            DialogButtons::YesNo if index == 0 => DialogResult::Yes,
            DialogButtons::YesNo if index == 1 => DialogResult::No,
            DialogButtons::YesNoCancel if index == 0 => DialogResult::Yes,
            DialogButtons::YesNoCancel if index == 1 => DialogResult::No,
            DialogButtons::YesNoCancel if index == 2 => DialogResult::Cancel,
            _ => DialogResult::Ok,
        }
    }

    /// Nút bấm khi nhấn Esc / X (Cancel nếu có; YesNo chọn No; Custom trả Cancel).
    fn cancel_result(buttons: DialogButtons) -> DialogResult {
        match buttons {
            DialogButtons::YesNo => DialogResult::No,
            DialogButtons::OkCancel | DialogButtons::YesNoCancel => DialogResult::Cancel,
            DialogButtons::Custom(_, _) => DialogResult::Cancel,
            _ => DialogResult::Ok,
        }
    }

    /// Tính toán khung và vị trí thành phần (dùng lại trong `handle` để
    /// thử chuột mà không vẽ).
    fn layout(&self, screen_w: usize, screen_h: usize) -> (Layout, Lines<'_>) {
        let (labels, btn_count) = self.button_labels();
        let mut btn_w = [0usize; 3];
        let mut total_btn = 0usize;
        for i in 0..btn_count {
            let label = labels[i];
            btn_w[i] = GuiCanvas::text_width(label)
                .saturating_add(28)
                .clamp(BTN_MIN_W, BTN_MAX_W);
            total_btn = total_btn
                .saturating_add(btn_w[i])
                .saturating_add(if i > 0 { BTN_GAP } else { 0 });
        }

        let mut lines = Lines::new();
        let mut w = 480usize;
        for _ in 0..4 {
            lines = Lines::new();
            let icon_w = if self.icon != DialogIcon::None {
                ICON_BADGE + 16
            } else {
                0
            };
            let inner_w = w.saturating_sub(2 * PAD);
            let text_avail = inner_w.saturating_sub(icon_w);
            let max_cells = text_avail / text::FONT_WIDTH;
            for seg in self.message.text().split('\n') {
                Self::wrap_into(&mut lines, seg, max_cells);
            }
            if lines.count == 0 {
                lines.push("");
            }

            // Đo rộng cần thiết cho nội dung, tiêu đề, dòng gợi ý và dòng trợ
            // giúp (tránh chữ dài vẽ đè lên nút bấm / gợi ý khi màn hình hẹp).
            let mut text_needed = GuiCanvas::text_width(self.title_text());
            text_needed = text_needed.max(GuiCanvas::text_width(
                i18n::tr("Trái/Phải hoặc Tab: chọn   Enter: xác nhận   Esc: hủy"),
            ));
            if self.help_shown {
                text_needed = text_needed.max(GuiCanvas::text_width(
                    i18n::tr("?: Trợ giúp   •   Enter: xác nhận   •   Esc hoặc X: hủy"),
                ));
            }
            for i in 0..lines.count {
                text_needed = text_needed.max(GuiCanvas::text_width(lines.items[i]));
            }
            // Khi không vẽ biểu tượng, cần chừa khoảng bên phải cho nút X
            // trên thanh tiêu đề (tránh tiêu đề dài chạm nút X).
            let title_needed = GuiCanvas::text_width(self.title_text())
                .saturating_add(2 * PAD)
                .saturating_add(if self.icon == DialogIcon::None { 32 } else { 0 });
            let max_w = screen_w.saturating_sub(2 * PAD);
            let min_w = 320usize.min(max_w);
            let w_needed = title_needed
                .max(text_needed.saturating_add(icon_w).saturating_add(2 * PAD))
                .max(total_btn.saturating_add(2 * PAD))
                .clamp(min_w, max_w);
            if w_needed == w {
                break;
            }
            w = w_needed;
        }

        let content_h = lines.count.saturating_mul(LINE_H).saturating_add(12);
        let help_h = if self.help_shown { LINE_H } else { 0 };
        let mut h = HEADER_H
            .saturating_add(12)
            .saturating_add(content_h)
            .saturating_add(help_h)
            .saturating_add(12)
            .saturating_add(FOOTER_H)
            .saturating_add(8);
        let max_h = screen_h.saturating_sub(2 * PAD);
        let min_h = 150usize.min(max_h);
        h = h.clamp(min_h, max_h);

        let x = screen_w.saturating_sub(w) / 2;
        let y = screen_h.saturating_sub(h) / 2;
        let text_x = x + PAD + if self.icon != DialogIcon::None { ICON_BADGE + 16 } else { 0 };
        let line_top = y + HEADER_H + 4;
        let footer_y = y + h.saturating_sub(FOOTER_H);
        let btn_y = footer_y + FOOTER_H.saturating_sub(BTN_H) / 2;
        let mut row_x = x + w.saturating_sub(PAD).saturating_sub(total_btn);
        let mut btns = [ButtonRect { x: 0, w: 0 }; 3];
        for i in 0..btn_count {
            btns[i] = ButtonRect { x: row_x, w: btn_w[i] };
            row_x = row_x.saturating_add(btn_w[i]).saturating_add(BTN_GAP);
        }
        let layout = Layout {
            x,
            y,
            w,
            h,
            text_x,
            line_top,
            hint_y: footer_y,
            btn_y,
            btns,
            btn_count,
        };
        (layout, lines)
    }

    fn rect(&self, screen_w: usize, screen_h: usize) -> (usize, usize, usize, usize) {
        let (layout, _) = Self::layout(self, screen_w, screen_h);
        (layout.x, layout.y, layout.w, layout.h)
    }

    /// Nút bấm ở (mx, my), hoặc None. `layout` được tính toán trước để tránh gọi lại.
    fn button_hit(&self, mx: usize, my: usize, layout: &Layout) -> Option<usize> {
        for i in 0..layout.btn_count {
            let b = &layout.btns[i];
            if (b.x..b.x.saturating_add(b.w)).contains(&mx)
                && (layout.btn_y..layout.btn_y.saturating_add(BTN_H)).contains(&my)
            {
                return Some(i);
            }
        }
        None
    }

    // ------------------------------------------------------------------
    // Sự kiện
    // ------------------------------------------------------------------

    /// Trả về `(nên vẽ lại, kết quả nếu hộp thoại đã đóng)`.
    pub fn handle(
        &mut self,
        event: InputEvent,
        screen_w: usize,
        screen_h: usize,
    ) -> (bool, Option<DialogResult>) {
        match event {
            InputEvent::Key(KeyEvent::Esc) => {
                self.result = Self::cancel_result(self.buttons);
                return (true, Some(self.result));
            }
            InputEvent::Key(KeyEvent::Enter | KeyEvent::Char(' ')) => {
                if self.button_count() == 0 {
                    return (false, None);
                }
                self.result = Self::result_for_button(self.buttons, self.selected);
                return (true, Some(self.result));
            }
            InputEvent::Key(KeyEvent::Char('?')) => {
                self.help_shown = !self.help_shown;
                return (true, None);
            }
            InputEvent::Key(KeyEvent::Left | KeyEvent::Up) => {
                let n = self.button_count();
                if n > 0 {
                    self.selected = (self.selected + n - 1) % n;
                }
                return (true, None);
            }
            InputEvent::Key(KeyEvent::Right | KeyEvent::Down | KeyEvent::Char('\t')) => {
                let n = self.button_count();
                if n > 0 {
                    self.selected = (self.selected + 1) % n;
                }
                return (true, None);
            }
            InputEvent::Key(_) => return (false, None),
            InputEvent::MouseMove(mx, my) | InputEvent::MouseLeftClick(mx, my) => {
                let layout = Self::layout(self, screen_w, screen_h).0;
                let (x, y, w, _) = (layout.x, layout.y, layout.w, layout.h);
                // Nút × ở góc trên phải (vùng draw_win11_dialog_card vẽ).
                let in_close = (x + w.saturating_sub(40)..x + w.saturating_sub(12)).contains(&mx)
                    && (y + 10..y + 36).contains(&my);
                match event {
                    InputEvent::MouseMove(_, _) => {
                        if in_close != self.close_hovered {
                            self.close_hovered = in_close;
                            return (true, None);
                        }
                        match self.button_hit(mx, my, &layout) {
                            Some(i) if i != self.selected => {
                                self.selected = i;
                                (true, None)
                            }
                            _ => (false, None),
                        }
                    }
                    InputEvent::MouseLeftClick(_, _) => {
                        if in_close {
                            self.result = Self::cancel_result(self.buttons);
                            return (true, Some(self.result));
                        }
                        if let Some(i) = self.button_hit(mx, my, &layout) {
                            self.result = Self::result_for_button(self.buttons, i);
                            return (true, Some(self.result));
                        }
                        (false, None)
                    }
                    _ => unreachable!(),
                }
            }
            _ => (false, None),
        }
    }

    // ------------------------------------------------------------------
    // Vẽ
    // ------------------------------------------------------------------

    /// Vẽ hộp thoại lên trên cảnh hiện tại theo phong cách Windows 11 Fluent Dark.
    /// Trả về khung hộp thoại (dùng để vẽ lại vùng bẩn nếu người điều phối muốn).
    pub fn render(
        &self,
        canvas: &mut GuiCanvas,
        screen_w: usize,
        screen_h: usize,
    ) -> (usize, usize, usize, usize) {
        let (layout, lines) = Self::layout(self, screen_w, screen_h);
        let (x, y, w, h) = (layout.x, layout.y, layout.w, layout.h);

        // Khung Win11 Fluent: backdrop, bóng, thân liền tiêu đề, khay đáy, nút ×.
        canvas.draw_win11_dialog_card(
            screen_w,
            screen_h,
            x,
            y,
            w,
            h,
            FOOTER_H,
            self.title_text(),
            self.close_hovered,
        );

        // Biểu tượng vòng sáng mờ (Soft Halo 36x36, bo tròn r = 18).
        if self.icon != DialogIcon::None {
            let (bg, ring, fg, glyph) = match self.icon {
                DialogIcon::Info => (
                    crate::theme::ICON_INFO_BG,
                    crate::theme::BTN_PRIMARY,
                    crate::theme::ICON_INFO_FG,
                    "i",
                ),
                DialogIcon::Warning => (
                    crate::theme::ICON_WARN_BG,
                    crate::theme::CAUTION,
                    crate::theme::ICON_WARN_FG,
                    "!",
                ),
                DialogIcon::Error => (
                    crate::theme::ICON_ERR_BG,
                    crate::theme::BTN_DANGER,
                    crate::theme::ICON_ERR_FG,
                    "x",
                ),
                DialogIcon::Question => (
                    crate::theme::ICON_INFO_BG,
                    crate::theme::ICON_INFO_FG,
                    crate::theme::ICON_INFO_FG,
                    "?",
                ),
                DialogIcon::None => unreachable!(),
            };
            let bx = x + PAD;
            let by = layout.line_top;
            let r = ICON_BADGE / 2;
            canvas.fill_round_rect(bx, by, ICON_BADGE, ICON_BADGE, r, bg);
            canvas.stroke_round_rect(bx, by, ICON_BADGE, ICON_BADGE, r, ring);
            let gw = GuiCanvas::text_width(glyph);
            let gy = by + ICON_BADGE.saturating_sub(text::FONT_HEIGHT) / 2;
            canvas.draw_text_blend(
                bx + ICON_BADGE.saturating_sub(gw) / 2,
                gy,
                glyph,
                fg,
            );
        }

        // Nội dung dừng trước mép trên của khay footer (chừa lề 14px).
        let content_bottom = y + h.saturating_sub(FOOTER_H).saturating_sub(14);
        let mut cy = layout.line_top;
        for i in 0..lines.count {
            if cy.saturating_add(LINE_H) > content_bottom {
                break;
            }
            canvas.draw_text_blend(layout.text_x, cy, lines.items[i], crate::theme::DLG_TEXT);
            cy += LINE_H;
        }

        // Góc dưới bên trái khay footer: gợi ý cực gọn (thay cho dòng BIOS cũ).
        let footer_text_y = layout.btn_y + BTN_H.saturating_sub(text::FONT_HEIGHT) / 2;
        let footer_hint = if self.help_shown {
            crate::i18n::tr("Tab: chọn  •  Enter: đồng ý  •  Esc: hủy")
        } else {
            crate::i18n::tr("?: Trợ giúp")
        };
        // Chỉ vẽ nếu không đè vào nút đầu tiên.
        if layout.btn_count == 0
            || x + PAD + GuiCanvas::text_width(footer_hint) + 16 < layout.btns[0].x
        {
            canvas.draw_text_blend(x + PAD, footer_text_y, footer_hint, crate::theme::DLG_MUTED);
        }

        // Các nút bấm có viền sáng 1px ở cạnh trên tạo độ bóng nổi Fluent.
        let (labels, btn_count) = self.button_labels();
        for i in 0..btn_count {
            let focused = self.selected == i;
            let is_danger = self.danger_button == Some(i);
            let (bg, top_hl, stroke, fg) = match (focused, is_danger) {
                (true, true) => (
                    crate::theme::BTN_DANGER,
                    crate::theme::BTN_DANGER_TOP,
                    crate::theme::ICON_ERR_FG,
                    crate::theme::WHITE,
                ),
                (false, true) => (
                    crate::theme::BTN_SECONDARY,
                    crate::theme::BTN_SECONDARY_TOP,
                    crate::theme::BTN_DANGER,
                    crate::theme::ICON_ERR_FG,
                ),
                (true, false) => (
                    crate::theme::BTN_PRIMARY,
                    crate::theme::BTN_PRIMARY_TOP,
                    crate::theme::BTN_PRIMARY_TOP,
                    crate::theme::WHITE,
                ),
                (false, false) => (
                    crate::theme::BTN_SECONDARY,
                    crate::theme::BTN_SECONDARY_TOP,
                    crate::theme::DLG_BORDER,
                    crate::theme::DLG_TEXT,
                ),
            };

            let bx = layout.btns[i].x;
            let bw = layout.btns[i].w;
            canvas.fill_round_rect(bx, layout.btn_y, bw, BTN_H, RADIUS_BTN, bg);
            canvas.stroke_round_rect(bx, layout.btn_y, bw, BTN_H, RADIUS_BTN, stroke);
            // Đường sáng kính 1px bên trong cạnh trên của nút.
            canvas.fill_rect(
                bx + RADIUS_BTN,
                layout.btn_y + 1,
                bw.saturating_sub(2 * RADIUS_BTN),
                1,
                top_hl,
            );

            let label = labels[i];
            let lw = GuiCanvas::text_width(label);
            canvas.draw_text_blend(
                bx + bw.saturating_sub(lw) / 2,
                layout.btn_y + BTN_H.saturating_sub(text::FONT_HEIGHT) / 2,
                label,
                fg,
            );
        }

        (x, y, w, h)
    }
}

/// Chủ sở hữu hộp thoại đang mở (dùng để định tuyến kết quả về đúng app).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DialogOwner {
    System,
    Explorer,
    SystemLog,
    // Sau này có thể thêm: App(u32),
}

/// Hộp thoại đang mở duy nhất, sở hữu bởi WindowManager.
pub struct ActiveDialog {
    pub owner: DialogOwner,
    pub tag: u32,      // Mã phân biệt mục đích gọi của app (xóa file, xóa log…)
    pub dialog: Dialog,
}

/// Hàng đợi hộp thoại cố định (không heap, không treo OS).
/// Giữ tối đa MAX_DIALOG_SLOTS hộp thoại; phần tử đầu tiên (slots[0]) là hộp
/// thoại hiện đang nhận sự kiện và vẽ trên cùng.
pub struct DialogQueue {
    slots: [Option<ActiveDialog>; MAX_DIALOG_SLOTS],
    len: usize,
}

const MAX_DIALOG_SLOTS: usize = 4;

impl DialogQueue {
    pub const fn new() -> Self {
        Self {
            slots: [None, None, None, None],
            len: 0,
        }
    }

    /// Hộp thoại hiện tại (đầu hàng đợi).
    pub fn current(&self) -> Option<&ActiveDialog> {
        self.slots[0].as_ref()
    }

    /// Hộp thoại hiện tại (mutable).
    pub fn current_mut(&mut self) -> Option<&mut ActiveDialog> {
        self.slots[0].as_mut()
    }

    /// Thêm hộp thoại vào cuối hàng đợi. Tra `false` nếu đầy hoặc đã có dialog
    /// cùng (owner, tag) trong hàng đợi (chống spam hộp thoại trùng nhau).
    pub fn push(&mut self, item: ActiveDialog) -> bool {
        if self.len >= MAX_DIALOG_SLOTS {
            return false;
        }
        if self.slots[..self.len]
            .iter()
            .flatten()
            .any(|d| d.owner == item.owner && d.tag == item.tag)
        {
            return false;
        }
        self.slots[self.len] = Some(item);
        self.len += 1;
        true
    }

    /// Lấy hộp thoại đầu hàng đợi và xóa, dịch các phần tử còn lại lên trước.
    pub fn pop_front(&mut self) -> Option<ActiveDialog> {
        if self.len == 0 {
            return None;
        }
        let first = self.slots[0].take();
        for i in 1..self.len {
            self.slots[i - 1] = self.slots[i].take();
        }
        self.slots[self.len - 1] = None;
        self.len -= 1;
        first
    }

    /// Hủy toàn bộ hộp thoại thuộc về `owner` (gọi khi app đóng/reset để tránh
    /// hộp thoại mồ côi kẹt trạng thái modal). Tra `true` nếu đã xóa ít nhất
    /// một dialog (đánh dấu cần vẽ lại màn hình sau khi gọi).
    pub fn cancel_owner(&mut self, owner: DialogOwner) -> bool {
        let old_len = self.len;
        let mut write = 0;
        for read in 0..self.len {
            let keep = self.slots[read]
                .as_ref()
                .map_or(false, |d| d.owner != owner);
            if keep {
                if write != read {
                    self.slots[write] = self.slots[read].take();
                }
                write += 1;
            } else {
                self.slots[read] = None;
            }
        }
        for i in write..self.len {
            self.slots[i] = None;
        }
        self.len = write;
        self.len != old_len
    }

    /// Số hộp thoại đang chờ trong hàng đợi.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
}
