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
    MenuRow::Item("Khởi động lại", Command::Power(Action::Restart)),
    MenuRow::Separator,
    MenuRow::Item("Tắt máy", Command::Power(Action::Shutdown)),
];

const SYSTEM_WITH_SETUP: [MenuRow; 7] = [
    MenuRow::Item("Máy tính", Command::Computer),
    MenuRow::Item("Mạng", Command::NetworkSettings),
    MenuRow::Item("Thám sát Mạng", Command::NetworkProber),
    MenuRow::Item("Nhật ký hệ thống", Command::Logs),
    MenuRow::Item("Cài đặt Easy OS", Command::Setup),
    MenuRow::Item("Cài đặt màn hình", Command::DisplaySettings),
    MenuRow::Item("Ngôn ngữ / Language", Command::LanguageSettings),
];

const SYSTEM_INSTALLED: [MenuRow; 6] = [
    MenuRow::Item("Máy tính", Command::Computer),
    MenuRow::Item("Mạng", Command::NetworkSettings),
    MenuRow::Item("Thám sát Mạng", Command::NetworkProber),
    MenuRow::Item("Nhật ký hệ thống", Command::Logs),
    MenuRow::Item("Cài đặt màn hình", Command::DisplaySettings),
    MenuRow::Item("Ngôn ngữ / Language", Command::LanguageSettings),
];

const NOTES: [MenuRow; 1] = [MenuRow::Item("Ghi chú", Command::Notepad)];

#[derive(Clone, Copy)]
pub enum Command {
    Computer,
    NetworkSettings,
    NetworkProber,
    Notepad,
    Logs,
    Setup,
    DisplaySettings,
    LanguageSettings,
    LanguageChanged,
    Power(Action),
}

#[derive(Clone, Copy, PartialEq)]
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

/// Mức độ vẽ lại cần thiết cho menu sau một sự kiện.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MenuRedraw {
    /// Không cần vẽ lại gì (chỉ consume sự kiện).
    None,
    /// Vẽ lại chỉ các dòng/menu con trong khung (x, y, w, h).
    RowsOnly(usize, usize, usize, usize),
    /// Vẽ lại khung menu con vừa mở (không full repaint): khung + các hàng
    /// trong vùng dirty (x, y, w, h).
    SubmenuOpen(usize, usize, usize, usize),
    /// Vẽ lại toàn màn hình (mở/đóng menu, dialog, lệnh…).
    Full,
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
    language_open: bool,
    language_selected: usize,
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
            language_open: false,
            language_selected: 0,
        }
    }
    pub fn visible(&self) -> bool {
        self.open || self.confirmation.is_some() || self.error.is_some() || self.language_open
    }
    /// Dialog chọn ngôn ngữ đang mở?
    pub fn language_open(&self) -> bool {
        self.language_open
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
        self.language_open = false;
    }
    pub fn toggle_rescue(&mut self) {
        self.language_open = false;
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
        crate::log_info!(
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
    /// Khung vẽ của một hàng, không bao gồm bóng/viền của khung menu.
    fn row_rect(x: usize, y: usize, row: MenuRow) -> (usize, usize, usize, usize) {
        match row {
            MenuRow::Separator => (x + 18, y + 5, MENU_WIDTH - 36, 1),
            MenuRow::Group(_, _) | MenuRow::Item(_, _) => {
                (x + 8, y, MENU_WIDTH - 16, 34)
            }
        }
    }
    fn rect_union(
        a: (usize, usize, usize, usize),
        b: (usize, usize, usize, usize),
    ) -> (usize, usize, usize, usize) {
        let x = a.0.min(b.0);
        let y = a.1.min(b.1);
        let right = a.0.saturating_add(a.2).max(b.0.saturating_add(b.2));
        let bottom = a.1.saturating_add(a.3).max(b.1.saturating_add(b.3));
        (x, y, right.saturating_sub(x), bottom.saturating_sub(y))
    }
    fn rect_intersects(
        a: (usize, usize, usize, usize),
        b: (usize, usize, usize, usize),
    ) -> bool {
        a.0 < b.0.saturating_add(b.2)
            && b.0 < a.0.saturating_add(a.2)
            && a.1 < b.1.saturating_add(b.3)
            && b.1 < a.1.saturating_add(a.3)
    }
    fn add_rect(
        dirty: &mut Option<(usize, usize, usize, usize)>,
        rect: (usize, usize, usize, usize),
    ) {
        *dirty = Some(match dirty.take() {
            Some(current) => Self::rect_union(current, rect),
            None => rect,
        });
    }
    fn main_row_rect(&self, width: usize, height: usize, row: usize) -> (usize, usize, usize, usize) {
        let (mx, y) = self.menu_pos(width, height);
        Self::row_rect(mx, Self::row_y(y, row), Self::rows()[row])
    }
    fn main_rows_rect(
        &self,
        width: usize,
        height: usize,
        first: usize,
        second: usize,
    ) -> (usize, usize, usize, usize) {
        Self::rect_union(
            self.main_row_rect(width, height, first),
            self.main_row_rect(width, height, second),
        )
    }
    fn submenu_row_rect(&self, width: usize, height: usize, row: usize) -> Option<(usize, usize, usize, usize)> {
        let group = self.submenu?;
        let item = *group.rows().get(row)?;
        let (sx, sy, _) = self.submenu_rect(width, height);
        Some(Self::row_rect(
            sx,
            sy + MENU_TOP_PADDING + row * 38,
            item,
        ))
    }
    /// Khung menu con mo rong voi blur anh duong tat ca 4 phia va dich xuong blur/3,
    /// khong trong gioi han man hinh. Dung khi vua mo menu con de tinh dirty rect nho.
    fn submenu_frame_dirty_rect(&self, width: usize, height: usize) -> (usize, usize, usize, usize) {
        let blur = crate::theme::POPUP_SHADOW_BLUR;
        let (sx, sy, sh) = self.submenu_rect(width, height);
        let expanded = (
            sx.saturating_sub(blur),
            sy.saturating_sub(blur).saturating_add(blur / 3),
            MENU_WIDTH.saturating_add(blur * 2),
            sh.saturating_add(blur * 2).saturating_sub(blur / 3),
        );
        (
            expanded.0.min(width),
            expanded.1.min(height),
            (expanded.0 + expanded.2).min(width).saturating_sub(expanded.0),
            (expanded.1 + expanded.3).min(height).saturating_sub(expanded.1),
        )
    }
    /// Hop hai hang menu con (x, y, w, h) cua hai chi muc.
    fn submenu_rows_rect(
        &self,
        width: usize,
        height: usize,
        first: usize,
        second: usize,
    ) -> (usize, usize, usize, usize) {
        Self::rect_union(
            self.submenu_row_rect(width, height, first).unwrap_or_default(),
            self.submenu_row_rect(width, height, second).unwrap_or_default(),
        )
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
        if matches!(cmd, Command::LanguageSettings) {
            self.language_open = true;
            self.language_selected = crate::i18n::language() as usize;
            None
        } else if let Command::Power(action) = cmd {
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
    ) -> (bool, MenuRedraw, Option<Command>) {
        let mut consumed = false;
        let mut redraw: MenuRedraw = MenuRedraw::None;
        let mut command: Option<Command> = None;

        if self.language_open {
            let (x, y) = Self::language_rect(width, height);
            let mut apply = false;
            match event {
                InputEvent::Key(KeyEvent::Esc | KeyEvent::SystemMenu | KeyEvent::AltTab) => {
                    self.language_open = false;
                    consumed = true;
                    redraw = MenuRedraw::Full;
                }
                InputEvent::Key(KeyEvent::Up | KeyEvent::Down | KeyEvent::Left | KeyEvent::Right) => {
                    self.language_selected ^= 1;
                    consumed = true;
                    redraw = MenuRedraw::Full;
                }
                InputEvent::Key(KeyEvent::Enter) => apply = true,
                InputEvent::MouseLeftClick(mx, my) => {
                    let mut changed = false;
                    if (x + 20..x + 440).contains(&mx) {
                        for row in 0..2 {
                            if (y + 68 + row * 42..y + 106 + row * 42).contains(&my) {
                                if self.language_selected != row {
                                    self.language_selected = row;
                                    changed = true;
                                }
                            }
                        }
                    }
                    if (y + 190..y + 222).contains(&my) {
                        if (x + 20..x + 220).contains(&mx) { apply = true; }
                        if (x + 240..x + 440).contains(&mx) {
                            self.language_open = false;
                            changed = true;
                        }
                    }
                    if (x + 424..x + 454).contains(&mx) && (y + 6..y + 32).contains(&my) {
                        self.language_open = false;
                        changed = true;
                    }
                    consumed = true;
                    if changed {
                        redraw = MenuRedraw::Full;
                    }
                }
                InputEvent::MouseMove(_, _) => consumed = true,
                _ => {}
            }
            if apply {
                let language = if self.language_selected == 0 {
                    crate::i18n::Language::Vietnamese
                } else {
                    crate::i18n::Language::English
                };
                crate::i18n::set_language(language);
                self.language_open = false;
                crate::log_info!("[LANG] changed code={}", if language == crate::i18n::Language::English { "en" } else { "vi" });
                command = Some(Command::LanguageChanged);
                consumed = true;
                redraw = MenuRedraw::Full;
            }
            return (consumed, redraw, command);
        }
        if self.error.is_some() {
            let was_error = self.error.is_some();
            match event {
                InputEvent::Key(KeyEvent::Enter | KeyEvent::Esc)
                | InputEvent::MouseLeftClick(_, _) => self.error = None,
                _ => {}
            }
            consumed = true;
            if was_error && self.error.is_none() {
                redraw = MenuRedraw::Full;
            }
            return (consumed, redraw, None);
        }
        if let Some(action) = self.confirmation {
            let (x, y) = Self::dialog(width, height);
            let mut confirm = false;
            let prev_confirm_yes = self.confirm_yes;
            let had_confirmation = self.confirmation.is_some();
            match event {
                InputEvent::Key(KeyEvent::Esc | KeyEvent::SystemMenu) => {
                    self.confirmation = None;
                    consumed = true;
                    redraw = MenuRedraw::Full;
                }
                InputEvent::Key(KeyEvent::Left) => {
                    self.confirm_yes = false;
                    consumed = true;
                    if prev_confirm_yes {
                        redraw = MenuRedraw::Full;
                    }
                }
                InputEvent::Key(KeyEvent::Right) => {
                    self.confirm_yes = true;
                    consumed = true;
                    if !prev_confirm_yes {
                        redraw = MenuRedraw::Full;
                    }
                }
                InputEvent::Key(KeyEvent::Enter) => {
                    confirm = self.confirm_yes;
                    self.confirmation = None;
                    consumed = true;
                    redraw = MenuRedraw::Full;
                }
                InputEvent::MouseLeftClick(mx, my) if (y + 156..y + 190).contains(&my) => {
                    if (x + 24..x + 216).contains(&mx) {
                        self.confirmation = None;
                        consumed = true;
                        redraw = MenuRedraw::Full;
                    }
                    if (x + 240..x + 432).contains(&mx) {
                        confirm = true;
                        self.confirmation = None;
                        consumed = true;
                        redraw = MenuRedraw::Full;
                    }
                }
                _ => {}
            }
            command = if confirm { Some(Command::Power(action)) } else { None };
            consumed = true;
            return (consumed, redraw, command);
        }
        let toggle = matches!(event, InputEvent::Key(KeyEvent::SystemMenu))
            || matches!(event, InputEvent::MouseLeftClick(x, y) if (6..98).contains(&x) && y >= height.saturating_sub(32));
        if toggle {
            let was_open = self.open;
            self.open = !self.open;
            self.rescue_anchor = false;
            self.selected = 0;
            self.submenu = None;
            self.submenu_focused = false;
            crate::log_info!(
                "[SYSTEM MENU] {}",
                if self.open { "opened" } else { "closed" }
            );
            if was_open != self.open {
                redraw = MenuRedraw::Full;
            }
            return (true, redraw, None);
        }
        if !self.open {
            return (false, MenuRedraw::None, None);
        }
        let rows = Self::rows();
        let menu_h = Self::menu_height();
        if self.selected >= rows.len() {
            self.selected = rows.len() - 1;
            redraw = MenuRedraw::Full;
        }
        let (menu_x, y) = self.menu_pos(width, height);
        match event {
            InputEvent::Key(KeyEvent::Esc) if self.submenu.is_some() => {
                self.submenu = None;
                self.submenu_focused = false;
                consumed = true;
                redraw = MenuRedraw::Full;
            }
            InputEvent::Key(KeyEvent::Esc | KeyEvent::AltTab) => {
                let was_open = self.open;
                self.open = false;
                self.rescue_anchor = false;
                self.submenu = None;
                self.submenu_focused = false;
                consumed = true;
                if was_open {
                    redraw = MenuRedraw::Full;
                }
            }
            InputEvent::Key(KeyEvent::Down) => {
                let previous_selected = self.selected;
                let prev_sub = self.submenu_selected;
                let had_submenu = self.submenu.is_some();
                self.move_selection(true);
                consumed = true;
                if self.submenu_focused && self.submenu.is_some() && self.submenu_selected != prev_sub {
                    // Di chuyen highlight trong menu con: chi ve lai hang cu/moi.
                    let (rx, ry, rw, rh) =
                        self.submenu_rows_rect(width, height, prev_sub, self.submenu_selected);
                    redraw = MenuRedraw::RowsOnly(rx, ry, rw, rh);
                } else if !self.submenu_focused && self.submenu.is_none() && !had_submenu {
                    // Chỉ thay đổi hàng được highlight trên menu chính.
                    let (rx, ry, rw, rh) =
                        self.main_rows_rect(width, height, previous_selected, self.selected);
                    redraw = MenuRedraw::RowsOnly(rx, ry, rw, rh);
                } else {
                    // Di chuyển từ submenu về menu chính cũng phải xóa submenu cũ.
                    redraw = MenuRedraw::Full;
                }
            }
            InputEvent::Key(KeyEvent::Up) => {
                let previous_selected = self.selected;
                let prev_sub = self.submenu_selected;
                let had_submenu = self.submenu.is_some();
                self.move_selection(false);
                consumed = true;
                if self.submenu_focused && self.submenu.is_some() && self.submenu_selected != prev_sub {
                    let (rx, ry, rw, rh) =
                        self.submenu_rows_rect(width, height, prev_sub, self.submenu_selected);
                    redraw = MenuRedraw::RowsOnly(rx, ry, rw, rh);
                } else if !self.submenu_focused && self.submenu.is_none() && !had_submenu {
                    let (rx, ry, rw, rh) =
                        self.main_rows_rect(width, height, previous_selected, self.selected);
                    redraw = MenuRedraw::RowsOnly(rx, ry, rw, rh);
                } else {
                    redraw = MenuRedraw::Full;
                }
            }
            InputEvent::Key(KeyEvent::Right) => {
                let prev_sub = self.submenu;
                if let MenuRow::Group(_, group) = rows[self.selected] {
                    if !self.submenu_focused {
                        self.open_submenu(group, true);
                        if prev_sub.is_none() {
                            // Vua mo menu con moi: ve khung + hang, khong full repaint.
                            let mut dirty_rect = None;
                            Self::add_rect(
                                &mut dirty_rect,
                                self.submenu_frame_dirty_rect(width, height),
                            );
                            if let Some((rx, ry, rw, rh)) = dirty_rect {
                                redraw = MenuRedraw::SubmenuOpen(rx, ry, rw, rh);
                            }
                        } else {
                            redraw = MenuRedraw::Full;
                        }
                    }
                }
                consumed = true;
            }
            InputEvent::Key(KeyEvent::Left) => {
                if self.submenu.is_some() || self.submenu_focused {
                    self.submenu = None;
                    self.submenu_focused = false;
                    redraw = MenuRedraw::Full;
                }
                consumed = true;
            }
            InputEvent::Key(KeyEvent::Home) => {
                if self.submenu_focused {
                    let prev_sub = self.submenu_selected;
                    if self.submenu_selected != 0 {
                        self.submenu_selected = 0;
                        let (rx, ry, rw, rh) =
                            self.submenu_rows_rect(width, height, prev_sub, 0);
                        redraw = MenuRedraw::RowsOnly(rx, ry, rw, rh);
                    }
                } else {
                    let was_selected = self.selected;
                    let had_submenu = self.submenu.is_some();
                    self.selected = 0;
                    self.submenu = None;
                    if had_submenu {
                        redraw = MenuRedraw::Full;
                    } else if was_selected != self.selected {
                        let (rx, ry, rw, rh) =
                            self.main_rows_rect(width, height, was_selected, self.selected);
                        redraw = MenuRedraw::RowsOnly(rx, ry, rw, rh);
                    }
                }
                consumed = true;
            }
            InputEvent::Key(KeyEvent::End) => {
                if self.submenu_focused {
                    let last = self.submenu.unwrap().rows().len() - 1;
                    let prev_sub = self.submenu_selected;
                    if self.submenu_selected != last {
                        self.submenu_selected = last;
                        let (rx, ry, rw, rh) =
                            self.submenu_rows_rect(width, height, prev_sub, last);
                        redraw = MenuRedraw::RowsOnly(rx, ry, rw, rh);
                    }
                } else {
                    let was_selected = self.selected;
                    let had_submenu = self.submenu.is_some();
                    self.selected = rows.len() - 1;
                    self.submenu = None;
                    if had_submenu {
                        redraw = MenuRedraw::Full;
                    } else if was_selected != self.selected {
                        let (rx, ry, rw, rh) =
                            self.main_rows_rect(width, height, was_selected, self.selected);
                        redraw = MenuRedraw::RowsOnly(rx, ry, rw, rh);
                    }
                }
                consumed = true;
            }
            InputEvent::Key(KeyEvent::Enter) => {
                consumed = true;
                command = self.choose();
                redraw = MenuRedraw::Full;
            }
            InputEvent::MouseMove(mx, my) | InputEvent::MouseLeftClick(mx, my) => {
                let click = matches!(event, InputEvent::MouseLeftClick(_, _));
                let moving_toward_submenu = if self.submenu.is_some() {
                    mx >= self.last_mouse_x
                } else {
                    mx > self.last_mouse_x
                };
                self.last_mouse_x = mx;
                consumed = true;

                let prev_open = self.open;
                let prev_selected = self.selected;
                let prev_submenu = self.submenu;
                let prev_submenu_selected = self.submenu_selected;
                let prev_submenu_focused = self.submenu_focused;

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
                                        command = self.activate(*cmd);
                                    }
                                }
                            }
                        }
                        if self.open != prev_open
                            || self.submenu != prev_submenu
                            || self.language_open
                            || self.confirmation.is_some()
                            || command.is_some()
                        {
                            redraw = MenuRedraw::Full;
                        } else if self.submenu_selected != prev_submenu_selected
                            || self.submenu_focused != prev_submenu_focused
                        {
                            // Chỉ vẽ lại các hàng submenu vừa đổi highlight.
                            let mut dirty_rect = None;
                            if prev_submenu_focused {
                                if let Some(rect) =
                                    self.submenu_row_rect(width, height, prev_submenu_selected)
                                {
                                    Self::add_rect(&mut dirty_rect, rect);
                                }
                            }
                            if self.submenu_focused {
                                if let Some(rect) =
                                    self.submenu_row_rect(width, height, self.submenu_selected)
                                {
                                    Self::add_rect(&mut dirty_rect, rect);
                                }
                            }
                            if let Some((rx, ry, rw, rh)) = dirty_rect {
                                redraw = MenuRedraw::RowsOnly(rx, ry, rw, rh);
                            }
                        }
                        return (consumed, redraw, command);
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
                                        command = self.activate(cmd);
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

                let changed =
                    self.selected != prev_selected
                        || self.submenu != prev_submenu
                        || self.submenu_selected != prev_submenu_selected
                        || self.submenu_focused != prev_submenu_focused
                        || self.open != prev_open;
                if self.open != prev_open || command.is_some() {
                    redraw = MenuRedraw::Full;
                } else if prev_submenu.is_none() && self.submenu.is_some() {
                    // Vua mo menu con moi: ve khung menu con + hang chinh vua doi,
                    // khong ep full repaint toan man hinh.
                    let mut dirty_rect = None;
                    Self::add_rect(
                        &mut dirty_rect,
                        self.submenu_frame_dirty_rect(width, height),
                    );
                    if prev_selected != self.selected {
                        Self::add_rect(
                            &mut dirty_rect,
                            self.main_rows_rect(width, height, prev_selected, self.selected),
                        );
                    }
                    if let Some((rx, ry, rw, rh)) = dirty_rect {
                        redraw = MenuRedraw::SubmenuOpen(rx, ry, rw, rh);
                    }
                } else if self.submenu != prev_submenu {
                    redraw = MenuRedraw::Full;
                } else if changed {
                    // Hover chỉ thay đổi hàng highlight → vẽ lại các hàng cũ/mới.
                    let mut dirty_rect = None;
                    if prev_selected != self.selected {
                        Self::add_rect(
                            &mut dirty_rect,
                            self.main_rows_rect(width, height, prev_selected, self.selected),
                        );
                    }
                    if prev_submenu_focused {
                        if let Some(rect) =
                            self.submenu_row_rect(width, height, prev_submenu_selected)
                        {
                            Self::add_rect(&mut dirty_rect, rect);
                        }
                    }
                    if self.submenu_focused {
                        if let Some(rect) =
                            self.submenu_row_rect(width, height, self.submenu_selected)
                        {
                            Self::add_rect(&mut dirty_rect, rect);
                        }
                    }
                    if let Some((rx, ry, rw, rh)) = dirty_rect {
                        redraw = MenuRedraw::RowsOnly(rx, ry, rw, rh);
                    }
                }
            }
            _ => {}
        }
        (consumed, redraw, command)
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
            crate::theme::ACCENT_DEEP
        } else {
            crate::theme::START_BUTTON
        };
        canvas.fill_round_rect(6, y + 4, 94, 24, crate::theme::RADIUS_CONTROL, bg);
        canvas.stroke_round_rect(6, y + 4, 94, 24, crate::theme::RADIUS_CONTROL, crate::theme::TASKBAR_STROKE);
        Self::draw_gemini_mai(canvas, 19, (y + 16) as isize, bg);
        canvas.draw_text(32, y + 8, "Easy OS", crate::theme::WHITE, bg);
    }
    fn render_row(canvas: &mut GuiCanvas, x: usize, y: usize, row: MenuRow, selected: bool) {
        let panel = crate::theme::FLYOUT_BG;
        let white = crate::theme::NEUTRAL_100;
        let bg = if selected { crate::theme::FLYOUT_HOVER } else { panel };
        match row {
            MenuRow::Separator => {
                canvas.fill_rect(x + 18, y + 5, MENU_WIDTH - 36, 1, crate::theme::NEUTRAL_700);
            }
            MenuRow::Group(title, _) => {
                let title = crate::i18n::tr(title);
                canvas.fill_round_rect(x + 8, y, MENU_WIDTH - 16, 34, crate::theme::RADIUS_CONTROL, bg);
                canvas.draw_text(x + 20, y + 10, title, crate::theme::AMBER_400, bg);
                canvas.draw_text(x + MENU_WIDTH - 28, y + 10, ">", white, bg);
            }
            MenuRow::Item(label, cmd) => {
                let is_shutdown = matches!(cmd, Command::Power(Action::Shutdown));
                let accent = if is_shutdown {
                    crate::theme::ROSE_400
                } else if matches!(cmd, Command::Setup) {
                    crate::theme::SUCCESS_MINT
                } else {
                    crate::theme::SKY_300
                };
                canvas.fill_round_rect(x + 8, y, MENU_WIDTH - 16, 34, crate::theme::RADIUS_CONTROL, bg);
                canvas.draw_border(x + 20, y + 10, 14, 14, accent);
                if matches!(cmd, Command::Power(_)) {
                    canvas.fill_rect(x + 26, y + 7, 2, 10, accent);
                }
                canvas.draw_text(
                    x + 48,
                    y + 10, crate::i18n::tr(label),
                    if is_shutdown { accent } else { white },
                    bg,
                );
            }
        }
    }

    /// Chi ve lai cac hang (dong) cua menu chinh va submenu (neu dang mo),
    /// KHONG goi drop_shadow / fill_round_rect khung ngoai hay draw_desktop.
    /// Dung cho Dirty-Rect khi chi thay doi dong hover.
    pub fn render_rows_only(
        &self,
        canvas: &mut GuiCanvas,
        width: usize,
        height: usize,
        dirty: (usize, usize, usize, usize),
    ) {
        if !self.open {
            return;
        }
        let rows = Self::rows();
        let (menu_x, y) = self.menu_pos(width, height);
        for (row, item) in rows.iter().enumerate() {
            let row_y = Self::row_y(y, row);
            if Self::rect_intersects(Self::row_rect(menu_x, row_y, *item), dirty) {
                Self::render_row(canvas, menu_x, row_y, *item, row == self.selected);
            }
        }
        if let Some(group) = self.submenu {
            let (sx, sy, _) = self.submenu_rect(width, height);
            for (index, row) in group.rows().iter().enumerate() {
                let row_y = sy + MENU_TOP_PADDING + index * 38;
                if Self::rect_intersects(Self::row_rect(sx, row_y, *row), dirty) {
                    Self::render_row(
                        canvas,
                        sx,
                        row_y,
                        *row,
                        self.submenu_focused && self.submenu_selected == index,
                    );
                }
            }
        }
    }

    /// Ve lai hang menu chinh giao voi dirty va khung menu con hien tai (neu co),
    /// khong ve lai nen desktop. Dung khi vua mo menu con de tranh full repaint.
    pub fn render_submenu_open(
        &self,
        canvas: &mut GuiCanvas,
        width: usize,
        height: usize,
        dirty: (usize, usize, usize, usize),
    ) {
        if !self.open {
            return;
        }
        let rows = Self::rows();
        let (menu_x, y) = self.menu_pos(width, height);
        // Ve lai cac hang menu chinh giao voi dirty.
        for (row, item) in rows.iter().enumerate() {
            let row_y = Self::row_y(y, row);
            if Self::rect_intersects(Self::row_rect(menu_x, row_y, *item), dirty) {
                Self::render_row(canvas, menu_x, row_y, *item, row == self.selected);
            }
        }
        // Ve khung menu con + cac hang neu dang mo.
        if let Some(group) = self.submenu {
            let panel = crate::theme::FLYOUT_BG;
            let (sx, sy, sh) = self.submenu_rect(width, height);
            canvas.drop_shadow(sx, sy, MENU_WIDTH, sh);
            canvas.fill_round_rect(sx, sy, MENU_WIDTH, sh, crate::theme::RADIUS_WINDOW, panel);
            canvas.stroke_round_rect(
                sx,
                sy,
                MENU_WIDTH,
                sh,
                crate::theme::RADIUS_WINDOW,
                crate::theme::NEUTRAL_600,
            );
            for (index, row) in group.rows().iter().enumerate() {
                let row_y = sy + MENU_TOP_PADDING + index * 38;
                if Self::rect_intersects(Self::row_rect(sx, row_y, *row), dirty) {
                    Self::render_row(
                        canvas,
                        sx,
                        row_y,
                        *row,
                        self.submenu_focused && self.submenu_selected == index,
                    );
                }
            }
        }
    }

    pub fn render(&self, canvas: &mut GuiCanvas, width: usize, height: usize, unsaved: bool) {
        if self.language_open {
            self.render_language(canvas, width, height);
            return;
        }
        let panel = crate::theme::FLYOUT_BG;
        let white = crate::theme::NEUTRAL_100;
        let muted = crate::theme::NEUTRAL_400;
        if self.open {
            let rows = Self::rows();
            let menu_h = Self::menu_height();
            let (menu_x, y) = self.menu_pos(width, height);
            canvas.drop_shadow(menu_x, y, MENU_WIDTH, menu_h);
            canvas.fill_round_rect(menu_x, y, MENU_WIDTH, menu_h, crate::theme::RADIUS_WINDOW, panel);
            canvas.stroke_round_rect(menu_x, y, MENU_WIDTH, menu_h, crate::theme::RADIUS_WINDOW, crate::theme::NEUTRAL_600);
            for (row, item) in rows.iter().enumerate() {
                let ry = Self::row_y(y, row);
                Self::render_row(canvas, menu_x, ry, *item, row == self.selected);
            }
            let footer_y = y + menu_h - 30;
            canvas.draw_text(
                menu_x + 14,
                footer_y,
                crate::i18n::tr("Ctrl+Alt+LShift / F10   Esc: đóng"),
                muted,
                panel,
            );
            if let Some(group) = self.submenu {
                let (sx, sy, sh) = self.submenu_rect(width, height);
                canvas.drop_shadow(sx, sy, MENU_WIDTH, sh);
                canvas.fill_round_rect(sx, sy, MENU_WIDTH, sh, crate::theme::RADIUS_WINDOW, panel);
                canvas.stroke_round_rect(sx, sy, MENU_WIDTH, sh, crate::theme::RADIUS_WINDOW, crate::theme::NEUTRAL_600);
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
            canvas.drop_shadow(x, y, 464, 212);
            canvas.fill_round_rect(x, y, 464, 212, crate::theme::RADIUS_WINDOW, panel);
            canvas.stroke_round_rect(x, y, 464, 212, crate::theme::RADIUS_WINDOW, crate::theme::NEUTRAL_600);
            if let Some(message) = self.error {
                canvas.draw_text(x + 24, y + 24, crate::i18n::tr("Chưa thực hiện được"), white, panel);
                canvas.draw_text(x + 24, y + 75, crate::i18n::tr(message), muted, panel);
                canvas.draw_text(x + 24, y + 166, crate::i18n::tr("Enter / Esc: đóng"), white, panel);
            } else {
                let action = self.confirmation.unwrap();
                let title = if action == Action::Restart {
                    crate::i18n::tr("Khởi động lại Easy OS?")
                } else {
                    crate::i18n::tr("Tắt máy Easy OS?")
                };
                canvas.draw_text(x + 24, y + 24, title, white, panel);
                canvas.draw_text(x + 24, y + 67, crate::i18n::tr("Dữ liệu trong RAM sẽ mất."), muted, panel);
                if unsaved {
                    canvas.draw_text(
                        x + 24,
                        y + 95,
                        crate::i18n::tr("Ghi chú còn nội dung chưa lưu."),
                        crate::theme::AMBER_400,
                        panel,
                    );
                }
                canvas.draw_text(
                    x + 24,
                    y + 126,
                    crate::i18n::tr("Trái / Phải để chọn, Enter để xác nhận"),
                    muted,
                    panel,
                );
                for (bx, selected, text) in [
                    (x + 24, !self.confirm_yes, crate::i18n::tr("Hủy")),
                    (
                        x + 240,
                        self.confirm_yes,
                        if action == Action::Restart {
                            crate::i18n::tr("Khởi động lại")
                        } else {
                            crate::i18n::tr("Tắt máy")
                        },
                    ),
                ] {
                    let bg = if selected {
                        crate::theme::ACCENT
                    } else {
                        crate::theme::NEUTRAL_700
                    };
                    canvas.fill_round_rect(bx, y + 156, 192, 34, crate::theme::RADIUS_CONTROL, bg);
                    canvas.draw_text(bx + 16, y + 166, crate::i18n::tr(text), white, bg);
                }
            }
        }
    }

    fn language_rect(width: usize, height: usize) -> (usize, usize) {
        (width.saturating_sub(460) / 2, height.saturating_sub(240) / 2)
    }

    fn render_language(&self, canvas: &mut GuiCanvas, width: usize, height: usize) {
        let (x, y) = Self::language_rect(width, height);
        let bg = crate::theme::FLYOUT_BG;
        let fg = crate::theme::WHITE;
        canvas.drop_shadow(x, y, 460, 240);
        canvas.fill_round_rect(x, y, 460, 240, crate::theme::RADIUS_WINDOW, bg);
        canvas.stroke_round_rect(x, y, 460, 240, crate::theme::RADIUS_WINDOW, crate::theme::NEUTRAL_600);
        canvas.draw_text(x + 20, y + 18, crate::i18n::tr("Chọn ngôn ngữ giao diện"), fg, bg);
        canvas.draw_text(x + 432, y + 14, "X", fg, bg);
        for (row, name) in ["Tiếng Việt", "English"].iter().enumerate() {
            let ry = y + 68 + row * 42;
            let selected = row == self.language_selected;
            let color = if selected { crate::theme::FLYOUT_HOVER } else { bg };
            canvas.fill_round_rect(x + 20, ry, 420, 38, crate::theme::RADIUS_CONTROL, color);
            if selected { canvas.fill_round_rect(x + 22, ry + 10, 3, 18, 1, crate::theme::ACCENT_LIGHT); }
            canvas.draw_text(x + 38, ry + 11, name, fg, color);
        }
        canvas.draw_text(x + 20, y + 160, crate::i18n::tr("Áp dụng trong phiên này; không cần khởi động lại."), crate::theme::TASKBAR_TEXT_DIM, bg);
        for (offset, label) in [(20, "Áp dụng [Enter]"), (240, "Hủy")] {
            let color = if offset == 20 { crate::theme::ACCENT } else { crate::theme::FLYOUT_HOVER };
            canvas.fill_round_rect(x + offset, y + 190, 200, 32, crate::theme::RADIUS_CONTROL, color);
            canvas.draw_text(x + offset + 14, y + 199, crate::i18n::tr(label), fg, color);
        }
    }
}
