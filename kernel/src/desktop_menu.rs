use crate::canvas::GuiCanvas;
use crate::power::Action;
use crate::ps2::{InputEvent, KeyEvent};

pub const TASK_START: usize = 104;
pub const STATUS_WIDTH: usize = 240;
const MENU_WIDTH: usize = 286;
const MENU_TOP_PADDING: usize = 8;

const ROWS: [MenuRow; 6] = [
    MenuRow::Group("Hệ thống", Group::System),
    MenuRow::Group("Phụ trợ", Group::Notes),
    MenuRow::Separator,
    MenuRow::Item("Restart", Command::Power(Action::Restart)),
    MenuRow::Separator,
    MenuRow::Item("Shutdown", Command::Power(Action::Shutdown)),
];

const SYSTEM_WITH_SETUP: [MenuRow; 4] = [
    MenuRow::Item("My System", Command::Computer),
    MenuRow::Item("System Log", Command::Logs),
    MenuRow::Item("Install Easy OS", Command::Setup),
    MenuRow::Item("Cài đặt màn hình", Command::DisplaySettings),
];

const SYSTEM_INSTALLED: [MenuRow; 3] = [
    MenuRow::Item("My System", Command::Computer),
    MenuRow::Item("System Log", Command::Logs),
    MenuRow::Item("Cài đặt màn hình", Command::DisplaySettings),
];

const NOTES: [MenuRow; 1] = [MenuRow::Item("Easy Note", Command::Notepad)];

#[derive(Clone, Copy)]
pub enum Command {
    Computer,
    Notepad,
    Logs,
    Setup,
    DisplaySettings,
    Power(Action),
}

#[derive(Clone, Copy)]
enum Group {
    System,
    Notes,
}

impl Group {
    fn rows(self) -> &'static [MenuRow] {
        match self {
            Self::System if crate::installer_gui::is_setup_available() => &SYSTEM_WITH_SETUP,
            Self::System => &SYSTEM_INSTALLED,
            Self::Notes => &NOTES,
        }
    }
}

#[derive(Clone, Copy)]
enum MenuRow {
    Group(&'static str, Group),
    Item(&'static str, Command),
    Separator,
}

impl MenuRow {
    fn height(self) -> usize {
        match self {
            Self::Group(_, _) => 38,
            Self::Item(_, _) => 38,
            Self::Separator => 12,
        }
    }
}

pub struct DesktopMenu {
    open: bool,
    rescue_anchor: bool,
    selected: usize,
    submenu: Option<Group>,
    submenu_selected: usize,
    submenu_focused: bool,
    last_mouse_x: usize,
    confirmation: Option<Action>,
    confirm_yes: bool,
    error: Option<&'static str>,
}

impl DesktopMenu {
    pub const fn new() -> Self {
        Self {
            open: false,
            rescue_anchor: false,
            selected: 0,
            submenu: None,
            submenu_selected: 0,
            submenu_focused: false,
            last_mouse_x: 0,
            confirmation: None,
            confirm_yes: false,
            error: None,
        }
    }
    pub fn visible(&self) -> bool {
        self.open || self.confirmation.is_some() || self.error.is_some()
    }
    pub fn is_rescue(&self) -> bool {
        self.rescue_anchor
    }
    pub fn close_all(&mut self) {
        self.open = false;
        self.rescue_anchor = false;
        self.submenu = None;
        self.submenu_focused = false;
        self.confirmation = None;
        self.error = None;
    }
    pub fn toggle_rescue(&mut self) {
        self.confirmation = None;
        self.error = None;
        if self.open && self.rescue_anchor {
            self.open = false;
            self.rescue_anchor = false;
        } else {
            self.open = true;
            self.rescue_anchor = true;
        }
        self.selected = 0;
        self.submenu = None;
        self.submenu_focused = false;
        crate::serial_println!(
            "[SYSTEM MENU] {} (rescue)",
            if self.open { "opened" } else { "closed" }
        );
    }
    pub fn power_failed(&mut self, message: &'static str) {
        self.error = Some(message);
    }
    fn rows() -> &'static [MenuRow] {
        &ROWS
    }
    fn menu_height() -> usize {
        MENU_TOP_PADDING + Self::rows().iter().map(|row| row.height()).sum::<usize>() + 30
    }
    fn menu_y(height: usize) -> usize {
        height.saturating_sub(32 + 6 + Self::menu_height())
    }
    fn menu_pos(&self, width: usize, height: usize) -> (usize, usize) {
        if self.rescue_anchor {
            let mh = Self::menu_height();
            let safe_w = width.min(800);
            let safe_h = height.min(600);
            (
                (safe_w.saturating_sub(MENU_WIDTH) / 2).max(6),
                (safe_h.saturating_sub(mh) / 2).max(6),
            )
        } else {
            (6, Self::menu_y(height))
        }
    }
    /// Toa do y cua hang row (dem theo index trong rows, gom ca Group).
    fn row_y(y: usize, row: usize) -> usize {
        let mut cy = y + MENU_TOP_PADDING;
        for i in 0..row {
            cy += Self::rows()[i].height();
        }
        cy
    }
    fn dialog(width: usize, height: usize) -> (usize, usize) {
        (
            width.saturating_sub(464) / 2,
            height.saturating_sub(212) / 2,
        )
    }
    fn submenu_rect(&self, width: usize, height: usize) -> (usize, usize, usize) {
        let rows = self.submenu.unwrap().rows();
        let h = MENU_TOP_PADDING * 2 + rows.iter().map(|row| row.height()).sum::<usize>();
        let (mx, my) = self.menu_pos(width, height);
        let bound_w = if self.rescue_anchor { width.min(800) } else { width };
        let bound_h = if self.rescue_anchor {
            height.min(600)
        } else {
            height.saturating_sub(38)
        };
        let x = if mx + MENU_WIDTH * 2 - 2 <= bound_w {
            mx + MENU_WIDTH - 2
        } else {
            bound_w.saturating_sub(MENU_WIDTH).max(6)
        };
        let y = Self::row_y(my, self.selected).min(bound_h.saturating_sub(h).max(6));
        (x, y, h)
    }
    fn open_submenu(&mut self, group: Group, focused: bool) {
        self.submenu = Some(group);
        self.submenu_selected = 0;
        self.submenu_focused = focused;
    }
    fn move_selection(&mut self, forward: bool) {
        if self.submenu_focused {
            let count = self.submenu.unwrap().rows().len();
            self.submenu_selected =
                (self.submenu_selected + if forward { 1 } else { count - 1 }) % count;
            return;
        }
        let count = Self::rows().len();
        loop {
            self.selected = (self.selected + if forward { 1 } else { count - 1 }) % count;
            if !matches!(Self::rows()[self.selected], MenuRow::Separator) {
                break;
            }
        }
        self.submenu = None;
    }
    fn activate(&mut self, cmd: Command) -> Option<Command> {
        self.open = false;
        self.rescue_anchor = false;
        self.submenu = None;
        self.submenu_focused = false;
        if let Command::Power(action) = cmd {
            self.confirmation = Some(action);
            self.confirm_yes = false;
            None
        } else {
            Some(cmd)
        }
    }
    fn choose(&mut self) -> Option<Command> {
        let row = if self.submenu_focused {
            self.submenu.unwrap().rows()[self.submenu_selected]
        } else {
            Self::rows()[self.selected]
        };
        match row {
            MenuRow::Group(_, group) => {
                self.open_submenu(group, true);
                None
            }
            MenuRow::Separator => None,
            MenuRow::Item(_, cmd) => self.activate(cmd),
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
            self.rescue_anchor = false;
            self.selected = 0;
            self.submenu = None;
            self.submenu_focused = false;
            crate::serial_println!(
                "[SYSTEM MENU] {}",
                if self.open { "opened" } else { "closed" }
            );
            return (true, None);
        }
        if !self.open {
            return (false, None);
        }
        let rows = Self::rows();
        let menu_h = Self::menu_height();
        if self.selected >= rows.len() {
            self.selected = rows.len() - 1;
        }
        let (menu_x, y) = self.menu_pos(width, height);
        match event {
            InputEvent::Key(KeyEvent::Esc) if self.submenu.is_some() => {
                self.submenu = None;
                self.submenu_focused = false;
            }
            InputEvent::Key(KeyEvent::Esc | KeyEvent::AltTab) => {
                self.open = false;
                self.rescue_anchor = false;
                self.submenu = None;
                self.submenu_focused = false;
            }
            InputEvent::Key(KeyEvent::Down) => self.move_selection(true),
            InputEvent::Key(KeyEvent::Up) => self.move_selection(false),
            InputEvent::Key(KeyEvent::Right) => {
                if let MenuRow::Group(_, group) = rows[self.selected] {
                    if !self.submenu_focused {
                        self.open_submenu(group, true);
                    }
                }
            }
            InputEvent::Key(KeyEvent::Left) => {
                self.submenu = None;
                self.submenu_focused = false;
            }
            InputEvent::Key(KeyEvent::Home) => {
                if self.submenu_focused {
                    self.submenu_selected = 0;
                } else {
                    self.selected = 0;
                    self.submenu = None;
                }
            }
            InputEvent::Key(KeyEvent::End) => {
                if self.submenu_focused {
                    self.submenu_selected = self.submenu.unwrap().rows().len() - 1;
                } else {
                    self.selected = rows.len() - 1;
                    self.submenu = None;
                }
            }
            InputEvent::Key(KeyEvent::Enter) => return (true, self.choose()),
            InputEvent::MouseMove(mx, my) | InputEvent::MouseLeftClick(mx, my) => {
                let click = matches!(event, InputEvent::MouseLeftClick(_, _));
                let moving_toward_submenu = mx > self.last_mouse_x;
                self.last_mouse_x = mx;
                if let Some(group) = self.submenu {
                    let (sx, sy, sh) = self.submenu_rect(width, height);
                    if (sx..sx + MENU_WIDTH).contains(&mx) && (sy..sy + sh).contains(&my) {
                        for (index, row) in group.rows().iter().enumerate() {
                            let ry = sy + MENU_TOP_PADDING + index * 38;
                            if (ry..ry + 34).contains(&my) {
                                self.submenu_selected = index;
                                self.submenu_focused = true;
                                if click {
                                    if let MenuRow::Item(_, cmd) = row {
                                        return (true, self.activate(*cmd));
                                    }
                                }
                            }
                        }
                        return (true, None);
                    }
                }
                if (menu_x..menu_x + MENU_WIDTH).contains(&mx) && (y..y + menu_h).contains(&my) {
                    for row in 0..rows.len() {
                        let ry = Self::row_y(y, row);
                        let rh = match rows[row] {
                            MenuRow::Group(_, _) => 34,
                            MenuRow::Item(_, _) => 34,
                            MenuRow::Separator => 0,
                        };
                        if (ry..ry + rh).contains(&my) {
                            let changed = self.selected != row;
                            // Keep the child open while crossing diagonally toward it.
                            if changed && self.submenu.is_some() && moving_toward_submenu && !click
                            {
                                continue;
                            }
                            self.selected = row;
                            self.submenu_focused = false;
                            match rows[row] {
                                MenuRow::Group(_, group) => {
                                    if changed || self.submenu.is_none() {
                                        self.open_submenu(group, false);
                                    }
                                }
                                MenuRow::Item(_, cmd) => {
                                    self.submenu = None;
                                    if click {
                                        return (true, self.activate(cmd));
                                    }
                                }
                                MenuRow::Separator => {}
                            }
                        }
                    }
                } else if click {
                    self.open = false;
                    self.rescue_anchor = false;
                    self.submenu = None;
                    self.submenu_focused = false;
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
                canvas.put_pixel(
                    (cx + px) as usize,
                    (cy + py) as usize,
                    (out_r, out_g, out_b),
                );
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
    fn render_row(canvas: &mut GuiCanvas, x: usize, y: usize, row: MenuRow, selected: bool) {
        let panel = (0x0F, 0x1E, 0x34);
        let white = (0xF1, 0xF5, 0xF9);
        let bg = if selected { (0x1E, 0x40, 0x6B) } else { panel };
        match row {
            MenuRow::Separator => {
                canvas.fill_rect(x + 18, y + 5, MENU_WIDTH - 36, 1, (0x33, 0x41, 0x55));
            }
            MenuRow::Group(title, _) => {
                canvas.fill_rect(x + 8, y, MENU_WIDTH - 16, 34, bg);
                canvas.draw_text(x + 20, y + 10, title, (0xFB, 0xBF, 0x24), bg);
                canvas.draw_text(x + MENU_WIDTH - 28, y + 10, ">", white, bg);
            }
            MenuRow::Item(label, cmd) => {
                let is_shutdown = matches!(cmd, Command::Power(Action::Shutdown));
                let accent = if is_shutdown {
                    (0xFB, 0x71, 0x85)
                } else if matches!(cmd, Command::Setup) {
                    (0x34, 0xD3, 0x99)
                } else {
                    (0x7D, 0xD3, 0xFC)
                };
                canvas.fill_rect(x + 8, y, MENU_WIDTH - 16, 34, bg);
                canvas.draw_border(x + 20, y + 10, 14, 14, accent);
                if matches!(cmd, Command::Power(_)) {
                    canvas.fill_rect(x + 26, y + 7, 2, 10, accent);
                }
                canvas.draw_text(
                    x + 48,
                    y + 10,
                    label,
                    if is_shutdown { accent } else { white },
                    bg,
                );
            }
        }
    }

    pub fn render(&self, canvas: &mut GuiCanvas, width: usize, height: usize, unsaved: bool) {
        let panel = (0x0F, 0x1E, 0x34);
        let white = (0xF1, 0xF5, 0xF9);
        let muted = (0x94, 0xA3, 0xB8);
        if self.open {
            let rows = Self::rows();
            let menu_h = Self::menu_height();
            let (menu_x, y) = self.menu_pos(width, height);
            canvas.fill_rect(menu_x + 4, y + 4, MENU_WIDTH, menu_h, (0x07, 0x0E, 0x18));
            canvas.fill_rect(menu_x, y, MENU_WIDTH, menu_h, panel);
            canvas.draw_border(menu_x, y, MENU_WIDTH, menu_h, (0x38, 0xBD, 0xF8));
            canvas.fill_rect(menu_x + 1, y + 1, MENU_WIDTH - 2, 3, (0x38, 0xBD, 0xF8));
            for (row, item) in rows.iter().enumerate() {
                let ry = Self::row_y(y, row);
                Self::render_row(canvas, menu_x, ry, *item, row == self.selected);
            }
            let footer_y = y + menu_h - 30;
            canvas.draw_text(
                menu_x + 14,
                footer_y,
                "Ctrl+Alt+LShift / F10   Esc: dong",
                muted,
                panel,
            );
            if let Some(group) = self.submenu {
                let (sx, sy, sh) = self.submenu_rect(width, height);
                canvas.fill_rect(sx + 4, sy + 4, MENU_WIDTH, sh, (0x07, 0x0E, 0x18));
                canvas.fill_rect(sx, sy, MENU_WIDTH, sh, panel);
                canvas.draw_border(sx, sy, MENU_WIDTH, sh, (0x38, 0xBD, 0xF8));
                for (index, row) in group.rows().iter().enumerate() {
                    Self::render_row(
                        canvas,
                        sx,
                        sy + MENU_TOP_PADDING + index * 38,
                        *row,
                        self.submenu_focused && self.submenu_selected == index,
                    );
                }
            }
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
