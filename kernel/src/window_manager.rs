//! Multiple native GUI instances in one kernel GUI event loop. These windows
//! are not user processes or a replacement for the Ring 3 scheduler.
use crate::theme;
use crate::canvas::GuiCanvas;
use crate::log::LogLevel;
use crate::context_menu::{ContextAction, ContextTarget, CtxRedraw, DesktopContextMenu};
use crate::desktop_menu::{Command, DesktopMenu, MenuRedraw, STATUS_WIDTH, TASK_START};
use crate::dialog::{ActiveDialog, Dialog, DialogButtons, DialogIcon, DialogOwner, DialogQueue, DialogResult, MessageBoxParams};
use crate::explorer::{DesktopIcon, EasyExplorer, EasyNotepad, NetworkProbeApp};
use crate::timer;
use crate::vfs::{Vfs,NodeId};
use crate::power::Action;
use crate::ps2::{InputEvent, KeyEvent};
use crate::system_log::SystemLog;
use crate::installer_gui;
use crate::remote::desktop;
use crate::ui::app::AppContext;
use crate::ui::dialogs::{InputDialog, InputDialogResult, Toast, ProgressDialog};
use core::fmt::{self, Write};

pub const MAX_WINDOWS: usize = 64;
pub const MAX_DIALOG_QUEUE: usize = 4;
pub const CLOCK_WIDTH: usize = 100;
pub const NET_ICON_WIDTH: usize = 38;
const TRAY_WIDTH: usize = CLOCK_WIDTH + NET_ICON_WIDTH;

/// Hop thoai "Cai dat man hinh".
const DISPLAY_DIALOG_W: usize = 480;

/// Toa do/layout o trong hop thoai cai dat man hinh (tinh tu y cua khung dialog).
const DISPLAY_ROW_FIRST: usize = 96;
const DISPLAY_ROW_PITCH: usize = 29;
const DISPLAY_ROW_H: usize = 26;
const DISPLAY_HINT_GAP: usize = 16;
const DISPLAY_BTN_GAP: usize = 28;
const DISPLAY_BTN_H: usize = 32;
const DISPLAY_BOTTOM_PAD: usize = 16;

/// Runtime modes supported by the Bochs DISPI driver (bo sung do phan giai cao hon 1080p).
const DISPLAY_PRESETS: &[(usize, usize, &'static str)] = &[
    (640, 480, "640 x 480"),
    (800, 600, "800 x 600"),
    (1024, 768, "1024 x 768"),
    (1280, 720, "1280 x 720"),
    (1280, 1024, "1280 x 1024"),
    (1360, 768, "1360 x 768"),
    (1920, 1080, "1920 x 1080"),
    (2560, 1440, "2560 x 1440"),
    (2560, 1600, "2560 x 1600"),
    (3840, 2160, "3840 x 2160"),
];

/// Chieu cao dialog duoc tinh dong de chua toan bo danh sach preset, dong huong dan
/// va 2 nut Ap dung / Huy, con duoi 600 px de hien toan tren che do cuu ho (800x600).
const DISPLAY_ROWS_END: usize =
    DISPLAY_ROW_FIRST + (DISPLAY_PRESETS.len() - 1) * DISPLAY_ROW_PITCH + DISPLAY_ROW_H;
const DISPLAY_HINT_Y: usize = DISPLAY_ROWS_END + DISPLAY_HINT_GAP;
const DISPLAY_BTN_Y: usize = DISPLAY_HINT_Y + DISPLAY_BTN_GAP;
const DISPLAY_DIALOG_H: usize = DISPLAY_BTN_Y + DISPLAY_BTN_H + DISPLAY_BOTTOM_PAD;

/// Mot bai trong dialog duy nhat cua WindowManager: owner + tag + dialog.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    Explorer,
    Notepad,
    Log,
    Network,
    NetworkProber,
    Setup,
}
impl Kind {
    fn title(self) -> &'static str {
        match self {
            Self::Explorer => crate::i18n::tr("Máy tính"),
            Self::Notepad => crate::i18n::tr("Ghi chú"),
            Self::Log => crate::i18n::tr("Nhật ký hệ thống"),
            Self::Network => crate::i18n::tr("Mạng"),
            Self::NetworkProber => crate::i18n::tr("Thám sát Mạng"),
            Self::Setup => crate::i18n::tr("Cài đặt Easy OS"),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Explorer => "My System",
            Self::Notepad => "Easy Note",
            Self::Log => "System Log",
            Self::Network => "Network",
            Self::NetworkProber => "Network Prober",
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
    corners: [crate::theme::Rgb; crate::canvas::CORNER_PIXELS],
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
    /// Vừa bắt đầu kéo: cần chụp snapshot ở khung `render_scene` kế tiếp.
    drag_cache_pending: bool,
    /// Đã chụp xong nền + cửa sổ: đang ở chế độ blit nhanh.
    drag_cache_active: bool,
    /// Vị trí logic của cửa sổ ở khung kéo trước.
    drag_last_rect: Option<(usize, usize, usize, usize)>,
    caption_hover: Option<(usize, u8)>,
    selected_icon: DesktopIcon,
    next_id: u64,
    screen_w: usize,
    screen_h: usize,
    repaint_all: bool,
    notice: &'static str,
    menu: DesktopMenu,
    ctx_menu: DesktopContextMenu,
    /// Khung dirty rect cua menu chi can ve lai cac hang (khong full repaint).
    /// `None` khi can ve toan man hinh hoac khong co menu dirty.
    menu_dirty_rect: Option<(usize, usize, usize, usize)>,
    /// Khung dirty rect cua menu chuot phai chi can ve lai cac hang (khong full repaint).
    /// `None` khi can ve toan man hinh hoac khong co ctx_menu dirty.
    ctx_dirty_rect: Option<(usize, usize, usize, usize)>,
    /// Co bao menu con vua mo can ve lai trong render_scene (khong full repaint).
    menu_open_submenu_pending: bool,
    power_request: Option<Action>,
    clock: crate::rtc::DateTime,
    clock_marker: u8,
    last_tray: (bool, bool, crate::pcnet::ActivityLed),
    display_open: bool,
    display_rescue: bool,
    display_selected: usize,
    display_request: Option<(usize, usize)>,
    power_dialog_open: bool,
    power_dialog_selected: usize,
    dialogs: DialogQueue,
    toast: Toast,
    progress: Option<ProgressDialog>,
    input_dialog: Option<(DialogOwner, u32, InputDialog)>,
    input_result: Option<(DialogOwner, u32, InputDialogResult)>,
    input_result_text: [u8; 256],
    input_result_text_len: usize,
    pending_power: Option<Action>,
    /// Ngữ cảnh overlay cố định: reset trước mỗi handle_event thay vì khởi tạo
    /// ~2–5 KiB tạm thời trên stack syscall 16 KiB mỗi khung sự kiện.
    app_ctx: AppContext,
}

#[derive(Clone, Copy)]
enum DisplayClick {
    Close,
    Cancel,
    Apply,
    Select(usize),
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
            drag_cache_pending: false,
            drag_cache_active: false,
            drag_last_rect: None,
            caption_hover: None,
            selected_icon: DesktopIcon::None,
            next_id: 1,
            screen_w: 0,
            screen_h: 0,
            repaint_all: true,
            notice: "",
            menu: DesktopMenu::new(),
            ctx_menu: DesktopContextMenu::new(),
            menu_dirty_rect: None,
            ctx_dirty_rect: None,
            menu_open_submenu_pending: false,
            power_request: None,
            clock: crate::rtc::DateTime::empty(),
            clock_marker: 255,
            last_tray: (false, false, crate::pcnet::ActivityLed::Idle),
            display_open: false,
            display_rescue: false,
            display_selected: 0,
            display_request: None,
            power_dialog_open: false,
            power_dialog_selected: 1,
            dialogs: DialogQueue::new(),
            toast: Toast::new(),
            progress: None,
            input_dialog: None,
            input_result: None,
            input_result_text: [0; 256],
            input_result_text_len: 0,
            pending_power: None,
            app_ctx: AppContext::new(),
        }
    }

    fn union_rect(
        dirty: &mut Option<(usize, usize, usize, usize)>,
        rect: (usize, usize, usize, usize),
    ) {
        *dirty = Some(match dirty.take() {
            Some((x, y, w, h)) => {
                let left = x.min(rect.0);
                let top = y.min(rect.1);
                let right = x.saturating_add(w).max(rect.0.saturating_add(rect.2));
                let bottom = y.saturating_add(h).max(rect.1.saturating_add(rect.3));
                (left, top, right.saturating_sub(left), bottom.saturating_sub(top))
            }
            None => rect,
        });
    }

    pub fn init(&mut self, width: usize, height: usize, _fs: &mut Vfs) {
        crate::log_info!("[LANG] initial code={}", if crate::i18n::language() == crate::i18n::Language::English { "en" } else { "vi" });
        self.screen_w = width;
        self.screen_h = height;
        self.clock = crate::rtc::now();
        self.last_tray = crate::network::tray_status();
        // Đăng ký ngữ cảnh GUI để bie_abi có thể hiện thông báo Adaptive Fallback
        // (toast không chặn) khi ứng dụng .BIE gọi ABI chưa được học.
        crate::bie_abi::register_gui_ctx(&mut self.app_ctx as *mut AppContext);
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
        if kind == Kind::Network {
            if let Some(existing) = self
                .windows
                .iter()
                .position(|w| w.as_ref().map_or(false, |w| w.kind == Kind::Network))
            {
                self.focus(existing);
                return;
            }
        }
        let Some(slot) = self.windows.iter().position(Option::is_none) else {
            if let Some(source) = source {
                self.windows[source].as_mut().unwrap().app.notepad = None;
            }
            self.notice = "Tối đa 64 cửa sổ. Hãy đóng bớt.";
            self.repaint_all = true;
            crate::log_warn!("WM: đạt giới hạn cửa sổ (64)");
            return;
        };
        let id = self.next_id;
        let mut app = EasyExplorer::new(self.screen_w, self.screen_h);
        match kind {
            Kind::Explorer => {
                // Mở cửa sổ trước, quét ổ nền sau: danh sách hiện lớp phủ
                // "Đang quét ổ k/x... Vui lòng đợi!" thay vì đứng hình.
                app.begin_drive_scan();
            }
            Kind::Log => app.system_log = Some(SystemLog::new()),
            Kind::NetworkProber => app.network_probe = Some(NetworkProbeApp::new()),
            Kind::Setup => {
                installer_gui::open_singleton();
                app.is_setup = true;
            }
            Kind::Network => {
                let mut dlg = crate::network_settings::NetworkSettings::new(false);
                if crate::network::diagnostics().wifi_stage
                    == Some(crate::net::wifi::iwlwifi::IwlBringupStage::AwaitingFirmware)
                {
                    let msg = match crate::network::try_load_wifi_firmware(fs) {
                        Ok(_fw) => "Đã nạp firmware Wi-Fi thành công (ALIVE).",
                        Err(err) => err,
                    };
                    dlg.set_notice(msg);
                }
                let net_w = 600usize;
                let net_h = 472 + theme::TITLE_BAR_H;
                let nx = self.screen_w.saturating_sub(net_w) / 2;
                let ny = self.screen_h.saturating_sub(theme::TASKBAR_H + net_h) / 2;
                app.set_rect(nx, ny, net_w, net_h);
                crate::log_info!(
                    "[WM-NET-OPEN] x={} y={} w={} h={} sw={} sh={}",
                    app.win_x,
                    app.win_y,
                    app.win_w,
                    app.win_h,
                    self.screen_w,
                    self.screen_h
                );
                crate::log_info!(
                    "[WM-NET-SIZE] ee={} ns={} stack_ok={} gen={}",
                    core::mem::size_of::<EasyExplorer>(),
                    core::mem::size_of::<crate::network_settings::NetworkSettings>(),
                    crate::syscall::gui_stack_intact(),
                    crate::network::generation()
                );
                app.network_settings = Some(dlg);
            }
            Kind::Notepad => {
                app.notepad = if let Some(source) = source {
                    self.windows[source].as_mut().unwrap().app.notepad.take()
                } else {
                    let mut name = Label::new();
                    let _ = write!(name, "note{}.txt", id);
                    let Some(file) = fs.create_file(NodeId::ROOT, name.text(), b"") else {
                        self.notice = "Không đủ chỗ tạo tệp mới.";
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
            (app.win_y + cascade).min(self.screen_h.saturating_sub(theme::TASKBAR_H + app.win_h + 8));
        app.set_position(x, y);
        self.windows[slot] = Some(Window {
            id,
            kind,
            app,
            minimized: false,
            restore_rect: None,
            corners: [(0, 0, 0); crate::canvas::CORNER_PIXELS],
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
            self.notice = "Đang ghi ổ đĩa, vui lòng chờ...";
            self.repaint_all = true;
            return;
        }
        let id = self.windows[slot].as_ref().unwrap().id;
        let kind = self.windows[slot].as_ref().unwrap().kind;
        self.windows[slot] = None;
        let position = self.order[..self.count]
            .iter()
            .position(|&value| value == slot)
            .unwrap();
        self.order.copy_within(position + 1..self.count, position);
        self.count -= 1;
        self.focused = self.top_visible();
        self.dragging = None;
        self.drag_cache_pending = false;
        self.drag_cache_active = false;
        self.drag_last_rect = None;
        self.selected_icon = DesktopIcon::None;
        self.repaint_all = true;
        self.notice = "";
        // Huy tat ca dialog cua cua so dang dong de khong con dialog mo cot.
        if self.dialogs.cancel_owner(match kind {
            Kind::Explorer => DialogOwner::Explorer,
            Kind::Log => DialogOwner::SystemLog,
            Kind::Notepad | Kind::Network | Kind::NetworkProber | Kind::Setup => DialogOwner::System,
        }) {
            self.repaint_all = true;
        }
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
        self.drag_cache_pending = false;
        self.drag_cache_active = false;
        self.drag_last_rect = None;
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
                self.screen_h.saturating_sub(theme::TASKBAR_H),
            );
            true
        };
        self.dragging = None;
        self.drag_cache_pending = false;
        self.drag_cache_active = false;
        self.drag_last_rect = None;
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
            DesktopIcon::RemoteSupport => {
                // Chỉ khởi tạo phiên khi chưa có, hoặc phiên đã Disabled /
                // Disconnected (không tạo lại ID/mật khẩu khi cửa sổ đang
                // thu nhỏ hoặc đang mở).
                let need_init = !desktop::is_initialized()
                    || matches!(
                        desktop::state(),
                        desktop::SessionState::Disabled
                            | desktop::SessionState::Disconnected
                    );
                if need_init {
                    desktop::init();
                }
                desktop::show();
                self.selected_icon = DesktopIcon::None;
                self.repaint_all = true;
            }
            DesktopIcon::None => {}
        }
    }

    /// Chuyển chọn icon Desktop bằng phím mũi tên (khi không có cửa sổ focus).
    /// Lưới dọc 1 cột: Máy tính -> Cài đặt (nếu boot từ ISO) -> Hỗ trợ từ xa, rồi vòng lại.
    fn cycle_desktop_icon(&mut self) {
        self.selected_icon = match self.selected_icon {
            DesktopIcon::None => DesktopIcon::MySystem,
            DesktopIcon::MySystem if installer_gui::is_setup_available() => DesktopIcon::InstallSetup,
            DesktopIcon::InstallSetup => DesktopIcon::RemoteSupport,
            DesktopIcon::RemoteSupport => DesktopIcon::MySystem,
            _ => DesktopIcon::MySystem,
        };
        self.repaint_all = true;
    }

    /// Chi so preset khop voi do phan giai man hinh hien tai (hoac 0 neu khong co trong danh sach).
    fn current_resolution_index(&self) -> usize {
        DISPLAY_PRESETS
            .iter()
            .position(|(w, h, _)| *w == self.screen_w && *h == self.screen_h)
            .unwrap_or(0)
    }

    fn open_display_settings(&mut self, rescue: bool) {
        self.display_open = true;
        self.display_rescue = rescue;
        self.display_selected = self.current_resolution_index();
        self.repaint_all = true;
        self.notice = "";
        crate::serial_println!(
            "[DISPLAY] mở cài đặt màn hình (hiện tại {} x {})",
            self.screen_w,
            self.screen_h
        );
    }

    fn close_display_settings(&mut self) {
        self.display_open = false;
        self.display_rescue = false;
        self.repaint_all = true;
        crate::serial_println!("[DISPLAY] đóng cài đặt màn hình");
    }

    /// Queue the hardware mode change for the GUI loop, which owns the canvas and mouse.
    fn apply_display_resolution(&mut self, full: &mut bool, index: usize) {
        self.display_request = DISPLAY_PRESETS.get(index).map(|&(w, h, _)| (w, h));
        *full = true;
    }

    pub fn take_display_request(&mut self) -> Option<(usize, usize)> {
        self.display_request.take()
    }

    pub fn finish_display_change(
        &mut self,
        result: Result<(), &'static str>,
        w: usize,
        h: usize,
        persisted: bool,
    ) {
        self.repaint_all = true;
        if let Err(error) = result {
            self.notice = error;
            self.display_open = false;
            self.display_rescue = false;
            crate::log_warn!("[DISPLAY] rejected {} x {}: {}", w, h, error);
            return;
        }
        self.screen_w = w;
        self.screen_h = h;
        self.dragging = None;
        self.drag_cache_pending = false;
        self.drag_cache_active = false;
        self.drag_last_rect = None;
        for window in self.windows.iter_mut().flatten() {
            let app = &mut window.app;
            app.address.close();
            if window.restore_rect.is_some() {
                window.restore_rect = window.restore_rect.map(|(x,y,rw,rh)| {
                    let rw = rw.min(w);
                    let rh = rh.min(h.saturating_sub(theme::TASKBAR_H));
                    (x.min(w-rw), y.min(h-theme::TASKBAR_H-rh), rw, rh)
                });
                app.set_rect(0, 0, w, h.saturating_sub(theme::TASKBAR_H));
            } else {
                let width = app.win_w.min(w);
                let height = app.win_h.min(h.saturating_sub(theme::TASKBAR_H));
                app.set_rect(app.win_x.min(w-width), app.win_y.min(h-theme::TASKBAR_H-height), width, height);
            }
        }
        self.display_open = false;
        self.display_rescue = false;
        self.notice = if persisted {
            "Đã đổi và lưu độ phân giải màn hình."
        } else {
            "Đã đổi độ phân giải màn hình."
        };
        crate::log_info!("[DISPLAY] applied {} x {} persisted={}", w, h, persisted);
    }

    fn display_dialog_rect(screen_w: usize, screen_h: usize, rescue: bool) -> (usize, usize) {
        let bw = if rescue { screen_w.min(800) } else { screen_w };
        let bh = if rescue { screen_h.min(600) } else { screen_h };
        (
            bw.saturating_sub(DISPLAY_DIALOG_W) / 2,
            bh.saturating_sub(DISPLAY_DIALOG_H) / 2,
        )
    }

    /// Chi so preset o dong (mx, my) nhan vao, neu co.
    fn display_hit_row(
        mx: usize,
        my: usize,
        screen_w: usize,
        screen_h: usize,
        rescue: bool,
    ) -> Option<usize> {
        let (x, y) = Self::display_dialog_rect(screen_w, screen_h, rescue);
        for i in 0..DISPLAY_PRESETS.len() {
            let ry = y + DISPLAY_ROW_FIRST + i * DISPLAY_ROW_PITCH;
            if (x + 18..x + 18 + 444).contains(&mx) && (ry..ry + DISPLAY_ROW_H).contains(&my) {
                return Some(i);
            }
        }
        None
    }

    /// Xac hanh hanh duoc khi click vao hop thoai cai dat man hinh.
    fn display_click_action(
        mx: usize,
        my: usize,
        screen_w: usize,
        screen_h: usize,
        rescue: bool,
    ) -> Option<DisplayClick> {
        let (x, y) = Self::display_dialog_rect(screen_w, screen_h, rescue);
        // Nut dong (X) o goc tren phai.
        if (x + DISPLAY_DIALOG_W - 30..x + DISPLAY_DIALOG_W - 6).contains(&mx)
            && (y + 5..y + 29).contains(&my)
        {
            return Some(DisplayClick::Close);
        }
        if let Some(i) = Self::display_hit_row(mx, my, screen_w, screen_h, rescue) {
            return Some(DisplayClick::Select(i));
        }
        // Nut Ap dung / Huy o duoi cung.
        if (y + DISPLAY_BTN_Y..y + DISPLAY_BTN_Y + DISPLAY_BTN_H).contains(&my) {
            if (x + 18..x + 218).contains(&mx) {
                return Some(DisplayClick::Apply);
            }
            if (x + 242..x + 442).contains(&mx) {
                return Some(DisplayClick::Cancel);
            }
        }
        None
    }

    /// Dieu khien hop thoai "Cai dat man hinh" (modal: an toan bo su kien cua cac cua so khac).
    fn handle_display_event(
        &mut self,
        event: InputEvent,
        _fs: &mut Vfs,
        full: &mut bool,
        _input: &mut bool,
        cursor: &mut bool,
    ) {
        match event {
            InputEvent::Key(KeyEvent::Esc) => {
                self.close_display_settings();
                *full = true;
            }
            InputEvent::Key(KeyEvent::Up) => {
                if self.display_selected > 0 {
                    self.display_selected -= 1;
                }
                self.repaint_all = true;
                *full = true;
            }
            InputEvent::Key(KeyEvent::Down) => {
                self.display_selected = (self.display_selected + 1).min(DISPLAY_PRESETS.len() - 1);
                self.repaint_all = true;
                *full = true;
            }
            InputEvent::Key(KeyEvent::Enter) => {
                self.apply_display_resolution(full, self.display_selected);
            }
            InputEvent::Key(_) => {}
            InputEvent::MouseMove(_, _) => {
                *cursor = true;

            }
            InputEvent::MouseLeftClick(mx, my) => {
                if let Some(action) = Self::display_click_action(
                    mx,
                    my,
                    self.screen_w,
                    self.screen_h,
                    self.display_rescue,
                ) {
                    match action {
                        DisplayClick::Close | DisplayClick::Cancel => self.close_display_settings(),
                        DisplayClick::Apply => self.apply_display_resolution(full, self.display_selected),
                        DisplayClick::Select(i) => {
                            self.display_selected = i;
                            self.repaint_all = true;
                        }
                    }
                    *full = true;
                }
            }
            InputEvent::MouseRightClick(_, _) => {
                self.close_display_settings();
                *full = true;
            }
            _ => {}
        }
    }

    /// Ve hop thoai "Cai dat man hinh" len tren toan bo scene (overlay modal).
    fn render_display_dialog(
        canvas: &mut GuiCanvas,
        screen_w: usize,
        screen_h: usize,
        selected: usize,
        rescue: bool,
    ) {
        let (x, y) = Self::display_dialog_rect(screen_w, screen_h, rescue);
        let panel = crate::theme::FLYOUT_BG;
        let accent = crate::theme::ACCENT_LIGHT;
        let white = crate::theme::NEUTRAL_100;
        let muted = crate::theme::NEUTRAL_400;

        canvas.draw_dialog_card(
            x,
            y,
            DISPLAY_DIALOG_W,
            DISPLAY_DIALOG_H,
            crate::theme::FLYOUT_DEEP,
            white,
            panel,
            crate::theme::NEUTRAL_600,
            crate::i18n::tr("Cài đặt màn hình"),
            true,
        );

        let mut line = Label::new();
        let _ = crate::tr_write!(line, "Độ phân giải hiện tại: {} x {}", screen_w, screen_h);
        canvas.draw_text(x + 18, y + 46, line.text(), white, panel);

        canvas.draw_text(x + 18, y + 72, crate::i18n::tr("Chọn độ phân giải:"), muted, panel);

        for (i, (w, h, label)) in DISPLAY_PRESETS.iter().enumerate() {
            let ry = y + DISPLAY_ROW_FIRST + i * DISPLAY_ROW_PITCH;
            let is_current = *w == screen_w && *h == screen_h;
            let is_sel = selected == i;
            let bg = if is_sel { crate::theme::FLYOUT_HOVER } else { panel };
            line.len = 0;
            let _ = write!(line, "{} {}", label, if is_current { crate::i18n::tr("(Hiện tại)") } else { "" });
            canvas.fill_round_rect(x + 18, ry, 444, 26, crate::theme::RADIUS_CONTROL, bg);
            if is_sel {
                canvas.fill_round_rect(x + 22, ry + 5, 3, 16, 1, accent);
            }
            canvas.draw_text(x + 36, ry + 5, line.text(), white, bg);
        }

        let apply_label = crate::i18n::tr("Áp dụng [Enter]");
        let cancel_label = crate::i18n::tr("Hủy");
        canvas.fill_round_rect(x + 18, y + DISPLAY_BTN_Y, 204, DISPLAY_BTN_H, crate::theme::RADIUS_CONTROL, crate::theme::ACCENT);
        canvas.draw_text(
            x + 18 + 204usize.saturating_sub(GuiCanvas::text_width(apply_label)) / 2,
            y + DISPLAY_BTN_Y + 8,
            apply_label,
            white,
            crate::theme::ACCENT,
        );
        canvas.fill_round_rect(
            x + 242,
            y + DISPLAY_BTN_Y,
            220,
            DISPLAY_BTN_H,
            crate::theme::RADIUS_CONTROL,
            crate::theme::FLYOUT_HOVER,
        );
        canvas.stroke_round_rect(
            x + 242,
            y + DISPLAY_BTN_Y,
            220,
            DISPLAY_BTN_H,
            crate::theme::RADIUS_CONTROL,
            crate::theme::NEUTRAL_600,
        );
        canvas.draw_text(
            x + 242 + 220usize.saturating_sub(GuiCanvas::text_width(cancel_label)) / 2,
            y + DISPLAY_BTN_Y + 8,
            cancel_label,
            white,
            crate::theme::FLYOUT_HOVER,
        );

        canvas.draw_text(
            x + 18,
            y + DISPLAY_HINT_Y,
            crate::i18n::tr("Lên/Xuống: chọn   Enter: Áp dụng & Lưu   Esc: Hủy"),
            muted,
            panel,
        );
    }

    fn power_dialog_rect(screen_w: usize, screen_h: usize) -> (usize, usize, usize, usize) {
        let dw = 464usize.min(screen_w.saturating_sub(16));
        let dh = 236usize.min(screen_h.saturating_sub(16));
        (
            screen_w.saturating_sub(dw) / 2,
            screen_h.saturating_sub(dh) / 2,
            dw,
            dh,
        )
    }

    fn handle_power_dialog_event(&mut self, event: InputEvent, full: &mut bool, cursor: &mut bool) {
        let (dx, dy, dw, _dh) = Self::power_dialog_rect(self.screen_w, self.screen_h);
        match event {
            InputEvent::MouseMove(_, _) => {
                *cursor = true;
            }
            InputEvent::Key(KeyEvent::Esc | KeyEvent::AltF4) => {
                self.power_dialog_open = false;
                self.repaint_all = true;
                *full = true;
            }
            InputEvent::Key(KeyEvent::Up | KeyEvent::Down | KeyEvent::Left | KeyEvent::Right) => {
                self.power_dialog_selected = 1 - self.power_dialog_selected;
                self.repaint_all = true;
                *full = true;
            }
            InputEvent::Key(KeyEvent::Enter) => {
                let action = if self.power_dialog_selected == 0 {
                    Action::Restart
                } else {
                    Action::Shutdown
                };
                self.power_dialog_open = false;
                self.power_request = Some(action);
                self.repaint_all = true;
                *full = true;
            }
            InputEvent::MouseLeftClick(mx, my) => {
                if (dx + dw - 30..dx + dw - 6).contains(&mx) && (dy + 5..dy + 29).contains(&my) {
                    self.power_dialog_open = false;
                    self.repaint_all = true;
                    *full = true;
                    return;
                }
                for row in 0..2usize {
                    let ry = dy + 72 + row * 40;
                    if (dx + 20..dx + dw - 20).contains(&mx) && (ry..ry + 34).contains(&my) {
                        if self.power_dialog_selected == row {
                            self.power_dialog_open = false;
                            self.power_request = Some(if row == 0 {
                                Action::Restart
                            } else {
                                Action::Shutdown
                            });
                        } else {
                            self.power_dialog_selected = row;
                        }
                        self.repaint_all = true;
                        *full = true;
                        return;
                    }
                }
                if (dy + 188..dy + 222).contains(&my) {
                    if (dx + 20..dx + 220).contains(&mx) {
                        let action = if self.power_dialog_selected == 0 {
                            Action::Restart
                        } else {
                            Action::Shutdown
                        };
                        self.power_dialog_open = false;
                        self.power_request = Some(action);
                        self.repaint_all = true;
                        *full = true;
                    } else if (dx + 244..dx + dw - 20).contains(&mx) {
                        self.power_dialog_open = false;
                        self.repaint_all = true;
                        *full = true;
                    }
                }
            }
            _ => {}
        }
    }

    fn render_power_dialog(
        canvas: &mut GuiCanvas,
        screen_w: usize,
        screen_h: usize,
        selected: usize,
    ) {
        let (x, y, w, h) = Self::power_dialog_rect(screen_w, screen_h);
        let panel = crate::theme::FLYOUT_BG;
        let accent = crate::theme::ACCENT_LIGHT;
        let white = crate::theme::NEUTRAL_100;
        let muted = crate::theme::NEUTRAL_400;

        canvas.draw_dialog_card(
            x,
            y,
            w,
            h,
            crate::theme::FLYOUT_DEEP,
            white,
            panel,
            crate::theme::NEUTRAL_600,
            crate::i18n::tr("Tắt máy / Khởi động lại Easy OS (Alt + F4)"),
            true,
        );

        canvas.draw_text(
            x + 20,
            y + 46,
            crate::i18n::tr("Bạn muốn thực hiện thao tác nào?"),
            muted,
            panel,
        );

        let options = [
            (crate::i18n::tr("Khởi động lại máy tính"), crate::theme::ACCENT_MID),
            (crate::i18n::tr("Tắt máy tính"), crate::theme::CRITICAL),
        ];
        for (i, (label, badge_color)) in options.iter().enumerate() {
            let ry = y + 72 + i * 40;
            let is_sel = selected == i;
            let row_bg = if is_sel {
                crate::theme::FLYOUT_HOVER
            } else {
                crate::theme::FLYOUT_DEEP
            };
            let border = if is_sel { accent } else { crate::theme::NEUTRAL_700 };
            canvas.fill_round_rect(x + 20, ry, w - 40, 34, crate::theme::RADIUS_CONTROL, row_bg);
            canvas.stroke_round_rect(x + 20, ry, w - 40, 34, crate::theme::RADIUS_CONTROL, border);
            if is_sel {
                canvas.fill_round_rect(x + 24, ry + 8, 3, 18, 1, *badge_color);
            }
            canvas.fill_round_rect(x + 34, ry + 11, 12, 12, 3, *badge_color);
            canvas.draw_text(x + 56, ry + 9, crate::i18n::tr(label), white, row_bg);
        }

        canvas.draw_text(
            x + 20,
            y + 160,
            crate::i18n::tr("Lên/Xuống: chọn   |   Enter: Thực hiện   |   Esc: Hủy"),
            muted,
            panel,
        );

        let exec_lbl = crate::i18n::tr("Thực hiện [Enter]");
        let cancel_lbl = crate::i18n::tr("Hủy");
        canvas.fill_round_rect(x + 20, y + 188, 200, 32, crate::theme::RADIUS_CONTROL, crate::theme::ACCENT);
        canvas.draw_text(
            x + 20 + 200usize.saturating_sub(GuiCanvas::text_width(exec_lbl)) / 2,
            y + 196,
            exec_lbl,
            white,
            crate::theme::ACCENT,
        );
        let cw = w.saturating_sub(264);
        canvas.fill_round_rect(x + 244, y + 188, cw, 32, crate::theme::RADIUS_CONTROL, crate::theme::FLYOUT_HOVER);
        canvas.stroke_round_rect(x + 244, y + 188, cw, 32, crate::theme::RADIUS_CONTROL, crate::theme::NEUTRAL_600);
        canvas.draw_text(
            x + 244 + cw.saturating_sub(GuiCanvas::text_width(cancel_lbl)) / 2,
            y + 196,
            cancel_lbl,
            white,
            crate::theme::FLYOUT_HOVER,
        );
    }

    /// Số ô trên taskbar: các cửa sổ đang mở cộng (nếu có) ô "Hỗ trợ từ xa".
    fn taskbar_slot_count(&self) -> usize {
        self.windows.iter().flatten().count()
            + if desktop::is_visible() {
                1
            } else {
                0
            }
    }

    fn task_width(&self) -> usize {
        (self.screen_w.saturating_sub(TASK_START + STATUS_WIDTH + TRAY_WIDTH + 6)
            / self.taskbar_slot_count().max(1))
            .clamp(1, 144)
    }

    fn icon_at(mx: usize, my: usize) -> DesktopIcon {
        if (20..=116).contains(&mx) {
            match my {
                20..=104 => DesktopIcon::MySystem,
                y if installer_gui::is_setup_available() && (116..=200).contains(&y) => DesktopIcon::InstallSetup,
                y if installer_gui::is_setup_available() && (212..=296).contains(&y) => DesktopIcon::RemoteSupport,
                y if !installer_gui::is_setup_available() && (116..=200).contains(&y) => DesktopIcon::RemoteSupport,
                _ => DesktopIcon::None,
            }
        } else {
            DesktopIcon::None
        }
    }

    fn caption_control_at(&self, slot: usize, mx: usize, my: usize) -> Option<u8> {
        let window = self.windows[slot].as_ref()?;
        let app = &window.app;
        if !(app.win_y + 2..app.win_y + 30).contains(&my) || app.win_w < 90 {
            return None;
        }
        let right = app.win_x + app.win_w;
        if (right - 30..right - 2).contains(&mx) {
            Some(2)
        } else if (right - 58..right - 30).contains(&mx) {
            Some(1)
        } else if (right - 86..right - 58).contains(&mx) {
            Some(0)
        } else {
            None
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
        let net_open = self
            .windows
            .iter()
            .any(|w| w.as_ref().is_some_and(|w| w.kind == Kind::Network));
        if matches!(event, InputEvent::Key(KeyEvent::SystemMenuRescue)) {
            self.display_open = false;
            self.display_rescue = false;
            self.power_dialog_open = false;
            self.dialogs = DialogQueue::new();
            self.pending_power = None;
            self.ctx_menu.close();
            self.dragging = None;
            self.drag_cache_pending = false;
            self.drag_cache_active = false;
            self.drag_last_rect = None;
            if let Some(slot) = self.focused {
                if let Some(win) = self.windows[slot].as_mut() {
                    win.app.address.close();
                }
            }
            self.menu.toggle_rescue();
            self.repaint_all = true;
            *full = true;
            return;
        }
        // Hop thoai dung chung la modal: PHAI kiem tra TRUOC xu ly cua so/menu
        // de chan toan bo su kien chuot/ban phim khi hop thoai dang mo.
        let (sw, sh) = (self.screen_w, self.screen_h);
        if let Some(active) = self.dialogs.current_mut() {
            let (redraw, done) = active.dialog.handle(event, sw, sh);
            if matches!(event, InputEvent::MouseMove(_, _)) {
                *cursor = true;
            }
            if redraw {
                self.repaint_all = true;
                *full = true;
            }
            if let Some(result) = done {
                let entry = self.dialogs.pop_front();
                if let Some(entry) = entry {
                    let (owner, tag) = (entry.owner, entry.tag);
                    self.dispatch_dialog_result(owner, tag, result);
                }
                let action = self.pending_power.take();
                self.repaint_all = true;
                *full = true;
                if matches!(result, DialogResult::Yes) {
                    if let Some(action) = action {
                        self.power_request = Some(action);
                    }
                }
            }
            if net_open {
                if let InputEvent::MouseLeftClick(mx, my) = &event {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=dialogs mv={}",
                        mx,
                        my,
                        self.menu.visible()
                    );
                }
            }
            return;
        }
        if self.display_open {
            if net_open {
                if let InputEvent::MouseLeftClick(mx, my) = &event {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=display mv={}",
                        mx,
                        my,
                        self.menu.visible()
                    );
                }
            }
            self.handle_display_event(event, fs, full, input, cursor);
            return;
        }
        if self.power_dialog_open {
            if net_open {
                if let InputEvent::MouseLeftClick(mx, my) = &event {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=power mv={}",
                        mx,
                        my,
                        self.menu.visible()
                    );
                }
            }
            self.handle_power_dialog_event(event, full, cursor);
            return;
        }
        // Thanh tiến trình là modal: chặn sự kiện của cửa sổ / menu khác.
        if let Some(mut progress) = self.progress.take() {
            let redraw = progress.handle(event, self.screen_w, self.screen_h);
            if redraw {
                self.repaint_all = true;
                *full = true;
            }
            if progress.open {
                self.progress = Some(progress);
            } else {
                self.progress = None;
            }
            if net_open {
                if let InputEvent::MouseLeftClick(mx, my) = &event {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=progress mv={}",
                        mx,
                        my,
                        self.menu.visible()
                    );
                }
            }
            return;
        }
        // Hộp thoại nhập 1 dòng là modal: chặn sự kiện khác khi đang mở.
        if let Some((owner, tag, mut dlg)) = self.input_dialog.take() {
            let redraw = dlg.handle(event, self.screen_w, self.screen_h);
            if redraw {
                self.repaint_all = true;
                *full = true;
            }
            if !dlg.open {
                let result = if dlg.confirmed {
                    InputDialogResult::Ok
                } else {
                    InputDialogResult::Cancel
                };
                let len = dlg.copy_text(&mut self.input_result_text);
                // Sao chep sang buffer stack de text khong vay mượn self
                // khi goi dispatch_input_result(&mut self, ...).
                let mut text_buf = [0u8; 256];
                let n = len.min(text_buf.len());
                text_buf[..n].copy_from_slice(&self.input_result_text[..n]);
                self.input_result = Some((owner, tag, result));
                self.input_result_text_len = len;
                let text = core::str::from_utf8(&text_buf[..n]).unwrap_or("");
                self.dispatch_input_result(owner, tag, result, text, fs);
            } else {
                self.input_dialog = Some((owner, tag, dlg));
            }
            if net_open {
                if let InputEvent::MouseLeftClick(mx, my) = &event {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=input mv={}",
                        mx,
                        my,
                        self.menu.visible()
                    );
                }
            }
            return;
        }
        for window in self.windows.iter().flatten() {
            if window.kind==Kind::Explorer && window.app.view_type==crate::explorer::ExplorerView::Files {fs.pin_node(window.app.current_dir);}
            if let Some(note)=&window.app.notepad {fs.pin_node(note.file_idx);}
        }
        if let Some(slot)=self.focused {
            let leave=matches!(event,InputEvent::Key(KeyEvent::AltTab|KeyEvent::AltF4|KeyEvent::SystemMenu|KeyEvent::SystemMenuRescue))
                || matches!(event,InputEvent::MouseLeftClick(mx,my)|InputEvent::MouseRightClick(mx,my) if self.hit_window(mx,my)!=Some(slot));
            let window=self.windows[slot].as_mut().unwrap();
            if leave {window.app.address.close();}
            if !self.menu.visible() && (window.app.modal() || (window.app.address.editing && matches!(event,InputEvent::Key(key) if !matches!(key,KeyEvent::AltTab|KeyEvent::AltF4|KeyEvent::SystemMenu|KeyEvent::SystemMenuRescue)))) {
                self.app_ctx.clear();
                window.app.handle_event(event, fs, &mut self.app_ctx, full, input, cursor);
                Self::apply_app_requests(self, full);
                *full = true;
                if net_open {
                    if let InputEvent::MouseLeftClick(mx, my) = &event {
                        crate::log_info!(
                            "[WM-GATE] x={} y={} g=app_modal mv={}",
                            mx,
                            my,
                            self.menu.visible()
                        );
                    }
                }
                return;
            }
        }
        let (ctx_consumed, ctx_redraw, ctx_action) =
            self.ctx_menu.handle(event, self.screen_w, self.screen_h);
        if ctx_consumed && matches!(event, InputEvent::MouseMove(_, _)) {
            *cursor = true;
        }
        match ctx_redraw {
            CtxRedraw::Full => {
                self.repaint_all = true;
                self.ctx_dirty_rect = None;
                *full = true;
            }
            CtxRedraw::RowsOnly(rx, ry, rw, rh) => {
                // Chi thay doi hang highlight cua menu chuot phai -> dirty rect nho,
                // khong ep full repaint toan man hinh.
                Self::union_rect(&mut self.ctx_dirty_rect, (rx, ry, rw, rh));
                *full = true;
            }
            CtxRedraw::None => {}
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
                    self.app_ctx.clear();
                    app.begin_rename_computer_pub(&mut self.app_ctx);
                    self.repaint_all = true;
                    *full = true;
                    Self::apply_app_requests(self, full);
                    return;
                }
                ContextAction::DisplaySettings => self.open_display_settings(false),
            }
            self.repaint_all = true;
            *full = true;
            return;
        }
        if ctx_consumed {
            if net_open {
                if let InputEvent::MouseLeftClick(mx, my) = &event {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=ctx_menu mv={}",
                        mx,
                        my,
                        self.menu.visible()
                    );
                }
            }
            return;
        }

        let was_rescue = self.menu.is_rescue();
        let (consumed, menu_redraw, command) = self.menu.handle(event, self.screen_w, self.screen_h);
        if consumed {
            self.ctx_menu.close();
            self.dragging = None;
            self.drag_cache_pending = false;
            self.drag_cache_active = false;
            self.drag_last_rect = None;
            if matches!(event, InputEvent::MouseMove(_, _)) {
                *cursor = true;
            }
            // Lệnh từ menu (mở cửa sổ, tắt máy, đổi ngôn ngữ…) luôn full repaint.
            let need_full = command.is_some();
            match menu_redraw {
                MenuRedraw::Full | MenuRedraw::RowsOnly(_, _, _, _) if need_full => {
                    self.repaint_all = true;
                    self.menu_dirty_rect = None;
                    *full = true;
                }
                MenuRedraw::Full => {
                    // Mở/đóng menu, dialog, chuyển submenu → full repaint.
                    self.repaint_all = true;
                    self.menu_dirty_rect = None;
                    *full = true;
                }
                MenuRedraw::RowsOnly(rx, ry, rw, rh) => {
                    // Gộp vùng bẩn mới vào vùng bẩn đang chờ để không sot hàng
                    // khi USB HID đọc nhiều gói trước render.
                    Self::union_rect(&mut self.menu_dirty_rect, (rx, ry, rw, rh));
                    *full = true;
                }
                MenuRedraw::SubmenuOpen(rx, ry, rw, rh) => {
                    // Mo menu con moi: chi ve lai khung menu con va hang chinh vua doi,
                    // khong ep full repaint toan man hinh.
                    if !self.repaint_all {
                        Self::union_rect(&mut self.menu_dirty_rect, (rx, ry, rw, rh));
                        self.menu_open_submenu_pending = true;
                    }
                    *full = true;
                }
                MenuRedraw::None => {
                    // Chỉ consume sự kiện (vd: hover không đổi hàng) → không vẽ lại.
                }
            }
            match command {
                Some(Command::Computer) => self.open(Kind::Explorer, None, fs),
                Some(Command::NetworkSettings) => {
                    // Cửa sổ "Mạng" là singleton (giống Kind::Setup): nếu đã có
                    // cửa sổ thì focus lại, không tạo cửa sổ mới.
                    let existing = self
                        .windows
                        .iter()
                        .position(|w| w.as_ref().map_or(false, |w| w.kind == Kind::Network));
                    match existing {
                        Some(slot) => self.focus(slot),
                        None => self.open(Kind::Network, None, fs),
                    }
                },
                Some(Command::Notepad) => self.open(Kind::Notepad, None, fs),
                Some(Command::Logs) => self.open(Kind::Log, None, fs),
                Some(Command::NetworkProber) => {
                    let existing = self
                        .windows
                        .iter()
                        .position(|w| w.as_ref().map_or(false, |w| w.kind == Kind::NetworkProber));
                    match existing {
                        Some(slot) => self.focus(slot),
                        None => self.open(Kind::NetworkProber, None, fs),
                    }
                },
                Some(Command::Setup) => self.open(Kind::Setup, None, fs),
                Some(Command::LanguageChanged) => {
                    self.repaint_all = true;
                    self.notice = "Đã đổi ngôn ngữ giao diện.";
                }
                Some(Command::LanguageSettings) => {},
                Some(Command::DisplaySettings) => self.open_display_settings(was_rescue),
                Some(Command::Power(action)) => {
                    self.menu.close_all();
                    self.ctx_menu.close();
                    self.pending_power = Some(action);
                    let message = match action {
                        Action::Shutdown => crate::i18n::tr("Bạn chắc chắn muốn tắt máy tính?"),
                        Action::Restart => crate::i18n::tr("Bạn chắc chắn muốn khởi động lại máy tính?"),
                    };
                    // Nút "Có" (index 0) là hành động nguy hiểm (tắt / khởi động lại) → tô đỏ.
                    self.open_dialog(DialogOwner::System, 0, Dialog::from_params(MessageBoxParams {
                        owner: None,
                        title: crate::i18n::tr("Xác nhận"),
                        message,
                        icon: DialogIcon::Question,
                        buttons: DialogButtons::YesNo,
                        default_button: 1, // focus mặc định vào "Không"
                        danger_button: Some(0),
                    }));
                    self.repaint_all = true;
                    *full = true;
                }
                None => {}
            }
            if net_open {
                if let InputEvent::MouseLeftClick(mx, my) = &event {
                    crate::log_info!(
                        "[WM-GATE] x={} y={} g=menu mv={}",
                        mx,
                        my,
                        self.menu.visible()
                    );
                }
            }
            return;
        }
        match event {
            InputEvent::MouseWheel(mx, my, _) => {
                if let Some(slot) = self.hit_window(mx, my) {
                    self.app_ctx.clear();
                    self.windows[slot].as_mut().unwrap().app.handle_event(event, fs, &mut self.app_ctx, full, input, cursor);
                    Self::apply_app_requests(self, full);
                    self.repaint_all = true;
                    *full = true;
                }
                return;
            }
            InputEvent::MouseMove(mx, my) => {
                *cursor = true;
                if self.menu.visible() || self.ctx_menu.visible() {
                    return;
                }
                if let Some((slot, dx, dy)) = self.dragging {
                    let app = &mut self.windows[slot].as_mut().unwrap().app;
                    let x = mx
                        .saturating_sub(dx)
                        .min(self.screen_w.saturating_sub(app.win_w));
                    let y = my
                        .saturating_sub(dy)
                        .min(self.screen_h.saturating_sub(theme::TASKBAR_H + app.win_h + 8));
                    if x != app.win_x || y != app.win_y {
                        app.set_position(x, y);
                        // Bat dau chup cache o khung render_scene ke tiep (lan dau chuyen dong).
                        if !self.drag_cache_active && !self.drag_cache_pending {
                            self.drag_cache_pending = true;
                        }
                        *full = true;
                    }
                } else {
                    let hovered = self.hit_window(mx, my);
                    let new_cap = hovered.and_then(|s| self.caption_control_at(s, mx, my).map(|c| (s, c)));
                    if new_cap != self.caption_hover {
                        self.caption_hover = new_cap;
                        // Hover nút tiêu đề của cửa sổ khác focus → vẽ lại toàn màn
                        // (cửa sổ đó cần highlight). Hover của cửa sổ đang focus chỉ
                        // vẽ lại đúng cửa sổ đó qua fast-path của render_scene.
                        if hovered != self.focused {
                            self.repaint_all = true;
                        }
                        *full = true;
                    }
                    let previous_hover = self.hovered;
                    self.hovered = hovered;
                    // Notify hovered window (or active scrollbar drag), and clear hover on others.
                    for slot in 0..MAX_WINDOWS {
                        if let Some(window) = self.windows[slot].as_mut() {
                            if Some(slot) == hovered || window.app.is_dragging_scrollbar() {
                                self.app_ctx.clear();
                                window.app.handle_event(event, fs, &mut self.app_ctx, full, input, cursor);
                                Self::apply_app_requests(self, full);
                            } else if (Some(slot) == previous_hover || Some(slot) == self.focused)
                                && window.app.clear_all_hovers()
                            {
                                *full = true;
                                // Cửa sổ đang focus nằm trên cùng → không cần repaint_all.
                                if Some(slot) != self.focused {
                                    self.repaint_all = true;
                                }
                            }
                        }
                    }
                    let hovered_other = hovered.is_some() && hovered != self.focused;
                    let left_other = previous_hover.is_some() && previous_hover != self.focused;
                    if *full && (hovered_other || left_other) {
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
                let did_drag_move = self.drag_cache_active || self.drag_cache_pending;
                self.dragging = None;
                self.drag_cache_pending = false;
                self.drag_cache_active = false;
                self.drag_last_rect = None;
                if did_drag_move {
                    // Vẽ lại 1 khung hoàn chỉnh: soft_shadow, bo góc cuon cua so
                    // va các lớp phủ (Hỗ trợ từ xa nếu đang mở) hiện lại đầy đủ.
                    self.repaint_all = true;
                    *full = true;
                }
                if let Some(slot) = self.focused {
                    self.app_ctx.clear();
                    self.windows[slot].as_mut().unwrap().app.handle_event(event, fs, &mut self.app_ctx, full, input, cursor);
                    Self::apply_app_requests(self, full);
                }
                return;
            }
            InputEvent::MouseLeftClick(mx, my) => {
                let hit_i = self.hit_window(mx, my).map_or(-1isize, |v| v as isize);
                let foc_i = self.focused.map_or(-1isize, |v| v as isize);
                crate::log_info!(
                    "[WM-CLICK] x={} y={} hit={} foc={} mv={}",
                    mx,
                    my,
                    hit_i,
                    foc_i,
                    self.menu.visible()
                );
                if my >= self.screen_h.saturating_sub(theme::TASKBAR_H) {
                    if mx >= self.screen_w.saturating_sub(NET_ICON_WIDTH) {
                        self.open_network(fs);
                        self.repaint_all = true;
                        *full = true;
                        return;
                    }
                    let width = self.task_width();
                    if mx >= TASK_START && mx < self.screen_w.saturating_sub(STATUS_WIDTH + TRAY_WIDTH) {
                        let button = (mx - TASK_START) / width;
                        let window_count = self.windows.iter().flatten().count();
                        // Buttons use slot order, so taskbar positions remain stable while focusing.
                        if button < window_count {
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
                        } else if button == window_count && desktop::is_visible() {
                            // Bấm ô "Hỗ trợ từ xa": khôi phục cửa sổ lên trước
                            // (bỏ thu nhỏ nếu đang thu nhỏ).
                            desktop::show();
                            self.repaint_all = true;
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
                    if window.kind == Kind::Network {
                        let res_i = if window.restore_rect.is_some() { 1u8 } else { 0u8 };
                        crate::log_info!(
                            "[WM-NET-DRAG] act={} x={} y={} wy={} max={}",
                            "title_hit",
                            mx,
                            my,
                            app.win_y,
                            res_i
                        );
                    }
                    if my < app.win_y + 34 {
                        if let Some(ctrl) = self.caption_control_at(slot, mx, my) {
                            self.caption_hover = None;
                            match ctrl {
                                2 => self.close(slot),
                                1 => self.toggle_maximize(slot),
                                _ => self.minimize(slot),
                            }
                        } else if window.restore_rect.is_none() {
                            self.dragging = Some((slot, mx - app.win_x, my - app.win_y));
                            // Luu vi tri ban đầu de tinh vung hop nhat khi chup cache.
                            self.drag_last_rect = Some((app.win_x, app.win_y, app.win_w, app.win_h));
                            // Khong dat drag_cache_pending ngay luc click: tranh chup cache vo ích
                            // neu nguoi dung chi focus cua so khong keo. Chi bat dau chup khi chuot
                            // thuc su di chuyen (xem MouseMove duoi).
                            self.drag_cache_pending = false;
                            self.drag_cache_active = false;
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
                if my >= self.screen_h.saturating_sub(theme::TASKBAR_H) {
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
                } else if self.count == 0 {
                    self.menu.close_all();
                    self.ctx_menu.close();
                    self.power_dialog_open = true;
                    self.power_dialog_selected = 1;
                    self.repaint_all = true;
                    *full = true;
                    crate::serial_println!("[POWER DIALOG] opened via Alt+F4");
                } else if let Some(slot) = self.order[..self.count].last().copied() {
                    self.focus(slot);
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
            // Điều hướng bàn phím trên Desktop (không có cửa sổ focus): phím
            // mũi tên chọn icon, Enter mở — dùng được cả khi máy không có chuột.
            InputEvent::Key(KeyEvent::Up | KeyEvent::Down | KeyEvent::Left | KeyEvent::Right)
                if self.focused.is_none() =>
            {
                self.cycle_desktop_icon();
                *full = true;
                return;
            }
            InputEvent::Key(KeyEvent::Esc)
                if self.focused.is_none() && self.selected_icon != DesktopIcon::None =>
            {
                self.selected_icon = DesktopIcon::None;
                self.repaint_all = true;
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
        self.app_ctx.clear();
        window.app.handle_event(event, fs, &mut self.app_ctx, full, input, cursor);
        if let Some(action) = window.app.setup_power.take() {
            self.power_request = Some(action);
        }
        let closed = match window.kind {
            Kind::Notepad => window.app.notepad.is_none(),
            Kind::Log => window.app.system_log.is_none(),
            Kind::Network => window.app.network_settings.is_none(),
            Kind::NetworkProber => window.app.network_probe.is_none(),
            Kind::Setup => !window.app.is_setup,
            Kind::Explorer => !window.app.is_visible,
        };
        let open_lan_after_close =
            window.kind == Kind::Network && closed && window.app.network_view;
        // Pass a source slot instead of copying the editor through this event frame.
        // GUI runs on a 16 KiB syscall stack; multiple by-value editor temporaries overflow it.
        let pending = window.kind == Kind::Explorer && window.app.notepad.is_some();
        if closed {
            self.close(slot);
            if open_lan_after_close {
                self.open_network(fs);
            }
            *full = true;
        }
        if pending {
            self.open(Kind::Notepad, Some(slot), fs);
            *full = true;
        }
        if self.repaint_all {
            *full = true;
        }
        // Xu ly yeu cau overlay cua App sau khi tat ca viec su dung window da xong.
        Self::apply_app_requests(self, full);
    }

    pub fn poll_background(&mut self, mouse_x: usize, mouse_y: usize, fs: &mut Vfs) -> bool {
        let mut dirty = false;
        // Toast tự ẩn sau hết thời gian → cần vẽ lại để mất đi.
        if self.toast.tick() {
            dirty = true;
            self.repaint_all = true;
        }
        let mut pending_note_from = None;
        let menus_open = self.menu.visible() || self.ctx_menu.visible();
        let top_hover = if menus_open || self.dragging.is_some() {
            None
        } else {
            self.hit_window(mouse_x, mouse_y)
        };

        // Ket qua buoc 2 xuat nhat ky (hoan tat o khung nay) duoc xu ly sau
        // khoi trong bo, de tranh vay mu self cua `window` va cua `self` cung
        // luc (close_progress / show_toast).
        let mut log_export_done: Option<Result<(), &'static str>> = None;

        for slot in 0..MAX_WINDOWS {
            if let Some(window) = self.windows[slot].as_mut() {
                if window.minimized {
                    continue;
                }
                let mut win_dirty = if window.kind == Kind::Log {
                    // Buoc 2 xuat nhat ky chay o khung ke tiep sau ProgressDialog:
                    // dong hop thoai tien trinh va hien thi ket qua (toast / dialog ghi de).
                    let poll = window.app.poll_system_log();
                    log_export_done = poll.export_done;
                    poll.dirty
                } else {
                    let mut w = window.app.poll_system_log().dirty;
                    if window.kind == Kind::Explorer {
                        w |= window.app.sync_smb_state(fs);
                        if window.app.notepad.is_some() {
                            pending_note_from = Some(slot);
                        }
                    }
                    if window.kind == Kind::Network {
                        if let Some(ref mut net_dlg) = window.app.network_settings {
                            if net_dlg.poll_live_updates() {
                                w = true;
                            }
                        }
                    }
                    if window.kind == Kind::NetworkProber {
                        if window.app.poll_network_probe().dirty {
                            w = true;
                        }
                    }
                    // Quét ổ nền DÙNG CHUNG (lõi trong drive_manager): mỗi khung
                    // quét thêm một đĩa vật lý; Setup cũng bước cùng lõi này qua
                    // installer poll nên kết quả quét chia sẻ cho cả hai chương
                    // trình, ai mở trước cũng được.
                    if !window.app.is_setup
                        && window.app.notepad.is_none()
                        && window.app.system_log.is_none()
                        && window.app.network_settings.is_none()
                    {
                        w |= window.app.poll_drive_scan();
                    }
                    w
                };
                // Cua so Nhat ky cung can xu ly cuon / hover thanh cuon khi chuot o tren no.
                if Some(slot) == top_hover {
                    win_dirty |= window.app.poll_hover_scroll(fs);
                } else if !window.app.is_dragging_scrollbar() && window.app.clear_all_hovers() {
                    win_dirty = true;
                    // Cửa sổ đang focus nằm trên cùng → vẽ lại qua fast-path của render_scene,
                    // không cần repaint_all toàn màn hình.
                    if !menus_open && self.focused != Some(slot) {
                        self.repaint_all = true;
                    }
                }
                // Menu đang phủ lên desktop: vẫn cập nhật trạng thái app nền,
                // nhưng trì hoãn việc vẽ lại cửa sổ cho tới khi menu đóng. Nếu
                // không, render_scene sẽ đi vào nhánh full repaint vì menu.visible().
                if win_dirty && !menus_open {
                    dirty = true;
                    if self.focused != Some(slot) {
                        self.repaint_all = true;
                    }
                }
            }
        }

        if let Some(result) = log_export_done {
            self.close_progress();
            match result {
                Ok(()) => self.show_toast("Đã xuất nhật ký ra ổ đã chọn.", 3),
                Err(e) => self.show_toast(e, 5),
            }
        }
        if let Some(src_slot) = pending_note_from {
            self.open(Kind::Notepad, Some(src_slot), fs);
            dirty = true;
        }
        dirty
    }

    /// Hien hop thoai tai WindowManager. Neu dang co hop thoai khac,
    /// huy dialog cu (gui ket qua Cancel ve chu cu) truoc khi day moi vao hang doi.
    pub fn open_dialog(&mut self, owner: DialogOwner, tag: u32, dlg: Dialog) {
        // Huy dialog cu neu co (tránh kẹt trạng thái modal của app cũ).
        if let Some(old) = self.dialogs.current_mut() {
            let old_owner = old.owner;
            let old_tag = old.tag;
            self.dialogs.pop_front();
            self.dispatch_dialog_result(old_owner, old_tag, DialogResult::Cancel);
        }
        if !self.dialogs.push(ActiveDialog { owner, tag, dialog: dlg }) {
            crate::serial_println!("[DIALOG QUEUE] hang doi day, bo qua hop thoai moi");
        }
        self.repaint_all = true;
    }

    /// Hien thi thong bao thoang qua (toast) o goc duoi ben phai, tu tat sau `seconds` giay.
    pub fn show_toast(&mut self, message: &str, seconds: u64) {
        self.toast.show(message, seconds);
        self.repaint_all = true;
    }

    /// Hien thi hop thoai thanh tien trinh (modal). `value` la 0..=100.
    pub fn show_progress(&mut self, title: &str, message: &str) {
        let mut p = ProgressDialog::new();
        p.start(title, message);
        self.progress = Some(p);
        self.repaint_all = true;
    }

    /// Cap nhat gia tri tien trinh cua hop thoai dang hien thi.
    pub fn set_progress(&mut self, value: u32) {
        if let Some(p) = self.progress.as_mut() {
            p.set_progress(value);
            self.repaint_all = true;
        }
    }

    /// Dong hop thoai tien trinh neu dang hien thi.
    pub fn close_progress(&mut self) {
        if self.progress.is_some() {
            self.progress = None;
            self.repaint_all = true;
        }
    }

    /// Mo hop thoai nhap 1 dong (modal). Ket qua lay qua `input_result` / `clear_input_result`.
    pub fn open_input_dialog(
        &mut self,
        owner: DialogOwner,
        tag: u32,
        title: &str,
        prompt: &str,
        initial: &str,
    ) {
        let mut dlg = InputDialog::new();
        dlg.open(title, prompt, initial);
        self.input_dialog = Some((owner, tag, dlg));
        self.repaint_all = true;
    }

    /// Lay ket hop thoai nhap dang cho (neu co). Chuoi tra ve muon cua `self` (goi xong `clear_input_result`).
    pub fn input_result(&self) -> Option<(DialogOwner, u32, InputDialogResult, &str)> {
        self.input_result.as_ref().map(|(owner, tag, result)| {
            let text = core::str::from_utf8(&self.input_result_text[..self.input_result_text_len])
                .unwrap_or("");
            (*owner, *tag, *result, text)
        })
    }

    /// Xoa ket qua hop thoai nhap da lay.
    pub fn clear_input_result(&mut self) {
        self.input_result = None;
        self.input_result_text_len = 0;
    }

    /// Dinh tuyen ket qua dialog ve dung app chu (owner + tag).
    fn dispatch_dialog_result(&mut self, owner: DialogOwner, tag: u32, res: DialogResult) {
        match owner {
            DialogOwner::System => {}
            DialogOwner::Explorer | DialogOwner::SystemLog => {
                // Hien tai tat ca loai cua so dung EasyExplorer; tim hop Explorer
                // dau tien va truyen ket qua. App tu luu tag de biet muc dich.
                for slot in 0..MAX_WINDOWS {
                    if let Some(window) = self.windows[slot].as_mut() {
                        if window.kind == Kind::Explorer || window.kind == Kind::Log {
                            window.app.on_dialog_result(tag, res);
                            return;
                        }
                    }
                }
            }
            DialogOwner::App(_) => {
                // Chua co app user-space nhan duong dien App(id); bo qua tam thoi,
                // se tien route den cua so tuong ung khi co mapping id <-> slot.
            }
        }
    }

    /// Dinh tuyen ket qua InputDialog ve dung app chu (owner + tag).
    fn dispatch_input_result(
        &mut self,
        owner: DialogOwner,
        tag: u32,
        result: InputDialogResult,
        text: &str,
        fs: &mut Vfs,
    ) {
        match owner {
            DialogOwner::Explorer | DialogOwner::SystemLog => {
                for slot in 0..MAX_WINDOWS {
                    if let Some(window) = self.windows[slot].as_mut() {
                        if window.kind == Kind::Explorer || window.kind == Kind::Log {
                            let mut full = false;
                            window.app.on_input_result(tag, result, text, fs, &mut self.app_ctx);
                            Self::apply_app_requests(self, &mut full);
                            if full {
                                self.repaint_all = true;
                            }
                            return;
                        }
                    }
                }
            }
            DialogOwner::System => {}
            DialogOwner::App(_) => {
                // Chua co app user-space nhan duong dien App(id); bo qua tam thoi.
            }
        }
    }

    /// Thuc thi cac yeu cầu overlay mà app da ghi vao AppContext trong handle_event.
    fn apply_app_requests(&mut self, full: &mut bool) {
        if let Some(toast) = self.app_ctx.toast.take() {
            let text = core::str::from_utf8(&toast.msg[..toast.msg_len]).unwrap_or("");
            self.show_toast(text, toast.seconds);
        }
        if let Some(progress) = self.app_ctx.progress_show.take() {
            self.show_progress(
                core::str::from_utf8(&progress.title[..progress.title_len]).unwrap_or(""),
                core::str::from_utf8(&progress.message[..progress.message_len]).unwrap_or(""),
            );
        }
        if let Some(value) = self.app_ctx.progress_set.take() {
            self.set_progress(value);
        }
        if self.app_ctx.progress_close {
            self.close_progress();
        }
        if let Some(req) = self.app_ctx.input_open.take() {
            self.open_input_dialog(
                DialogOwner::Explorer,
                req.tag,
                core::str::from_utf8(&req.title[..req.title_len]).unwrap_or(""),
                core::str::from_utf8(&req.prompt[..req.prompt_len]).unwrap_or(""),
                core::str::from_utf8(&req.initial[..req.initial_len]).unwrap_or(""),
            );
        }
        if let Some(req) = self.app_ctx.message_box.take() {
            self.open_dialog(
                DialogOwner::Explorer,
                req.tag,
                Dialog::from_params(crate::dialog::MessageBoxParams {
                    owner: None,
                    title: req.title.text(),
                    message: req.message.text(),
                    icon: req.icon,
                    buttons: req.buttons,
                    default_button: req.default_button,
                    danger_button: req.danger_button,
                }),
            );
        }
        if let Some((buf, len)) = self.app_ctx.clipboard_set.take() {
            let text = core::str::from_utf8(&buf[..len]).unwrap_or("");
            let _ = crate::clipboard::set(text);
        }
    }

    /// Kich thuoc man hinh logic hien tai (sau khi da doi do phan giai).
    pub fn screen_size(&self) -> (usize, usize) {
        (self.screen_w, self.screen_h)
    }

    pub fn clock(&self) -> crate::rtc::DateTime {
        self.clock
    }

    fn open_network(&mut self, fs: &mut Vfs) {
        let slot = self.windows.iter().position(|w|
            w.as_ref().is_some_and(|w| w.kind == Kind::Explorer));
        if let Some(slot) = slot {
            self.focus(slot);
        } else {
            self.open(Kind::Explorer, None, fs);
        }
        if let Some(slot) = self.focused {
            if let Some(window) = self.windows[slot].as_mut() {
                if window.kind == Kind::Explorer {
                    window.app.open_my_network_pub();
                }
            }
        }
        self.repaint_all = true;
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
        // Menu chuot phai che khuat vung taskbar (dong ho / den TX/RX) -> can ve lai toan man hinh.
        // Chi bat repaint_all neu khung ctx_menu giao voi vung taskbar (y >= screen_h - TASKBAR_H),
        // tranh den TX/RX va dong ho ep full repaint 1920x1080 lien tuc khi mo menu chuot phai.
        if let Some((cx, cy, cw, ch)) = self.ctx_menu.frame_rect() {
            let taskbar_y = self.screen_h.saturating_sub(theme::TASKBAR_H);
            if cy + ch > taskbar_y {
                self.repaint_all = true;
            }
        }
        true
    }

    pub fn needs_full_repaint(&self) -> bool {
        self.repaint_all
    }

    /// Cửa sổ nào đang bị kéo chuột hay không.
    pub fn is_dragging(&self) -> bool {
        self.dragging.is_some()
    }

    pub fn menu_or_context_visible(&self) -> bool {
        self.menu.visible() || self.ctx_menu.visible()
    }

    /// Yêu cầu vẽ lại toàn bộ scene (wallpaper + cửa sổ + taskbar) ở khung `render_scene` kế tiếp.
    pub fn request_full_repaint(&mut self) {
        self.repaint_all = true;
    }

    /// Có cửa sổ hoặc hộp thoại nào đang hiển thị trên Desktop (không phải Desktop trống).
    pub fn has_visible_windows_or_dialogs(&self) -> bool {
        self.count > 0
            || self.dialogs.len() > 0
            || self.power_dialog_open
            || self.windows.iter().any(|w| {
                w.as_ref().map_or(false, |w| w.kind == Kind::Network)
            })
            || self.display_open
            || self.progress.is_some()
            || self.input_dialog.is_some()
            || self.menu.visible()
            || self.ctx_menu.visible()
    }

    pub fn poll_net_tray(&mut self) -> bool {
        let current = crate::network::tray_status();
        if current == self.last_tray {
            return false;
        }
        self.last_tray = current;
        // Menu chuot phai che khuat vung taskbar (den TX/RX) -> can ve lai toan man hinh.
        if let Some((cx, cy, cw, ch)) = self.ctx_menu.frame_rect() {
            let taskbar_y = self.screen_h.saturating_sub(theme::TASKBAR_H);
            if cy + ch > taskbar_y {
                self.repaint_all = true;
            }
        }
        true
    }

    pub fn render_clock_only(&self, canvas: &mut GuiCanvas) -> (usize, usize, usize, usize) {
        let x = canvas.info.width.saturating_sub(TRAY_WIDTH);
        let y = canvas.info.height.saturating_sub(theme::TASKBAR_H);
        canvas.fill_taskbar(x, y, CLOCK_WIDTH, theme::TASKBAR_H);
        canvas.fill_rect(x + 2, y + 6, 1, 20, crate::theme::NEUTRAL_700);
        let t = self.clock;
        let mut time = Label::new();
        let mut date = Label::new();
        let _ = write!(time, "{:02}:{:02}:{:02}", t.hour, t.minute, t.second);
        let _ = write!(date, "{:02}/{:02}/{:04}", t.day, t.month, t.year);
        canvas.draw_text_blend(x + 20, y, time.text(), crate::theme::TASKBAR_TEXT);
        canvas.draw_text_blend(x + 13, y + 16, date.text(), crate::theme::TASKBAR_TEXT_DIM);
        (x, y, CLOCK_WIDTH, theme::TASKBAR_H)
    }

    pub fn render_net_tray_only(&self, canvas: &mut GuiCanvas) -> (usize, usize, usize, usize) {
        let x = canvas.info.width.saturating_sub(NET_ICON_WIDTH);
        let y = canvas.info.height.saturating_sub(theme::TASKBAR_H);
        canvas.fill_taskbar(x, y, NET_ICON_WIDTH, theme::TASKBAR_H);
        canvas.fill_rect(x, y + 6, 1, 20, crate::theme::NEUTRAL_700);

        let (has_adapter, is_bound, led) = self.last_tray;
        let bezel = if has_adapter { crate::theme::NEUTRAL_300 } else { crate::theme::NEUTRAL_600 };
        let stand = if has_adapter { crate::theme::NEUTRAL_400 } else { crate::theme::NEUTRAL_600 };
        let screen = if is_bound { crate::theme::ACCENT_MID } else { crate::theme::NEUTRAL_800 };

        // Left computer monitor + stand
        canvas.fill_rect(x + 3, y + 8, 11, 9, bezel);
        canvas.fill_rect(x + 4, y + 9, 9, 7, screen);
        if is_bound {
            canvas.fill_rect(x + 5, y + 10, 4, 3, crate::theme::ACCENT_LIGHT);
        }
        canvas.fill_rect(x + 7, y + 17, 3, 2, stand);
        canvas.fill_rect(x + 5, y + 19, 7, 2, stand);

        // Right computer monitor + stand
        canvas.fill_rect(x + 25, y + 8, 11, 9, bezel);
        canvas.fill_rect(x + 26, y + 9, 9, 7, screen);
        if is_bound {
            canvas.fill_rect(x + 27, y + 10, 4, 3, crate::theme::ACCENT_LIGHT);
        }
        canvas.fill_rect(x + 29, y + 17, 3, 2, stand);
        canvas.fill_rect(x + 27, y + 19, 7, 2, stand);

        // Subtle cable connecting the two computers
        let cable = if is_bound { crate::theme::NEUTRAL_600 } else { crate::theme::NEUTRAL_700 };
        canvas.fill_rect(x + 8, y + 23, 23, 1, cable);
        canvas.fill_rect(x + 8, y + 21, 1, 2, cable);
        canvas.fill_rect(x + 30, y + 21, 1, 2, cable);

        // Center circular LED dot between the 2 monitors (Green = TX, Blue = RX)
        let (dot_main, dot_core) = match led {
            crate::pcnet::ActivityLed::TxGreen => (crate::theme::GREEN_500, crate::theme::GREEN_300),
            crate::pcnet::ActivityLed::RxBlue => (crate::theme::BLUE_500, crate::theme::BLUE_300),
            crate::pcnet::ActivityLed::Idle => {
                if is_bound {
                    (crate::theme::NEUTRAL_500, crate::theme::NEUTRAL_400)
                } else {
                    (crate::theme::NEUTRAL_700, crate::theme::NEUTRAL_600)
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
                    canvas.put_pixel((cx + dx) as usize, (cy + dy) as usize, crate::theme::NEUTRAL_800);
                }
            }
        }
        (x, y, NET_ICON_WIDTH, theme::TASKBAR_H)
    }

    pub fn take_power_request(&mut self) -> Option<Action> {
        self.power_request.take()
    }

    pub fn power_failed(&mut self, message: &'static str) {
        crate::log::log_raw(LogLevel::Error, message);
        crate::crash_log::checkpoint(format_args!("{}", message));
        self.menu.power_failed(message);
        self.repaint_all = true;
    }

    /// `rounded` = false dùng khi chụp/vẽ cửa sổ đang kéo trong giai đoạn cache:
    /// bỏ bo góc và soft_shadow để tránh dính màu nền cũ ở 4 góc khi di chuyển.
    fn decorate(
        canvas: &mut GuiCanvas,
        window: &Window,
        focused: bool,
        hovered_ctrl: Option<u8>,
        rounded: bool,
    ) {
        let app = &window.app;
        let background = if focused { crate::theme::TITLE_BG_ACTIVE } else { crate::theme::TITLE_BG_INACTIVE };
        let foreground = if focused { crate::theme::TITLE_TEXT } else { crate::theme::TITLE_TEXT_INACTIVE };
        canvas.fill_rect(app.win_x, app.win_y, app.win_w, crate::theme::TITLE_BAR_H, background);
        canvas.fill_rect(
            app.win_x,
            app.win_y + crate::theme::TITLE_BAR_H - 1,
            app.win_w,
            1,
            crate::theme::NEUTRAL_200,
        );
        // Small Fluent app glyph on the left of the title bar
        let gx = app.win_x + 12;
        let gy = app.win_y + 9;
        match window.kind {
            Kind::Explorer => {
                canvas.fill_round_rect(gx, gy + 2, 16, 12, 2, crate::theme::ACCENT_MID);
                canvas.fill_rect(gx + 2, gy + 4, 12, 7, crate::theme::ACCENT_LIGHT);
                canvas.fill_rect(gx + 5, gy + 14, 6, 2, crate::theme::NEUTRAL_500);
            }
            Kind::Notepad => {
                canvas.fill_round_rect(gx + 1, gy + 1, 14, 15, 2, crate::theme::TEAL_600);
                canvas.fill_rect(gx + 4, gy + 5, 8, 1, crate::theme::WHITE);
                canvas.fill_rect(gx + 4, gy + 8, 8, 1, crate::theme::WHITE);
                canvas.fill_rect(gx + 4, gy + 11, 5, 1, crate::theme::WHITE);
            }
            Kind::Network => {
                canvas.fill_round_rect(gx + 1, gy + 1, 14, 15, 2, crate::theme::ACCENT_MID);
                canvas.fill_rect(gx + 3, gy + 4, 4, 2, crate::theme::WHITE);
                canvas.fill_rect(gx + 8, gy + 4, 4, 2, crate::theme::WHITE);
                canvas.fill_rect(gx + 5, gy + 9, 6, 2, crate::theme::WHITE);
            }
            Kind::Log => {
                canvas.fill_round_rect(gx + 1, gy + 1, 14, 15, 2, crate::theme::NEUTRAL_700);
                canvas.fill_rect(gx + 4, gy + 5, 3, 2, crate::theme::ACCENT_LIGHT);
                canvas.fill_rect(gx + 8, gy + 5, 4, 2, crate::theme::NEUTRAL_300);
                canvas.fill_rect(gx + 4, gy + 9, 3, 2, crate::theme::AMBER_400);
                canvas.fill_rect(gx + 8, gy + 9, 4, 2, crate::theme::NEUTRAL_300);
            }
            Kind::NetworkProber => {
                canvas.fill_round_rect(gx + 1, gy + 1, 14, 15, 2, crate::theme::ACCENT_MID);
                canvas.fill_rect(gx + 3, gy + 4, 4, 2, crate::theme::WHITE);
                canvas.fill_rect(gx + 8, gy + 4, 4, 2, crate::theme::WHITE);
                canvas.fill_rect(gx + 6, gy + 9, 4, 2, crate::theme::WHITE);
                canvas.fill_rect(gx + 3, gy + 12, 4, 2, crate::theme::WHITE);
                canvas.fill_rect(gx + 8, gy + 12, 4, 2, crate::theme::WHITE);
            }
            Kind::Setup => {
                canvas.fill_round_rect(gx, gy + 2, 16, 13, 2, crate::theme::ACCENT);
                canvas.fill_rect(gx + 7, gy + 4, 2, 6, crate::theme::WHITE);
                canvas.fill_rect(gx + 5, gy + 8, 6, 2, crate::theme::WHITE);
            }
        }
        let mut title = Label::new();
        let _ = write!(title, "{} #{}", window.kind.title(), window.id);
        if let Some(note) = &app.notepad {
            let name = core::str::from_utf8(&note.title[..note.title_len]).unwrap_or("note.txt");
            let _ = write!(
                title,
                " - {}{}",
                name,
                if note.is_modified { crate::i18n::tr(" (*Chưa lưu)") } else { "" }
            );
        }
        let text = title.text();
        let end = crate::text::cell_end(text, app.win_w.saturating_sub(132) / crate::text::FONT_WIDTH);
        canvas.draw_text(
            app.win_x + 34,
            app.win_y + 9,
            &text[..end],
            foreground,
            background,
        );
        for (offset, control) in [(86, 0u8), (58, 1u8), (30, 2u8)] {
            let x = app.win_x + app.win_w - offset;
            let y = app.win_y + 3;
            let is_hover = hovered_ctrl == Some(control);
            let (bg, fg) = if is_hover && control == 2 {
                (crate::theme::CAPTION_CLOSE_HOVER, crate::theme::WHITE)
            } else if is_hover {
                (crate::theme::CAPTION_HOVER, crate::theme::TITLE_TEXT)
            } else {
                (background, foreground)
            };
            if is_hover {
                canvas.fill_round_rect(x, y, 26, 26, crate::theme::RADIUS_CONTROL, bg);
            } else {
                canvas.fill_rect(x, y, 26, 26, bg);
            }
            match control {
                0 => canvas.fill_rect(x + 8, y + 13, 10, 1, fg),
                1 if window.restore_rect.is_some() => {
                    canvas.draw_border(x + 10, y + 7, 9, 9, fg);
                    canvas.fill_rect(x + 7, y + 10, 9, 9, bg);
                    canvas.draw_border(x + 7, y + 10, 9, 9, fg);
                }
                1 => {
                    canvas.stroke_round_rect(x + 8, y + 8, 10, 10, 2, fg);
                }
                _ => canvas.draw_close_glyph(x, y, 26, fg),
            }
        }
        let stroke = if focused { crate::theme::WINDOW_STROKE_ACTIVE } else { crate::theme::WINDOW_STROKE };
        if window.restore_rect.is_none() {
            if rounded {
                canvas.round_corners(app.win_x, app.win_y, app.win_w, app.win_h, &window.corners);
                canvas.stroke_round_rect(app.win_x, app.win_y, app.win_w, app.win_h, crate::theme::RADIUS_WINDOW, stroke);
            } else {
                canvas.draw_border(app.win_x, app.win_y, app.win_w, app.win_h, stroke);
            }
        } else {
            canvas.draw_border(
                app.win_x,
                app.win_y,
                app.win_w,
                app.win_h,
                stroke,
            );
        }
    }

    fn taskbar(&self, canvas: &mut GuiCanvas) {
        // Taskbar luon o duoi cua man hinh VAT LY (canvas.info.height), khong theo
        // kich thuc logic self.screen_h, de khong bi sa vi tri khi doi do phan giai.
        let y = canvas.info.height.saturating_sub(theme::TASKBAR_H);
        canvas.fill_taskbar(0, y, canvas.info.width, theme::TASKBAR_H);
        canvas.fill_rect(0, y, canvas.info.width, 1, crate::theme::TASKBAR_STROKE);
        self.menu.task_button(canvas, canvas.info.height);
        let width = self.task_width();
        let mut button = 0;
        for (slot, window) in self.windows.iter().enumerate() {
            if let Some(window) = window {
                let x = TASK_START + button * width;
                let active = self.focused == Some(slot);
                canvas.fill_round_rect_alpha(x, y + 4, width.saturating_sub(4), 24, crate::theme::RADIUS_CONTROL,
                    crate::theme::WHITE, if active { crate::theme::TASKBAR_ITEM_ACTIVE_ALPHA } else { crate::theme::TASKBAR_ITEM_ALPHA });
                let mut label = Label::new();
                let name = window.kind.title();
                let _ = write!(label, "#{} {}", window.id, name);
                let text = label.text();
                let end = crate::text::cell_end(text, width.saturating_sub(16) / crate::text::FONT_WIDTH);
                canvas.draw_text_blend(x + 5, y + 8, &text[..end], crate::theme::TASKBAR_TEXT);
                let indicator_w = if active { 18 } else { 8 }.min(width.saturating_sub(8));
                canvas.fill_round_rect(x + width.saturating_sub(4 + indicator_w) / 2, y + 27, indicator_w, 2, 1,
                    if active { crate::theme::TASKBAR_INDICATOR } else { crate::theme::TASKBAR_INDICATOR_DIM });
                button += 1;
            }
        }
        // Nút "Hỗ trợ từ xa" trên Taskbar: hiện khi cửa sổ hỗ trợ từ xa đang
        // mở (kể cả khi đang thu nhỏ); bấm để khôi phục cửa sổ lên trước.
        if desktop::is_visible() {
            let x = TASK_START + button * width;
            let remote_active = !desktop::is_minimized();
            canvas.fill_round_rect_alpha(
                x,
                y + 4,
                width.saturating_sub(4),
                24,
                crate::theme::RADIUS_CONTROL,
                crate::theme::WHITE,
                if remote_active {
                    crate::theme::TASKBAR_ITEM_ACTIVE_ALPHA
                } else {
                    crate::theme::TASKBAR_ITEM_ALPHA
                },
            );
            let label = crate::i18n::tr("Hỗ trợ từ xa");
            let end = crate::text::cell_end(label, width.saturating_sub(16) / crate::text::FONT_WIDTH);
            canvas.draw_text_blend(
                x + 5,
                y + 8,
                &label[..end],
                if remote_active {
                    crate::theme::TASKBAR_TEXT
                } else {
                    crate::theme::TASKBAR_TEXT_DIM
                },
            );
            button += 1;
        }
        let mut label = Label::new();
        if self.notice.is_empty() {
            // Bo hien thi dem cua so: mo so cua so vo cuc, khong gioi han 8.
        } else {
            let _ = write!(label, "{}", crate::i18n::tr(self.notice));
        }
        let text = label.text();
        let end = text
            .char_indices()
            .nth((STATUS_WIDTH - 16) / 8)
            .map_or(text.len(), |(i, _)| i);
        canvas.draw_text_blend(
            canvas.info.width.saturating_sub(STATUS_WIDTH + TRAY_WIDTH - 6),
            y + 9,
            &text[..end],
            if self.notice.is_empty() {
                crate::theme::NEUTRAL_300
            } else {
                crate::theme::AMBER_400
            },
        );
        self.render_clock_only(canvas);
        self.render_net_tray_only(canvas);
    }

    pub fn render_scene(
        &mut self,
        canvas: &mut GuiCanvas,
        fs: &mut Vfs,
    ) -> (usize, usize, usize, usize) {
        // Fast-path: chi can ve lai khung menu con vua mo (khong full repaint)
        // khi menu_open_submenu_pending duoc dat boi handle_event va khong co repaint_all.
        if !self.repaint_all && self.menu_open_submenu_pending {
            if let Some((mx, my, mw, mh)) = self.menu_dirty_rect.take() {
                self.menu_open_submenu_pending = false;
                if self.menu.visible() {
                    self.menu.render_submenu_open(
                        canvas,
                        canvas.info.width,
                        canvas.info.height,
                        (mx, my, mw, mh),
                    );
                }
                return (mx, my, mw, mh);
            }
        }
        // Fast-path: chi can ve lai cac hang menu (khong full repaint) khi co
        // menu_dirty_rect duoc dat boi handle_event va khong co repaint_all.
        if !self.repaint_all {
            if let Some((mx, my, mw, mh)) = self.menu_dirty_rect.take() {
                if self.menu.visible() {
                    self.menu.render_rows_only(
                        canvas,
                        canvas.info.width,
                        canvas.info.height,
                        (mx, my, mw, mh),
                    );
                }
                return (mx, my, mw, mh);
            }
        }
        // Fast-path: chi can ve lai cac hang menu chuot phai (khong full repaint)
        // khi co ctx_dirty_rect duoc dat boi handle_event va khong co repaint_all.
        if !self.repaint_all {
            if let Some((rx, ry, rw, rh)) = self.ctx_dirty_rect.take() {
                if self.ctx_menu.visible() {
                    self.ctx_menu.render_rows_only(
                        canvas,
                        canvas.info.width,
                        canvas.info.height,
                        fs,
                    );
                }
                return (rx, ry, rw, rh);
            }
        }

        // ------------------------------------------------------------------
        // Kéo cửa sổ bằng cache nền + snapshot cửa sổ:
        // khong ve lai nen, khong ve lai chu/noi dung cua so, khong tinh soft_shadow
        // khi dang keo; chi memcpy trong RAM roi present vung hop nhat cu + moi.
        // ------------------------------------------------------------------

        // Nhia A: khoi tao cache o khung render_scene dau tien sau khi bam vao thanh tieu de.
        if self.drag_cache_pending {
            if let Some(drag_slot) = self.dragging.map(|(s, _, _)| s) {
                if canvas.has_drag_cache() {
                    let was_repaint_all = self.repaint_all;
                    let prev_rect = self.drag_last_rect;
                    let rect = {
                        let app = &self.windows[drag_slot].as_ref().unwrap().app;
                        (app.win_x, app.win_y, app.win_w, app.win_h)
                    };

                    // 1. Nen tinh: wallpaper + icon desktop + tat ca cua so KHONG
                    //    phai cua so dang keo (full shadow va bo goc nhu binh thuong).
                    //    fill_wallpaper bây giờ chỉ copy_from_slice tu wallpaper_buf
                    //    (duoc dung mot lan duy nhất), khong vẽ lại gradient chaque khung.
                    canvas.fill_wallpaper(0, 0, canvas.info.width, canvas.info.height);
                    crate::explorer::draw_desktop_icons(canvas, self.selected_icon);
                    for &slot in &self.order[..self.count] {
                        if slot == drag_slot {
                            continue;
                        }
                        let window = self.windows[slot].as_mut().unwrap();
                        if window.minimized {
                            continue;
                        }
                        let cap_hover = self.caption_hover.and_then(|(s, c)| (s == slot).then_some(c));
                        Self::paint_window(canvas, window, fs, true);
                        Self::decorate(canvas, window, self.focused == Some(slot), cap_hover, true);
                    }
                    self.taskbar(canvas);
                    canvas.capture_drag_bg();

                    // 2. Cua so dang keo: noi dung + tieu de + vien, KHONG soft_shadow
                    //    va KHONG bo goc (tranh dinh mau nen cu o 4 goc khi di chuyen).
                    let drag_window = self.windows[drag_slot].as_mut().unwrap();
                    Self::paint_window(canvas, drag_window, fs, false);
                    Self::decorate(canvas, drag_window, true, None, false);
                    canvas.capture_drag_window(rect.0, rect.1, rect.2, rect.3);

                    self.drag_last_rect = Some(rect);
                    self.drag_cache_pending = false;
                    self.drag_cache_active = true;
                    self.repaint_all = false;
                    self.menu_dirty_rect = None;
                    self.ctx_dirty_rect = None;
                    self.menu_open_submenu_pending = false;
                    // Tinh vung tra ve de present:
                    //  - neu khung truoc da full repaint: tra toan man hinh.
                    //  - neu khong: tra hop nhat giua cu so cu (mo rong de xoa bot cu)
                    //    va cu so moi, thay khong phai toan man hinh.
                    if was_repaint_all {
                        return (0, 0, canvas.info.width, canvas.info.height);
                    }
                    let prev_rect = prev_rect.unwrap_or(rect);
                    let pad = crate::theme::WINDOW_SHADOW_BLUR + 4;
                    let ox = prev_rect.0.saturating_sub(pad);
                    let oy = prev_rect.1.saturating_sub(pad);
                    let ow = (prev_rect.0 + prev_rect.2 + pad)
                        .saturating_sub(ox)
                        .min(canvas.info.width);
                    let oh = (prev_rect.1 + prev_rect.3 + pad)
                        .saturating_sub(oy)
                        .min(canvas.info.height);
                    let (nx, ny, nw, nh) = rect;
                    let left = ox.min(nx);
                    let top = oy.min(ny);
                    let right = (ox + ow).max(nx + nw).min(canvas.info.width);
                    let bottom = (oy + oh).max(ny + nh).min(canvas.info.height);
                    return (left, top, right.saturating_sub(left), bottom.saturating_sub(top));
                }
            }
            // Thieu RAM cap buffer: tat cache, ve binh thuong.
            self.drag_cache_pending = false;
            self.drag_cache_active = false;
            self.drag_last_rect = None;
            self.repaint_all = true;
        }

        // Nhia B: blit siêu nhanh moi khung keo.
        if self.drag_cache_active && !self.repaint_all {
            if let Some(drag_slot) = self.dragging.map(|(s, _, _)| s) {
                let app = &self.windows[drag_slot].as_ref().unwrap().app;
                let new_rect = (app.win_x, app.win_y, app.win_w, app.win_h);
                let old_rect = self.drag_last_rect.unwrap_or(new_rect);
                if old_rect != new_rect {
                    canvas.restore_drag_bg_rect(old_rect.0, old_rect.1, old_rect.2, old_rect.3);
                    canvas.blit_drag_window(new_rect.0, new_rect.1);
                    self.drag_last_rect = Some(new_rect);
                    let (ox, oy, ow, oh) = old_rect;
                    let (nx, ny, nw, nh) = new_rect;
                    let left = ox.min(nx);
                    let top = oy.min(ny);
                    let right = (ox + ow).max(nx + nw).min(canvas.info.width);
                    let bottom = (oy + oh).max(ny + nh).min(canvas.info.height);
                    return (left, top, right.saturating_sub(left), bottom.saturating_sub(top));
                }
                return (0, 0, 0, 0);
            }
            self.drag_cache_active = false;
        }
        if !canvas.has_drag_cache() {
            self.drag_cache_pending = false;
            self.drag_cache_active = false;
            self.drag_last_rect = None;
        }

        if self.repaint_all
            || self.focused.is_none()
            || self.menu.visible()
            || self.ctx_menu.visible()
            || self.display_open
            || self.power_dialog_open
            || self.dialogs.len() > 0
            || self.progress.is_some()
            || self.input_dialog.is_some()
            || self.toast.visible
        {
            // Luôn xóa sạch toàn bộ framebuffer vật lý (canvas.info), chứ không chỉ
            // vùng màn hình logic (self.screen_w/self.screen_h). Nếu không, khi đổi
            // độ phân giải sang nhỏ hơn, phần màn hình bên phải / bên dưới vẫn giữ
            // nội dung cũ -> vết rạch, cửa sổ và taskbar bị che mất.
            // Luôn vẽ lại nền trước khi vẽ icon/cửa sổ để không để lại vệt chồng lớp
            // khi kéo cửa sổ, đóng/đóng menu hoặc đổi ngôn ngữ.
            canvas.fill_wallpaper(0, 0, canvas.info.width, canvas.info.height);
            crate::explorer::draw_desktop_icons(canvas, self.selected_icon);
            let t_win = timer::ticks();
            let drag_slot = self.dragging.map(|(s, _, _)| s);
            for &slot in &self.order[..self.count] {
                let window = self.windows[slot].as_mut().unwrap();
                if window.minimized {
                    continue;
                }
                let cap_hover = self.caption_hover.and_then(|(s, c)| (s == slot).then_some(c));
                // Fallback khi không đủ RAM cho cache: cửa sổ đang kéo không vẽ
                // soft_shadow và không bo góc (khung sẽ khôi phục đầy đủ khi thả).
                let is_drag_slot = drag_slot == Some(slot);
                Self::paint_window(canvas, window, fs, !is_drag_slot);
                Self::decorate(canvas, window, self.focused == Some(slot), cap_hover, !is_drag_slot);
            }
            self.taskbar(canvas);
            let unsaved = self
                .windows
                .iter()
                .flatten()
                .any(|w| w.app.notepad.as_ref().map_or(false, |n| n.is_modified));
            self.ctx_menu
                .render(canvas, canvas.info.width, canvas.info.height, fs);
            if self.display_open {
                Self::render_display_dialog(
                    canvas,
                    canvas.info.width,
                    canvas.info.height,
                    self.display_selected,
                    self.display_rescue,
                );
            }
            // Menu he thong (Start Menu) luon duoc ve SAU cua so "Mangan" de
            // hien tren cung (khong bi che khuat) khi cung cung mo.
            let t_menu = timer::ticks();
            self.menu
                .render(canvas, canvas.info.width, canvas.info.height, unsaved);
            if self.power_dialog_open {
                Self::render_power_dialog(
                    canvas,
                    canvas.info.width,
                    canvas.info.height,
                    self.power_dialog_selected,
                );
            }
            if let Some(active) = self.dialogs.current() {
                active.dialog.render(canvas, canvas.info.width, canvas.info.height);
            }
            // Lop noi bat duoc quan ly boi WindowManager.
            if let Some(progress) = self.progress.as_mut() {
                progress.render(canvas, canvas.info.width, canvas.info.height);
            }
            if let Some((_, _, dlg)) = self.input_dialog.as_mut() {
                dlg.render(canvas, canvas.info.width, canvas.info.height);
            }
            self.toast.render(canvas, canvas.info.width, canvas.info.height);
            // Được gián đoạn bởi full repaint (repaint_all) khi dang chay che do blit
            // nhanh: tat drag_cache_active, giu drag_cache_pending neu cua so van dang
            // bi keo de co the chup lai cache o khung ke tiep.
            if self.drag_cache_active {
                self.drag_cache_active = false;
                self.drag_cache_pending = self.dragging.is_some();
            }
            self.repaint_all = false;
            self.menu_dirty_rect = None;
            self.ctx_dirty_rect = None;
            self.menu_open_submenu_pending = false;
            (0, 0, canvas.info.width, canvas.info.height)
        } else {
            let foc_slot = self.focused.unwrap();
            let cap_hover = self.caption_hover.and_then(|(s, c)| (s == foc_slot).then_some(c));
            let window = self.windows[foc_slot].as_mut().unwrap();
            Self::paint_window(canvas, window, fs, false);
            Self::decorate(canvas, window, true, cap_hover, true);
            (
                window.app.win_x,
                window.app.win_y,
                window.app.win_w,
                window.app.win_h,
            )
        }
    }

    fn paint_window(canvas: &mut GuiCanvas, window: &mut Window, fs: &mut Vfs, full: bool) {
        let app = &mut window.app;
        if full && window.restore_rect.is_none() {
            canvas.soft_shadow(app.win_x, app.win_y, app.win_w, app.win_h, crate::theme::RADIUS_WINDOW,
                crate::theme::WINDOW_SHADOW_BLUR, crate::theme::WINDOW_SHADOW_ALPHA);
            canvas.save_corners(app.win_x, app.win_y, app.win_w, app.win_h, &mut window.corners);
        }
        app.render_window(canvas, fs);
    }

    pub fn render_dialog_input_only(&mut self, canvas: &mut GuiCanvas, fs: &mut Vfs) -> (usize, usize, usize, usize) {
        if let Some(slot) = self.focused {
            let cap_hover = self.caption_hover.and_then(|(s, c)| (s == slot).then_some(c));
            let window = self.windows[slot].as_mut().unwrap();
            // The editor's status strip reaches into the rounded corners. Paint
            // fresh window pixels before compositing the saved background once.
            Self::paint_window(canvas, window, fs, false);
            Self::decorate(canvas, window, true, cap_hover, true);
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
