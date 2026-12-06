//! Multiple native GUI instances in one kernel GUI event loop. These windows
//! are not user processes or a replacement for the Ring 3 scheduler.
use crate::canvas::GuiCanvas;
use crate::context_menu::{ContextAction, ContextTarget, DesktopContextMenu};
use crate::desktop_menu::{Command, DesktopMenu, STATUS_WIDTH, TASK_START};
use crate::explorer::{draw_desktop, DesktopIcon, EasyExplorer, EasyNotepad};
use crate::vfs::{Vfs,NodeId};
use crate::power::Action;
use crate::ps2::{InputEvent, KeyEvent};
use crate::system_log::SystemLog;
use crate::installer_gui;
use core::fmt::{self, Write};

pub const MAX_WINDOWS: usize = 8;
const TASKBAR_HEIGHT: usize = 32;
pub const CLOCK_WIDTH: usize = 100;
pub const NET_ICON_WIDTH: usize = 38;
const TRAY_WIDTH: usize = CLOCK_WIDTH + NET_ICON_WIDTH;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Explorer,
    Notepad,
    Log,
    Setup,
}
impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Explorer => "My System",
            Self::Notepad => "Easy Note",
            Self::Log => "System Log",
            Self::Setup => "Easy OS Setup",
        }
    }
}

struct Window {
    id: u64,
    kind: Kind,
    app: EasyExplorer,
    minimized: bool,
    restore_rect: Option<(usize, usize, usize, usize)>,
}
struct Label {
    bytes: [u8; 112],
    len: usize,
}
impl Label {
    fn new() -> Self {
        Self {
            bytes: [0; 112],
            len: 0,
        }
    }
    fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}
impl Write for Label {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if self.len + value.len() > self.bytes.len() {
            return Err(fmt::Error);
        }
        self.bytes[self.len..self.len + value.len()].copy_from_slice(value.as_bytes());
        self.len += value.len();
        Ok(())
    }
}

pub struct WindowManager {
    windows: [Option<Window>; MAX_WINDOWS],
    order: [usize; MAX_WINDOWS],
    count: usize,
    focused: Option<usize>,
    hovered: Option<usize>,
    dragging: Option<(usize, usize, usize)>,
    selected_icon: DesktopIcon,
    next_id: u64,
    screen_w: usize,
    screen_h: usize,
    repaint_all: bool,
    notice: &'static str,
    menu: DesktopMenu,
    ctx_menu: DesktopContextMenu,
    power_request: Option<Action>,
    clock: crate::rtc::DateTime,
    clock_marker: u8,
    last_tray: (bool, bool, crate::pcnet::ActivityLed),
}

impl WindowManager {
    pub const fn empty() -> Self {
        Self {
            windows: [const { None }; MAX_WINDOWS],
            order: [0; MAX_WINDOWS],
            count: 0,
            focused: None,
            hovered: None,
            dragging: None,
            selected_icon: DesktopIcon::None,
            next_id: 1,
            screen_w: 0,
            screen_h: 0,
            repaint_all: true,
            notice: "",
            menu: DesktopMenu::new(),
            ctx_menu: DesktopContextMenu::new(),
            power_request: None,
            clock: crate::rtc::DateTime::empty(),
            clock_marker: 255,
            last_tray: (false, false, crate::pcnet::ActivityLed::Idle),
        }
    }

    pub fn init(&mut self, width: usize, height: usize, _fs: &mut Vfs) {
        self.screen_w = width;
        self.screen_h = height;
        self.clock = crate::rtc::now();
        self.last_tray = crate::network::tray_status();
    }

    fn open(&mut self, kind: Kind, source: Option<usize>, fs: &mut Vfs) {
        if kind == Kind::Setup {
            if !installer_gui::is_setup_available() {
                return;
            }
            if let Some(existing) = self
                .windows
                .iter()
                .position(|w| w.as_ref().map_or(false, |w| w.kind == Kind::Setup))
            {
                self.focus(existing);
                return;
            }
        }
        let Some(slot) = self.windows.iter().position(Option::is_none) else {
            if let Some(source) = source {
                self.windows[source].as_mut().unwrap().app.notepad = None;
            }
            self.notice = "Toi da 8 cua so. Hay dong bot.";
            self.repaint_all = true;
            crate::log::log_warn("WM: window limit reached (8)");
            return;
        };
        let id = self.next_id;
        let mut app = EasyExplorer::new(self.screen_w, self.screen_h);
        match kind {
            Kind::Explorer => {}
            Kind::Log => app.system_log = Some(SystemLog::new()),
            Kind::Setup => {
                installer_gui::open_singleton();
                app.is_setup = true;
            }
            Kind::Notepad => {
                app.notepad = if let Some(source) = source {
                    self.windows[source].as_mut().unwrap().app.notepad.take()
                } else {
                    let mut name = Label::new();
                    let _ = write!(name, "note{}.txt", id);
                    let Some(file) = fs.create_file(NodeId::ROOT, name.text(), b"") else {
                        self.notice = "Khong du cho tao file moi.";
                        self.repaint_all = true;
                        return;
                    };
                    match EasyNotepad::open(
                        file, fs, app.win_x, app.win_y, app.win_w, app.win_h,
                    ){Ok(note)=>Some(note),Err(err)=>{self.notice=err;self.repaint_all=true;return;}}
                };
            }
        }
        let cascade = ((id - 1) as usize % 6) * 24;
        let x = (app.win_x + cascade).min(self.screen_w.saturating_sub(app.win_w));
        let y =
            (app.win_y + cascade).min(self.screen_h.saturating_sub(TASKBAR_HEIGHT + app.win_h + 8));
        app.set_position(x, y);
        self.windows[slot] = Some(Window {
            id,
            kind,
            app,
            minimized: false,
            restore_rect: None,
        });
        self.order[self.count] = slot;
        self.count += 1;
        self.next_id += 1;
        self.focused = Some(slot);
        self.selected_icon = DesktopIcon::None;
        self.repaint_all = true;
        self.notice = "";
        crate::serial_println!(
            "[WM] opened id={} slot={} kind={} x={} y={} count={}",
            id,
            slot,
            kind.name(),
            x,
            y,
            self.count
        );
    }

    fn focus(&mut self, slot: usize) {
        if self.focused!=Some(slot) {
            if let Some(old)=self.focused {if let Some(window)=self.windows[old].as_mut(){window.app.address.close();}}
        }
        let window = self.windows[slot].as_mut().unwrap();
        if window.minimized {
            window.minimized = false;
            crate::serial_println!("[WM] unminimized id={}", window.id);
        }
        if self.focused == Some(slot) {
            return;
        }
        if let Some(position) = self.order[..self.count]
            .iter()
            .position(|&value| value == slot)
        {
            self.order.copy_within(position + 1..self.count, position);
            self.order[self.count - 1] = slot;
            self.focused = Some(slot);
            self.selected_icon = DesktopIcon::None;
            self.repaint_all = true;
            self.notice = "";
            crate::serial_println!(
                "[WM] focused id={}",
                self.windows[slot].as_ref().unwrap().id
            );
        }
    }

    fn close(&mut self, slot: usize) {
        if self.windows[slot]
            .as_ref()
            .map_or(false, |w| w.app.is_setup && installer_gui::singleton_ref().is_busy())
        {
            self.notice = "Dang ghi o dia, vui long cho...";
            self.repaint_all = true;
            return;
        }
        let id = self.windows[slot].as_ref().unwrap().id;
        self.windows[slot] = None;
        let position = self.order[..self.count]
            .iter()
            .position(|&value| value == slot)
            .unwrap();
        self.order.copy_within(position + 1..self.count, position);
        self.count -= 1;
        self.focused = self.top_visible();
        self.dragging = None;
        self.selected_icon = DesktopIcon::None;
        self.repaint_all = true;
        self.notice = "";
        crate::serial_println!("[WM] closed id={} count={}", id, self.count);
        if let Some(focused) = self.focused {
            crate::serial_println!(
                "[WM] focused id={}",
                self.windows[focused].as_ref().unwrap().id
            );
        }
    }

    fn top_visible(&self) -> Option<usize> {
        self.order[..self.count]
            .iter()
            .rev()
            .copied()
            .find(|&slot| !self.windows[slot].as_ref().unwrap().minimized)
    }

    fn minimize(&mut self, slot: usize) {
        let window = self.windows[slot].as_mut().unwrap();
        window.app.address.close();
        window.minimized = true;
        crate::serial_println!("[WM] minimized id={}", window.id);
        self.focused = self.top_visible();
        self.dragging = None;
        self.selected_icon = DesktopIcon::None;
        self.repaint_all = true;
        if let Some(slot) = self.focused {
            crate::serial_println!(
                "[WM] focused id={}",
                self.windows[slot].as_ref().unwrap().id
            );
        }
    }

    fn toggle_maximize(&mut self, slot: usize) {
        let window = self.windows[slot].as_mut().unwrap();
        let maximized = if let Some((x, y, w, h)) = window.restore_rect.take() {
            window.app.set_rect(x, y, w, h);
            false
        } else {
            window.restore_rect = Some((
                window.app.win_x,
                window.app.win_y,
                window.app.win_w,
                window.app.win_h,
            ));
            window.app.set_rect(
                0,
                0,
                self.screen_w,
                self.screen_h.saturating_sub(TASKBAR_HEIGHT),
            );
            true
        };
        self.dragging = None;
        self.repaint_all = true;
        crate::serial_println!(
            "[WM] resized id={} maximized={} x={} y={} w={} h={}",
            window.id,
            maximized,
            window.app.win_x,
            window.app.win_y,
            window.app.win_w,
            window.app.win_h
        );
    }

    fn launch_icon(&mut self, fs: &mut Vfs) {
        match self.selected_icon {
            DesktopIcon::MySystem => self.open(Kind::Explorer, None, fs),
            DesktopIcon::EasyNote => self.open(Kind::Notepad, None, fs),
            DesktopIcon::SystemLog => self.open(Kind::Log, None, fs),
            DesktopIcon::InstallSetup => self.open(Kind::Setup, None, fs),
            DesktopIcon::None => {}
        }
    }

    fn task_width(&self) -> usize {
        (self.screen_w.saturating_sub(TASK_START + STATUS_WIDTH + TRAY_WIDTH + 6) / self.count.max(1))
            .clamp(1, 144)
    }

    fn icon_at(mx: usize, my: usize) -> DesktopIcon {
        if (20..=116).contains(&mx) {
            match my {
                20..=104 => DesktopIcon::MySystem,
                302..=386 if installer_gui::is_setup_available() => DesktopIcon::InstallSetup,
                _ => DesktopIcon::None,
            }
        } else {
            DesktopIcon::None
        }
    }

    fn hit_window(&self, mx: usize, my: usize) -> Option<usize> {
        self.order[..self.count]
            .iter()
            .rev()
            .copied()
            .find(|&slot| {
                let window = self.windows[slot].as_ref().unwrap();
                let app = &window.app;
                !window.minimized
                    && mx >= app.win_x
                    && mx < app.win_x + app.win_w
                    && my >= app.win_y
                    && my < app.win_y + app.win_h
            })
    }

    pub fn handle_event(
        &mut self,
        event: InputEvent,
        fs: &mut Vfs,
        full: &mut bool,
        input: &mut bool,
        cursor: &mut bool,
    ) {
        #[cfg(feature = "crash-self-test")]
        if matches!(event, InputEvent::Key(KeyEvent::Ctrl('k'))) {
            panic!("CRASH-SELF-TEST: deliberate panic for disk recovery test");
        }
        fs.clear_mount_pins();
        for window in self.windows.iter().flatten() {
            if window.kind==Kind::Explorer && window.app.view_type==crate::explorer::ExplorerView::Files {fs.pin_node(window.app.current_dir);}
            if let Some(note)=&window.app.notepad {fs.pin_node(note.file_idx);}
        }
        if let Some(slot)=self.focused {
            let leave=matches!(event,InputEvent::Key(KeyEvent::AltTab|KeyEvent::AltF4|KeyEvent::SystemMenu))
                || matches!(event,InputEvent::MouseLeftClick(mx,my)|InputEvent::MouseRightClick(mx,my) if self.hit_window(mx,my)!=Some(slot));
            let window=self.windows[slot].as_mut().unwrap();
            if leave {window.app.address.close();}
            if window.app.modal() || (window.app.address.editing && matches!(event,InputEvent::Key(key) if !matches!(key,KeyEvent::AltTab|KeyEvent::AltF4|KeyEvent::SystemMenu))) {
                window.app.handle_event(event,fs,full,input,cursor);
                *full=true;
                return;
            }
        }
        let (ctx_consumed, ctx_redraw, ctx_action) =
            self.ctx_menu.handle(event, self.screen_w, self.screen_h);
        if ctx_redraw {
            self.repaint_all = true;
            *full = true;
        }
        if let Some(action) = ctx_action {
            match action {
                ContextAction::OpenIcon(icon) => {
                    self.selected_icon = icon;
                    self.launch_icon(fs);
                }
                ContextAction::ClearSelection => {
                    self.selected_icon = DesktopIcon::None;
                }
                ContextAction::RefreshDesktop => {
                    self.notice = "";
                }
                ContextAction::RenameComputer => {
                    let slot = self
                        .windows
                        .iter()
                        .position(|w| w.as_ref().map_or(false, |w| w.kind == Kind::Explorer));
                    let slot = match slot {
                        Some(slot) => {
                            self.focus(slot);
                            slot
                        }
                        None => {
                            self.open(Kind::Explorer, None, fs);
                            self.windows
                                .iter()
                                .position(|w| w.as_ref().map_or(false, |w| w.kind == Kind::Explorer))
                                .unwrap_or(0)
                        }
                    };
                    let app = &mut self.windows[slot].as_mut().unwrap().app;
                    app.view_type = crate::explorer::ExplorerView::Files;
                    app.begin_rename_computer_pub();
                    self.repaint_all = true;
                    *full = true;
                    return;
                }
            }
            self.repaint_all = true;
            *full = true;
            return;
        }
        if ctx_consumed {
            return;
        }

        let (consumed, command) = self.menu.handle(event, self.screen_w, self.screen_h);
        if consumed {
            self.ctx_menu.close();
            self.dragging = None;
            self.repaint_all = true;
            *full = true;
            match command {
                Some(Command::Computer) => self.open(Kind::Explorer, None, fs),
                Some(Command::Notepad) => self.open(Kind::Notepad, None, fs),
                Some(Command::Logs) => self.open(Kind::Log, None, fs),
                Some(Command::Setup) => self.open(Kind::Setup, None, fs),
                Some(Command::Power(action)) => self.power_request = Some(action),
                None => {}
            }
            return;
        }
        match event {
            InputEvent::MouseWheel(mx, my, _) => {
                if let Some(slot) = self.hit_window(mx, my) {
                    self.windows[slot].as_mut().unwrap().app.handle_event(event, fs, full, input, cursor);
                    self.repaint_all = true;
                    *full = true;
                }
                return;
            }
            InputEvent::MouseMove(mx, my) => {
                *cursor = true;
                if let Some((slot, dx, dy)) = self.dragging {
                    let app = &mut self.windows[slot].as_mut().unwrap().app;
                    let x = mx
                        .saturating_sub(dx)
                        .min(self.screen_w.saturating_sub(app.win_w));
                    let y = my
                        .saturating_sub(dy)
                        .min(self.screen_h.saturating_sub(TASKBAR_HEIGHT + app.win_h + 8));
                    if x != app.win_x || y != app.win_y {
                        app.set_position(x, y);
                        self.repaint_all = true;
                        *full = true;
                    }
                } else {
                    let hovered = self.hit_window(mx, my);
                    let previous_hover = self.hovered;
                    self.hovered = hovered;
                    // Notify hovered window (or active scrollbar drag), and clear hover on others.
                    for slot in 0..MAX_WINDOWS {
                        if let Some(window) = self.windows[slot].as_mut() {
                            if Some(slot) == hovered || window.app.is_dragging_scrollbar() {
                                window.app.handle_event(event, fs, full, input, cursor);
                            } else if (Some(slot) == previous_hover || Some(slot) == self.focused)
                                && window.app.clear_all_hovers()
                            {
                                *full = true;
                                self.repaint_all = true;
                            }
                        }
                    }
                    if *full && (hovered != self.focused || previous_hover != self.focused) {
                        self.repaint_all = true;
                    }
                }
                return;
            }
            InputEvent::MouseLeftUp(_, _) => {
                if let Some((slot, _, _)) = self.dragging {
                    let window = self.windows[slot].as_ref().unwrap();
                    crate::serial_println!(
                        "[WM] moved id={} x={} y={}",
                        window.id,
                        window.app.win_x,
                        window.app.win_y
                    );
                }
                self.dragging = None;
                if let Some(slot) = self.focused {
                    self.windows[slot].as_mut().unwrap().app.handle_event(event, fs, full, input, cursor);
                }
                return;
            }
            InputEvent::MouseLeftClick(mx, my) => {
                if my >= self.screen_h.saturating_sub(TASKBAR_HEIGHT) {
                    if mx >= self.screen_w.saturating_sub(NET_ICON_WIDTH) {
                        let slot = self
                            .windows
                            .iter()
                            .position(|w| w.as_ref().map_or(false, |w| w.kind == Kind::Explorer));
                        let slot = match slot {
                            Some(s) => {
                                self.focus(s);
                                s
                            }
                            None => {
                                self.open(Kind::Explorer, None, fs);
                                self.focused.unwrap_or(0)
                            }
                        };
                        if let Some(window) = self.windows[slot].as_mut() {
                            window.app.open_my_network_pub();
                        }
                        self.repaint_all = true;
                        *full = true;
                        return;
                    }
                    let width = self.task_width();
                    if mx >= TASK_START && mx < self.screen_w.saturating_sub(STATUS_WIDTH + TRAY_WIDTH) {
                        let button = (mx - TASK_START) / width;
                        // Buttons use slot order, so taskbar positions remain stable while focusing.
                        if let Some(slot) = self
                            .windows
                            .iter()
                            .enumerate()
                            .filter(|(_, w)| w.is_some())
                            .nth(button)
                            .map(|(i, _)| i)
                        {
                            self.focus(slot);
                            *full = true;
                        }
                    }
                    return;
                }
                let hit = self.hit_window(mx, my);
                if let Some(slot) = hit {
                    self.focus(slot);
                    let window = self.windows[slot].as_ref().unwrap();
                    let app = &window.app;
                    if my < app.win_y + 34 {
                        let right = app.win_x + app.win_w;
                        let buttons_y = (app.win_y + 4..app.win_y + 28).contains(&my);
                        if buttons_y && (right - 28..right - 4).contains(&mx) {
                            self.close(slot);
                        } else if buttons_y && (right - 56..right - 32).contains(&mx) {
                            self.toggle_maximize(slot);
                        } else if buttons_y && (right - 84..right - 60).contains(&mx) {
                            self.minimize(slot);
                        } else if window.restore_rect.is_none() {
                            self.dragging = Some((slot, mx - app.win_x, my - app.win_y));
                        }
                        *full = true;
                        return;
                    }
                } else {
                    self.focused = None;
                    let icon = Self::icon_at(mx, my);
                    let launch = icon != DesktopIcon::None && icon == self.selected_icon;
                    self.selected_icon = icon;
                    self.repaint_all = true;
                    if launch {
                        self.launch_icon(fs);
                    }
                    *full = true;
                    return;
                }
            }
            InputEvent::MouseRightClick(mx, my) => {
                if my >= self.screen_h.saturating_sub(TASKBAR_HEIGHT) {
                    return;
                }
                if let Some(slot) = self.hit_window(mx, my) {
                    self.focus(slot);
                    *full = true;
                    // Fall through so focused window (e.g. Explorer) can also receive right-click if needed.
                } else {
                    self.focused = None;
                    let icon = Self::icon_at(mx, my);
                    self.selected_icon = icon;
                    let target = if icon != DesktopIcon::None {
                        ContextTarget::Icon(icon)
                    } else {
                        ContextTarget::Desktop
                    };
                    self.ctx_menu
                        .open_at(target, mx, my, self.screen_w, self.screen_h);
                    self.repaint_all = true;
                    *full = true;
                    return;
                }
            }
            InputEvent::Key(KeyEvent::AltTab) => {
                let start = self.focused.map_or(0, |slot| slot + 1);
                for step in 0..MAX_WINDOWS {
                    let slot = (start + step) % MAX_WINDOWS;
                    if self.windows[slot].is_some() {
                        self.focus(slot);
                        break;
                    }
                }
                *full = true;
                return;
            }
            InputEvent::Key(KeyEvent::AltF4) => {
                if let Some(slot) = self.focused {
                    self.close(slot);
                    *full = true;
                }
                return;
            }
            InputEvent::Key(KeyEvent::Ctrl('n')) => {
                let kind = self.focused.map_or(Kind::Explorer, |slot| {
                    self.windows[slot].as_ref().unwrap().kind
                });
                self.open(kind, None, fs);
                *full = true;
                return;
            }
            InputEvent::Key(KeyEvent::Enter) if self.focused.is_none() => {
                self.launch_icon(fs);
                *full = true;
                return;
            }
            _ => {}
        }
        let Some(slot) = self.focused else {
            return;
        };
        let window = self.windows[slot].as_mut().unwrap();
        window.app.handle_event(event, fs, full, input, cursor);
        if let Some(action) = window.app.setup_power.take() {
            self.power_request = Some(action);
        }
        let closed = match window.kind {
            Kind::Notepad => window.app.notepad.is_none(),
            Kind::Log => window.app.system_log.is_none(),
            Kind::Setup => !window.app.is_setup,
            Kind::Explorer => !window.app.is_visible,
        };
        // Pass a source slot instead of copying the editor through this event frame.
        // GUI runs on a 16 KiB syscall stack; multiple by-value editor temporaries overflow it.
        let pending = window.kind == Kind::Explorer && window.app.notepad.is_some();
        if closed {
            self.close(slot);
            *full = true;
        }
        if pending {
            self.open(Kind::Notepad, Some(slot), fs);
            *full = true;
        }
        if self.repaint_all {
            *full = true;
        }
    }

    pub fn poll_background(&mut self, mouse_x: usize, mouse_y: usize, fs: &mut Vfs) -> bool {
        let mut dirty = false;
        let mut pending_note_from = None;
        let menus_open = self.menu.visible() || self.ctx_menu.visible();
        let top_hover = if menus_open || self.dragging.is_some() {
            None
        } else {
            self.hit_window(mouse_x, mouse_y)
        };

        for slot in 0..MAX_WINDOWS {
            if let Some(window) = self.windows[slot].as_mut() {
                if window.minimized {
                    continue;
                }
                let mut win_dirty = window.app.poll_system_log();
                if window.kind == Kind::Explorer {
                    win_dirty |= window.app.sync_smb_state(fs);
                    if window.app.notepad.is_some() {
                        pending_note_from = Some(slot);
                    }
                }
                if Some(slot) == top_hover {
                    win_dirty |= window.app.poll_hover_scroll(fs);
                } else if !window.app.is_dragging_scrollbar() && window.app.clear_all_hovers() {
                    win_dirty = true;
                    self.repaint_all = true;
                }
                if win_dirty {
                    dirty = true;
                    if self.focused != Some(slot) {
                        self.repaint_all = true;
                    }
                }
            }
        }
        if let Some(src_slot) = pending_note_from {
            self.open(Kind::Notepad, Some(src_slot), fs);
            dirty = true;
        }
        dirty
    }

    pub fn clock(&self) -> crate::rtc::DateTime {
        self.clock
    }

    pub fn poll_clock(&mut self) -> bool {
        let marker = crate::rtc::second_marker();
        if marker == u8::MAX || marker == self.clock_marker {
            return false;
        }
        self.clock_marker = marker;
        let now = crate::rtc::now();
        if now == self.clock {
            return false;
        }
        self.clock = now;
        if self.menu.visible() || self.ctx_menu.visible() {
            self.repaint_all = true;
        }
        true
    }

    pub fn needs_full_repaint(&self) -> bool {
        self.repaint_all
    }

    pub fn poll_net_tray(&mut self) -> bool {
        let current = crate::network::tray_status();
        if current == self.last_tray {
            return false;
        }
        self.last_tray = current;
        if self.ctx_menu.visible() {
            self.repaint_all = true;
        }
        true
    }

    pub fn render_clock_only(&self, canvas: &mut GuiCanvas) -> (usize, usize, usize, usize) {
        let x = self.screen_w.saturating_sub(TRAY_WIDTH);
        let y = self.screen_h.saturating_sub(TASKBAR_HEIGHT);
        let bg = (0x0F, 0x17, 0x2A);
        canvas.fill_rect(x, y, CLOCK_WIDTH, TASKBAR_HEIGHT, bg);
        canvas.fill_rect(x + 2, y + 6, 1, 20, (0x33, 0x41, 0x55));
        let t = self.clock;
        let mut time = Label::new();
        let mut date = Label::new();
        let _ = write!(time, "{:02}:{:02}:{:02}", t.hour, t.minute, t.second);
        let _ = write!(date, "{:02}/{:02}/{:04}", t.day, t.month, t.year);
        canvas.draw_text(x + 20, y, time.text(), (255, 255, 255), bg);
        canvas.draw_text(x + 13, y + 16, date.text(), (0xCB, 0xD5, 0xE1), bg);
        (x, y, CLOCK_WIDTH, TASKBAR_HEIGHT)
    }

    pub fn render_net_tray_only(&self, canvas: &mut GuiCanvas) -> (usize, usize, usize, usize) {
        let x = self.screen_w.saturating_sub(NET_ICON_WIDTH);
        let y = self.screen_h.saturating_sub(TASKBAR_HEIGHT);
        let bg = (0x0F, 0x17, 0x2A);
        canvas.fill_rect(x, y, NET_ICON_WIDTH, TASKBAR_HEIGHT, bg);
        canvas.fill_rect(x, y + 6, 1, 20, (0x33, 0x41, 0x55));

        let (has_adapter, is_bound, led) = self.last_tray;
        let bezel = if has_adapter { (0xCB, 0xD5, 0xE1) } else { (0x47, 0x55, 0x69) };
        let stand = if has_adapter { (0x94, 0xA3, 0xB8) } else { (0x47, 0x55, 0x69) };
        let screen = if is_bound { (0x02, 0x84, 0xC7) } else { (0x1E, 0x29, 0x3B) };

        // Left computer monitor + stand
        canvas.fill_rect(x + 3, y + 8, 11, 9, bezel);
        canvas.fill_rect(x + 4, y + 9, 9, 7, screen);
        if is_bound {
            canvas.fill_rect(x + 5, y + 10, 4, 3, (0x38, 0xBD, 0xF8));
        }
        canvas.fill_rect(x + 7, y + 17, 3, 2, stand);
        canvas.fill_rect(x + 5, y + 19, 7, 2, stand);

        // Right computer monitor + stand
        canvas.fill_rect(x + 25, y + 8, 11, 9, bezel);
        canvas.fill_rect(x + 26, y + 9, 9, 7, screen);
        if is_bound {
            canvas.fill_rect(x + 27, y + 10, 4, 3, (0x38, 0xBD, 0xF8));
        }
        canvas.fill_rect(x + 29, y + 17, 3, 2, stand);
        canvas.fill_rect(x + 27, y + 19, 7, 2, stand);

        // Subtle cable connecting the two computers
        let cable = if is_bound { (0x47, 0x55, 0x69) } else { (0x33, 0x41, 0x55) };
        canvas.fill_rect(x + 8, y + 23, 23, 1, cable);
        canvas.fill_rect(x + 8, y + 21, 1, 2, cable);
        canvas.fill_rect(x + 30, y + 21, 1, 2, cable);

        // Center circular LED dot between the 2 monitors (Green = TX, Blue = RX)
        let (dot_main, dot_core) = match led {
            crate::pcnet::ActivityLed::TxGreen => ((0x22, 0xC5, 0x5E), (0x86, 0xEF, 0xAC)),
            crate::pcnet::ActivityLed::RxBlue => ((0x3B, 0x82, 0xF6), (0x93, 0xC5, 0xFD)),
            crate::pcnet::ActivityLed::Idle => {
                if is_bound {
                    ((0x64, 0x74, 0x8B), (0x94, 0xA3, 0xB8))
                } else {
                    ((0x33, 0x41, 0x55), (0x47, 0x55, 0x69))
                }
            }
        };
        let cx = (x + 19) as isize;
        let cy = (y + 13) as isize;
        for dy in -3isize..=3 {
            for dx in -3isize..=3 {
                let r2 = dx * dx + dy * dy;
                if r2 <= 2 {
                    canvas.put_pixel((cx + dx) as usize, (cy + dy) as usize, dot_core);
                } else if r2 <= 10 {
                    canvas.put_pixel((cx + dx) as usize, (cy + dy) as usize, dot_main);
                } else if r2 <= 13 {
                    canvas.put_pixel((cx + dx) as usize, (cy + dy) as usize, (0x1E, 0x29, 0x3B));
                }
            }
        }
        (x, y, NET_ICON_WIDTH, TASKBAR_HEIGHT)
    }

    pub fn take_power_request(&mut self) -> Option<Action> {
        self.power_request.take()
    }

    pub fn power_failed(&mut self, message: &'static str) {
        crate::log::log_error(message);
        crate::crash_log::checkpoint(format_args!("{}", message));
        self.menu.power_failed(message);
        self.repaint_all = true;
    }

    fn decorate(canvas: &mut GuiCanvas, window: &Window, focused: bool) {
        let app = &window.app;
        let background = if focused {
            match window.kind {
                Kind::Explorer => (0x2B, 0x57, 0x9A),
                Kind::Notepad => (0x0F, 0x76, 0x6E),
                Kind::Log => (0x33, 0x41, 0x55),
                Kind::Setup => (0x1D, 0x4E, 0xD8),
            }
        } else {
            (0x64, 0x74, 0x8B)
        };
        canvas.fill_rect(app.win_x + 2, app.win_y + 2, app.win_w - 4, 30, background);
        let mut title = Label::new();
        let _ = write!(title, "{} #{}", window.kind.name(), window.id);
        if let Some(note) = &app.notepad {
            let name = core::str::from_utf8(&note.title[..note.title_len]).unwrap_or("note.txt");
            let _ = write!(
                title,
                " - {}{}",
                name,
                if note.is_modified { " (*Chua luu)" } else { "" }
            );
        }
        let text = title.text();
        let end = text
            .char_indices()
            .nth(app.win_w.saturating_sub(112) / 8)
            .map_or(text.len(), |(i, _)| i);
        canvas.draw_text(
            app.win_x + 14,
            app.win_y + 9,
            &text[..end],
            (255, 255, 255),
            background,
        );
        for (offset, control) in [(84, 0), (56, 1), (28, 2)] {
            let x = app.win_x + app.win_w - offset;
            let y = app.win_y + 4;
            let bg = if control == 2 {
                (0xB9, 0x1C, 0x1C)
            } else {
                background
            };
            let fg = (0xF1, 0xF5, 0xF9);
            canvas.fill_rect(x, y, 24, 24, bg);
            match control {
                0 => canvas.fill_rect(x + 6, y + 16, 12, 2, fg),
                1 if window.restore_rect.is_some() => {
                    canvas.draw_border(x + 9, y + 5, 10, 10, fg);
                    canvas.fill_rect(x + 5, y + 9, 10, 10, bg);
                    canvas.draw_border(x + 5, y + 9, 10, 10, fg);
                }
                1 => {
                    canvas.draw_border(x + 6, y + 6, 12, 12, fg);
                    canvas.fill_rect(x + 6, y + 6, 12, 2, fg);
                }
                _ => canvas.draw_text(x + 8, y + 5, "X", fg, bg),
            }
        }
        canvas.draw_border(
            app.win_x,
            app.win_y,
            app.win_w,
            app.win_h,
            if focused {
                (0x38, 0xBD, 0xF8)
            } else {
                (0x94, 0xA3, 0xB8)
            },
        );
    }

    fn taskbar(&self, canvas: &mut GuiCanvas) {
        let y = self.screen_h.saturating_sub(TASKBAR_HEIGHT);
        canvas.fill_rect(0, y, self.screen_w, TASKBAR_HEIGHT, (0x0F, 0x17, 0x2A));
        self.menu.task_button(canvas, self.screen_h);
        let width = self.task_width();
        let mut button = 0;
        for (slot, window) in self.windows.iter().enumerate() {
            if let Some(window) = window {
                let x = TASK_START + button * width;
                let background = if self.focused == Some(slot) {
                    (0x25, 0x63, 0xEB)
                } else {
                    (0x33, 0x41, 0x55)
                };
                canvas.fill_rect(x, y + 4, width.saturating_sub(4), 24, background);
                let mut label = Label::new();
                let name = match window.kind {
                    Kind::Explorer => "My System",
                    Kind::Notepad => "Easy Note",
                    Kind::Log => "Logs",
                    Kind::Setup => "Setup",
                };
                let _ = write!(label, "#{} {}", window.id, name);
                let text = label.text();
                let end = text
                    .char_indices()
                    .nth(width.saturating_sub(16) / 8)
                    .map_or(text.len(), |(i, _)| i);
                canvas.draw_text(x + 5, y + 8, &text[..end], (255, 255, 255), background);
                if window.minimized {
                    canvas.fill_rect(
                        x + 5,
                        y + 25,
                        width.saturating_sub(14),
                        2,
                        (0x94, 0xA3, 0xB8),
                    );
                }
                button += 1;
            }
        }
        let mut label = Label::new();
        if self.notice.is_empty() {
            let _ = write!(label, "{}/8 cua so | Ctrl+N: mo them", self.count);
        } else {
            let _ = write!(label, "{}", self.notice);
        }
        let text = label.text();
        let end = text
            .char_indices()
            .nth((STATUS_WIDTH - 16) / 8)
            .map_or(text.len(), |(i, _)| i);
        canvas.draw_text(
            self.screen_w.saturating_sub(STATUS_WIDTH + TRAY_WIDTH - 6),
            y + 9,
            &text[..end],
            if self.notice.is_empty() {
                (0xCB, 0xD5, 0xE1)
            } else {
                (0xFB, 0xBF, 0x24)
            },
            (0x0F, 0x17, 0x2A),
        );
        self.render_clock_only(canvas);
        self.render_net_tray_only(canvas);
    }

    pub fn render_scene(
        &mut self,
        canvas: &mut GuiCanvas,
        fs: &mut Vfs,
    ) -> (usize, usize, usize, usize) {
        if self.repaint_all || self.focused.is_none() || self.menu.visible() || self.ctx_menu.visible() {
            draw_desktop(canvas, self.screen_w, self.screen_h, self.selected_icon);
            for &slot in &self.order[..self.count] {
                let window = self.windows[slot].as_mut().unwrap();
                if window.minimized {
                    continue;
                }
                Self::paint_window(canvas, window, fs);
                Self::decorate(canvas, window, self.focused == Some(slot));
            }
            self.taskbar(canvas);
            let unsaved = self
                .windows
                .iter()
                .flatten()
                .any(|w| w.app.notepad.as_ref().map_or(false, |n| n.is_modified));
            self.menu
                .render(canvas, self.screen_w, self.screen_h, unsaved);
            self.ctx_menu
                .render(canvas, self.screen_w, self.screen_h, fs);
            self.repaint_all = false;
            (0, 0, self.screen_w, self.screen_h)
        } else {
            let window = self.windows[self.focused.unwrap()].as_mut().unwrap();
            Self::paint_window(canvas, window, fs);
            Self::decorate(canvas, window, true);
            (
                window.app.win_x,
                window.app.win_y,
                window.app.win_w + 8,
                window.app.win_h + 8,
            )
        }
    }

    fn paint_window(canvas: &mut GuiCanvas, window: &mut Window, fs: &mut Vfs) {
        let app = &mut window.app;
        if window.restore_rect.is_none() {
            canvas.fill_rect(
                app.win_x + 6,
                app.win_y + 6,
                app.win_w,
                app.win_h,
                (0x0A, 0x10, 0x18),
            );
        }
        app.render_window(canvas, fs);
    }

    pub fn render_dialog_input_only(&self, canvas: &mut GuiCanvas) -> (usize, usize, usize, usize) {
        if let Some(slot) = self.focused {
            let window = self.windows[slot].as_ref().unwrap();
            window.app.render_dialog_input_only(canvas);
            Self::decorate(canvas, window, true);
            (
                window.app.win_x,
                window.app.win_y,
                window.app.win_w,
                window.app.win_h,
            )
        } else {
            (0, 0, 0, 0)
        }
    }
}
