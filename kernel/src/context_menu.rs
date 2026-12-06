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

    /// Returns `(consumed, needs_redraw, action)`.
    pub fn handle(
        &mut self,
        event: InputEvent,
        screen_w: usize,
        screen_h: usize,
    ) -> (bool, bool, Option<ContextAction>) {
        if self.properties.is_some() {
            let (px, py) = Self::prop_rect(screen_w, screen_h);
            match event {
                InputEvent::Key(KeyEvent::Enter | KeyEvent::Esc) => {
                    self.properties = None;
                    return (true, true, None);
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    let close_top = (px + PROP_W - 30..px + PROP_W - 6).contains(&mx)
                        && (py + 5..py + 29).contains(&my);
                    let close_btn = (px + PROP_W - 148..px + PROP_W - 18).contains(&mx)
                        && (py + PROP_H - 44..py + PROP_H - 14).contains(&my);
                    if close_top || close_btn {
                        self.properties = None;
                    }
                    return (true, true, None);
                }
                InputEvent::MouseMove(_, _) => return (false, false, None),
                InputEvent::MouseRightClick(_, _) => {
                    self.properties = None;
                    return (false, true, None);
                }
                _ => return (true, false, None),
            }
        }

        let Some(target) = self.target else {
            return (false, false, None);
        };
        let is_icon = matches!(target, ContextTarget::Icon(_));

        match event {
            InputEvent::Key(KeyEvent::Esc | KeyEvent::AltTab | KeyEvent::SystemMenu) => {
                self.target = None;
                (true, true, None)
            }
            InputEvent::Key(KeyEvent::Down) => {
                let row_count = if is_icon { 4 } else { 5 };
                self.selected = (self.selected + 1) % row_count;
                (true, true, None)
            }
            InputEvent::Key(KeyEvent::Up) => {
                let row_count = if is_icon { 4 } else { 5 };
                self.selected = (self.selected + row_count - 1) % row_count;
                (true, true, None)
            }
            InputEvent::Key(KeyEvent::Home) => {
                self.selected = 0;
                (true, true, None)
            }
            InputEvent::Key(KeyEvent::End) => {
                let row_count = if is_icon { 4 } else { 5 };
                self.selected = row_count - 1;
                (true, true, None)
            }
            InputEvent::Key(KeyEvent::Enter) => {
                let action = self.activate(target, self.selected);
                (true, true, action)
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
                            return (false, true, None);
                        }
                    }
                }
                (false, false, None)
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
                            return (true, true, action);
                        }
                    }
                    (true, false, None)
                } else {
                    self.target = None;
                    (true, true, None)
                }
            }
            InputEvent::MouseRightClick(_, _) => {
                // Let WindowManager re-open the context menu at the new right-click coordinates.
                self.target = None;
                (false, true, None)
            }
            _ => (true, false, None),
        }
    }

    fn icon_title(icon: DesktopIcon) -> &'static str {
        match icon {
            DesktopIcon::MySystem => "My System",
            DesktopIcon::EasyNote => "Easy Note",
            DesktopIcon::SystemLog => "System Log",
            DesktopIcon::InstallSetup => "Easy Setup",
            DesktopIcon::None => "Desktop",
        }
    }

    pub fn render(
        &self,
        canvas: &mut GuiCanvas,
        screen_w: usize,
        screen_h: usize,
        fs: &Vfs,
    ) {
        let panel = (0x0F, 0x1E, 0x34);
        let white = (0xF1, 0xF5, 0xF9);
        let accent = (0x38, 0xBD, 0xF8);

        if let Some(target) = self.target {
            let is_icon = matches!(target, ContextTarget::Icon(_));
            canvas.fill_rect(self.x + 5, self.y + 5, MENU_W, MENU_H, (0x07, 0x0E, 0x18));
            canvas.fill_rect(self.x, self.y, MENU_W, MENU_H, panel);
            canvas.draw_border(self.x, self.y, MENU_W, MENU_H, accent);

            let header = match target {
                ContextTarget::Icon(icon) => Self::icon_title(icon),
                ContextTarget::Desktop => "Desktop - Easy OS",
            };
            canvas.fill_rect(self.x + 2, self.y + 2, MENU_W - 4, 30, (0x16, 0x2A, 0x47));
            canvas.draw_text(self.x + 14, self.y + 8, header, accent, (0x16, 0x2A, 0x47));

            let items: &[&str] = match target {
                ContextTarget::Icon(DesktopIcon::MySystem) => &[
                    "Mo (Open)",
                    "Mo cua so moi",
                    "Ten may",
                    "Thuoc tinh...",
                ],
                ContextTarget::Icon(_) => &[
                    "Mo (Open)",
                    "Mo cua so moi",
                    "Bo chon",
                    "Thuoc tinh...",
                ],
                ContextTarget::Desktop => &[
                    "Mo My System",
                    "Mo Easy Note",
                    "Mo System Log",
                    "Cai dat man hinh...",
                    "Lam moi Desktop",
                ],
            };

            if is_icon {
                let sep_y = Self::row_y(self.y, 1, true) + 33;
                canvas.fill_rect(self.x + 12, sep_y, MENU_W - 24, 1, (0x33, 0x41, 0x55));
            }

            for (row, label) in items.iter().enumerate() {
                let ry = Self::row_y(self.y, row, is_icon);
                let bg = if row == self.selected {
                    (0x25, 0x63, 0xEB)
                } else {
                    panel
                };
                canvas.fill_rect(self.x + 6, ry, MENU_W - 12, 30, bg);
                canvas.draw_text(
                    self.x + 18,
                    ry + 7,
                    label,
                    if row == self.selected {
                        (0xFF, 0xFF, 0xFF)
                    } else if is_icon && row == 0 {
                        (0x7D, 0xD3, 0xFC)
                    } else {
                        white
                    },
                    bg,
                );
            }
        }

        if let Some(icon) = self.properties {
            let (px, py) = Self::prop_rect(screen_w, screen_h);
            canvas.fill_rect(px + 6, py + 6, PROP_W, PROP_H, (0x07, 0x0E, 0x18));
            canvas.fill_rect(px, py, PROP_W, PROP_H, (0xF8, 0xFA, 0xFC));
            canvas.draw_border(px, py, PROP_W, PROP_H, (0x25, 0x63, 0xEB));
            canvas.fill_rect(px + 2, py + 2, PROP_W - 4, 32, (0x1E, 0x3A, 0x8A));

            let mut line = SmallLine::new();
            let _ = write!(line, "Thuoc tinh: {}", Self::icon_title(icon));
            canvas.draw_text(px + 14, py + 9, line.text(), (0xFF, 0xFF, 0xFF), (0x1E, 0x3A, 0x8A));
            canvas.fill_rect(px + PROP_W - 30, py + 5, 24, 24, (0xDC, 0x26, 0x26));
            canvas.draw_text(
                px + PROP_W - 22,
                py + 8,
                "X",
                (0xFF, 0xFF, 0xFF),
                (0xDC, 0x26, 0x26),
            );

            let ink = (0x0F, 0x17, 0x2A);
            let sub = (0x47, 0x55, 0x69);
            let card = (0xF8, 0xFA, 0xFC);

            match icon {
                DesktopIcon::MySystem => {
                    let used = fs.cached_objects();
                    canvas.draw_text(px + 18, py + 48, "Loai: Trinh quan ly he thong Easy Explorer", ink, card);
                    canvas.draw_text(px + 18, py + 76, "Vi tri: /Root (RAM Filesystem)", sub, card);
                    line.len = 0;
                    let _ = write!(line, "Trang thai: Dang luu {}/{} doi tuong trong RAM", used, MAX_NODES);
                    canvas.draw_text(px + 18, py + 104, line.text(), sub, card);
                    canvas.draw_text(px + 18, py + 132, "Thao tac: Tao thu muc [N], Tao file [F], Xoa [D]", sub, card);
                }
                DesktopIcon::EasyNote => {
                    canvas.draw_text(px + 18, py + 48, "Loai: Trinh soan thao van ban Easy Note", ink, card);
                    canvas.draw_text(px + 18, py + 76, "Dinh dang: Van ban UTF-8 (.txt)", sub, card);
                    canvas.draw_text(px + 18, py + 104, "Bo dem: Toi da 512 bytes / tap tin", sub, card);
                    canvas.draw_text(px + 18, py + 132, "Phim tat: Ctrl+S (luu), Ctrl+N (file moi)", sub, card);
                }
                DesktopIcon::SystemLog => {
                    let mut page = const { log::LogPage::empty() };
                    log::read_page(None, 0, 1, true, &mut page);
                    canvas.draw_text(px + 18, py + 48, "Loai: Trinh xem nhat ky he thong (System Log)", ink, card);
                    line.len = 0;
                    let _ = write!(line, "Bo nho vong: {}/{} su kien kem ngay gio RTC", page.total, LOG_CAPACITY);
                    canvas.draw_text(px + 18, py + 76, line.text(), sub, card);
                    canvas.draw_text(px + 18, py + 104, "Bo loc: All [A], Info [I], Warn [W], Error [E]", sub, card);
                    canvas.draw_text(px + 18, py + 132, "Dieu huong: PgUp/PgDn, Home/End, Follow [F]", sub, card);
                }
                DesktopIcon::InstallSetup => {
                    canvas.draw_text(px + 18, py + 48, "Loai: Trinh chia o dia & cai dat Easy OS Setup", ink, card);
                    canvas.draw_text(px + 18, py + 76, "Dinh dang ho tro: MBR / EBR + FAT32 (LBA28)", sub, card);
                    canvas.draw_text(px + 18, py + 104, "Tinh nang: Tao moi [N], Xoa [D], Format [F]", sub, card);
                    canvas.draw_text(px + 18, py + 132, "Ghi chu: Tu dong go bo sau khi cai len o dia", sub, card);
                }
                DesktopIcon::None => {}
            }

            canvas.fill_rect(px + 18, py + 168, PROP_W - 36, 1, (0xCB, 0xD5, 0xE1));
            canvas.fill_rect(px + PROP_W - 148, py + PROP_H - 44, 130, 30, (0x25, 0x63, 0xEB));
            canvas.draw_text(
                px + PROP_W - 126,
                py + PROP_H - 36,
                "Dong [Esc]",
                (0xFF, 0xFF, 0xFF),
                (0x25, 0x63, 0xEB),
            );
        }
    }
}
