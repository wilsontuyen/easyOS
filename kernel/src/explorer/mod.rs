use crate::ahci::DiskSource;
use crate::block::BlockDevice;
use crate::canvas::GuiCanvas;
use crate::drive_manager::{Drive, DriveFs};
use crate::fat32::Volume;
use crate::i18n;
use crate::install_disk::SECTORS_PER_MIB;
use crate::installer_gui::{self, SetupOutcome};
use crate::log::{self, ExportResult, LogLevel};
use crate::power::Action;
use crate::remote::desktop as remote_desktop;
use crate::ps2::{InputEvent, KeyEvent};
use crate::serial_println;
use crate::system_log::{self, DrivePicker, PICKER_VISIBLE_ROWS, picker_layout, SystemLog};
use crate::text_navigation;
use crate::theme;
use alloc::vec::Vec;
use core::fmt::Write;
use crate::ui::app::{App, AppContext};
use crate::ui::dialogs::InputDialogResult;
use crate::ui::geom::Rect;
use crate::ui::widgets::{Button, ButtonKind, ButtonState, ListView, ListViewEvent, NavDir};
use crate::vfs::{
    File, Metadata, NodeId, Vfs, MAX_DIRECTORY_ENTRIES as MAX_NODES, NAME_CAPACITY as MAX_NAME_LEN,
    PATH_CAPACITY,
};


mod notepad;
pub use notepad::{EasyNotepad, NotepadAction};
mod network_view;
mod desktop;
mod disk_view;
pub use network_view::NetItemProperties;
pub use desktop::{DesktopIcon, draw_desktop_icons, draw_desktop};
pub use disk_view::{DiskInfo, PartitionEntry, DiskPartitionPage, render_disk_partitions};
use disk_view::disk_partition_rows;
use network_view::{NetLevel, NetMenuTarget};

fn explorer_page_rows(win_h: usize) -> usize {
    (win_h.saturating_sub(176) / 28).max(1)
}

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum AppMode {
    Normal,
    CreatingFolder,
    CreatingFile,
    Renaming,
    RenamingComputer,
}

const TAG_NEW_FOLDER: u32 = 1;
const TAG_NEW_FILE: u32 = 2;
const TAG_RENAME: u32 = 3;
const TAG_RENAME_COMPUTER: u32 = 4;

//
// ============================================================================

#[derive(PartialEq, Clone, Copy, Debug)]
pub enum ExplorerView {
    Files,
    Disks,
    DiskPartitions { disk_idx: usize },
}

pub fn draw_button(canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, label: &str) {
    canvas.fill_round_rect(x, y, w, 24, crate::theme::RADIUS_CONTROL, crate::theme::CONTROL_BG);
    canvas.stroke_round_rect(x, y, w, 24, crate::theme::RADIUS_CONTROL, crate::theme::CONTROL_STROKE);
    if w > 8 {
        canvas.fill_rect(x + 3, y + 23, w - 6, 1, crate::theme::CONTROL_STROKE_BOTTOM);
    }
    let txt = crate::i18n::tr(label);
    let tw = GuiCanvas::text_width(txt);
    let pad = if tw + 12 <= w { (w - tw) / 2 } else { 6 };
    canvas.draw_text_clipped(x + pad, y + 4, txt, crate::theme::CONTROL_TEXT, crate::theme::CONTROL_BG, w.saturating_sub(pad + 4));
}

fn format_file_size(size: usize, buf: &mut [u8; 16]) -> &str {
    if size == 0 {
        return "0 B";
    }
    let mut temp = [0u8; 10];
    let mut s = size;
    let mut i = 0;
    while s > 0 && i < temp.len() {
        temp[i] = b'0' + (s % 10) as u8;
        s /= 10;
        i += 1;
    }
    let mut out_len = 0;
    for j in (0..i).rev() {
        buf[out_len] = temp[j];
        out_len += 1;
    }
    buf[out_len] = b' ';
    buf[out_len + 1] = b'B';
    out_len += 2;
    core::str::from_utf8(&buf[..out_len]).unwrap_or("")
}

// Desktop applications.
pub fn render_dialog_input_only(
    canvas: &mut GuiCanvas,
    win_x: usize,
    win_y: usize,
    win_w: usize,
    win_h: usize,
    input_buf: &[u8; MAX_NAME_LEN],
    input_len: usize,
) -> (usize, usize, usize, usize) {
    let dlg_w = 420;
    let dlg_h = 110;
    let dlg_x = win_x + (win_w - dlg_w) / 2;
    let dlg_y = win_y + (win_h - dlg_h) / 2;

    let box_x = dlg_x + 16;
    let box_y = dlg_y + 46;
    let box_w = dlg_w - 32;
    let box_h = 30;

    canvas.fill_round_rect(box_x, box_y, box_w, box_h, crate::theme::RADIUS_CONTROL, crate::theme::NEUTRAL_50);
    canvas.stroke_round_rect(box_x, box_y, box_w, box_h, crate::theme::RADIUS_CONTROL, crate::theme::ACCENT);

    let input_str = core::str::from_utf8(&input_buf[..input_len]).unwrap_or("");
    canvas.draw_text(box_x + 10, box_y + 7, input_str, crate::theme::BLACK, crate::theme::NEUTRAL_50);
    canvas.draw_text(
        box_x + 10 + GuiCanvas::text_width(input_str),
        box_y + 7,
        "_",
        crate::theme::ACCENT,
        crate::theme::NEUTRAL_50,
    );

    (box_x, box_y, box_w, box_h)
}

pub fn render_easy_explorer(
    canvas: &mut GuiCanvas,
    address: &crate::address_bar::AddressBar,
    tree: &crate::directory_tree::DirectoryTree,
    fs: &Vfs,
    current_dir: NodeId,
    children: &[NodeId],
    metas: &[Option<Metadata>; MAX_NODES],
    children_count: usize,
    hovered_idx: Option<usize>,
    pane_hovered: bool,
    list_view: &ListView,
    mode: &AppMode,
    input_buf: &[u8; MAX_NAME_LEN],
    input_len: usize,
    status_msg: &str,
    win_x: usize,
    win_y: usize,
    win_w: usize,
    win_h: usize,
) {
    canvas.fill_rect(win_x, win_y, win_w, win_h, crate::theme::WINDOW_BG);
    canvas.draw_border(win_x, win_y, win_w, win_h, crate::theme::ACCENT_DARK);

    // Thanh tiêu đề màu xanh (có thể kéo thả)
    canvas.fill_rect(win_x, win_y, win_w, 34, crate::theme::ACCENT_DARK);
    let mut name_buf = [0u8; 40];
    let name_len = crate::netwire::write_display_name(&mut name_buf);
    let title = core::str::from_utf8(&name_buf[..name_len]).unwrap_or("[Easy OS]");
    canvas.draw_text(
        win_x + 14,
        win_y + 9,
        title,
        crate::theme::WHITE,
        crate::theme::ACCENT_DARK,
    );

    // Nút Close [X] góc trên bên phải
    let close_x = win_x + win_w - 28;
    let close_y = win_y + 5;
    canvas.fill_rect(close_x, close_y, 22, 22, crate::theme::CRITICAL);
    canvas.draw_text(close_x + 6, close_y + 3, "X", crate::theme::WHITE, crate::theme::CRITICAL);

    // Thanh công cụ gồm 6 nút (có + File [F])
    canvas.fill_rect(win_x + 2, win_y + 34, win_w - 4, 34, crate::theme::TOOLBAR_BG);
    let btn_y = win_y + 39;
    Button::new(1, crate::i18n::tr("+ Thư mục [N]"), ButtonKind::Secondary)
        .with_state(ButtonState::Normal)
        .render(canvas, Rect::new(win_x + 14, btn_y, 110, 24));
    Button::new(2, crate::i18n::tr("+ Tệp [F]"), ButtonKind::Secondary)
        .with_state(ButtonState::Normal)
        .render(canvas, Rect::new(win_x + 128, btn_y, 100, 24));
    Button::new(3, crate::i18n::tr("Đổi tên [R]"), ButtonKind::Secondary)
        .with_state(ButtonState::Normal)
        .render(canvas, Rect::new(win_x + 232, btn_y, 105, 24));
    Button::new(4, crate::i18n::tr("Xóa [D]"), ButtonKind::Secondary)
        .with_state(ButtonState::Normal)
        .render(canvas, Rect::new(win_x + 341, btn_y, 85, 24));
    Button::new(5, crate::i18n::tr("Mở [Enter]"), ButtonKind::Secondary)
        .with_state(ButtonState::Normal)
        .render(canvas, Rect::new(win_x + 430, btn_y, 95, 24));
    Button::new(6, crate::i18n::tr("< Lùi [Bksp]"), ButtonKind::Secondary)
        .with_state(ButtonState::Normal)
        .render(canvas, Rect::new(win_x + 529, btn_y, 125, 24));

    address.render(canvas,fs,current_dir,win_x,win_y,win_w);

    // Danh sách tập tin & thư mục (dùng ListView widget dùng chung).
    let sidebar = crate::directory_tree::width(win_w);
    let list_x = win_x + 14 + sidebar;
    let list_y = win_y + 112;
    let list_w = win_w - 28 - sidebar;
    let list_h = win_h - 160;
    let pane_border = if pane_hovered {
        crate::theme::BLUE_500
    } else {
        crate::theme::NEUTRAL_300
    };
    canvas.fill_rect(list_x, list_y, list_w, list_h, crate::theme::WHITE);
    canvas.draw_border(list_x, list_y, list_w, list_h, pane_border);

    if children_count == 0 {
        canvas.draw_text(
            list_x + 20,
            list_y + 20,
            crate::i18n::tr("(Thư mục trống - Dùng nút '+ Thư mục [N]' hoặc '+ Tệp [F]')"),
            crate::theme::NEUTRAL_400,
            crate::theme::WHITE,
        );
    } else {
        let list_rect = crate::ui::geom::Rect::new(
            list_x + 2,
            list_y + 2,
            list_w.saturating_sub(4),
            list_h.saturating_sub(4),
        );
        list_view.render(canvas, list_rect, |canvas, index, row_rect, is_selected| {
            let metadata = match metas.get(index).copied().flatten() {
                Some(m) => m,
                None => return,
            };
            let is_dir = metadata.is_dir;
            let is_hovered = hovered_idx == Some(index);

            let (row_bg, text_fg) = if is_selected {
                (crate::theme::ACCENT, crate::theme::WHITE)
            } else if is_hovered {
                (crate::theme::ACCENT_SUBTLE, crate::theme::NEUTRAL_800)
            } else {
                (crate::theme::WHITE, crate::theme::NEUTRAL_800)
            };

            canvas.fill_round_rect(
                row_rect.x,
                row_rect.y,
                row_rect.w.saturating_sub(4),
                26,
                crate::theme::RADIUS_CONTROL,
                row_bg,
            );

            if is_dir {
                let icon_bg = crate::theme::CAUTION;
                canvas.fill_rect(row_rect.x + 12, row_rect.y + 5, 18, 14, icon_bg);
                canvas.fill_rect(row_rect.x + 12, row_rect.y + 3, 8, 3, icon_bg);
            } else {
                let icon_bg = crate::theme::ACCENT_LIGHT;
                canvas.fill_rect(row_rect.x + 13, row_rect.y + 3, 15, 17, icon_bg);
                canvas.fill_rect(row_rect.x + 16, row_rect.y + 6, 9, 2, crate::theme::WHITE);
                canvas.fill_rect(row_rect.x + 16, row_rect.y + 10, 9, 2, crate::theme::WHITE);
                canvas.fill_rect(row_rect.x + 16, row_rect.y + 14, 6, 2, crate::theme::WHITE);
            }

            canvas.draw_text(
                row_rect.x + 40,
                row_rect.y + 5,
                metadata.name.text(),
                text_fg,
                row_bg,
            );

            if !is_dir {
                let size = metadata.size as usize;
                let mut sz_buf = [0u8; 16];
                let sz_str = format_file_size(size, &mut sz_buf);
                let tag_fg = if is_selected { crate::theme::SKY_200 } else { crate::theme::NEUTRAL_500 };
                canvas.draw_text(row_rect.x + row_rect.w.saturating_sub(100), row_rect.y + 5, sz_str, tag_fg, row_bg);
            } else {
                let tag_fg = if is_selected { crate::theme::YELLOW_200 } else { crate::theme::NEUTRAL_400 };
                canvas.draw_text(
                    row_rect.x + row_rect.w.saturating_sub(100),
                    row_rect.y + 5,
                    crate::i18n::tr("<Thư mục>"),
                    tag_fg,
                    row_bg,
                );
            }
        });
    }

    tree.render(canvas, fs, Some(current_dir), win_x, win_y, win_w, win_h);

    // Thanh trạng thái
    let status_y = win_y + win_h - 36;
    canvas.fill_rect(win_x + 2, status_y, win_w - 4, 34, crate::theme::NEUTRAL_200);
    canvas.draw_text(
        win_x + 14,
        status_y + 9, crate::i18n::tr(status_msg),
        crate::theme::NEUTRAL_900,
        crate::theme::NEUTRAL_200,
    );

    // Hộp thoại Popup tạo mới / đổi tên
    if *mode != AppMode::Normal {
        let dlg_w = 420;
        let dlg_h = 110;
        let dlg_x = win_x + (win_w - dlg_w) / 2;
        let dlg_y = win_y + (win_h - dlg_h) / 2;

        canvas.drop_shadow(dlg_x, dlg_y, dlg_w, dlg_h);
        canvas.fill_round_rect(dlg_x, dlg_y, dlg_w, dlg_h, crate::theme::RADIUS_WINDOW, crate::theme::WHITE);
        canvas.stroke_round_rect(dlg_x, dlg_y, dlg_w, dlg_h, crate::theme::RADIUS_WINDOW, crate::theme::WINDOW_STROKE_ACTIVE);

        let title = match *mode {
            AppMode::CreatingFolder => crate::i18n::tr("Tạo thư mục mới (Enter = Lưu, Esc = Hủy):"),
            AppMode::CreatingFile => crate::i18n::tr("Tạo tệp văn bản mới (ví dụ note.txt):"),
            AppMode::Renaming => crate::i18n::tr("Đổi tên (Enter = Lưu, Esc = Hủy):"),
            AppMode::RenamingComputer => crate::i18n::tr("Đổi tên máy tính (Enter = Lưu, Esc = Hủy):"),
            AppMode::Normal => "",
        };
        canvas.draw_text(dlg_x + 16, dlg_y + 16, title, crate::theme::NEUTRAL_800, crate::theme::WHITE);

        render_dialog_input_only(canvas, win_x, win_y, win_w, win_h, input_buf, input_len);
    }
}

// ============================================================================
// GIAO DIEN QUAN LY O DIA (This PC / My Computer)
// ============================================================================
/// Vẽ 1 dòng o dia (hard drive) trong danh sach o dia.
/// Số slot cache danh sách thư mục của Explorer (LRU).
const DIR_CACHE_SLOTS: usize = 8;

/// Cache danh sách thư mục DÙNG CHUNG cho mọi cửa sổ Explorer: cùng VFS nên
/// cùng dữ liệu, và đặt ngoài `EasyExplorer` vì `open()` dựng bản tạm
/// `EasyExplorer::new()` trên stack syscall — 8 slot (~56 KiB) trong cấu trúc
/// làm mở BẤT KỲ cửa sổ nào cũng tràn stack (canary 0xa5 đáy stack vỡ, chỉ
/// phát hiện muộn ở yêu cầu tắt/khởi động lại).
static DIR_CACHE: spin::Mutex<[DirCacheSlot; DIR_CACHE_SLOTS]> = spin::Mutex::new([const {
    DirCacheSlot {
        valid: false,
        dir: NodeId::ROOT,
        gen: 0,
        children: [NodeId::ROOT; MAX_NODES],
        metas: [const { None }; MAX_NODES],
        len: 0,
    }
}; DIR_CACHE_SLOTS]);

/// Một slot cache danh sách thư mục: hợp lệ khi `dir` khớp thư mục đang mở
/// và generation cây VFS chưa đổi (tạo/xóa/đổi tên/lưu file/gắn kết đều
/// tăng generation — khóa an toàn của toàn bộ cache).
#[derive(Clone, Copy)]
struct DirCacheSlot {
    valid: bool,
    dir: NodeId,
    gen: u64,
    children: [NodeId; MAX_NODES],
    metas: [Option<Metadata>; MAX_NODES],
    len: usize,
}

pub struct EasyExplorer {
    pub(crate) address: crate::address_bar::AddressBar,
    pub(crate) drives: crate::drive_manager::DriveManager,
    tree: crate::directory_tree::DirectoryTree,
    pub current_dir: NodeId,
    pub selected_idx: usize,
    file_hovered: Option<usize>,
    file_pane_hovered: bool,
    list_start: usize,
    file_scroll: crate::scrollbar::ScrollState,
    /// Danh sách tệp dùng widget ListView dùng chung (src/ui/widgets/list_view.rs):
    /// quản lý chọn dòng, cuộn và thanh cuộn thay cho `list_start`/`file_scroll` thủ công.
    file_list: ListView,
    part_scroll: crate::scrollbar::ScrollState,
    pub(crate) network_view: bool,
    net_level: NetLevel,
    net_peer_ip: [u8; 4],
    net_peer_name: [u8; 32],
    net_peer_name_len: usize,
    net_share: [u8; crate::smb::MAX_SHARE_NAME],
    net_share_len: usize,
    net_subpath: [u8; crate::smb::MAX_PATH_LEN],
    net_subpath_len: usize,
    net_file_name: [u8; MAX_NAME_LEN],
    net_file_name_len: usize,
    net_awaiting_file: bool,
    net_login_open: bool,
    net_login_error_open: bool,
    // True only after Connect is pressed, until SMB returns the result of that
    // attempt. This prevents a stale Error/AuthRequired from a previous attempt
    // from reopening the error dialog while the user is typing.
    net_login_attempt_pending: bool,
    net_login_field: usize,
    net_login_user: [u8; crate::smb::MAX_CRED_LEN],
    net_login_user_len: usize,
    net_login_pass: [u8; crate::smb::MAX_CRED_LEN],
    net_login_pass_len: usize,
    net_login_err: &'static str,
    net_login_err_detail: [u8; 128],
    net_login_err_detail_len: usize,
    last_net_click: Option<usize>,
    selected_peer: usize,
    net_page_start: usize,
    net_hovered: Option<usize>,
    net_pane_hovered: bool,
    net_scroll: crate::scrollbar::ScrollState,
    pub mode: AppMode,
    pub input_buf: [u8; MAX_NAME_LEN],
    pub input_len: usize,
    /// Mục tiêu đang đổi tên (dùng khi on_input_result được gọi cho TAG_RENAME).
    pub pending_rename_target: NodeId,
    pub status_msg: &'static str,
    pub win_x: usize,
    pub win_y: usize,
    pub win_w: usize,
    pub win_h: usize,
    pub is_visible: bool,
    pub notepad: Option<EasyNotepad>,
    pub(crate) system_log: Option<SystemLog>,
    pub(crate) network_probe: Option<NetworkProbeApp>,
    pub(crate) is_setup: bool,
    pub(crate) setup_power: Option<Action>,
    pub network_settings: Option<crate::network_settings::NetworkSettings>,
    item_menu: Option<(usize, usize, bool, usize)>,
    drive_menu: Option<(usize, usize, crate::drive_manager::Drive, usize)>,
    net_menu: Option<(usize, usize, NetMenuTarget, usize)>,
    pub properties: Option<ExplorerProperties>,
    pub drive_properties: Option<DriveVolumeProperties>,
    pub net_properties: Option<NetItemProperties>,
    disk_details_open: bool,
    // --- Easy Explorer: Quan ly o dia ---
    pub view_type: ExplorerView,
    pub disks: Vec<DiskInfo>,
    pub selected_disk: usize,
    pub selected_partition: usize,
    pub current_part_page: Option<DiskPartitionPage>,
    last_disk_click: Option<usize>,
    /// Thế hệ quét toàn cục mà danh sách DiskInfo của cửa sổ đã nạp.
    disks_gen: u64,
    /// ProgressDialog quét ổ đã được hiển thị chưa (tránh gọi show_progress lặp).
    scan_progress_shown: bool,
    // Bộ đệm listing `current_dir` đã chuyển ra static DIR_CACHE dùng chung:
    // trước đây render gọi readdir + stat từng mục MỖI KHUNG HÌNH, MouseMove
    // gọi readdir MỖI SỰ KIỆN — với backend đọc đĩa (EXT/NTFS/Btrfs/HFS) là
    // hàng trăm lần đọc sector/sự kiện → GUI trông như treo máy. Đọc lại chỉ
    // khi đổi thư mục hoặc cây VFS đổi generation (tạo/xóa/đổi tên/lưu file/
    // gắn kết). Cache phải nằm ngoài EasyExplorer để `open()` dựng bản tạm
    // `EasyExplorer::new()` trên stack syscall không tràn.
}
pub struct ExplorerProperties {
    pub target: NodeId,
    pub path: [u8; PATH_CAPACITY],
    pub path_len: usize,
    pub meta: Metadata,
    pub summary: Result<(u64, usize, usize), &'static str>,
}

pub struct DriveVolumeProperties {
    pub drive: crate::drive_manager::Drive,
    pub created: u64,
    pub space: Result<(u64, u64, u64, u32), &'static str>,
}

fn write_grouped_u64(mut n: u64, out: &mut PropertiesLine) {
    use core::fmt::Write;
    let mut digits = [0u8; 20];
    let mut len = 0usize;
    if n == 0 {
        let _ = out.write_str("0");
        return;
    }
    while n > 0 {
        digits[len] = b'0' + (n % 10) as u8;
        n /= 10;
        len += 1;
    }
    for i in (0..len).rev() {
        let ch = [digits[i]];
        let _ = out.write_str(core::str::from_utf8(&ch).unwrap_or("0"));
        if i > 0 && i % 3 == 0 {
            let _ = out.write_str(",");
        }
    }
}

fn format_drive_capacity(bytes: u64, out: &mut PropertiesLine) {
    use core::fmt::Write;
    const KB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        let whole = bytes / GIB;
        let frac = ((bytes % GIB) * 100) / GIB;
        let _ = write!(out, "{}.{:02} GiB (", whole, frac);
    } else if bytes >= MIB {
        let whole = bytes / MIB;
        let frac = ((bytes % MIB) * 100) / MIB;
        let _ = write!(out, "{}.{:02} MiB (", whole, frac);
    } else if bytes >= KB {
        let whole = bytes / KB;
        let frac = ((bytes % KB) * 100) / KB;
        let _ = write!(out, "{}.{:02} KB (", whole, frac);
    } else {
        let _ = write!(out, "{} B (", bytes);
    }
    write_grouped_u64(bytes, out);
    let _ = out.write_str(" byte)");
}

struct PropertiesLine { bytes: [u8; 128], len: usize }
impl PropertiesLine {
    fn new() -> Self { Self { bytes: [0;128], len: 0 } }
    fn as_str(&self) -> &str { core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("") }
}
impl core::fmt::Write for PropertiesLine {
    fn write_str(&mut self, text: &str) -> core::fmt::Result {
        if self.len + text.len() > self.bytes.len() { return Err(core::fmt::Error); }
        self.bytes[self.len..self.len+text.len()].copy_from_slice(text.as_bytes());
        self.len += text.len();
        Ok(())
    }
}

/// Format a validated filesystem timestamp, retaining unknown dates as unknown.
fn format_ts(seconds: u64, buf: &mut [u8; 32]) -> &str {
    if seconds == 0 { return crate::i18n::tr("Chưa có thông tin"); }
    let (year, month, day, hour, minute, second) = crate::timestamp::calendar(seconds);
    let values = [day as u16, month as u16, year, hour as u16, minute as u16, second as u16];
    let mut pos = 0;
    for (i, value) in values.into_iter().enumerate() {
        if i != 0 { buf[pos] = match i {1 | 2 => b'/', 3 => b' ', _ => b':'}; pos += 1; }
        for div in if i == 2 { &[1000, 100, 10, 1][..] } else { &[10, 1][..] } {
            buf[pos] = b'0' + ((value / div) % 10) as u8;
            pos += 1;
        }
    }
    core::str::from_utf8(&buf[..pos]).unwrap_or("")
}

/// Ket qua mot lan quet nen cua he thong nhat ky (tra ve boi poll_system_log).
pub struct SystemLogPoll {
    pub dirty: bool,
    /// Ket qua xuat nhat ky neu buoc 2 hoan tat o khung nay (None neu chua
    /// co yeu cau xuat, hoac dang cho xac nhan ghi de).
    pub export_done: Option<Result<(), &'static str>>,
}

/// Ket qua mot lan poll cua app Thám sát Mạng (tra ve boi poll_network_probe).
pub struct NetworkProbePoll {
    pub dirty: bool,
    /// Ket qua xuat file neu buoc 2 hoan tat o khung nay.
    pub export_done: Option<Result<(), &'static str>>,
}

impl EasyExplorer {
    pub fn new(screen_w: usize, screen_h: usize) -> Self {
        let win_w = 760.min(screen_w.saturating_sub(40));
        let win_h = 520.min(screen_h.saturating_sub(40));
        let win_x = (screen_w - win_w) / 2;
        let win_y = (screen_h - win_h) / 2;

        let mut disks: Vec<DiskInfo> = Vec::new();
        // Mở cửa sổ NGAY: không liệt kê/quét đĩa ở đây. Danh sách DiskInfo được
        // nạp từ lõi quét dùng chung qua begin_drive_scan/poll_drive_scan.
        let devices = crate::drive_manager::scan_devices_vec();
        for d in devices.iter() {
            let (model_str, serial_str) = match d {
                DiskSource::Ata(a) => (
                    core::str::from_utf8(&a.model).unwrap_or("ATA"),
                    core::str::from_utf8(&a.serial).unwrap_or(""),
                ),
                DiskSource::Ahci(a) => (a.model_text(), a.serial_text()),
                DiskSource::Usb(_) => ("USB Mass Storage", ""),
                DiskSource::Nvme(d) => (d.model_text(), d.serial_text()),
            };
            let mut model = [0u8; 40];
            let mb = model_str.as_bytes();
            model[..mb.len().min(40)].copy_from_slice(&mb[..mb.len().min(40)]);
            let mut serial = [0u8; 20];
            let sb = serial_str.as_bytes();
            serial[..sb.len().min(20)].copy_from_slice(&sb[..sb.len().min(20)]);
            disks.push(DiskInfo {
                index: d.index(),
                present: true,
                sectors: d.sectors(),
                size_mib: d.sectors() / SECTORS_PER_MIB as u64,
                model,
                serial,
            });
        }

        Self {
            address: crate::address_bar::AddressBar::new(),
            drives: crate::drive_manager::DriveManager::new(devices, win_h),
            tree: crate::directory_tree::DirectoryTree::new(),
            current_dir: NodeId::ROOT,
            selected_idx: 0,
            file_hovered: None,
            file_pane_hovered: false,
            list_start: 0,
            file_scroll: crate::scrollbar::ScrollState::new(),
            part_scroll: crate::scrollbar::ScrollState::new(),
            network_view: false,
            net_level: NetLevel::Computers,
            net_peer_ip: [0; 4],
            net_peer_name: [0; 32],
            net_peer_name_len: 0,
            net_share: [0; crate::smb::MAX_SHARE_NAME],
            net_share_len: 0,
            net_subpath: [0; crate::smb::MAX_PATH_LEN],
            net_subpath_len: 0,
            net_file_name: [0; MAX_NAME_LEN],
            net_file_name_len: 0,
            net_awaiting_file: false,
            net_login_open: false,
            net_login_error_open: false,
            net_login_attempt_pending: false,
            net_login_field: 0,
            net_login_user: [0; crate::smb::MAX_CRED_LEN],
            net_login_user_len: 0,
            net_login_pass: [0; crate::smb::MAX_CRED_LEN],
            net_login_pass_len: 0,
            net_login_err: "",
            net_login_err_detail: [0; 128],
            net_login_err_detail_len: 0,
            last_net_click: None,
            selected_peer: 0,
            net_page_start: 0,
            net_hovered: None,
            net_pane_hovered: false,
            net_scroll: crate::scrollbar::ScrollState::new(),
            file_list: ListView::new(),
            mode: AppMode::Normal,
            input_buf: [0u8; MAX_NAME_LEN],
            input_len: 0,
            pending_rename_target: NodeId::ROOT,
            status_msg: "Nhấp đúp / Enter: Mở ổ đĩa   |   R: Phân vùng   |   Backspace: RAM",
            win_x,
            win_y,
            win_w,
            win_h,
            is_visible: true,
            notepad: None,
            system_log: None,
            network_probe: None,
            is_setup: false,
            setup_power: None,
            network_settings: None,
            item_menu: None,
            drive_menu: None,
            net_menu: None,
            properties: None,
            drive_properties: None,
            net_properties: None,
            disk_details_open: false,
            view_type: ExplorerView::Disks,
            disks,
            selected_disk: 0,
            selected_partition: 0,
            current_part_page: None,
            last_disk_click: None,
            disks_gen: 0,
            scan_progress_shown: false,
        }
    }
    /// Nhan ket qua tu hop thoai xac nhan (duoc goi boi WindowManager::dispatch_dialog_result).
    pub fn on_dialog_result(&mut self, tag: u32, res: crate::dialog::DialogResult) {
        crate::serial_println!(
            "[DIALOG RESULT] window={} tag={} result={:?}",
            self.win_x * 1000 + self.win_y,
            tag,
            res
        );
        // App luu tag de biet muc dich (VD: TAG_CONFIRM_DELETE) va thuc hien hanh dong khi res == Yes.
    }


    /// Kết quả từ InputDialog (được WindowManager gọi sau khi hộp thoại đóng).
    pub fn on_input_result(
        &mut self,
        tag: u32,
        result: InputDialogResult,
        text: &str,
        fs: &mut Vfs,
        ctx: &mut AppContext,
    ) {
        match tag {
            TAG_NEW_FOLDER => {
                if result == InputDialogResult::Ok && !text.is_empty() {
                    if fs.create_folder(self.current_dir, text).is_none() {
                        self.status_msg = fs.last_error.unwrap_or("Không tạo được thư mục.");
                    } else {
                        self.status_msg = "Đã tạo thư mục mới thành công!";
                        ctx.show_toast("Đã tạo thư mục mới", 2);
                    }
                }
            }
            TAG_NEW_FILE => {
                if result == InputDialogResult::Ok && !text.is_empty() {
                    if fs.create_file(self.current_dir, text, b"").is_none() {
                        self.status_msg = fs.last_error.unwrap_or("Không tạo được tệp.");
                    } else {
                        self.status_msg = "Đã tạo tệp văn bản mới thành công!";
                        ctx.show_toast("Đã tạo tệp văn bản mới", 2);
                    }
                }
            }
            TAG_RENAME => {
                if result == InputDialogResult::Ok && !text.is_empty() {
                    if let Err(err) = fs.rename_node(self.pending_rename_target, text) {
                        self.status_msg = err;
                    } else {
                        self.status_msg = "Đã cập nhật tên!";
                        ctx.show_toast("Đã đổi tên thành công", 2);
                    }
                }
            }
            TAG_RENAME_COMPUTER => {
                if result == InputDialogResult::Ok && !text.is_empty() {
                    match crate::netwire::set_computer_name(text) {
                        Ok(()) => {
                            crate::network::bump_generation();
                            self.status_msg = "Đã đổi tên máy tính thành công!";
                            ctx.show_toast("Đã đổi tên máy tính", 2);
                        }
                        Err(err) => {
                            self.status_msg = err;
                        }
                    }
                }
            }
            _ => {}
        }
    }



    pub fn window_rect(&self) -> (usize, usize, usize, usize) {
        (self.win_x, self.win_y, self.win_w, self.win_h)
    }

    /// Danh sách mục của `current_dir` (đã cache). Chỉ đọc lại khi đổi thư
    /// mục hoặc generation cây VFS thay đổi; lỗi readdir cũng được cache để
    /// backend chậm không bị hỏi lại liên tục. Trả bản sao để handler có thể
    /// vừa dùng vừa mutate self.
    /// Danh sách thư mục hiện tại, chép thẳng vào buffer của người gọi.
    /// Trước đây hàm trả 2 mảng ~5,5 KiB bằng giá trị và chép cả
    /// `DirCacheSlot` ~5,6 KiB ra stack cục bộ — cộng dồn ~16 KiB trên stack
    /// syscall 16 KiB của GUI, tràn ngay khi mở ổ EXT (readdir backend còn
    /// đang chạy dưới). Trả về số mục (`children_count`).
    fn listing(
        &mut self,
        fs: &mut Vfs,
        children: &mut [NodeId; MAX_NODES],
        metas: &mut [Option<Metadata>; MAX_NODES],
    ) -> usize {
        let gen = fs.tree_generation();
        // Tra 8 slot LRU: trúng (đúng thư mục + generation cây VFS chưa đổi)
        // trả ngay từ RAM — chuyển qua lại giữa các ổ/thư mục không readdir/
        // stat lại từ đĩa. Chỉ giữ khóa trong lúc chép, không ôm qua readdir.
        {
            let cache = &mut *DIR_CACHE.lock();
            if let Some(idx) = cache
                .iter()
                .position(|s| s.valid && s.dir == self.current_dir && s.gen == gen)
            {
                let len = cache[idx].len;
                children[..len].copy_from_slice(&cache[idx].children[..len]);
                metas[..len].copy_from_slice(&cache[idx].metas[..len]);
                // Đẩy slot trúng về đầu. copy_within(0..idx, 1) ghi đè slot idx
                // (nếu idx ≥ 1) — dữ liệu đã chép ra buffer người gọi nên dựng
                // lại slot đầu từ đó, không cần bản DirCacheSlot tạm trên stack.
                cache.copy_within(0..idx, 1);
                let s0 = &mut cache[0];
                s0.valid = true;
                s0.dir = self.current_dir;
                s0.gen = gen;
                s0.len = len;
                s0.children[..len].copy_from_slice(&children[..len]);
                s0.children[len..].fill(NodeId::ROOT);
                s0.metas[..len].copy_from_slice(&metas[..len]);
                s0.metas[len..].fill(None);
                return len;
            }
        }
        let count = match fs.readdir(self.current_dir, children) {
            Ok(n) => n,
            Err(err) => {
                self.status_msg = err;
                0
            }
        };
        for (i, meta) in metas.iter_mut().enumerate().take(count) {
            *meta = fs.stat(children[i]).ok();
        }
        // Bình thường hóa phần ngoài count để slot giữ bất biến như bản dựng
        // bằng mảng mới (children = ROOT, metas = None ngoài vùng dữ liệu).
        children[count..].fill(NodeId::ROOT);
        metas[count..].fill(None);
        // Đẩy tất cả sang phải một slot, bỏ slot cuối (lâu nhất không dùng).
        {
            let cache = &mut *DIR_CACHE.lock();
            cache.copy_within(0..DIR_CACHE_SLOTS - 1, 1);
            let s0 = &mut cache[0];
            s0.valid = true;
            s0.dir = self.current_dir;
            s0.gen = gen;
            s0.children = *children;
            s0.metas = *metas;
            s0.len = count;
        }
        count
    }

    fn enter_directory(&mut self, directory: NodeId, fs: &mut Vfs) {
        // Thư mục đã nằm trong cache hợp lệ (generation khớp) → bỏ qua
        // load_directory (một lần readdir thừa trên đĩa); listing của nó
        // cũng đã sẵn sàng trong cache.
        let gen = fs.tree_generation();
        let cached = DIR_CACHE
            .lock()
            .iter()
            .any(|s| s.valid && s.dir == directory && s.gen == gen);
        if !cached {
            if let Err(err) = fs.load_directory(directory) {
                self.status_msg = err;
                return;
            }
        }
        self.current_dir = directory;
        self.selected_idx = 0;
        self.list_start = 0;
        self.address.close();
        self.status_msg = "Đã mở thư mục.";
    }

    fn follow_address(&mut self,fs:&mut Vfs)->Result<(),&'static str>{
        let path=self.address.text();
        if let Some(after)=path.strip_prefix('<'){
            let end=after.find('>').ok_or("Đường dẫn ổ đĩa phải có dạng <A1>/thư mục.")?;
            let prefix=&path[..end+2];
            if fs.mounted_root(prefix).is_none(){
                let code=crate::partitions::Code::parse(&after[..end])?;
                let drive=self.drives.find(code)?;
                Self::mount_drive(fs, drive)?;
            }
        }
        let directory=fs.lookup_path(self.current_dir,path)?;
        if !fs.stat(directory)?.is_dir{return Err("Đường dẫn trỏ đến tệp, không phải thư mục.");}
        self.enter_directory(directory,fs);
        crate::serial_println!("[PATH] navigated node={}",directory);
        Ok(())
    }

    fn open_file(&mut self, target: NodeId, fs: &mut Vfs, ctx: &mut AppContext) {
        let Ok(meta) = fs.stat(target) else { return; };
        if !meta.is_dir && crate::win32::is_exe_filename(meta.name.text()) {
            self.status_msg = match crate::win32::execute_pe_from_vfs(target, fs, ctx) {
                Ok(msg) => msg,
                Err(err) => err,
            };
            return;
        }
        if !meta.is_dir && crate::bie_loader::is_bie_filename(meta.name.text()) {
            self.status_msg = match crate::bie_loader::execute_bie_from_vfs(target, fs, ctx) {
                Ok(msg) => msg,
                Err(err) => err,
            };
            return;
        }
        match EasyNotepad::open(target, fs, self.win_x, self.win_y, self.win_w, self.win_h) {
            Ok(note) => self.notepad = Some(note),
            Err(err) => self.status_msg = err,
        }
    }

    fn begin_rename(&mut self, target: NodeId, fs: &mut Vfs, ctx: &mut AppContext) {
        match fs.stat(target) {
            Ok(meta) => {
                let name = meta.name.text();
                self.pending_rename_target = target;
                ctx.open_input_dialog(
                    TAG_RENAME,
                    crate::i18n::tr("Đổi tên"),
                    crate::i18n::tr("Tên mới:"),
                    name,
                );
                self.status_msg = "Đang đổi tên...";
            }
            Err(err) => self.status_msg = err,
        }
    }

    fn begin_rename_computer(&mut self, ctx: &mut AppContext) {
        let mut tmp = [0u8; 40];
        let n = crate::netwire::copy_computer_name(&mut tmp).min(MAX_NAME_LEN - 1);
        let name = core::str::from_utf8(&tmp[..n]).unwrap_or("");
        ctx.open_input_dialog(
            TAG_RENAME_COMPUTER,
            crate::i18n::tr("Đổi tên máy tính"),
            crate::i18n::tr("Tên máy tính mới:"),
            name,
        );
        self.status_msg = "Nhập tên máy tính mới (Enter = Lưu, Esc = Hủy)...";
    }
    pub(crate) fn begin_rename_computer_pub(&mut self, ctx: &mut AppContext) {
        self.begin_rename_computer(ctx);
    }

    fn go_parent(&mut self, fs: &mut Vfs) {
        if fs.is_root(self.current_dir) {
            self.view_type = ExplorerView::Disks;
            self.last_disk_click = None;
            self.status_msg = "Nhấp đúp / Enter: Mở ổ đĩa   |   R: Phân vùng";
        } else {
            match fs.parent(self.current_dir){Ok(parent)=>self.enter_directory(parent,fs),Err(err)=>self.status_msg=err}
        }
    }

    fn validate_directory(&mut self, fs: &Vfs) -> bool {
        if fs.stat(self.current_dir).is_ok_and(|meta|meta.is_dir) {
            return false;
        }
        self.current_dir = NodeId::ROOT;
        self.selected_idx = 0;
        self.list_start = 0;
        self.mode = AppMode::Normal;
        self.address.close();
        self.input_len = 0;
        self.status_msg = "Thư mục đã bị xóa/thay thế. Đã quay về Gốc.";
        true
    }

    pub fn handle_event(
        &mut self,
        event: InputEvent,
        fs: &mut Vfs,
        ctx: &mut AppContext,
        need_window_redraw: &mut bool,
        need_input_only_redraw: &mut bool,
        _need_cursor_redraw: &mut bool,
    ) {
        // Quản lý ProgressDialog cho quét ổ nền (chỉ áp dụng cho cửa sổ Máy tính / Explorer,
        // không áp dụng cho Cài đặt, Nhật ký, Mạng hay Ghi chú).
        if !self.is_setup
            && self.system_log.is_none()
            && self.network_probe.is_none()
            && self.network_settings.is_none()
            && self.notepad.is_none()
        {
            let scan = crate::drive_manager::scan_state();
            match scan {
                crate::drive_manager::ScanState::Scanning { part_done, part_total, .. } => {
                    let pct = if part_total > 0 { (part_done * 100) / part_total } else { 0 };
                    if !self.scan_progress_shown {
                        ctx.show_progress("Đang quét ổ đĩa", "Đang quét phân vùng…");
                        self.scan_progress_shown = true;
                    }
                    ctx.set_progress(pct as u32);
                }
                _ => {
                    if self.scan_progress_shown {
                        ctx.close_progress();
                        self.scan_progress_shown = false;
                    }
                }
            }
        }

        // Cửa sổ "Mạng" (Kind::Network): xử lý độc lập như cửa sổ thường (KHÔNG modal).
        // Bỏ qua click trái/phải trên thanh tiêu đề (my < self.win_y + 34) để WindowManager
        // xử lý kéo thả và các nút _ / □ / X; luôn return để không bao giờ rơi xuống cây ổ đĩa ẩn.
        if let Some(dlg) = self.network_settings.as_mut() {
            if matches!(
                event,
                InputEvent::MouseLeftClick(_, my) | InputEvent::MouseRightClick(_, my)
                    if my < self.win_y + 34
            ) {
                return;
            }
            let action = dlg.handle(
                event,
                self.win_x,
                self.win_y + crate::theme::TITLE_BAR_H,
                self.win_w,
                self.win_h.saturating_sub(crate::theme::TITLE_BAR_H),
                fs,
            );
            match action {
                crate::network_settings::Action::Close => {
                    self.network_settings = None;
                    *need_window_redraw = true;
                }
                crate::network_settings::Action::Browse => {
                    self.open_my_network_pub();
                    self.network_settings = None;
                    *need_window_redraw = true;
                }
                crate::network_settings::Action::OpenWifi => {
                    let msg = match crate::network::try_load_wifi_firmware(fs) {
                        Ok(_fw) => match crate::network::wifi_ensure_scan_on_open() {
                            Ok(true) => "Đang quét các mạng Wi-Fi 2.4 GHz & 5 GHz...",
                            Ok(false) => "",
                            Err(err) => err,
                        },
                        Err(err) => err,
                    };
                    dlg.enter_wifi_view();
                    dlg.set_notice(msg);
                    *need_window_redraw = true;
                }
                crate::network_settings::Action::RescanWifi => {
                    let msg = match crate::network::try_load_wifi_firmware(fs) {
                        Ok(_fw) => match crate::network::wifi_start_scan() {
                            Ok(()) => "Đang quét các mạng Wi-Fi 2.4 GHz & 5 GHz...",
                            Err(err) => err,
                        },
                        Err(err) => err,
                    };
                    dlg.enter_wifi_view();
                    dlg.set_notice(msg);
                    *need_window_redraw = true;
                }
                crate::network_settings::Action::None => {
                    if matches!(
                        event,
                        InputEvent::Key(_)
                            | InputEvent::MouseLeftClick(_, _)
                            | InputEvent::MouseWheel(_, _, _)
                    ) {
                        *need_window_redraw = true;
                    }
                }
            }
            return;
        }

        if self.properties.is_some()
            || self.disk_details_open
            || self.drive_properties.is_some()
            || self.net_properties.is_some()
        {
            match event {
                InputEvent::Key(KeyEvent::Esc) => {
                    self.properties = None;
                    self.drive_properties = None;
                    self.net_properties = None;
                    self.disk_details_open = false;
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Enter) => {
                    self.properties = None;
                    self.drive_properties = None;
                    self.net_properties = None;
                    self.disk_details_open = false;
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    let (x, y, w, h) = self.properties_rect();
                    if ((x+w-30..x+w-6).contains(&mx) && (y+5..y+29).contains(&my))
                        || ((x+w-148..x+w-18).contains(&mx) && (y+h-44..y+h-14).contains(&my)) {
                        self.properties = None;
                        self.drive_properties = None;
                        self.net_properties = None;
                        self.disk_details_open = false;
                        *need_window_redraw = true;
                    }
                    return;
                }
                _ => return,
            }
        }
        if let Some((menu_x, menu_y, target, sel_row)) = self.net_menu {
            const NW: usize = 214;
            const NH: usize = 115;
            match event {
                InputEvent::MouseMove(mx, my) => {
                    if (menu_x..menu_x + NW).contains(&mx) && (menu_y + 8..menu_y + NH - 8).contains(&my) {
                        let r = ((my - (menu_y + 8)) / 33).min(2);
                        if r != sel_row {
                            self.net_menu = Some((menu_x, menu_y, target, r));
                            *need_window_redraw = true;
                        }
                    }
                    return;
                }
                InputEvent::Key(KeyEvent::Esc) => {
                    self.net_menu = None;
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Down) => {
                    self.net_menu = Some((menu_x, menu_y, target, (sel_row + 1) % 3));
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Up) => {
                    self.net_menu = Some((menu_x, menu_y, target, (sel_row + 2) % 3));
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Enter) => {
                    self.net_menu = None;
                    *need_window_redraw = true;
                    self.exec_net_menu_choice(sel_row, target);
                    return;
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    self.net_menu = None;
                    *need_window_redraw = true;
                    if (menu_x..menu_x + NW).contains(&mx) && (menu_y + 8..menu_y + NH - 8).contains(&my) {
                        let choice = ((my - (menu_y + 8)) / 33).min(2);
                        self.exec_net_menu_choice(choice, target);
                    }
                    return;
                }
                InputEvent::MouseRightClick(_, _) => {
                    self.net_menu = None;
                    *need_window_redraw = true;
                }
                InputEvent::MouseLeftUp(_, _) => {
                    self.tree.pointer_up();
                    self.drives.on_up();
                    self.file_scroll.on_up();
                    self.part_scroll.on_up();
                    self.net_scroll.on_up();
                    return;
                }
                _ => return,
            }
        }
        if let Some((menu_x, menu_y, drive, sel_row)) = self.drive_menu {
            const DW: usize = 214;
            const DH: usize = 115;
            match event {
                InputEvent::MouseMove(mx, my) => {
                    if (menu_x..menu_x + DW).contains(&mx) && (menu_y + 8..menu_y + DH - 8).contains(&my) {
                        let r = ((my - (menu_y + 8)) / 33).min(2);
                        if r != sel_row {
                            self.drive_menu = Some((menu_x, menu_y, drive, r));
                            *need_window_redraw = true;
                        }
                    }
                    return;
                }
                InputEvent::Key(KeyEvent::Esc) => {
                    self.drive_menu = None;
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Down) => {
                    self.drive_menu = Some((menu_x, menu_y, drive, (sel_row + 1) % 3));
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Up) => {
                    self.drive_menu = Some((menu_x, menu_y, drive, (sel_row + 2) % 3));
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Enter) => {
                    self.drive_menu = None;
                    *need_window_redraw = true;
                    self.exec_drive_menu_choice(sel_row, drive, fs);
                    return;
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    self.drive_menu = None;
                    *need_window_redraw = true;
                    if (menu_x..menu_x + DW).contains(&mx) && (menu_y + 8..menu_y + DH - 8).contains(&my) {
                        let choice = ((my - (menu_y + 8)) / 33).min(2);
                        self.exec_drive_menu_choice(choice, drive, fs);
                    }
                    return;
                }
                InputEvent::MouseRightClick(_, _) => {
                    self.drive_menu = None;
                    *need_window_redraw = true;
                }
                InputEvent::MouseLeftUp(_, _) => {
                    self.tree.pointer_up();
                    self.drives.on_up();
                    self.file_scroll.on_up();
                    self.part_scroll.on_up();
                    self.net_scroll.on_up();
                    return;
                }
                _ => return,
            }
        }
        if self.validate_directory(fs) {
            *need_window_redraw = true;
        }
        if self.is_setup {
            let setup = installer_gui::singleton_mut();
            let outcome = match event {
                InputEvent::Key(key) => setup.handle_key(key, self.win_h),
                InputEvent::MouseLeftClick(mx, my) => {
                    setup.handle_click(mx, my, self.win_x, self.win_y, self.win_w, self.win_h)
                }
                InputEvent::MouseRightClick(mx, my) => {
                    setup.handle_right_click(mx, my, self.win_x, self.win_y, self.win_w, self.win_h);
                    SetupOutcome::Continue
                }
                InputEvent::MouseMove(mx, my) => {
                    setup.handle_hover(mx, my, self.win_x, self.win_y, self.win_w, self.win_h);
                    SetupOutcome::Continue
                }
                _ => SetupOutcome::Continue,
            };
            match outcome {
                SetupOutcome::Continue => {}
                SetupOutcome::Close => self.is_setup = false,
                SetupOutcome::Power(action) => self.setup_power = Some(action),
            }
            *need_window_redraw = true;
            return;
        }
        if let Some(ref mut viewer) = self.system_log {
            match event {
                InputEvent::MouseLeftUp(_, _) => {
                    viewer.handle_up();
                    return;
                }
                InputEvent::MouseMove(mx, my) => {
                    if viewer.handle_move(mx, my, self.win_x, self.win_y, self.win_w, self.win_h) {
                        *need_window_redraw = true;
                    }
                    return;
                }
                _ => {}
            }
            let close = match event {
                InputEvent::Key(key) => viewer.handle_key(key, self.win_w, self.win_h),
                InputEvent::MouseLeftClick(mx, my) => viewer.handle_click(mx, my, self.win_x, self.win_y, self.win_w, self.win_h),
                InputEvent::MouseWheel(_, _, delta) => {
                    for _ in 0..delta.unsigned_abs() as usize * 3 {
                        viewer.handle_key(if delta < 0 { KeyEvent::Up } else { KeyEvent::Down }, self.win_w, self.win_h);
                    }
                    false
                }
                _ => false,
            };
            // Buoc 1 cua xuat nhat ky: yeu cau da luu o SystemLog -> hien
            // ProgressDialog ngay de UI ve duoc truoc khi I/O o USB chay o buoc 2
            // (WindowManager::poll_background -> poll_system_log).
            if viewer.export_requested() {
                ctx.show_progress(crate::i18n::tr("Xuất nhật ký"), "Đang ghi ra ổ USB...");
            }
            if close { self.system_log = None; }
            *need_window_redraw = true;
            return;
        }

        // Cửa sổ "Thám sát Mạng" (Network Prober): xử lý sự kiện như SystemLog.
        if let Some(ref mut viewer) = self.network_probe {
            match event {
                InputEvent::MouseLeftUp(_, _) => {
                    viewer.handle_up();
                    return;
                }
                InputEvent::MouseMove(mx, my) => {
                    if viewer.handle_move(mx, my, self.win_x, self.win_y, self.win_w, self.win_h) {
                        *need_window_redraw = true;
                    }
                    return;
                }
                _ => {}
            }
            let close = match event {
                InputEvent::Key(key) => viewer.handle_key(key, self.win_w, self.win_h),
                InputEvent::MouseLeftClick(mx, my) => viewer.handle_click(mx, my, self.win_x, self.win_y, self.win_w, self.win_h),
                InputEvent::MouseWheel(_, _, delta) => {
                    for _ in 0..delta.unsigned_abs() as usize * 3 {
                        viewer.handle_key(if delta < 0 { KeyEvent::Up } else { KeyEvent::Down }, self.win_w, self.win_h);
                    }
                    false
                }
                _ => false,
            };
            if viewer.export_requested() {
                ctx.show_progress(crate::i18n::tr("Xuất nhật ký mạng"), "Đang ghi ra ổ USB...");
            }
            if close { self.network_probe = None; }
            *need_window_redraw = true;
            return;
        }

        // 1. Nếu đang mở Easy Notepad: ủy quyền sự kiện cho Notepad
        if let Some(ref mut notepad) = self.notepad {
            match event {
                InputEvent::MouseLeftUp(_, _) => {
                    notepad.handle_mouse_up();
                }
                InputEvent::MouseMove(mx, my) => {
                    if notepad.handle_mouse_move(mx, my) {
                        *need_window_redraw = true;
                    }
                }
                InputEvent::MouseWheel(_, _, delta) => {
                    let total = text_navigation::position(&notepad.buffer[..notepad.buffer_len],
                        notepad.text_columns(), notepad.buffer_len).0 + 1;
                    notepad.scroll_row = crate::scrollbar::wheel(notepad.scroll_row, delta, total, notepad.text_rows());
                    *need_window_redraw = true;
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    match notepad.handle_mouse_click(mx, my, fs) {
                        NotepadAction::Close => {
                            self.notepad = None;
                            self.status_msg = "Đã đóng Ghi chú, quay lại Trình quản lý tệp.";
                            *need_window_redraw = true;
                        }
                        NotepadAction::RedrawFullWindow => {
                            *need_window_redraw = true;
                        }
                        NotepadAction::RedrawTextOnly => {
                            *need_input_only_redraw = true;
                        }
                        NotepadAction::None => {}
                    }
                }
                InputEvent::Key(key) => {
                    match notepad.handle_key(key, fs) {
                        NotepadAction::Close => {
                            self.notepad = None;
                            self.status_msg = "Đã đóng Ghi chú, quay lại Trình quản lý tệp.";
                            *need_window_redraw = true;
                        }
                        NotepadAction::RedrawFullWindow => {
                            *need_window_redraw = true;
                        }
                        NotepadAction::RedrawTextOnly => {
                            *need_input_only_redraw = true;
                        }
                        NotepadAction::None => {}
                    }
                }
                _ => {}
            }
            return;
        }

        if matches!(event, InputEvent::MouseLeftUp(_, _)) {
            self.tree.pointer_up();
            self.drives.on_up();
            self.file_scroll.on_up();
            self.part_scroll.on_up();
            self.net_scroll.on_up();
        }

        if (self.view_type == ExplorerView::Files && self.mode == AppMode::Normal
            && !self.address.editing && self.item_menu.is_none() && self.drive_menu.is_none() && self.net_menu.is_none())
            || (self.view_type == ExplorerView::Disks && !self.drives.modal() && !self.drives.scan_busy() && !self.net_login_open && !self.net_login_error_open && self.drive_menu.is_none() && self.net_menu.is_none()) {
            if let InputEvent::MouseMove(mx, my) = event {
                *need_window_redraw |= self.tree.pointer_move(
                    mx, my, self.win_x, self.win_y, self.win_w, self.win_h,
                );
            }
            if let InputEvent::MouseWheel(mx, my, delta) = event {
                let width = crate::directory_tree::width(self.win_w);
                if (self.win_x + 14..self.win_x + 14 + width).contains(&mx)
                    && (self.win_y + 112..self.win_y + self.win_h - 48).contains(&my)
                {
                    self.tree.scroll(delta, self.win_h);
                    *need_window_redraw = true;
                    return;
                }
            }
            if matches!(event, InputEvent::MouseLeftClick(_, _) | InputEvent::MouseRightClick(_, _)) {
                let selected = if self.view_type == ExplorerView::Files {
                    Some(self.current_dir)
                } else {
                    None
                };
                self.tree.refresh(fs, &mut self.drives, selected, self.win_h);
            }
            match self.tree.handle(event, self.win_x, self.win_y, self.win_w, self.win_h) {
                crate::directory_tree::Action::None => {},
                crate::directory_tree::Action::Consumed => { *need_window_redraw = true; return; },
                crate::directory_tree::Action::Disks => {
                    self.network_view = false;
                    self.view_type = ExplorerView::Disks; *need_window_redraw = true; return;
                },
                crate::directory_tree::Action::Network(peer) => {
                    self.network_view = true;
                    self.net_level = NetLevel::Computers;
                    self.last_net_click = None;
                    self.view_type = ExplorerView::Disks;
                    if let Some(idx) = peer {
                        self.selected_peer = idx as usize;
                    }
                    self.status_msg = "Nhấp đúp / Enter: Mở máy tính xem thư mục chia sẻ  |  S: Quét lại  |  N: Đổi tên";
                    *need_window_redraw = true;
                    return;
                },
                crate::directory_tree::Action::OpenPeer(idx) => {
                    self.open_peer_by_index(idx as usize);
                    *need_window_redraw = true;
                    return;
                },
                crate::directory_tree::Action::Open(node) => {
                    self.network_view = false;
                    self.tree.set_active_network(false);
                    self.enter_directory(node, fs); self.view_type = ExplorerView::Files;
                    serial_println!("[TREE] opened node={}", node);
                    *need_window_redraw = true; return;
                },
                crate::directory_tree::Action::OpenDrive(dref) => {
                    self.network_view = false;
                    self.tree.set_active_network(false);
                    if let Some(drive) = dref.to_drive(&self.drives) {
                        self.open_drive(drive, fs);
                    } else {
                        self.status_msg = "Không tìm thấy ổ đĩa.";
                    }
                    *need_window_redraw = true; return;
                },
                crate::directory_tree::Action::ExpandDrive(dref) => {
                    if let Some(drive) = dref.to_drive(&self.drives) {
                        match Self::mount_drive(fs, drive) {
                            Ok(root) => self.tree.expand_node(root),
                            Err(err) => {
                                self.status_msg = err;
                                self.drives.status = err;
                            }
                        }
                    } else {
                        self.status_msg = "Không tìm thấy ổ đĩa.";
                    }
                    *need_window_redraw = true; return;
                },
                crate::directory_tree::Action::ContextDrive(dref, mx, my) => {
                    if let Some(drive) = dref.to_drive(&self.drives) {
                        self.open_drive_menu(drive, mx, my);
                    } else {
                        self.status_msg = "Không tìm thấy ổ đĩa.";
                    }
                    *need_window_redraw = true; return;
                },
                crate::directory_tree::Action::ContextNode(node, mx, my) => {
                    if node != NodeId::ROOT && fs.is_root(node) {
                        if let Some((disk, start)) = fs.mount_key(node) {
                            if let Some(drive) = self.drives.find_by_key(disk.index(), start) {
                                self.open_drive_menu(drive, mx, my);
                            }
                        }
                    }
                    *need_window_redraw = true; return;
                },
                crate::directory_tree::Action::ContextPeer(idx, mx, my) => {
                    self.open_net_menu(NetMenuTarget::Computer(idx as usize), mx, my);
                    *need_window_redraw = true; return;
                },
            }
        }

        // 3. Nếu đang xem o dia / phan vung / mang LAN: chuyen xu ly sang handle_disk_event
        if self.view_type != ExplorerView::Files {
            self.handle_disk_event(event, fs, ctx, need_window_redraw, need_input_only_redraw);
            return;
        }
        if let InputEvent::MouseMove(mx, my) = event {
            // Dùng bộ đệm listing: readdir cho MỖI sự kiện chuột với backend
            // đọc đĩa (EXT/NTFS...) từng làm GUI trông như treo máy.
            let mut children = [NodeId::ROOT; MAX_NODES];
            let mut metas = [const { None }; MAX_NODES];
            let children_count = self.listing(fs, &mut children, &mut metas);
            let rows = explorer_page_rows(self.win_h);
            let sidebar = crate::directory_tree::width(self.win_w);
            let list_x = self.win_x + 14 + sidebar;
            let list_y = self.win_y + 112;
            let list_w = self.win_w - 28 - sidebar;
            let sb_x = list_x + list_w.saturating_sub(15);
            if self.mode == AppMode::Normal && self.item_menu.is_none() {
                let (moved, hover_changed) = self.file_scroll.on_move(
                    mx, my, sb_x, list_y + 2, self.win_h.saturating_sub(164), self.list_start, children_count, rows,
                );
                if let Some(next) = moved {
                    self.list_start = next;
                    self.file_hovered = None;
                    *need_window_redraw = true;
                    return;
                }
                if self.file_scroll.dragging {
                    if hover_changed {
                        *need_window_redraw = true;
                    }
                    return;
                }
                let in_pane = (list_x..list_x + list_w).contains(&mx)
                    && (list_y..list_y + self.win_h - 160).contains(&my);
                let hovered = if in_pane && mx < sb_x && my >= list_y + 8 {
                    let vis = (my - (list_y + 8)) / 28;
                    let idx = self.list_start + vis;
                    (vis < rows).then_some(idx)
                } else {
                    None
                };
                if self.file_hovered != hovered || self.file_pane_hovered != in_pane || hover_changed {
                    self.file_hovered = hovered;
                    self.file_pane_hovered = in_pane;
                    *need_window_redraw = true;
                }
            }
            return;
        }

        if self.mode==AppMode::Normal && self.item_menu.is_none(){
            match self.address.handle(event,fs,self.current_dir,self.win_x,self.win_y,self.win_w,&mut self.status_msg){
                crate::address_bar::Action::None=>{},
                crate::address_bar::Action::Consumed=>{*need_window_redraw=true;return;},
                crate::address_bar::Action::Navigate=>{
                    if let Err(err)=self.follow_address(fs){self.status_msg=err;}
                    *need_window_redraw=true;return;
                }
            }
        }

        // 2. Nếu đang ở màn hình Desktop / Easy Explorer
        let mut children = [NodeId::ROOT; MAX_NODES];
        let mut metas = [const { None }; MAX_NODES];
        let children_count = self.listing(fs, &mut children, &mut metas);
        if self.selected_idx >= children_count && children_count > 0 {
            self.selected_idx = children_count - 1;
        }

        if let Some((menu_x, menu_y, has_item, selected_row)) = self.item_menu {
            const EW: usize = 198;
            let count = if has_item { 6 } else { 7 };
            let menu_h = if has_item { 214 } else { 247 };
            match event {
                InputEvent::Key(KeyEvent::Esc) => {
                    self.item_menu = None;
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Down) => {
                    self.item_menu = Some((menu_x, menu_y, has_item, (selected_row + 1) % count));
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Up) => {
                    self.item_menu = Some((menu_x, menu_y, has_item, (selected_row + count - 1) % count));
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    self.item_menu = None;
                    *need_window_redraw = true;
                    if (menu_x..menu_x + EW).contains(&mx) && (menu_y + 8..menu_y + menu_h - 8).contains(&my) {
                        let choice = (my - (menu_y + 8)) / 33;
                        self.exec_item_menu_choice(choice, has_item, &children, children_count, fs, ctx);
                    }
                    return;
                }
                InputEvent::Key(KeyEvent::Enter) => {
                    self.item_menu = None;
                    *need_window_redraw = true;
                    self.exec_item_menu_choice(selected_row, has_item, &children, children_count, fs, ctx);
                    return;
                }
                InputEvent::MouseRightClick(_, _) => {
                    self.item_menu = None;
                    // Fall through to open at new position
                }
                _ => return,
            }
        }

        match event {
            InputEvent::MouseLeftUp(_, _) => { self.file_scroll.on_up(); return; }
            InputEvent::MouseWheel(mx, my, delta) => {
                let sidebar = crate::directory_tree::width(self.win_w);
                let left = self.win_x + 14 + sidebar;
                let list_w = self.win_w - 28 - sidebar;
                if self.mode == AppMode::Normal && !self.address.editing
                    && (left..self.win_x + self.win_w - 14).contains(&mx)
                    && (self.win_y + 112..self.win_y + self.win_h - 48).contains(&my) {
                    self.list_start = crate::scrollbar::wheel(self.list_start, delta,
                        children_count, explorer_page_rows(self.win_h));
                    self.file_pane_hovered = true;
                    self.file_hovered = if mx < left + list_w.saturating_sub(16) && my >= self.win_y + 120 {
                        let vis = (my - (self.win_y + 120)) / 28;
                        (vis < explorer_page_rows(self.win_h)).then_some(self.list_start + vis)
                    } else {
                        None
                    };
                    *need_window_redraw = true;
                }
                return;
            }
            InputEvent::MouseRightClick(mx, my) => {
                if self.is_visible && self.mode == AppMode::Normal {
                    let sidebar = crate::directory_tree::width(self.win_w);
                    let list_x = self.win_x + 14 + sidebar;
                    let list_y = self.win_y + 112;
                    let list_w = self.win_w - 28 - sidebar;
                    if mx >= list_x && mx <= list_x + list_w && my >= list_y && my <= list_y + self.win_h - 160 {
                        let mut hit_item = false;
                        if my >= list_y + 8 {
                            let visible_row = (my - (list_y + 8)) / 28;
                            let clicked_row = self.list_start + visible_row;
                            if visible_row < explorer_page_rows(self.win_h) && clicked_row < children_count {
                                self.selected_idx = clicked_row;
                                hit_item = true;
                            }
                        }
                        let menu_h = if hit_item { 214 } else { 247 };
                        let px = mx.min((self.win_x + self.win_w).saturating_sub(204));
                        let py = my.min((self.win_y + self.win_h).saturating_sub(menu_h));
                        self.item_menu = Some((px, py, hit_item, 0));
                        serial_println!("[CTX MENU] explorer hit_item={} x={} y={}", hit_item, px, py);
                        *need_window_redraw = true;
                    }
                }
            }
            InputEvent::MouseLeftClick(mx, my) => {
                // A. Nếu cửa sổ Explorer đang mở: kiểm tra tương tác cửa sổ
                if self.is_visible {
                    // Tương tác thanh công cụ Explorer qua widget Button.
                    if self.mode == AppMode::Normal {
                        let btn_y = self.win_y + 39;
                        let btn_h = 24;
                        let btns = [
                            (1u32, Rect::new(self.win_x + 14, btn_y, 110, btn_h)),
                            (2u32, Rect::new(self.win_x + 128, btn_y, 100, btn_h)),
                            (3u32, Rect::new(self.win_x + 232, btn_y, 105, btn_h)),
                            (4u32, Rect::new(self.win_x + 341, btn_y, 85, btn_h)),
                            (5u32, Rect::new(self.win_x + 430, btn_y, 95, btn_h)),
                            (6u32, Rect::new(self.win_x + 529, btn_y, 125, btn_h)),
                        ];
                        let mut clicked = None;
                        for (id, rect) in btns.iter() {
                            let mut b = Button::new(*id, "", ButtonKind::Secondary);
                            if b.on_event(event, *rect).event.is_some() {
                                clicked = Some(*id);
                                break;
                            }
                        }
                        if let Some(id) = clicked {
                            match id {
                                1 => {
                                    ctx.open_input_dialog(
                                        TAG_NEW_FOLDER,
                                        crate::i18n::tr("Tạo thư mục mới"),
                                        crate::i18n::tr("Tên thư mục:"),
                                        "",
                                    );
                                    self.status_msg = "Đang nhập tên thư mục mới...";
                                }
                                2 => {
                                    ctx.open_input_dialog(
                                        TAG_NEW_FILE,
                                        crate::i18n::tr("Tạo tệp văn bản mới"),
                                        crate::i18n::tr("Tên tệp:"),
                                        "note.txt",
                                    );
                                    self.status_msg = "Đang nhập tên tệp văn bản (.txt)...";
                                }
                                3 => {
                                    if children_count > 0 {
                                        let target = children[self.selected_idx];
                                        self.begin_rename(target, fs, ctx);
                                    }
                                }
                                4 => {
                                    if children_count > 0 {
                                        let target = children[self.selected_idx];
                                        self.status_msg = match fs.delete_node(target) {
                                            Ok(()) => "Đã xóa thành công!",
                                            Err(err) => err,
                                        };
                                    }
                                }
                                5 => {
                                    if children_count > 0 {
                                        let target = children[self.selected_idx];
                                        if fs.stat(target).is_ok_and(|m|m.is_dir) {
                                            self.enter_directory(target, fs);
                                        } else {
                                            self.open_file(target, fs, ctx);
                                        }
                                    }
                                }
                                6 => {
                                    self.go_parent(fs);
                                }
                                _ => {}
                            }
                            *need_window_redraw = true;
                            return;
                        }

                        // Danh sách file/thư mục trong cửa sổ
                        let sidebar = crate::directory_tree::width(self.win_w);
                        let list_x = self.win_x + 14 + sidebar;
                        let list_y = self.win_y + 112;
                        let list_w = self.win_w - 28 - sidebar;
                        let sb_x = list_x + list_w.saturating_sub(15);
                        if let Some(next) = self.file_scroll.on_click(
                            mx, my, sb_x, list_y + 2, self.win_h.saturating_sub(164),
                            self.list_start, children_count, explorer_page_rows(self.win_h),
                        ) {
                            self.file_hovered = None;
                            self.list_start = next;
                            *need_window_redraw = true;
                            return;
                        }
                        if mx >= list_x && mx <= list_x + list_w && my >= list_y + 8 && my <= list_y + self.win_h - 160 {
                            let visible_row = (my - (list_y + 8)) / 28;
                            let clicked_row = self.list_start + visible_row;
                            if visible_row < explorer_page_rows(self.win_h) && clicked_row < children_count {
                                if self.selected_idx == clicked_row {
                                    let target = children[clicked_row];
                                    if fs.stat(target).is_ok_and(|m|m.is_dir) {
                                        self.enter_directory(target, fs);
                                    } else {
                                        self.open_file(target, fs, ctx);
                                    }
                                } else {
                                    self.selected_idx = clicked_row;
                                    let target = children[clicked_row];
                                    if fs.stat(target).is_ok_and(|m|m.is_dir) {
                                        self.status_msg = "Đã chọn thư mục. Nhấp thêm lần nữa để mở!";
                                    } else {
                                        self.status_msg = "Đã chọn tệp .txt. Nhấp thêm lần nữa để mở Ghi chú!";
                                    }
                                }
                                *need_window_redraw = true;
                                return;
                            }
                        }
                    }
                }

            }
            InputEvent::Key(key) => {
                match self.mode {
                    AppMode::Normal => match key {
                        KeyEvent::Up | KeyEvent::Down | KeyEvent::Home | KeyEvent::CtrlHome | KeyEvent::End | KeyEvent::CtrlEnd | KeyEvent::PageUp | KeyEvent::PageDown => {
                            // Điều hướng danh sách tệp qua ListView widget dùng chung.
                            let sidebar = crate::directory_tree::width(self.win_w);
                            let list_w = self.win_w.saturating_sub(28).saturating_sub(sidebar);
                            let list_h = self.win_h.saturating_sub(164);
                            let list_rect = Rect::new(
                                self.win_x.saturating_add(14).saturating_add(sidebar),
                                self.win_y.saturating_add(112),
                                list_w,
                                list_h,
                            );
                            let outcome = self.file_list.on_event(event, list_rect, list_h);
                            if outcome.event.is_some() || outcome.redraw {
                                self.selected_idx = self.file_list.selected;
                                self.list_start = self.file_list.scroll_start;
                                *need_window_redraw = true;
                            }
                        }
                        KeyEvent::Enter => {
                            if children_count > 0 {
                                let target = children[self.selected_idx];
                                if fs.stat(target).is_ok_and(|m|m.is_dir) {
                                    self.enter_directory(target, fs);
                                } else {
                                    self.open_file(target, fs, ctx);
                                }
                                *need_window_redraw = true;
                            }
                        }
                        KeyEvent::Backspace => {
                            self.go_parent(fs);
                            *need_window_redraw = true;
                        }
                        KeyEvent::Char('n') | KeyEvent::Char('N') => {
                            ctx.open_input_dialog(
                                TAG_NEW_FOLDER,
                                crate::i18n::tr("Tạo thư mục mới"),
                                crate::i18n::tr("Tên thư mục:"),
                                "",
                            );
                            self.status_msg = "Đang nhập tên thư mục mới...";
                            *need_window_redraw = true;
                        }
                        KeyEvent::Char('f') | KeyEvent::Char('F') => {
                            ctx.open_input_dialog(
                                TAG_NEW_FILE,
                                crate::i18n::tr("Tạo tệp văn bản mới"),
                                crate::i18n::tr("Tên tệp:"),
                                "note.txt",
                            );
                            self.status_msg = "Đang nhập tên tệp văn bản (.txt)...";
                            *need_window_redraw = true;
                        }
                        KeyEvent::Char('r') | KeyEvent::Char('R') => {
                            if children_count > 0 {
                                let target = children[self.selected_idx];
                                self.begin_rename(target, fs, ctx);
                                *need_window_redraw = true;
                            }
                        }
                        KeyEvent::Char('d') | KeyEvent::Char('D') => {
                            if children_count > 0 {
                                let target = children[self.selected_idx];
                                self.status_msg = match fs.delete_node(target) {
                                    Ok(()) => "Đã xóa thành công!",
                                    Err(err) => err,
                                };
                                *need_window_redraw = true;
                            }
                        }
                        KeyEvent::Char('h') | KeyEvent::Char('H') => {
                            // Mở (hoặc khôi phục) cửa sổ hỗ trợ từ xa; chỉ khởi tạo
                            // phiên khi chưa có (không tạo lại ID/mật khẩu).
                            if !remote_desktop::is_initialized() {
                                remote_desktop::init();
                            }
                            remote_desktop::show();
                            self.status_msg = "Hỗ trợ từ xa: ID và mật khẩu hiển thị trên cửa sổ.";
                            ctx.show_toast("Hỗ trợ từ xa đã mở", 2);
                            *need_window_redraw = true;
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            _ => {}
        }
        if matches!(event, InputEvent::Key(_)) {
            let rows = explorer_page_rows(self.win_h);
            if self.selected_idx < self.list_start { self.list_start = self.selected_idx; }
            if self.selected_idx >= self.list_start + rows {
                self.list_start = self.selected_idx + 1 - rows;
            }
            self.list_start = self.list_start.min(children_count.saturating_sub(rows));
        }
    }

    /// Paint this window only; desktop composition belongs to WindowManager.
    pub fn render_window(&mut self, canvas: &mut GuiCanvas, fs: &mut Vfs) {
        self.validate_directory(fs);
        // 2. Nếu Setup / Log / Notepad đang mở
        if self.is_setup {
            installer_gui::singleton_ref().render(
                canvas, self.win_x, self.win_y, self.win_w, self.win_h,
            );
        }
        else if let Some(ref mut viewer) = self.system_log {
            viewer.render(canvas, self.win_x, self.win_y, self.win_w, self.win_h);
        }
        else if let Some(ref mut viewer) = self.network_probe {
            viewer.render(canvas, self.win_x, self.win_y, self.win_w, self.win_h);
        }
        else if let Some(ref notepad) = self.notepad {
            notepad.render(canvas);
        }
        // 2a. Nếu cửa sổ "Mạng" (NetworkSettings) đang mở: vẽ nội dung trong vùng client.
        else if let Some(ref dlg) = self.network_settings {
            dlg.render(
                canvas,
                self.win_x,
                self.win_y + crate::theme::TITLE_BAR_H,
                self.win_w,
                self.win_h.saturating_sub(crate::theme::TITLE_BAR_H),
            );
        }
        // 4. Xem o dia / phan vung (Easy Explorer - Quan ly o dia)
        else if self.view_type != ExplorerView::Files && self.is_visible {
            self.sync_smb_state(fs);
            self.render_disk_window(canvas);
            if self.view_type == ExplorerView::Disks {
                self.tree.refresh(fs, &mut self.drives, None, self.win_h);
                self.tree.render(canvas, fs, None, self.win_x, self.win_y, self.win_w, self.win_h);
                if self.network_view {
                    self.render_net_login_dialog(canvas);
                } else {
                    self.drives.render_dialog(canvas, self.win_x, self.win_y, self.win_w, self.win_h);
                }
            }
        }
        // 3. Duyet thu muc thong qua VFS cho moi backend.
        else if self.is_visible {

            let mut children = [NodeId::ROOT; MAX_NODES];
            let mut metas = [const { None }; MAX_NODES];
            let children_count = self.listing(fs, &mut children, &mut metas);
            self.list_start = self.list_start.min(children_count.saturating_sub(explorer_page_rows(self.win_h)));
            // Đồng bộ ListView với trạng thái hiện tại của Explorer.
            self.file_list.set_total(children_count);
            self.file_list.row_h = 28;
            self.file_list.selected = self.selected_idx;
            self.file_list.scroll_start = self.list_start;

            self.tree.set_active_network(false);
            self.tree.refresh(fs, &mut self.drives, Some(self.current_dir), self.win_h);
            let hovered = self.file_hovered.filter(|&h| h < children_count);
            render_easy_explorer(
                canvas,
                &self.address,
                &self.tree,
                fs,
                self.current_dir,
                &children,
                &metas,
                children_count,
                hovered,
                self.file_pane_hovered || self.file_scroll.active(),
                &self.file_list,
                &self.mode,
                &self.input_buf,
                self.input_len,
                self.status_msg,
                self.win_x,
                self.win_y,
                self.win_w,
                self.win_h,
            );
            if let Some((mx, my, has_item, sel_row)) = self.item_menu {
                const EW: usize = 198;
                let menu_h = if has_item { 214 } else { 247 };
                canvas.drop_shadow(mx, my, EW, menu_h);
                canvas.fill_round_rect(mx, my, EW, menu_h, crate::theme::RADIUS_WINDOW, crate::theme::WHITE);
                canvas.stroke_round_rect(mx, my, EW, menu_h, crate::theme::RADIUS_WINDOW, crate::theme::NEUTRAL_300);
                let labels: &[&str] = if has_item {
                    &[crate::i18n::tr("Mở [Enter]"), crate::i18n::tr("Đổi tên [R]"), crate::i18n::tr("Xóa [D]"), crate::i18n::tr("Sao chép [C]"), crate::i18n::tr("Thuộc tính"), crate::i18n::tr("+ Tạo tệp [F]")]
                } else {
                    &[crate::i18n::tr("+ Thư mục [N]"), crate::i18n::tr("+ Tệp mới [F]"), crate::i18n::tr("< Thư mục cha"), crate::i18n::tr("Dán [V]"), crate::i18n::tr("Thuộc tính"), crate::i18n::tr("Làm mới"), crate::i18n::tr("Hỗ trợ từ xa [H]")]
                };
                for (r, text) in labels.iter().enumerate() {
                    let ry = my + 8 + r * 33;
                    let (bg, fg) = if r == sel_row {
                        (crate::theme::ACCENT_SUBTLE, crate::theme::NEUTRAL_900)
                    } else {
                        (crate::theme::WHITE, crate::theme::NEUTRAL_900)
                    };
                    canvas.fill_round_rect(mx + 6, ry, EW - 12, 30, crate::theme::RADIUS_CONTROL, bg);
                    if r == sel_row {
                        canvas.fill_round_rect(mx + 8, ry + 7, 3, 16, 1, crate::theme::ACCENT);
                    }
                    canvas.draw_text(mx + 16, ry + 6, text, fg, bg);
                }
            }
        }

        if let Some((mx, my, _, sel_row)) = self.drive_menu {
            const DW: usize = 214;
            const DH: usize = 115;
            canvas.drop_shadow(mx, my, DW, DH);
            canvas.fill_round_rect(mx, my, DW, DH, crate::theme::RADIUS_WINDOW, crate::theme::WHITE);
            canvas.stroke_round_rect(mx, my, DW, DH, crate::theme::RADIUS_WINDOW, crate::theme::NEUTRAL_300);
            let labels = [crate::i18n::tr("Mở [Enter]"), crate::i18n::tr("Phân vùng ổ cứng [R]"), crate::i18n::tr("Thuộc tính")];
            for (r, text) in labels.iter().enumerate() {
                let ry = my + 8 + r * 33;
                let (bg, fg) = if r == sel_row {
                    (crate::theme::ACCENT_SUBTLE, crate::theme::NEUTRAL_900)
                } else {
                    (crate::theme::WHITE, crate::theme::NEUTRAL_900)
                };
                canvas.fill_round_rect(mx + 6, ry, DW - 12, 30, crate::theme::RADIUS_CONTROL, bg);
                if r == sel_row {
                    canvas.fill_round_rect(mx + 8, ry + 7, 3, 16, 1, crate::theme::ACCENT);
                }
                canvas.draw_text(mx + 16, ry + 6, text, fg, bg);
            }
        }
        if let Some((mx, my, target, sel_row)) = self.net_menu {
            const NW: usize = 214;
            const NH: usize = 115;
            canvas.drop_shadow(mx, my, NW, NH);
            canvas.fill_round_rect(mx, my, NW, NH, crate::theme::RADIUS_WINDOW, crate::theme::WHITE);
            canvas.stroke_round_rect(mx, my, NW, NH, crate::theme::RADIUS_WINDOW, crate::theme::NEUTRAL_300);
            let labels = match target {
                NetMenuTarget::Computer(_) => [crate::i18n::tr("Mở chia sẻ [Enter]"), crate::i18n::tr("Quét lại LAN [S]"), crate::i18n::tr("Thuộc tính")],
                NetMenuTarget::Share(_) => [crate::i18n::tr("Mở [Enter]"), crate::i18n::tr("Tài khoản [L]"), crate::i18n::tr("Thuộc tính")],
                NetMenuTarget::Entry(_) => [crate::i18n::tr("Mở [Enter]"), crate::i18n::tr("Tải lại [S]"), crate::i18n::tr("Thuộc tính")],
                NetMenuTarget::CurrentFolder => [crate::i18n::tr("Tải lại [S]"), crate::i18n::tr("< Lùi [Bksp]"), crate::i18n::tr("Thuộc tính")],
            };
            for (r, text) in labels.iter().enumerate() {
                let ry = my + 8 + r * 33;
                let (bg, fg) = if r == sel_row {
                    (crate::theme::ACCENT_SUBTLE, crate::theme::NEUTRAL_900)
                } else {
                    (crate::theme::WHITE, crate::theme::NEUTRAL_900)
                };
                canvas.fill_round_rect(mx + 6, ry, NW - 12, 30, crate::theme::RADIUS_CONTROL, bg);
                if r == sel_row {
                    canvas.fill_round_rect(mx + 8, ry + 7, 3, 16, 1, crate::theme::ACCENT);
                }
                canvas.draw_text(mx + 16, ry + 6, text, fg, bg);
            }
        }
        if self.properties.is_some() { self.render_properties_dialog(canvas, fs); }
        if self.drive_properties.is_some() { self.render_drive_properties_dialog(canvas); }
        if self.net_properties.is_some() { self.render_net_properties_dialog(canvas); }
        if self.disk_details_open { self.render_disk_details(canvas); }
        // Lớp phủ tiến độ quét / hộp thoại tổng kết — vẽ sau cùng để đè lên
        // mọi nội dung; chỉ cho cửa sổ Explorer thật (không phải Setup/Log/Notepad).
        if !self.is_setup
            && self.notepad.is_none()
            && self.system_log.is_none()
            && self.network_probe.is_none()
            && self.network_settings.is_none()
        {
            self.drives.render_scan_status(canvas, self.win_x, self.win_y, self.win_w, self.win_h);
        }
    }

    /// Ve cua so theo view_type hien tai (Danh sach o dia hoac Danh sach phan vung).
    fn exec_item_menu_choice(
        &mut self,
        choice: usize,
        has_item: bool,
        children: &[NodeId; MAX_NODES],
        children_count: usize,
        fs: &mut Vfs,
        ctx: &mut AppContext,
    ) {
        if has_item {
            match choice {
                0 if children_count > 0 => {
                    let target = children[self.selected_idx];
                    if fs.stat(target).is_ok_and(|m|m.is_dir) {
                        self.enter_directory(target, fs);
                    } else {
                        self.open_file(target, fs, ctx);
                    }
                }
                1 if children_count > 0 => {
                    let target = children[self.selected_idx];
                    self.begin_rename(target, fs, ctx);
                }
                2 if children_count > 0 => {
                    let target = children[self.selected_idx];
                    self.status_msg = match fs.delete_node(target) {
                        Ok(()) => "Đã xóa thành công!",
                        Err(err) => err,
                    };
                }
                3 if children_count > 0 && self.selected_idx < children_count => {
                    // Sao chép: lưu tên mục đang chọn vào clipboard.
                    let target = children[self.selected_idx];
                    if let Ok(meta) = fs.stat(target) {
                        let name = meta.name.text();
                        let _ = crate::clipboard::set(name);
                        self.status_msg = "Đã sao chép vào clipboard!";
                        ctx.show_toast("Đã sao chép", 2);
                    }
                }
                4 if children_count > 0 && self.selected_idx < children_count => {
                    let target = children[self.selected_idx];
                    self.open_properties(target, fs);
                }
                5 => {
                    ctx.open_input_dialog(
                        TAG_NEW_FILE,
                        crate::i18n::tr("Tạo tệp văn bản mới"),
                        crate::i18n::tr("Tên tệp:"),
                        "note.txt",
                    );
                    self.status_msg = "Đang nhập tên tệp văn bản (.txt)...";
                }
                _ => {}
            }
        } else {
            match choice {
                0 => {
                    ctx.open_input_dialog(
                        TAG_NEW_FOLDER,
                        crate::i18n::tr("Tạo thư mục mới"),
                        crate::i18n::tr("Tên thư mục:"),
                        "",
                    );
                    self.status_msg = "Đang nhập tên thư mục mới...";
                }
                1 => {
                    ctx.open_input_dialog(
                        TAG_NEW_FILE,
                        crate::i18n::tr("Tạo tệp văn bản mới"),
                        crate::i18n::tr("Tên tệp:"),
                        "note.txt",
                    );
                    self.status_msg = "Đang nhập tên tệp văn bản (.txt)...";
                }
                2 => self.go_parent(fs),
                3 => {
                    // Dán: tạo tệp/thư mục từ nội dung clipboard.
                    let mut buf = [0u8; PATH_CAPACITY];
                    let n = ctx.clipboard_get(&mut buf);
                    if n > 0 {
                        let name = core::str::from_utf8(&buf[..n]).unwrap_or("");
                        if !name.is_empty() {
                            if fs.create_file(self.current_dir, name, b"").is_none() {
                                self.status_msg = fs.last_error.unwrap_or("Không dán được.");
                            } else {
                                self.status_msg = "Đã dán từ clipboard!";
                                ctx.show_toast("Đã dán từ clipboard", 2);
                            }
                        }
                    }
                }
                4 => {
                    if self.current_dir != NodeId::ROOT && fs.is_root(self.current_dir) {
                        if let Some((disk, start)) = fs.mount_key(self.current_dir) {
                            if let Some(drive) = self.drives.find_by_key(disk.index(), start) {
                                self.open_drive_properties(drive);
                                return;
                            }
                        }
                    }
                    self.open_properties(self.current_dir, fs);
                }
                5 => {
                    // "Làm mới": buộc đọc lại listing (xóa toàn bộ cache).
                    for slot in DIR_CACHE.lock().iter_mut() {
                        slot.valid = false;
                    }
                    self.status_msg = "Đã làm mới danh sách.";
                }
                6 => {
                    // Mở (hoặc khôi phục) cửa sổ hỗ trợ từ xa; chỉ khởi tạo
                    // phiên khi chưa có (không tạo lại ID/mật khẩu).
                    if !remote_desktop::is_initialized() {
                        remote_desktop::init();
                    }
                    remote_desktop::show();
                    self.status_msg = "Hỗ trợ từ xa: ID và mật khẩu hiển thị trên cửa sổ.";
                    ctx.show_toast("Hỗ trợ từ xa đã mở", 2);
                }
                _ => {}
            }
        }
    }

    fn open_properties(&mut self, target: NodeId, fs: &mut Vfs) {
        let Ok(meta) = fs.stat(target) else { return; };
        let mut path_buf = [0u8; PATH_CAPACITY];
        let path_str = fs.path(target, &mut path_buf).unwrap_or("");
        let path_len = path_str.len();
        let mut path = [0u8; PATH_CAPACITY];
        path[..path_len].copy_from_slice(path_str.as_bytes());
        serial_println!("[EXPLORER] item properties path={} size={} readonly={}", path_str, meta.size, meta.readonly);
        self.properties = Some(ExplorerProperties {
            target,
            path,
            path_len,
            meta,
            summary: fs.subtree_summary(target),
        });
    }

    fn properties_rect(&self) -> (usize, usize, usize, usize) {
        let w = (if self.disk_details_open {
            560usize
        } else if self.drive_properties.is_some() || self.net_properties.is_some() {
            500usize
        } else {
            460usize
        })
        .min(self.win_w.saturating_sub(24));
        let h = 340usize.min(self.win_h.saturating_sub(24));
        let x = self.win_x + (self.win_w - w) / 2;
        let y = self.win_y + (self.win_h - h) / 2;
        (x, y, w, h)
    }
    fn render_properties_dialog(&self, canvas: &mut GuiCanvas, _fs: &Vfs) {
        let props = match self.properties.as_ref() {
            Some(p) => p,
            None => return,
        };
        let (x, y, w, h) = self.properties_rect();
        let bg = crate::theme::NEUTRAL_50;
        let ink = crate::theme::NEUTRAL_900;
        let sub = crate::theme::NEUTRAL_600;
        canvas.draw_dialog_card(
            x,
            y,
            w,
            h,
            crate::theme::TITLE_BG_ACTIVE,
            crate::theme::TITLE_TEXT,
            bg,
            crate::theme::WINDOW_STROKE_ACTIVE,
            crate::i18n::tr("Thuộc tính"),
            true,
        );

        let ty = y + 48;
        canvas.draw_text(x + 18, ty, crate::i18n::tr("Tên:"), sub, bg);
        let name = props.meta.name.text();
        canvas.draw_text_clipped(x + 58, ty, name, ink, bg, w.saturating_sub(76));

        let mut kind = PropertiesLine::new();
        let _ = write!(kind, "{}", if props.meta.is_dir { crate::i18n::tr("Thư mục") } else { crate::i18n::tr("Tệp") });
        if props.meta.is_dir {
            if let Ok((_, files, folders)) = props.summary { let _ = crate::tr_write!(kind, " ({} tệp, {} thư mục)", files, folders); }
        }
        let loai = kind.as_str();
        canvas.draw_text(x + 18, ty + 28, crate::i18n::tr("Loại:"), sub, bg);
        canvas.draw_text(x + 18 + GuiCanvas::text_width(crate::i18n::tr("Loại:")) + 10, ty + 28, loai, ink, bg);

        canvas.draw_text(x + 18, ty + 56, crate::i18n::tr("Kích thước:"), sub, bg);
        let mut sz_buf = [0u8; 16];
        let sz = match props.summary { Ok((bytes,_,_)) => format_file_size(bytes as usize, &mut sz_buf), Err(_) => crate::i18n::tr("Không đọc được") };
        canvas.draw_text(x + 18 + GuiCanvas::text_width(crate::i18n::tr("Kích thước:")) + 10, ty + 56, sz, ink, bg);

        let mut ts_buf = [0u8; 32];
        canvas.draw_text(x + 18, ty + 84, crate::i18n::tr("Ngày tạo:"), sub, bg);
        canvas.draw_text(x + 18 + GuiCanvas::text_width(crate::i18n::tr("Ngày tạo:")) + 10, ty + 84, format_ts(props.meta.created, &mut ts_buf), ink, bg);
        canvas.draw_text(x + 18, ty + 112, crate::i18n::tr("Ngày truy cập:"), sub, bg);
        canvas.draw_text(x + 18 + GuiCanvas::text_width(crate::i18n::tr("Ngày truy cập:")) + 10, ty + 112, format_ts(props.meta.accessed, &mut ts_buf), ink, bg);
        canvas.draw_text(x + 18, ty + 140, crate::i18n::tr("Ngày sửa:"), sub, bg);
        canvas.draw_text(x + 18 + GuiCanvas::text_width(crate::i18n::tr("Ngày sửa:")) + 10, ty + 140, format_ts(props.meta.modified, &mut ts_buf), ink, bg);

        canvas.draw_text(x + 18, ty + 168, crate::i18n::tr("Đường dẫn:"), sub, bg);
        let path_str = core::str::from_utf8(&props.path[..props.path_len]).unwrap_or("");
        canvas.draw_text_clipped(x + 108, ty + 168, path_str, ink, bg, w.saturating_sub(126));
        canvas.draw_text(x + 18, ty + 196, crate::i18n::tr("Quyền:"), sub, bg);
        canvas.draw_text(x + 78, ty + 196, if props.meta.readonly { crate::i18n::tr("Chỉ đọc") } else { crate::i18n::tr("Đọc / Ghi") }, ink, bg);

        canvas.draw_primary_button(x + w - 148, y + h - 44, 130, 30, "Đóng [Esc]");

    }

    pub fn set_position(&mut self, x: usize, y: usize) {
        self.win_x = x;
        self.win_y = y;
        if let Some(ref mut note) = self.notepad { note.win_x = x; note.win_y = y; }
    }

    pub fn set_rect(&mut self, x: usize, y: usize, width: usize, height: usize) {
        self.set_position(x, y);
        self.win_w = width;
        self.win_h = height;
        self.drives.resize(height);
        if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
            let rows = disk_partition_rows(height);
            let start = self.selected_partition / rows * rows;
            self.load_partition_page_at(disk_idx, start);
        }
        if let Some(ref mut note) = self.notepad {
            note.win_w = width;
            note.win_h = height;
            note.preferred_column = None;
            note.ensure_cursor_visible();
        }
    }

    pub fn render_dialog_input_only(&self, canvas: &mut GuiCanvas) -> (usize, usize, usize, usize) {
        if let Some(ref notepad) = self.notepad {
            return notepad.render_text_area_only(canvas);
        }

        render_dialog_input_only(
            canvas,
            self.win_x,
            self.win_y,
            self.win_w,
            self.win_h,
            &self.input_buf,
            self.input_len,
        )
    }

    pub fn modal(&self) -> bool {
        // Cửa sổ "Mạng" (Kind::Network) là cửa sổ chuẩn, KHÔNG phải hộp thoại modal.
        if self.network_settings.is_some() || self.network_probe.is_some() || self.system_log.is_some() {
            return false;
        }
        self.drives.modal()
            || self.net_login_open
            || self.net_login_error_open
            || self.properties.is_some()
            || self.drive_properties.is_some()
            || self.net_properties.is_some()
            || self.drive_menu.is_some()
            || self.net_menu.is_some()
            || self.disk_details_open
    }

    pub fn is_dragging_scrollbar(&self) -> bool {
        self.file_scroll.dragging
            || self.part_scroll.dragging
            || self.net_scroll.dragging
            || self.notepad.as_ref().map_or(false, |n| n.scroll.dragging)
    }


    pub fn clear_all_hovers(&mut self) -> bool {
        let mut changed = false;
        if let Some(ref mut viewer) = self.system_log {
            changed |= viewer.clear_hover();
        }
        if let Some(ref mut viewer) = self.network_probe {
            changed |= viewer.clear_hover();
        }
        if let Some(ref mut notepad) = self.notepad {
            changed |= notepad.clear_hover();
        }
        changed |= self.tree.clear_hover();
        changed |= self.drives.clear_hover();
        changed |= self.file_scroll.clear_hover();
        changed |= self.part_scroll.clear_hover();
        changed |= self.net_scroll.clear_hover();
        if self.file_hovered.is_some() || self.file_pane_hovered {
            self.file_hovered = None;
            self.file_pane_hovered = false;
            changed = true;
        }
        if self.net_hovered.is_some() || self.net_pane_hovered {
            self.net_hovered = None;
            self.net_pane_hovered = false;
            changed = true;
        }
        changed
    }

    pub fn poll_hover_scroll(&mut self, fs: &mut Vfs) -> bool {
        if self.is_setup || self.network_settings.is_some() {
            return false;
        }
        if let Some(ref mut viewer) = self.system_log {
            return viewer.poll_hover(self.win_w, self.win_h);
        }
        if let Some(ref mut viewer) = self.network_probe {
            return viewer.poll_hover(self.win_w, self.win_h);
        }
        if let Some(ref mut notepad) = self.notepad {
            return notepad.poll_hover();
        }
        if self.mode != AppMode::Normal
            || self.item_menu.is_some()
            || self.drive_menu.is_some()
            || self.net_menu.is_some()
            || self.drive_properties.is_some()
            || self.net_properties.is_some()
            || self.properties.is_some()
            || self.disk_details_open
            || self.drives.modal()
            || self.net_login_open
            || self.net_login_error_open
        {
            return false;
        }
        let mut dirty = false;
        if self.view_type == ExplorerView::Files || self.view_type == ExplorerView::Disks {
            dirty |= self.tree.poll_hover(self.win_h);
        }
        match self.view_type {
            ExplorerView::Files => {
                let mut children = [NodeId::ROOT; MAX_NODES];
                let mut metas = [const { None }; MAX_NODES];
                let children_count = self.listing(fs, &mut children, &mut metas);
                let rows = explorer_page_rows(self.win_h);
                if let Some(next) = self.file_scroll.poll_hover(self.list_start, children_count, rows) {
                    self.list_start = next;
                    dirty = true;
                }
            }
            ExplorerView::DiskPartitions { disk_idx } => {
                let rows = disk_partition_rows(self.win_h);
                let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                let page_start = self.current_part_page.as_ref().map_or(0, |p| p.page_start);
                if let Some(next) = self.part_scroll.poll_hover(page_start, total, rows) {
                    self.select_partition_index(disk_idx, next);
                    dirty = true;
                }
            }
            ExplorerView::Disks => {
                if self.network_view {
                    let count = self.current_network_item_count();
                    let rows = Self::network_rows(self.win_h);
                    if let Some(next) = self.net_scroll.poll_hover(self.net_page_start, count, rows) {
                        self.net_page_start = next;
                        dirty = true;
                    }
                } else {
                    dirty |= self.drives.poll_hover();
                }
            }
        }
        dirty
    }

    pub fn poll_system_log(&mut self) -> SystemLogPoll {
        let log_dirty = self.system_log.as_ref().map_or(false, |viewer| viewer.poll());
        let setup_dirty = if self.is_setup {
            installer_gui::singleton_mut().poll()
        } else {
            false
        };
        let mut poll = SystemLogPoll {
            dirty: log_dirty || setup_dirty,
            export_done: None,
        };
        // Buoc 2 cua xuat nhat ky: thuc thi yeu cau da luu o buoc 1, dong
        // ProgressDialog va bao ket qua (hoac mo dialog xac nhan ghi de).
        if let Some(result) = self
            .system_log
            .as_mut()
            .and_then(|viewer| viewer.run_pending_export())
        {
            poll.dirty = true;
            poll.export_done = Some(result);
        }
        poll
    }

    /// Poll app "Thám sát Mạng" (Network Prober): xử lý trạng thái chạy, xuất file…
    pub fn poll_network_probe(&mut self) -> NetworkProbePoll {
        let dirty = self
            .network_probe
            .as_mut()
            .map_or(false, |viewer| viewer.poll());
        let mut poll = NetworkProbePoll { dirty, export_done: None };
        if let Some(result) = self
            .network_probe
            .as_mut()
            .and_then(|viewer| viewer.run_pending_export())
        {
            poll.dirty = true;
            poll.export_done = Some(result);
        }
        poll
    }
}

// ============================================================================
// Ứng dụng "Thám sát Mạng" (Network Prober)
// ============================================================================

/// Ứng dụng "Thám sát Mạng" — cửa sổ độc lập hiển thị log probe và các nút chức năng.
pub struct NetworkProbeApp {
    /// Cuộn log (chỉ số dòng đầu tiên đang hiển thị).
    log_scroll: usize,
    /// Chỉ số nút đang focus (0..=5).
    button_focus: usize,
    /// Đang chạy probe (không cho nhấn nút khác).
    is_running: bool,
    /// Thông báo trạng thái.
    status_msg: Option<&'static str>,
    /// Thông báo kết quả xuất.
    export_msg: Option<&'static str>,
    /// Dialog chọn ổ đang mở (bước 1 của xuất file).
    export_picker: Option<DrivePicker>,
}

/// Nhãn 6 nút chức năng (tiếng Việt / tiếng Anh).
const BUTTON_LABELS: [(&str, &str); 6] = [
    ("Quét thiết bị", "Scan Devices"),
    ("Test Wi-Fi", "Probe Wi-Fi"),
    ("Test LAN", "Probe LAN"),
    ("Xóa", "Clear"),
    ("Xuất", "Export"),
    ("Đóng", "Close"),
];

/// Buffer văn bản tĩnh nhỏ để format chuỗi khi vẽ (không tốn stack GUI 16 KiB).
struct FmtBuf([u8; 128], usize);
impl FmtBuf {
    fn new() -> Self { Self([0; 128], 0) }
    fn text(&self) -> &str { core::str::from_utf8(&self.0[..self.1]).unwrap_or("") }
}
impl core::fmt::Write for FmtBuf {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let n = s.len().min(self.0.len().saturating_sub(self.1));
        self.0[self.1..self.1 + n].copy_from_slice(s.as_bytes());
        self.1 += n;
        Ok(())
    }
}

/// Bộ đệm tin nhắn xuất tĩnh để hiển thị tên file động (không alloc).
static mut EXPORT_MSG_BUF: [u8; 64] = [0; 64];
static mut EXPORT_MSG_LEN: usize = 0;

/// Ghi `args` vào bộ đệm thông báo xuất tĩnh.
fn set_export_msg(args: core::fmt::Arguments) {
    unsafe {
        EXPORT_MSG_LEN = 0;
        let _ = write!(&mut ExportMsgWriter, "{}", args);
    }
}

/// Trả về nội dung thông báo xuất hiện tại dưới dạng `&'static str`.
fn export_msg_str() -> &'static str {
    unsafe { core::str::from_utf8_unchecked(&EXPORT_MSG_BUF[..EXPORT_MSG_LEN]) }
}

struct ExportMsgWriter;
impl core::fmt::Write for ExportMsgWriter {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let b = s.as_bytes();
        let n = b.len().min(64 - unsafe { EXPORT_MSG_LEN });
        unsafe {
            EXPORT_MSG_BUF[EXPORT_MSG_LEN..EXPORT_MSG_LEN + n].copy_from_slice(&b[..n]);
            EXPORT_MSG_LEN += n;
        }
        Ok(())
    }
}

/// Tìm tên file log chưa tồn tại trên thư mục gốc của ổ FAT32:
/// `net_probe_test1.log` .. `net_probe_test999.log`.
/// Format tên vào buffer `[u8; 32]` trên stack (không alloc), dùng `core::fmt::Write`.
/// Trả về tên đầu tiên chưa tồn tại; nếu hết thì về `net_probe_test999.log`.
fn find_available_probe_log_name<'a>(
    disk: &mut crate::ahci::DiskSource,
    vol: &crate::fat32::Volume,
    root: u32,
    name_buf: &'a mut [u8; 32],
) -> Result<&'a str, &'static str> {
    struct FixedBuf<'b> {
        buf: &'b mut [u8],
        len: usize,
    }
    impl<'b> core::fmt::Write for FixedBuf<'b> {
        fn write_str(&mut self, s: &str) -> core::fmt::Result {
            let b = s.as_bytes();
            let n = b.len().min(self.buf.len().saturating_sub(self.len));
            self.buf[self.len..self.len + n].copy_from_slice(&b[..n]);
            self.len += n;
            Ok(())
        }
    }

    for idx in 1u32..=999 {
        for b in name_buf.iter_mut() {
            *b = 0;
        }
        let mut w = FixedBuf { buf: name_buf, len: 0 };
        let _ = write!(&mut w, "net_probe_test{}.log", idx);
        let len = w.len;
        let name =
            core::str::from_utf8(&name_buf[..len]).map_err(|_| "Tên tệp không hợp lệ.")?;

        // Kiểm tra file đã tồn tại chưa.
        let mut exists = false;
        vol.list(disk, root, |e| {
            if e.name().eq_ignore_ascii_case(name) {
                exists = true;
            }
            Ok(())
        })
        .map_err(|e| e)?;

        if !exists {
            return Ok(name);
        }
    }

    // Tất cả 1..999 đều tồn tại: dùng net_probe_test999.log (sẽ ghi đè).
    for b in name_buf.iter_mut() {
        *b = 0;
    }
    let mut w = FixedBuf { buf: name_buf, len: 0 };
    let _ = write!(&mut w, "net_probe_test999.log");
    let len = w.len;
    Ok(core::str::from_utf8(&name_buf[..len]).map_err(|_| "Tên tệp không hợp lệ.")?)
}

impl NetworkProbeApp {
    pub fn new() -> Self {
        Self {
            log_scroll: 0,
            button_focus: 0,
            is_running: false,
            status_msg: None,
            export_msg: None,
            export_picker: None,
        }
    }

    /// Xóa log.
    fn clear_log(&mut self) {
        crate::net::network_probling::probe_log_clear();
        self.log_scroll = 0;
        self.status_msg = Some("Đã xóa log.");
    }

    /// Chạy quét thiết bị mạng.
    fn run_scan_devices(&mut self) {
        self.is_running = true;
        self.status_msg = Some("Đang quét thiết bị…");
        crate::net::network_probling::probe_scan_all_net_devices();
        self.is_running = false;
        self.status_msg = Some("Quét thiết bị xong.");
    }

    /// Chạy test Wi-Fi (ma trận Gen 3).
    fn run_probe_wifi(&mut self) {
        if crate::net::network_probling::AUTO_RUN_ON_BOOT {
            self.status_msg = Some("Test Wi-Fi đang chạy lúc boot.");
        } else {
            self.is_running = true;
            self.status_msg = Some("Đang chạy ma trận test Wi-Fi…");
            crate::net::network_probling::run_wifi_probe_matrix();
            self.is_running = false;
            self.status_msg = Some("Ma trận test Wi-Fi xong.");
        }
    }

    /// Chạy test LAN.
    fn run_probe_lan(&mut self) {
        self.is_running = true;
        self.status_msg = Some("Đang thám sát LAN…");
        crate::net::network_probling::probe_lan_controllers();
        self.is_running = false;
        self.status_msg = Some("Thám sát LAN xong.");
    }

    /// Mở dialog chọn ổ xuất file (bước 1).
    fn request_export(&mut self) {
        let picker = DrivePicker::new();
        if picker.drives.is_empty() {
            self.status_msg = Some("Không tìm thấy phân vùng nào để xuất.");
        } else {
            self.export_picker = Some(picker);
            self.status_msg = Some("Chọn ổ để xuất log Thám sát Mạng.");
        }
    }

    /// Thực thi xuất file ngay sau khi người dùng chọn ổ (không qua ProgressDialog).
    fn export_selected_drive(&mut self, picker: DrivePicker) {
        if let Some(drive) = picker.selected_drive() {
            match drive.fs {
                DriveFs::Fat32 => {
                    let part_start = drive.partition.start;
                    let part_sectors = drive.partition.sectors;
                    let mut disk = drive.disk;
                    match self.do_export_probe_log(&mut disk, part_start, part_sectors) {
                        Ok(()) => {
                            // Tên file thực tế đã được ghi vào export_msg bởi do_export_probe_log.
                        }
                        Err(e) => {
                            self.export_msg = Some(e);
                        }
                    }
                }
                DriveFs::Ntfs => {
                    self.export_msg = Some("Chỉ có thể xuất ra ổ FAT32.");
                }
                _ => {
                    self.export_msg = Some("Chỉ có thể xuất ra ổ FAT32.");
                }
            }
        } else {
            self.export_msg = Some("Không có ổ để chọn.");
        }
    }

    /// Ghi toàn bộ log probe vào tệp `net_probe_testN.log` (N tự động tăng) trên phân vùng FAT32.
    fn do_export_probe_log(
        &mut self,
        disk: &mut crate::ahci::DiskSource,
        part_start: u64,
        part_sectors: u64,
    ) -> Result<(), &'static str> {
        use crate::fat32::Volume;

        let log = crate::net::network_probling::probe_log_snapshot();
        if log.is_empty() {
            return Err("Log trống, không có gì để xuất.");
        }

        let vol = Volume::mount(disk, part_start, part_sectors)
            .map_err(|e| e)?;

        // Tìm tên file chưa tồn tại: net_probe_test1.log .. net_probe_test999.log.
        let mut name_buf = [0u8; 32];
        let name = find_available_probe_log_name(disk, &vol, vol.root, &mut name_buf)?;

        // Tạo file mới và ghi log.
        match vol.create(disk, vol.root, name, false) {
            Ok(mut entry) => {
                vol.write_file(disk, &mut entry, log).map_err(|e| e)?;
                disk.flush().map_err(|e| e)?;
                set_export_msg(format_args!("Đã xuất: {}.", name));
                self.export_msg = Some(export_msg_str());
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }

    /// Kiểm tra có yêu cầu xuất đang chờ không (luôn false vì xuất ngay lập tức).
    pub fn export_requested(&self) -> bool {
        false
    }

    /// Thực thi xuất file (bước 2): không dùng vì xuất ngay khi chọn ổ.
    pub fn run_pending_export(&mut self) -> Option<Result<(), &'static str>> {
        None
    }

    /// Poll trạng thái (trả về dirty nếu cần vẽ lại).
    pub fn poll(&mut self) -> bool {
        true
    }

    /// Xử lý phím bấm.
    pub fn handle_key(&mut self, key: crate::ps2::KeyEvent, _w: usize, _h: usize) -> bool {
        // Khi dialog chọn ổ đang mở: chỉ xử lý phím điều khiển picker.
        if self.export_picker.is_some() {
            return self.handle_picker_key(key);
        }

        match key {
            crate::ps2::KeyEvent::Esc => {
                return true; // đóng cửa sổ
            }
            crate::ps2::KeyEvent::Enter => {
                self.execute_button();
                // Đóng cửa sổ nếu focus nút "Đóng" (index 5), đồng nhất với chuột.
                return self.button_focus == 5;
            }
            crate::ps2::KeyEvent::Up => {
                if self.log_scroll > 0 {
                    self.log_scroll -= 1;
                }
                return false;
            }
            crate::ps2::KeyEvent::Down => {
                self.log_scroll = self.log_scroll.saturating_add(1);
                return false;
            }
            crate::ps2::KeyEvent::PageUp => {
                self.log_scroll = self.log_scroll.saturating_sub(10);
                return false;
            }
            crate::ps2::KeyEvent::PageDown => {
                self.log_scroll = self.log_scroll.saturating_add(10);
                return false;
            }
            crate::ps2::KeyEvent::Left => {
                self.button_focus = self.button_focus.wrapping_sub(1) % BUTTON_LABELS.len();
                return false;
            }
            crate::ps2::KeyEvent::Right => {
                self.button_focus = (self.button_focus + 1) % BUTTON_LABELS.len();
                return false;
            }
            crate::ps2::KeyEvent::Char('\t') => {
                self.button_focus = (self.button_focus + 1) % BUTTON_LABELS.len();
                return false;
            }
            _ => {}
        }
        false
    }

    /// Xử lý phím khi dialog chọn ổ đang mở.
    fn handle_picker_key(&mut self, key: crate::ps2::KeyEvent) -> bool {
        let picker = self.export_picker.as_mut().unwrap();
        match key {
            crate::ps2::KeyEvent::Esc => {
                self.export_picker = None;
                self.status_msg = Some("Hủy chọn ổ xuất.");
                false // KHÔNG đóng cửa sổ chính, chỉ đóng picker
            }
            crate::ps2::KeyEvent::Up => {
                picker.selected = picker.selected.saturating_sub(1);
                picker.ensure_selected_visible();
                false
            }
            crate::ps2::KeyEvent::Down => {
                let last = picker.drives.len().saturating_sub(1);
                picker.selected = (picker.selected + 1).min(last);
                picker.ensure_selected_visible();
                false
            }
            crate::ps2::KeyEvent::PageUp => {
                picker.selected = picker.selected.saturating_sub(PICKER_VISIBLE_ROWS);
                picker.ensure_selected_visible();
                false
            }
            crate::ps2::KeyEvent::PageDown => {
                let last = picker.drives.len().saturating_sub(1);
                picker.selected = (picker.selected + PICKER_VISIBLE_ROWS).min(last);
                picker.ensure_selected_visible();
                false
            }
            crate::ps2::KeyEvent::Home | crate::ps2::KeyEvent::CtrlHome => {
                picker.selected = 0;
                picker.ensure_selected_visible();
                false
            }
            crate::ps2::KeyEvent::End | crate::ps2::KeyEvent::CtrlEnd => {
                picker.selected = picker.drives.len().saturating_sub(1);
                picker.ensure_selected_visible();
                false
            }
            crate::ps2::KeyEvent::Enter => {
                let picker = self.export_picker.take().unwrap();
                self.export_selected_drive(picker);
                false // KHÔNG đóng cửa sổ chính
            }
            _ => false,
        }
    }

    /// Thực hiện nút đang focus.
    fn execute_button(&mut self) {
        if self.is_running {
            return;
        }
        match self.button_focus {
            0 => self.run_scan_devices(),
            1 => self.run_probe_wifi(),
            2 => self.run_probe_lan(),
            3 => self.clear_log(),
            4 => self.request_export(),
            5 => {} // Đóng - xử lý ở caller (close = true)
            _ => {}
        }
    }

    /// Xử lý click chuột.
    pub fn handle_click(
        &mut self,
        mx: usize,
        my: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    ) -> bool {
        // Khi dialog chọn ổ đang mở: xử lý click trên dialog (không đóng cửa sổ chính).
        if self.export_picker.is_some() {
            self.handle_picker_click(mx, my, x, y, w, h);
            return false;
        }

        // Nút nằm ở phía trên cửa sổ (dưới thanh tiêu đề).
        let btn_y = y + crate::theme::TITLE_BAR_H + 10;
        let btn_h = 28;
        let btn_w = 100;
        let gap = 10;
        let start_x = x + 10;
        for i in 0..6 {
            let bx = start_x + i * (btn_w + gap);
            if mx >= bx && mx < bx + btn_w && my >= btn_y && my < btn_y + btn_h {
                self.button_focus = i;
                self.execute_button();
                // Chỉ đóng cửa sổ khi bấm nút "Đóng" (index 5).
                return i == 5;
            }
        }
        false
    }

    /// Xử lý click khi dialog chọn ổ đang mở (trả về false: không đóng cửa sổ chính).
    fn handle_picker_click(
        &mut self,
        mx: usize,
        my: usize,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    ) {
        let picker = self.export_picker.as_ref().unwrap();
        let (dx, dy, dw, _row_w, _has_scrollbar) = picker_layout(picker, x, y, w, h);
        let dh: usize = 220;
        // Nút X ở góc trên phải của dialog.
        let close_x = dx + dw.saturating_sub(28);
        let close_y = dy + 5;
        if mx >= close_x && mx < close_x + 22 && my >= close_y && my < close_y + 22 {
            self.export_picker = None;
            self.status_msg = Some("Hủy chọn ổ xuất.");
            return;
        }
        // Click chọn dòng ổ trong danh sách.
        let mut ly = dy + 80;
        for (idx, _drive) in picker.drives.iter().enumerate().skip(picker.scroll_offset).take(PICKER_VISIBLE_ROWS) {
            if mx >= dx + 18 && mx < dx + 18 + dw.saturating_sub(36)
                && my >= ly && my < ly + 30
            {
                // Cập nhật selected rồi export (không lấy picker ra ngoài).
                if let Some(mut p) = self.export_picker.take() {
                    p.selected = idx; // idx đã là chỉ số tuyệt đối (skip qua scroll_offset)
                    p.ensure_selected_visible();
                    self.export_selected_drive(p);
                }
                return;
            }
            ly += 34;
            if ly > dy + dh - 40 { break; }
        }
    }

    /// Xử lý di chuyển chuột (hover nút).
    pub fn handle_move(
        &mut self,
        mx: usize,
        my: usize,
        x: usize,
        y: usize,
        _w: usize,
        _h: usize,
    ) -> bool {
        if self.export_picker.is_some() {
            return self.handle_picker_move(mx, my, x, y);
        }

        let btn_y = y + crate::theme::TITLE_BAR_H + 10;
        let btn_h = 28;
        let btn_w = 100;
        let gap = 10;
        let start_x = x + 10;
        let mut changed = false;
        for i in 0..6 {
            let bx = start_x + i * (btn_w + gap);
            if mx >= bx && mx < bx + btn_w && my >= btn_y && my < btn_y + btn_h {
                if self.button_focus != i {
                    self.button_focus = i;
                    changed = true;
                }
                return changed;
            }
        }
        changed
    }

    /// Xử lý di chuyển chuột khi dialog chọn ổ đang opened.
    fn handle_picker_move(&mut self, _mx: usize, _my: usize, _x: usize, _y: usize) -> bool {
        false
    }

    /// Xử lý nhả chuột.
    pub fn handle_up(&mut self) {
        if let Some(picker) = self.export_picker.as_mut() {
            picker.scroll.on_up();
            return;
        }
    }

    /// Xử lý cuộn chuột khi dialog chọn ổ đang opened.
    pub fn poll_hover(&mut self, _w: usize, _h: usize) -> bool {
        if let Some(picker) = self.export_picker.as_mut() {
            if let Some(next) = picker.scroll.poll_hover(picker.scroll_offset, picker.drives.len(), PICKER_VISIBLE_ROWS) {
                picker.scroll_offset = next;
                return true;
            }
        }
        false
    }

    /// Xóa trạng thái hover khi dialog chọn ổ đang opened.
    pub fn clear_hover(&mut self) -> bool {
        if let Some(picker) = self.export_picker.as_mut() {
            return picker.scroll.clear_hover();
        }
        false
    }

    /// Vẽ cửa sổ Network Prober.
    pub fn render(
        &mut self,
        canvas: &mut crate::canvas::GuiCanvas,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    ) {
        // Khi dialog chọn ổ đang opened: vẽ dialog picker overlay.
        if let Some(picker) = self.export_picker.as_ref() {
            self.render_picker_dialog(canvas, picker, x, y, w, h);
            return;
        }

        // Vẽ 6 nút chức năng.
        let btn_y = y + crate::theme::TITLE_BAR_H + 10;
        let btn_h = 28;
        let btn_w = 100;
        let gap = 10;
        let start_x = x + 10;
        let lang = crate::i18n::language();
        for i in 0..6 {
            let bx = start_x + i * (btn_w + gap);
            let focused = self.button_focus == i;
            let label = if lang == crate::i18n::Language::English {
                BUTTON_LABELS[i].1
            } else {
                BUTTON_LABELS[i].0
            };
            let (bg_color, text_color) = if focused {
                // Nút focus: nền xanh dương đậm, chữ trắng.
                (crate::theme::ACCENT_DEEP, crate::theme::WHITE)
            } else {
                // Nút thường: nền xám nhạt, chữ đen.
                (crate::theme::NEUTRAL_200, crate::theme::BLACK)
            };
            canvas.fill_round_rect(bx, btn_y, btn_w, btn_h, 4, bg_color);
            canvas.stroke_round_rect(bx, btn_y, btn_w, btn_h, 4, crate::theme::NEUTRAL_400);
            // Vẽ nhãn nút (căn giữa), nền chữ khớp với nền nút.
            let text_w = label.len() * 8; // 8px/ký tự (xấp xỉ)
            let tx = bx + (btn_w.saturating_sub(text_w)) / 2;
            let ty = btn_y + (btn_h.saturating_sub(16)) / 2;
            canvas.draw_text_clipped(tx, ty, label, text_color, bg_color, btn_w.saturating_sub(8));
        }

        // Vẽ vùng log (có thanh cuộn).
        let log_y = y + crate::theme::TITLE_BAR_H + 10 + btn_h + 10;
        let log_h = h.saturating_sub(log_y - y).saturating_sub(30); // để chỗ cho status bar
        let log_x = x + 10;
        let log_w = w.saturating_sub(20);

        // Vẽ khung log.
        canvas.fill_rect(log_x, log_y, log_w, log_h, crate::theme::WHITE);
        canvas.stroke_round_rect(log_x, log_y, log_w, log_h, 4, crate::theme::NEUTRAL_300);

        // Vẽ các dòng log.
        let snapshot = crate::net::network_probling::probe_log_snapshot();
        let text = core::str::from_utf8(snapshot).unwrap_or("");
        let lines: Vec<&str> = text.split('\n').collect();
        let visible_lines = log_h / 16;
        let start = self.log_scroll.min(lines.len().saturating_sub(1));
        let end = (start + visible_lines).min(lines.len());

        let mut line_y = log_y + 4;
        for idx in start..end {
            if line_y + 16 > log_y + log_h {
                break;
            }
            canvas.draw_text_clipped(log_x + 4, line_y, lines[idx], crate::theme::BLACK, crate::theme::WHITE, log_w.saturating_sub(14));
            line_y += 16;
        }

        // Vẽ thanh cuộn nếu cần.
        if lines.len() > visible_lines {
            let sb_x = log_x + log_w - 6;
            let sb_h = log_h * visible_lines / lines.len();
            let sb_y = log_y + (log_h.saturating_sub(sb_h)) * self.log_scroll / lines.len().saturating_sub(1).max(1);
            canvas.fill_rect(sb_x, sb_y, 6, sb_h, crate::theme::ACCENT_MID);
        }

        // Vẽ status bar.
        let status_y = y + h - 24;
        canvas.fill_rect(x, status_y, w, 24, crate::theme::NEUTRAL_100);
        let status_text = self.export_msg
            .or(self.status_msg)
            .unwrap_or(if self.is_running { "Đang chạy…" } else { "Sẵn sàng" });
        canvas.draw_text_clipped(x + 4, status_y + 4, crate::i18n::tr(status_text), crate::theme::BLACK, crate::theme::NEUTRAL_100, w.saturating_sub(8));
    }

    /// Vẽ dialog chọn ổ xuất file (overlay).
    fn render_picker_dialog(
        &self,
        canvas: &mut crate::canvas::GuiCanvas,
        picker: &DrivePicker,
        x: usize,
        y: usize,
        w: usize,
        h: usize,
    ) {
        let ink = crate::theme::NEUTRAL_800;
        let white = crate::theme::WHITE;
        canvas.fill_rect(x, y, w, h, crate::theme::NEUTRAL_100);
        let (dx, dy, dw, _row_w, has_scrollbar) = picker_layout(picker, x, y, w, h);
        let dh: usize = 220;
        canvas.fill_rect(dx, dy, dw, dh, crate::theme::NEUTRAL_200);
        canvas.draw_border(dx, dy, dw, dh, crate::theme::NEUTRAL_600);
        canvas.fill_rect(dx, dy, dw, 34, crate::theme::NEUTRAL_700);
        canvas.draw_text(dx + 14, dy + 9, crate::i18n::tr("Chọn ổ xuất nhật ký"), white, crate::theme::NEUTRAL_700);
        canvas.fill_rect(dx + dw - 28, dy + 5, 22, 22, crate::theme::CRITICAL);
        canvas.draw_text(dx + dw - 22, dy + 8, "X", white, crate::theme::CRITICAL);
        canvas.draw_text(dx + 14, dy + 48,
            crate::i18n::tr("Lên/Xuống: chọn  Enter: xuất ở đây  Esc: hủy"),
            ink, crate::theme::NEUTRAL_200);
        let mut ly = dy + 80;
        for (idx, drive) in picker.drives.iter().enumerate().skip(picker.scroll_offset).take(PICKER_VISIBLE_ROWS) {
            let selected = idx == picker.selected;
            let row_bg = if selected { crate::theme::ACCENT } else { white };
            let fg = if selected { white } else { ink };
            canvas.fill_rect(dx + 18, ly, dw.saturating_sub(36), 30, row_bg);
            let mut line = FmtBuf::new();
            let _ = core::write!(
                line,
                "<{}>  {}  |  {} MiB  |  LBA {}",
                drive.code.text(), drive.fs.name(),
                drive.partition.sectors / 2048,
                drive.partition.start
            );
            canvas.draw_text(dx + 24, ly + 6, line.text(), fg, row_bg);
            ly += 34;
            if ly > dy + dh - 40 { break; }
        }
        if has_scrollbar {
            let sb_x = dx + dw.saturating_sub(29);
            let sb_h = dh.saturating_sub(120);
            crate::scrollbar::draw_with_state(
                canvas,
                sb_x,
                dy + 80,
                sb_h,
                picker.scroll_offset,
                picker.drives.len(),
                PICKER_VISIBLE_ROWS,
                picker.scroll.hover,
            );
        }
        if picker.drives.is_empty() {
            canvas.draw_text(dx + 14, dy + dh - 30,
                crate::i18n::tr("Không có phân vùng nào."),
                crate::theme::NEUTRAL_500, crate::theme::NEUTRAL_200);
        }
    }
}

impl App for EasyExplorer {
    fn handle_event(
        &mut self,
        event: InputEvent,
        fs: &mut Vfs,
        ctx: &mut AppContext,
        full: &mut bool,
        input: &mut bool,
        cursor: &mut bool,
    ) {
        EasyExplorer::handle_event(self, event, fs, ctx, full, input, cursor);
    }

    fn render_window(&mut self, canvas: &mut GuiCanvas, fs: &mut Vfs) {
        EasyExplorer::render_window(self, canvas, fs);
    }

    fn modal(&self) -> bool {
        EasyExplorer::modal(self)
    }

    fn on_input_result(
        &mut self,
        tag: u32,
        result: InputDialogResult,
        text: &str,
        fs: &mut Vfs,
        ctx: &mut AppContext,
    ) {
        EasyExplorer::on_input_result(self, tag, result, text, fs, ctx);
    }
}
