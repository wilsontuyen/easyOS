use crate::canvas::GuiCanvas;
use crate::power::Action;
use crate::ps2::{InputEvent, KeyEvent};

pub const TASK_START: usize = 104;
pub const STATUS_WIDTH: usize = 240;
const MENU_WIDTH: usize = 286;
const MENU_HEIGHT: usize = 300;
const LABELS: [&str; 5] = [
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
    fn menu_y(height: usize) -> usize {
        height.saturating_sub(32 + 6 + MENU_HEIGHT)
    }
    fn row_y(y: usize, row: usize) -> usize {
        y + 74 + row * 38 + if row >= 3 { 12 } else { 0 }
    }
    fn dialog(width: usize, height: usize) -> (usize, usize) {
        (
            width.saturating_sub(464) / 2,
            height.saturating_sub(212) / 2,
        )
    }
    fn choose(&mut self) -> Option<Command> {
        self.open = false;
        match self.selected {
            0 => Some(Command::Computer),
            1 => Some(Command::Notepad),
            2 => Some(Command::Logs),
            index => {
                self.confirmation = Some(if index == 3 {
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
        let y = Self::menu_y(height);
        match event {
            InputEvent::Key(KeyEvent::Esc | KeyEvent::AltTab) => self.open = false,
            InputEvent::Key(KeyEvent::Down) => self.selected = (self.selected + 1) % 5,
            InputEvent::Key(KeyEvent::Up) => self.selected = (self.selected + 4) % 5,
            InputEvent::Key(KeyEvent::Home) => self.selected = 0,
            InputEvent::Key(KeyEvent::End) => self.selected = 4,
            InputEvent::Key(KeyEvent::Enter) => return (true, self.choose()),
            InputEvent::MouseMove(mx, my) | InputEvent::MouseLeftClick(mx, my) => {
                let click = matches!(event, InputEvent::MouseLeftClick(_, _));
                if (6..6 + MENU_WIDTH).contains(&mx) && (y..y + MENU_HEIGHT).contains(&my) {
                    for row in 0..5 {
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
    pub fn task_button(&self, canvas: &mut GuiCanvas, height: usize) {
        let y = height.saturating_sub(32);
        let bg = if self.open {
            (0x25, 0x63, 0xEB)
        } else {
            (0x1E, 0x40, 0x6B)
        };
        canvas.fill_rect(6, y + 4, 92, 24, bg);
        for (dx, dy) in [(0, 0), (7, 0), (0, 7), (7, 7)] {
            canvas.fill_rect(13 + dx, y + 9 + dy, 5, 5, (0x7D, 0xD3, 0xFC));
        }
        canvas.draw_text(32, y + 8, "Easy OS", (255, 255, 255), bg);
    }
    pub fn render(&self, canvas: &mut GuiCanvas, width: usize, height: usize, unsaved: bool) {
        let panel = (0x0F, 0x1E, 0x34);
        let white = (0xF1, 0xF5, 0xF9);
        let muted = (0x94, 0xA3, 0xB8);
        if self.open {
            let y = Self::menu_y(height);
            canvas.fill_rect(10, y + 4, MENU_WIDTH, MENU_HEIGHT, (0x07, 0x0E, 0x18));
            canvas.fill_rect(6, y, MENU_WIDTH, MENU_HEIGHT, panel);
            canvas.draw_border(6, y, MENU_WIDTH, MENU_HEIGHT, (0x38, 0xBD, 0xF8));
            canvas.fill_rect(7, y + 1, MENU_WIDTH - 2, 3, (0x38, 0xBD, 0xF8));
            canvas.draw_text(24, y + 20, "Easy OS", white, panel);
            canvas.draw_text(24, y + 43, "SYSTEM MENU", muted, panel);
            canvas.fill_rect(20, y + 184, MENU_WIDTH - 28, 1, (0x33, 0x41, 0x55));
            for (row, label) in LABELS.iter().enumerate() {
                let ry = Self::row_y(y, row);
                let bg = if row == self.selected {
                    (0x1E, 0x40, 0x6B)
                } else {
                    panel
                };
                canvas.fill_rect(14, ry, MENU_WIDTH - 16, 34, bg);
                let accent = if row == 4 {
                    (0xFB, 0x71, 0x85)
                } else {
                    (0x7D, 0xD3, 0xFC)
                };
                canvas.draw_border(26, ry + 10, 14, 14, accent);
                if row >= 3 {
                    canvas.fill_rect(32, ry + 7, 2, 10, accent);
                }
                canvas.draw_text(
                    54,
                    ry + 10,
                    label,
                    if row == 4 { accent } else { white },
                    bg,
                );
                if row == self.selected {
                    canvas.draw_text(264, ry + 10, ">", accent, bg);
                }
            }
            canvas.draw_text(24, y + 282, "F10 / Win: menu   Esc: dong", muted, panel);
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
