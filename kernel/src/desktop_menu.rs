use crate::canvas::GuiCanvas;
use crate::power::Action;
use crate::ps2::{InputEvent, KeyEvent};

pub const TASK_START: usize = 104;
pub const STATUS_WIDTH: usize = 240;
const MENU_WIDTH: usize = 286;
const LABELS_WITH_SETUP: [&str; 6] = [
    "My Computer",
    "Notepad",
    "System Log",
    "Install Easy OS",
    "Restart",
    "Shutdown",
];
const LABELS_INSTALLED: [&str; 5] = [
    "My Computer",
    "Notepad",
    "System Log",
    "Restart",
    "Shutdown",
];

#[derive(Clone, Copy)]
pub enum Command {
    Computer,
    Notepad,
    Logs,
    Setup,
    Power(Action),
}

pub struct DesktopMenu {
    open: bool,
    selected: usize,
    confirmation: Option<Action>,
    confirm_yes: bool,
    error: Option<&'static str>,
}

impl DesktopMenu {
    pub const fn new() -> Self {
        Self {
            open: false,
            selected: 0,
            confirmation: None,
            confirm_yes: false,
            error: None,
        }
    }
    pub fn visible(&self) -> bool {
        self.open || self.confirmation.is_some() || self.error.is_some()
    }
    pub fn power_failed(&mut self, message: &'static str) {
        self.error = Some(message);
    }
    fn has_setup() -> bool {
        crate::installer_gui::is_setup_available()
    }
    fn labels() -> &'static [&'static str] {
        if Self::has_setup() {
            &LABELS_WITH_SETUP
        } else {
            &LABELS_INSTALLED
        }
    }
    fn menu_height() -> usize {
        if Self::has_setup() {
            338
        } else {
            300
        }
    }
    fn power_start() -> usize {
        if Self::has_setup() {
            4
        } else {
            3
        }
    }
    fn menu_y(height: usize) -> usize {
        height.saturating_sub(32 + 6 + Self::menu_height())
    }
    fn row_y(y: usize, row: usize) -> usize {
        y + 74 + row * 38 + if row >= Self::power_start() { 12 } else { 0 }
    }
    fn dialog(width: usize, height: usize) -> (usize, usize) {
        (
            width.saturating_sub(464) / 2,
            height.saturating_sub(212) / 2,
        )
    }
    fn choose(&mut self) -> Option<Command> {
        self.open = false;
        let has_setup = Self::has_setup();
        let power_start = Self::power_start();
        match self.selected {
            0 => Some(Command::Computer),
            1 => Some(Command::Notepad),
            2 => Some(Command::Logs),
            3 if has_setup => Some(Command::Setup),
            index => {
                self.confirmation = Some(if index == power_start {
                    Action::Restart
                } else {
                    Action::Shutdown
                });
                self.confirm_yes = false;
                None
            }
        }
    }
    pub fn handle(
        &mut self,
        event: InputEvent,
        width: usize,
        height: usize,
    ) -> (bool, Option<Command>) {
        if self.error.is_some() {
            match event {
                InputEvent::Key(KeyEvent::Enter | KeyEvent::Esc)
                | InputEvent::MouseLeftClick(_, _) => self.error = None,
                _ => {}
            }
            return (true, None);
        }
        if let Some(action) = self.confirmation {
            let (x, y) = Self::dialog(width, height);
            let mut confirm = false;
            match event {
                InputEvent::Key(KeyEvent::Esc | KeyEvent::SystemMenu) => self.confirmation = None,
                InputEvent::Key(KeyEvent::Left) => self.confirm_yes = false,
                InputEvent::Key(KeyEvent::Right) => self.confirm_yes = true,
                InputEvent::Key(KeyEvent::Enter) => {
                    confirm = self.confirm_yes;
                    self.confirmation = None;
                }
                InputEvent::MouseLeftClick(mx, my) if (y + 156..y + 190).contains(&my) => {
                    if (x + 24..x + 216).contains(&mx) {
                        self.confirmation = None;
                    }
                    if (x + 240..x + 432).contains(&mx) {
                        confirm = true;
                        self.confirmation = None;
                    }
                }
                _ => {}
            }
            return (
                true,
                if confirm {
                    Some(Command::Power(action))
                } else {
                    None
                },
            );
        }
        let toggle = matches!(event, InputEvent::Key(KeyEvent::SystemMenu))
            || matches!(event, InputEvent::MouseLeftClick(x, y) if (6..98).contains(&x) && y >= height.saturating_sub(32));
        if toggle {
            self.open = !self.open;
            self.selected = 0;
            crate::serial_println!(
                "[SYSTEM MENU] {}",
                if self.open { "opened" } else { "closed" }
            );
            return (true, None);
        }
        if !self.open {
            return (false, None);
        }
        let labels = Self::labels();
        let menu_h = Self::menu_height();
        if self.selected >= labels.len() {
            self.selected = labels.len() - 1;
        }
        let y = Self::menu_y(height);
        match event {
            InputEvent::Key(KeyEvent::Esc | KeyEvent::AltTab) => self.open = false,
            InputEvent::Key(KeyEvent::Down) => self.selected = (self.selected + 1) % labels.len(),
            InputEvent::Key(KeyEvent::Up) => {
                self.selected = (self.selected + labels.len() - 1) % labels.len()
            }
            InputEvent::Key(KeyEvent::Home) => self.selected = 0,
            InputEvent::Key(KeyEvent::End) => self.selected = labels.len() - 1,
            InputEvent::Key(KeyEvent::Enter) => return (true, self.choose()),
            InputEvent::MouseMove(mx, my) | InputEvent::MouseLeftClick(mx, my) => {
                let click = matches!(event, InputEvent::MouseLeftClick(_, _));
                if (6..6 + MENU_WIDTH).contains(&mx) && (y..y + menu_h).contains(&my) {
                    for row in 0..labels.len() {
                        if (Self::row_y(y, row)..Self::row_y(y, row) + 34).contains(&my) {
                            self.selected = row;
                            if click {
                                return (true, self.choose());
                            }
                        }
                    }
                } else if click {
                    self.open = false;
                }
            }
            _ => {}
        }
        (true, None)
    }
    fn draw_gemini_mai(canvas: &mut GuiCanvas, cx: isize, cy: isize, bg: (u8, u8, u8)) {
        // 19x19 anti-aliased 4-petal rotated apricot blossom (Phương án 3 + nhụy vàng)
        for py in -9isize..=9 {
            for px in -9isize..=9 {
                let mut acc_r = 0u32;
                let mut acc_g = 0u32;
                let mut acc_b = 0u32;

                for sy in 0..4isize {
                    let y = (py * 8 + sy * 2 - 3) as i32;
                    let ay = y.unsigned_abs();
                    for sx in 0..4isize {
                        let x = (px * 8 + sx * 2 - 3) as i32;
                        let ax = x.unsigned_abs();
                        let r2 = ax * ax + ay * ay;

                        let (cr, cg, cb) = if r2 <= 14 * 14 {
                            // Vòng tròn nhụy vàng tươi ở tâm bông hoa mai
                            if r2 <= 8 * 8 {
                                (0xFFu32, 0xECu32, 0x70u32)
                            } else {
                                (0xFFu32, 0xDFu32, 0x45u32)
                            }
                        } else if r2 <= 18 * 18 {
                            // Viền tách nhẹ giữa nhụy vàng và 4 cánh hoa
                            (bg.0 as u32, bg.1 as u32, bg.2 as u32)
                        } else {
                            let u = ax + ay;
                            let v = ax.abs_diff(ay);
                            let du = u as i32 - 57;
                            let in_petal = du * du + (v * v) as i32 <= 40 * 40
                                || (u <= 57 && v * 57 <= u * 19);
                            if in_petal {
                                // Dải chuyển sắc Gemini: Xanh dương -> Tím -> Hồng cam
                                let num = (x * 65 - y * 75 + 7200).clamp(0, 14400) as u32;
                                if num <= 7200 {
                                    let inv = 7200 - num;
                                    (
                                        (0x38 * inv + 0x9B * num) / 7200,
                                        (0x8E * inv + 0x72 * num) / 7200,
                                        (0xFA * inv + 0xCB * num) / 7200,
                                    )
                                } else {
                                    let u2 = num - 7200;
                                    let inv = 7200 - u2;
                                    (
                                        (0x9B * inv + 0xEC * u2) / 7200,
                                        (0x72 * inv + 0x58 * u2) / 7200,
                                        (0xCB * inv + 0x78 * u2) / 7200,
                                    )
                                }
                            } else {
                                (bg.0 as u32, bg.1 as u32, bg.2 as u32)
                            }
                        };

                        acc_r += cr;
                        acc_g += cg;
                        acc_b += cb;
                    }
                }

                let out_r = ((acc_r + 8) / 16) as u8;
                let out_g = ((acc_g + 8) / 16) as u8;
                let out_b = ((acc_b + 8) / 16) as u8;
                canvas.put_pixel((cx + px) as usize, (cy + py) as usize, (out_r, out_g, out_b));
            }
        }
    }

    pub fn task_button(&self, canvas: &mut GuiCanvas, height: usize) {
        let y = height.saturating_sub(32);
        let bg = if self.open {
            (0x1E, 0x3A, 0x8A)
        } else {
            (0x0F, 0x24, 0x42)
        };
        canvas.fill_rect(6, y + 4, 94, 24, bg);
        canvas.draw_border(6, y + 4, 94, 24, (0x33, 0x41, 0x55));
        Self::draw_gemini_mai(canvas, 19, (y + 16) as isize, bg);
        canvas.draw_text(32, y + 8, "Easy OS", (255, 255, 255), bg);
    }
    pub fn render(&self, canvas: &mut GuiCanvas, width: usize, height: usize, unsaved: bool) {
        let panel = (0x0F, 0x1E, 0x34);
        let white = (0xF1, 0xF5, 0xF9);
        let muted = (0x94, 0xA3, 0xB8);
        if self.open {
            let labels = Self::labels();
            let menu_h = Self::menu_height();
            let has_setup = Self::has_setup();
            let power_start = Self::power_start();
            let shutdown_row = labels.len() - 1;
            let y = Self::menu_y(height);
            canvas.fill_rect(10, y + 4, MENU_WIDTH, menu_h, (0x07, 0x0E, 0x18));
            canvas.fill_rect(6, y, MENU_WIDTH, menu_h, panel);
            canvas.draw_border(6, y, MENU_WIDTH, menu_h, (0x38, 0xBD, 0xF8));
            canvas.fill_rect(7, y + 1, MENU_WIDTH - 2, 3, (0x38, 0xBD, 0xF8));
            Self::draw_gemini_mai(canvas, 27, (y + 30) as isize, panel);
            canvas.draw_text(44, y + 20, "Easy OS", white, panel);
            canvas.draw_text(44, y + 41, "SYSTEM MENU", muted, panel);
            let sep_y = if has_setup { y + 222 } else { y + 184 };
            canvas.fill_rect(20, sep_y, MENU_WIDTH - 28, 1, (0x33, 0x41, 0x55));
            for (row, label) in labels.iter().enumerate() {
                let ry = Self::row_y(y, row);
                let bg = if row == self.selected {
                    (0x1E, 0x40, 0x6B)
                } else {
                    panel
                };
                canvas.fill_rect(14, ry, MENU_WIDTH - 16, 34, bg);
                let accent = if row == shutdown_row {
                    (0xFB, 0x71, 0x85)
                } else if has_setup && row == 3 {
                    (0x34, 0xD3, 0x99)
                } else {
                    (0x7D, 0xD3, 0xFC)
                };
                canvas.draw_border(26, ry + 10, 14, 14, accent);
                if row >= power_start {
                    canvas.fill_rect(32, ry + 7, 2, 10, accent);
                }
                canvas.draw_text(
                    54,
                    ry + 10,
                    label,
                    if row == shutdown_row { accent } else { white },
                    bg,
                );
                if row == self.selected {
                    canvas.draw_text(264, ry + 10, ">", accent, bg);
                }
            }
            let footer_y = if has_setup { y + 320 } else { y + 282 };
            canvas.draw_text(24, footer_y, "F10 / Win: menu   Esc: dong", muted, panel);
        }
        if self.confirmation.is_some() || self.error.is_some() {
            let (x, y) = Self::dialog(width, height);
            canvas.fill_rect(x + 6, y + 6, 464, 212, (0x07, 0x0E, 0x18));
            canvas.fill_rect(x, y, 464, 212, panel);
            canvas.draw_border(x, y, 464, 212, (0x38, 0xBD, 0xF8));
            if let Some(message) = self.error {
                canvas.draw_text(x + 24, y + 24, "Chua thuc hien duoc", white, panel);
                canvas.draw_text(x + 24, y + 75, message, muted, panel);
                canvas.draw_text(x + 24, y + 166, "Enter / Esc: dong", white, panel);
            } else {
                let action = self.confirmation.unwrap();
                let title = if action == Action::Restart {
                    "Restart Easy OS?"
                } else {
                    "Shutdown Easy OS?"
                };
                canvas.draw_text(x + 24, y + 24, title, white, panel);
                canvas.draw_text(x + 24, y + 67, "Du lieu trong RAM se mat.", muted, panel);
                if unsaved {
                    canvas.draw_text(
                        x + 24,
                        y + 95,
                        "Notepad con noi dung chua luu.",
                        (0xFB, 0xBF, 0x24),
                        panel,
                    );
                }
                canvas.draw_text(
                    x + 24,
                    y + 126,
                    "Left / Right de chon, Enter de xac nhan",
                    muted,
                    panel,
                );
                for (bx, selected, text) in [
                    (x + 24, !self.confirm_yes, "Huy [Esc]"),
                    (
                        x + 240,
                        self.confirm_yes,
                        if action == Action::Restart {
                            "Restart"
                        } else {
                            "Shutdown"
                        },
                    ),
                ] {
                    let bg = if selected {
                        (0x25, 0x63, 0xEB)
                    } else {
                        (0x33, 0x41, 0x55)
                    };
                    canvas.fill_rect(bx, y + 156, 192, 34, bg);
                    canvas.draw_text(bx + 16, y + 166, text, white, bg);
                }
            }
        }
    }
}
