//! Right-click context menu and Properties dialog for Desktop icons and Desktop background.
use core::fmt::{self, Write};

use crate::canvas::GuiCanvas;
use crate::explorer::DesktopIcon;
use crate::vfs::{Vfs, MAX_DIRECTORY_ENTRIES as MAX_NODES};
use crate::log::{self, LOG_CAPACITY};
use crate::ps2::{InputEvent, KeyEvent};
use crate::serial_println;

const MENU_W: usize = 232;
const MENU_H: usize = 220;
const PROP_W: usize = 448;
const PROP_H: usize = 232;

struct SmallLine {
    bytes: [u8; 96],
    len: usize,
}
impl SmallLine {
    fn new() -> Self {
        Self {
            bytes: [0; 96],
            len: 0,
        }
    }
    fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}
impl Write for SmallLine {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        let avail = self.bytes.len().saturating_sub(self.len);
        let take = value.len().min(avail);
        self.bytes[self.len..self.len + take].copy_from_slice(&value.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ContextTarget {
    Icon(DesktopIcon),
    Desktop,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ContextAction {
    OpenIcon(DesktopIcon),
    ClearSelection,
    RefreshDesktop,
    RenameComputer,
    DisplaySettings,
}

/// Mức độ vẽ lại cần thiết cho menu chuột phải sau một sự kiện.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CtxRedraw {
    /// Không cần vẽ lại gì (chỉ consume sự kiện).
    None,
    /// Vẽ lại chỉ các dòng trong khung menu (x, y, w, h).
    RowsOnly(usize, usize, usize, usize),
    /// Vẽ lại toàn màn hình (mở/đóng menu, dialog, lệnh…).
    Full,
}

pub struct DesktopContextMenu {
    target: Option<ContextTarget>,
    x: usize,
    y: usize,
    selected: usize,
    properties: Option<DesktopIcon>,
}

impl DesktopContextMenu {
    pub const fn new() -> Self {
        Self {
            target: None,
            x: 0,
            y: 0,
            selected: 0,
            properties: None,
        }
    }

    pub fn visible(&self) -> bool {
        self.target.is_some() || self.properties.is_some()
    }

    pub fn close(&mut self) {
        self.target = None;
    }

    pub fn open_at(
        &mut self,
        target: ContextTarget,
        mx: usize,
        my: usize,
        screen_w: usize,
        screen_h: usize,
    ) {
        self.properties = None;
        self.target = Some(target);
        self.selected = 0;
        self.x = mx.min(screen_w.saturating_sub(MENU_W + 6));
        self.y = my.min(screen_h.saturating_sub(32 + MENU_H + 6));
        match target {
            ContextTarget::Icon(icon) => {
                serial_println!(
                    "[CTX MENU] opened icon={:?} x={} y={}",
                    icon,
                    self.x,
                    self.y
                );
            }
            ContextTarget::Desktop => {
                serial_println!("[CTX MENU] opened desktop x={} y={}", self.x, self.y);
            }
        }
    }

    /// Khung cua menu chuot phai (neu dang mo), dung de kiem tra giao voi vung taskbar.
    pub fn frame_rect(&self) -> Option<(usize, usize, usize, usize)> {
        self.target.map(|_| (self.x, self.y, MENU_W, MENU_H))
    }

    fn row_y(menu_y: usize, row: usize, is_icon: bool) -> usize {
        menu_y + 38 + row * 34 + if is_icon && row >= 2 { 8 } else { 0 }
    }

    fn prop_rect(screen_w: usize, screen_h: usize) -> (usize, usize) {
        (
            screen_w.saturating_sub(PROP_W) / 2,
            screen_h.saturating_sub(PROP_H + 32) / 2,
        )
    }

    fn activate(&mut self, target: ContextTarget, row: usize) -> Option<ContextAction> {
        self.target = None;
        match target {
            ContextTarget::Icon(icon) => match row {
                0 | 1 => Some(ContextAction::OpenIcon(icon)),
                2 if icon == DesktopIcon::MySystem => Some(ContextAction::RenameComputer),
                2 => Some(ContextAction::ClearSelection),
                _ => {
                    self.properties = Some(icon);
                    serial_println!("[CTX MENU] properties icon={:?}", icon);
                    None
                }
            },
            ContextTarget::Desktop => match row {
                0 => Some(ContextAction::OpenIcon(DesktopIcon::MySystem)),
                1 => Some(ContextAction::OpenIcon(DesktopIcon::EasyNote)),
                2 => Some(ContextAction::OpenIcon(DesktopIcon::SystemLog)),
                3 => Some(ContextAction::DisplaySettings),
                _ => Some(ContextAction::RefreshDesktop),
            },
        }
    }

    /// Returns `(consumed, ctx_redraw, action)`.
    pub fn handle(
        &mut self,
        event: InputEvent,
        screen_w: usize,
        screen_h: usize,
    ) -> (bool, CtxRedraw, Option<ContextAction>) {
        if self.properties.is_some() {
            let (px, py) = Self::prop_rect(screen_w, screen_h);
            match event {
                InputEvent::Key(KeyEvent::Enter | KeyEvent::Esc) => {
                    self.properties = None;
                    return (true, CtxRedraw::Full, None);
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    let close_top = (px + PROP_W - 30..px + PROP_W - 6).contains(&mx)
                        && (py + 5..py + 29).contains(&my);
                    let close_btn = (px + PROP_W - 148..px + PROP_W - 18).contains(&mx)
                        && (py + PROP_H - 44..py + PROP_H - 14).contains(&my);
                    if close_top || close_btn {
                        self.properties = None;
                    }
                    return (true, CtxRedraw::Full, None);
                }
                InputEvent::MouseMove(_, _) => return (false, CtxRedraw::None, None),
                InputEvent::MouseRightClick(_, _) => {
                    self.properties = None;
                    return (false, CtxRedraw::Full, None);
                }
                _ => return (true, CtxRedraw::None, None),
            }
        }

        let Some(target) = self.target else {
            return (false, CtxRedraw::None, None);
        };
        let is_icon = matches!(target, ContextTarget::Icon(_));

        match event {
            InputEvent::Key(KeyEvent::Esc | KeyEvent::AltTab | KeyEvent::SystemMenu) => {
                self.target = None;
                (true, CtxRedraw::Full, None)
            }
            InputEvent::Key(KeyEvent::Down) => {
                let row_count = if is_icon { 4 } else { 5 };
                self.selected = (self.selected + 1) % row_count;
                (
                    true,
                    CtxRedraw::RowsOnly(self.x, self.y, MENU_W, MENU_H),
                    None,
                )
            }
            InputEvent::Key(KeyEvent::Up) => {
                let row_count = if is_icon { 4 } else { 5 };
                self.selected = (self.selected + row_count - 1) % row_count;
                (
                    true,
                    CtxRedraw::RowsOnly(self.x, self.y, MENU_W, MENU_H),
                    None,
                )
            }
            InputEvent::Key(KeyEvent::Home) => {
                self.selected = 0;
                (
                    true,
                    CtxRedraw::RowsOnly(self.x, self.y, MENU_W, MENU_H),
                    None,
                )
            }
            InputEvent::Key(KeyEvent::End) => {
                let row_count = if is_icon { 4 } else { 5 };
                self.selected = row_count - 1;
                (
                    true,
                    CtxRedraw::RowsOnly(self.x, self.y, MENU_W, MENU_H),
                    None,
                )
            }
            InputEvent::Key(KeyEvent::Enter) => {
                let action = self.activate(target, self.selected);
                (true, CtxRedraw::Full, action)
            }
            InputEvent::MouseMove(mx, my) => {
                if (self.x..self.x + MENU_W).contains(&mx)
                    && (self.y..self.y + MENU_H).contains(&my)
                {
                    let row_count = if is_icon { 4 } else { 5 };
                    for row in 0..row_count {
                        let ry = Self::row_y(self.y, row, is_icon);
                        if (ry..ry + 30).contains(&my) && self.selected != row {
                            self.selected = row;
                            return (
                                false,
                                CtxRedraw::RowsOnly(self.x, self.y, MENU_W, MENU_H),
                                None,
                            );
                        }
                    }
                }
                (false, CtxRedraw::None, None)
            }
            InputEvent::MouseLeftClick(mx, my) => {
                if (self.x..self.x + MENU_W).contains(&mx)
                    && (self.y..self.y + MENU_H).contains(&my)
                {
                    let row_count = if is_icon { 4 } else { 5 };
                    for row in 0..row_count {
                        let ry = Self::row_y(self.y, row, is_icon);
                        if (ry..ry + 30).contains(&my) {
                            let action = self.activate(target, row);
                            return (true, CtxRedraw::Full, action);
                        }
                    }
                    (true, CtxRedraw::None, None)
                } else {
                    self.target = None;
                    (true, CtxRedraw::Full, None)
                }
            }
            InputEvent::MouseRightClick(_, _) => {
                // Let WindowManager re-open the context menu at the new right-click coordinates.
                self.target = None;
                (false, CtxRedraw::Full, None)
            }
            _ => (true, CtxRedraw::None, None),
        }
    }

    fn icon_title(icon: DesktopIcon) -> &'static str {
        match icon {
            DesktopIcon::MySystem => crate::i18n::tr("Máy tính"),
            DesktopIcon::EasyNote => crate::i18n::tr("Ghi chú"),
            DesktopIcon::SystemLog => crate::i18n::tr("Nhật ký hệ thống"),
            DesktopIcon::InstallSetup => crate::i18n::tr("Cài đặt"),
            DesktopIcon::RemoteSupport => crate::i18n::tr("Hỗ trợ từ xa"),
            DesktopIcon::None => crate::i18n::tr("Màn hình nền"),
        }
    }

    /// Chi ve lai cac hang (dong) trong khung menu chuot phải,
    /// KHONG goi drop_shadow / fill_round_rect khung ngoai va khong ve lai nen Desktop.
    /// Dung cho Dirty-Rect khi chi thay doi dong hover.
    pub fn render_rows_only(&self, canvas: &mut GuiCanvas, _width: usize, _height: usize, _fs: &Vfs) {
        let Some(target) = self.target else {
            return;
        };
        let is_icon = matches!(target, ContextTarget::Icon(_));
        let panel = crate::theme::FLYOUT_BG;
        let white = crate::theme::NEUTRAL_100;
        let accent = crate::theme::ACCENT_LIGHT;

        let items: &[&str] = match target {
            ContextTarget::Icon(DesktopIcon::MySystem) => &[
                crate::i18n::tr("Mở"),
                crate::i18n::tr("Mở cửa sổ mới"),
                crate::i18n::tr("Tên máy"),
                crate::i18n::tr("Thuộc tính..."),
            ],
            ContextTarget::Icon(_) => &[
                crate::i18n::tr("Mở"),
                crate::i18n::tr("Mở cửa sổ mới"),
                crate::i18n::tr("Bỏ chọn"),
                crate::i18n::tr("Thuộc tính..."),
            ],
            ContextTarget::Desktop => &[
                crate::i18n::tr("Mở máy tính"),
                crate::i18n::tr("Mở ghi chú"),
                crate::i18n::tr("Mở nhật ký hệ thống"),
                crate::i18n::tr("Cài đặt màn hình..."),
                crate::i18n::tr("Làm mới màn hình nền"),
            ],
        };

        if is_icon {
            let sep_y = Self::row_y(self.y, 1, true) + 33;
            canvas.fill_rect(self.x + 12, sep_y, MENU_W - 24, 1, crate::theme::NEUTRAL_700);
        }

        for (row, label) in items.iter().enumerate() {
            let ry = Self::row_y(self.y, row, is_icon);
            let bg = if row == self.selected {
                crate::theme::FLYOUT_HOVER
            } else {
                panel
            };
            canvas.fill_round_rect(self.x + 6, ry, MENU_W - 12, 30, crate::theme::RADIUS_CONTROL, bg);
            canvas.draw_text(
                self.x + 18,
                ry + 7, crate::i18n::tr(label),
                if row == self.selected {
                    crate::theme::WHITE
                } else if is_icon && row == 0 {
                    crate::theme::SKY_300
                } else {
                    white
                },
                bg,
            );
        }
    }

    pub fn render(
        &self,
        canvas: &mut GuiCanvas,
        screen_w: usize,
        screen_h: usize,
        fs: &Vfs,
    ) {
        let panel = crate::theme::FLYOUT_BG;
        let white = crate::theme::NEUTRAL_100;
        let accent = crate::theme::ACCENT_LIGHT;

        if let Some(target) = self.target {
            let is_icon = matches!(target, ContextTarget::Icon(_));
            canvas.drop_shadow(self.x, self.y, MENU_W, MENU_H);
            canvas.fill_round_rect(self.x, self.y, MENU_W, MENU_H, crate::theme::RADIUS_WINDOW, panel);
            canvas.stroke_round_rect(self.x, self.y, MENU_W, MENU_H, crate::theme::RADIUS_WINDOW, crate::theme::NEUTRAL_600);

            let header = match target {
                ContextTarget::Icon(icon) => Self::icon_title(icon),
                ContextTarget::Desktop => crate::i18n::tr("Màn hình nền - Easy OS"),
            };
            canvas.fill_rect(self.x + 12, self.y + 32, MENU_W - 24, 1, crate::theme::NEUTRAL_700);
            canvas.draw_text(self.x + 14, self.y + 8, header, accent, panel);

            let items: &[&str] = match target {
                ContextTarget::Icon(DesktopIcon::MySystem) => &[
                    crate::i18n::tr("Mở"),
                    crate::i18n::tr("Mở cửa sổ mới"),
                    crate::i18n::tr("Tên máy"),
                    crate::i18n::tr("Thuộc tính..."),
                ],
                ContextTarget::Icon(_) => &[
                    crate::i18n::tr("Mở"),
                    crate::i18n::tr("Mở cửa sổ mới"),
                    crate::i18n::tr("Bỏ chọn"),
                    crate::i18n::tr("Thuộc tính..."),
                ],
                ContextTarget::Desktop => &[
                    crate::i18n::tr("Mở máy tính"),
                    crate::i18n::tr("Mở ghi chú"),
                    crate::i18n::tr("Mở nhật ký hệ thống"),
                    crate::i18n::tr("Cài đặt màn hình..."),
                    crate::i18n::tr("Làm mới màn hình nền"),
                ],
            };

            if is_icon {
                let sep_y = Self::row_y(self.y, 1, true) + 33;
                canvas.fill_rect(self.x + 12, sep_y, MENU_W - 24, 1, crate::theme::NEUTRAL_700);
            }

            for (row, label) in items.iter().enumerate() {
                let ry = Self::row_y(self.y, row, is_icon);
                let bg = if row == self.selected {
                    crate::theme::FLYOUT_HOVER
                } else {
                    panel
                };
                canvas.fill_round_rect(self.x + 6, ry, MENU_W - 12, 30, crate::theme::RADIUS_CONTROL, bg);
                canvas.draw_text(
                    self.x + 18,
                    ry + 7, crate::i18n::tr(label),
                    if row == self.selected {
                        crate::theme::WHITE
                    } else if is_icon && row == 0 {
                        crate::theme::SKY_300
                    } else {
                        white
                    },
                    bg,
                );
            }
        }

        if let Some(icon) = self.properties {
            let (px, py) = Self::prop_rect(screen_w, screen_h);
            let mut line = SmallLine::new();
            let _ = crate::tr_write!(line, "Thuộc tính: {}", Self::icon_title(icon));
            canvas.draw_dialog_card(
                px,
                py,
                PROP_W,
                PROP_H,
                crate::theme::TITLE_BG_ACTIVE,
                crate::theme::TITLE_TEXT,
                crate::theme::NEUTRAL_50,
                crate::theme::WINDOW_STROKE_ACTIVE,
                line.text(),
                true,
            );

            let ink = crate::theme::NEUTRAL_900;
            let sub = crate::theme::NEUTRAL_600;
            let card = crate::theme::NEUTRAL_50;

            match icon {
                DesktopIcon::MySystem => {
                    let used = fs.cached_objects();
                    canvas.draw_text(px + 18, py + 48, crate::i18n::tr("Loại: Trình quản lý tệp"), ink, card);
                    canvas.draw_text(px + 18, py + 76, crate::i18n::tr("Vị trí: /Root (Hệ thống tệp RAM)"), sub, card);
                    line.len = 0;
                    let _ = crate::tr_write!(line, "Trạng thái: Đang lưu {}/{} đối tượng trong RAM", used, MAX_NODES);
                    canvas.draw_text(px + 18, py + 104, line.text(), sub, card);
                    canvas.draw_text(px + 18, py + 132, crate::i18n::tr("Thao tác: Tạo thư mục [N], Tạo tệp [F], Xóa [D]"), sub, card);
                }
                DesktopIcon::EasyNote => {
                    canvas.draw_text(px + 18, py + 48, crate::i18n::tr("Loại: Trình soạn thảo văn bản"), ink, card);
                    canvas.draw_text(px + 18, py + 76, crate::i18n::tr("Định dạng: Văn bản UTF-8 (.txt)"), sub, card);
                    canvas.draw_text(px + 18, py + 104, crate::i18n::tr("Bộ đệm: Tối đa 512 byte / tệp"), sub, card);
                    canvas.draw_text(px + 18, py + 132, crate::i18n::tr("Phím tắt: Ctrl+S (lưu), Ctrl+N (tệp mới)"), sub, card);
                }
                DesktopIcon::SystemLog => {
                    let mut page = const { log::LogPage::empty() };
                    log::read_page(None, 0, 1, true, &mut page);
                    canvas.draw_text(px + 18, py + 48, crate::i18n::tr("Loại: Trình xem nhật ký hệ thống"), ink, card);
                    line.len = 0;
                    let _ = crate::tr_write!(line, "Bộ nhớ vòng: {}/{} sự kiện kèm ngày giờ RTC", page.total, LOG_CAPACITY);
                    canvas.draw_text(px + 18, py + 76, line.text(), sub, card);
                    canvas.draw_text(px + 18, py + 104, crate::i18n::tr("Bộ lọc: Tất cả [A], Tin [I], Báo [W], Lỗi [E]"), sub, card);
                    canvas.draw_text(px + 18, py + 132, crate::i18n::tr("Điều hướng: PgUp/PgDn, Home/End, Theo dõi [F]"), sub, card);
                }
                DesktopIcon::InstallSetup => {
                    canvas.draw_text(px + 18, py + 48, crate::i18n::tr("Loại: Trình cài đặt và phân vùng ổ đĩa"), ink, card);
                    canvas.draw_text(px + 18, py + 76, crate::i18n::tr("Định dạng hỗ trợ: MBR / EBR + FAT32 (LBA28)"), sub, card);
                    canvas.draw_text(px + 18, py + 104, crate::i18n::tr("Tính năng: Tạo mới [N], Xóa [D], Định dạng [F]"), sub, card);
                    canvas.draw_text(px + 18, py + 132, crate::i18n::tr("Ghi chú: Tự động gỡ bỏ sau khi cài lên ổ đĩa"), sub, card);
                }
                DesktopIcon::RemoteSupport => {
                    canvas.draw_text(px + 18, py + 48, crate::i18n::tr("Loại: Dịch vụ điều khiển từ xa"), ink, card);
                    canvas.draw_text(px + 18, py + 76, crate::i18n::tr("Vị trí: Bảng điều khiển góc trên phải màn hình"), sub, card);
                    canvas.draw_text(px + 18, py + 104, crate::i18n::tr("Bắt đầu: Biểu tượng Màn hình nền hoặc menu Installer [H]"), sub, card);
                    canvas.draw_text(px + 18, py + 132, crate::i18n::tr("Xem thêm: ID phiên và mật khẩu kết nối"), sub, card);
                }
                DesktopIcon::None => {}
            }

            canvas.fill_rect(px + 18, py + 168, PROP_W - 36, 1, crate::theme::NEUTRAL_300);
            canvas.draw_primary_button(px + PROP_W - 148, py + PROP_H - 44, 130, 30, "Đóng [Esc]");
        }
    }
}
