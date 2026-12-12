use crate::ahci::DiskSource;
use crate::block::BlockDevice;
use crate::log::LogLevel;
use core::fmt::Write;
use crate::canvas::GuiCanvas;
use crate::drive_manager::{Drive, DriveFs};
use crate::install_disk::SECTORS_PER_MIB;
use crate::installer_gui::{self, SetupOutcome};
use crate::power::Action;
use crate::ps2::{InputEvent, KeyEvent};
use crate::serial_println;
use crate::system_log::SystemLog;
use crate::text_navigation;
use crate::ui::app::{App, AppContext};
use crate::ui::dialogs::InputDialogResult;
use crate::ui::geom::Rect;
use crate::ui::widgets::{Button, ButtonKind, ButtonState, ListView, ListViewEvent, NavDir};
use crate::vfs::{
    File, Metadata, NodeId, Vfs, MAX_DIRECTORY_ENTRIES as MAX_NODES, NAME_CAPACITY as MAX_NAME_LEN,
    PATH_CAPACITY,
};

const EDITOR_BUFFER_SIZE: usize = 512;
const TEXT_CHAR_WIDTH: usize = 9;
const TEXT_LINE_HEIGHT: usize = 20;

fn explorer_page_rows(win_h: usize) -> usize {
    (win_h.saturating_sub(176) / 28).max(1)
}


#[derive(PartialEq, Clone, Copy, Debug)]
pub enum DesktopIcon {
    None,
    MySystem,
    EasyNote,
    SystemLog,
    InstallSetup,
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

// ============================================================================
// THONG TIN O DIA & PHAN VUNG (Easy Explorer - Quan ly o dia)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct DiskInfo {
    pub index: u8,
    pub present: bool,
    pub sectors: u64,
    pub size_mib: u64,
    pub model: [u8; 40],
    pub serial: [u8; 20],
}

impl DiskInfo {
    pub fn empty() -> Self {
        Self {
            index: 0,
            present: false,
            sectors: 0,
            size_mib: 0,
            model: [b' '; 40],
            serial: [b' '; 20],
        }
    }
    pub fn model_text(&self) -> &str {
        core::str::from_utf8(&self.model).unwrap_or("").trim()
    }
    pub fn serial_text(&self) -> &str {
        core::str::from_utf8(&self.serial).unwrap_or("").trim()
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PartitionEntry {
    /// LBA đầu phân vùng (u64 — đĩa GPT lớn có phân vùng sau mốc 2 TiB).
    pub start: u64,
    pub sectors: u64,
    pub part_type: u8,
    pub label: [u8; 11],
    pub utf8_label: [u8; crate::install_disk::DISPLAY_LABEL_CAP],
    pub utf8_label_len: u8,
    pub existing_fat32: bool,
    /// Hệ thống tệp nhận diện được từ boot sector ("NTFS", "exFAT"), rỗng nếu không nhận ra.
    pub fs_name: &'static str,
}

impl PartitionEntry {
    pub const fn empty() -> Self {
        Self {
            start: 0,
            sectors: 0,
            part_type: 0,
            label: *b"           ",
            utf8_label: [0; crate::install_disk::DISPLAY_LABEL_CAP],
            utf8_label_len: 0,
            existing_fat32: false,
            fs_name: "",
        }
    }
    pub fn size_mib(&self) -> u64 {
        self.sectors / u64::from(SECTORS_PER_MIB)
    }
    pub fn label_text(&self) -> &str {
        if self.utf8_label_len > 0 {
            let n = (self.utf8_label_len as usize).min(self.utf8_label.len());
            if let Ok(s) = core::str::from_utf8(&self.utf8_label[..n]) {
                return s.trim();
            }
        }
        core::str::from_utf8(&self.label).unwrap_or("").trim()
    }
    pub fn type_text(&self) -> &'static str {
        if !self.fs_name.is_empty() {
            self.fs_name
        } else {
            match self.part_type {
                0x0b | 0x0c => "FAT32",
                0x05 | 0x0f => crate::i18n::tr("Mở rộng"),
                0x07 => "NTFS / exFAT",
                0x83 => "Linux",
                0xef => "EFI",
                _ => crate::i18n::tr("Khác"),
            }
        }
    }
    pub fn status_text(&self) -> &'static str {
        if self.existing_fat32 || !self.fs_name.is_empty() {
            crate::i18n::tr("Đã định dạng")
        } else {
            crate::i18n::tr("Chưa định dạng")
        }
    }
}

const PART_PAGE_CAP: usize = 16;

#[derive(Clone, Copy)]
pub struct DiskPartitionPage {
    pub items: [PartitionEntry; PART_PAGE_CAP],
    pub len: usize,
    pub page_start: usize,
    pub total: usize,
    pub boot_sectors: u32,
    pub used_sectors: u64,
}

fn disk_partition_rows(win_h: usize) -> usize {
    (win_h.saturating_sub(128 + 50 + 32) / DISK_ROW_H).clamp(1, PART_PAGE_CAP)
}

fn write_usize_ascii(mut n: usize, out: &mut [u8], pos: &mut usize) {
    let mut tmp = [0u8; 20];
    let mut len = 0;
    if n == 0 {
        tmp[0] = b'0';
        len = 1;
    } else {
        while n > 0 && len < tmp.len() {
            tmp[len] = b'0' + (n % 10) as u8;
            n /= 10;
            len += 1;
        }
    }
    for i in (0..len).rev() {
        if *pos < out.len() {
            out[*pos] = tmp[i];
            *pos += 1;
        }
    }
}

fn stream_disk_partition_page(
    disk: &mut DiskSource,
    page_start: usize,
    rows: usize,
) -> Result<DiskPartitionPage, &'static str> {
    let mut sector = [0u8; 512];
    disk.read(0, &mut sector)?;
    let mut boot_sectors = 0u32;
    if sector[510..512] == [0x55, 0xaa] {
        let t1 = sector[450];
        let s1 = u32::from_le_bytes([sector[454], sector[455], sector[456], sector[457]]);
        let n1 = u32::from_le_bytes([sector[458], sector[459], sector[460], sector[461]]);
        let t2 = sector[466];
        let s2 = u32::from_le_bytes([sector[470], sector[471], sector[472], sector[473]]);
        let n2 = u32::from_le_bytes([sector[474], sector[475], sector[476], sector[477]]);
        if t1 == 0x20 && s1 == 1 && n1 > 0 && t2 == 0x0c && s2 == s1.saturating_add(n1) && n2 > 0 {
            let end = (s2 as u64 + n2 as u64).div_ceil(SECTORS_PER_MIB as u64) * SECTORS_PER_MIB as u64;
            if end < disk.sectors() {
                boot_sectors = end as u32;
            }
        }
    }
    let cap = rows.clamp(1, PART_PAGE_CAP);
    let mut page = DiskPartitionPage {
        items: [PartitionEntry::empty(); PART_PAGE_CAP],
        len: 0,
        page_start,
        total: 0,
        boot_sectors,
        used_sectors: 0,
    };
    crate::partitions::visit(disk, |d, p| {
        let p_end = p.start as u64 + p.sectors as u64;
        if boot_sectors > 0 && p_end <= boot_sectors as u64 {
            return Ok(());
        }
        page.used_sectors = page.used_sectors.saturating_add(p.sectors as u64);
        if page.total >= page_start && page.len < cap {
            let mut existing_fat32 = false;
            let mut fs_name = "";
            let mut label = *b"RAW PART   ";
            let mut utf8_label = [0u8; crate::install_disk::DISPLAY_LABEL_CAP];
            let mut utf8_label_len = 0u8;
            if d.read(p.start as u64, &mut sector).is_ok()
                && sector[510..512] == [0x55, 0xaa]
            {
                if &sector[82..90] == b"FAT32   "
                    && u16::from_le_bytes([sector[11], sector[12]]) == 512
                {
                    existing_fat32 = true;
                    label.copy_from_slice(&sector[71..82]);
                    for b in &mut label {
                        if !b.is_ascii_graphic() && *b != b' ' {
                            *b = b' ';
                        }
                    }
                } else if let Some(name) = crate::install_disk::detect_fs_name(&sector) {
                    // NTFS/exFAT: dòng phụ đã hiển thị loại hệ thống tệp (`fs_name`),
                    // nên nhãn chỉ giữ Volume Label thật từ MFT (rỗng nếu không đặt nhãn).
                    fs_name = name;
                    label = *b"           ";
                    if name == "NTFS" {
                        if let Some(n) = crate::install_disk::ntfs_volume_label(d, p.start, &mut utf8_label) {
                            utf8_label_len = n as u8;
                        }
                    }
                }
            }
            if !existing_fat32 && fs_name.is_empty()
                && crate::ext::probe(d, p.start)
            {
                // ext2/3/4: sector đầu không có 0x55AA (vùng boot trống) — dò
                // superblock tại byte 1024 của phân vùng, lấy s_volume_name.
                fs_name = "EXT";
                label = *b"           ";
                if let Some(n) = crate::ext::volume_label(d, p.start, &mut utf8_label) {
                    utf8_label_len = n as u8;
                }
            }
            page.items[page.len] = PartitionEntry {
                start: p.start,
                sectors: p.sectors,
                part_type: p.kind,
                label,
                utf8_label,
                utf8_label_len,
                existing_fat32,
                fs_name,
            };
            page.len += 1;
        }
        page.total += 1;
        Ok(())
    })?;
    Ok(page)
}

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
pub fn draw_desktop_icons(canvas: &mut GuiCanvas, selected_icon: DesktopIcon) {
    serial_println!("[GUI] draw_desktop_icons start");
    // 1. Icon 1: My System tại (20, 20)
    serial_println!("[GUI] icon1 fill_rect");
    if selected_icon == DesktopIcon::MySystem {
        canvas.fill_round_rect_alpha(20, 20, 96, 84, crate::theme::RADIUS_CONTROL, crate::theme::WHITE, 28);
        canvas.stroke_round_rect_alpha(20, 20, 96, 84, crate::theme::RADIUS_CONTROL, crate::theme::WHITE, 70);
    }
    // Vỏ màn hình Monitor (Fluent rounded tile)
    canvas.fill_round_rect(46, 26, 44, 30, 4, crate::theme::NEUTRAL_700);
    canvas.stroke_round_rect(46, 26, 44, 30, 4, crate::theme::NEUTRAL_400);
    // Màn hình hiển thị
    canvas.fill_round_rect(49, 29, 38, 24, 2, crate::theme::ACCENT_MID);
    canvas.fill_round_rect(53, 33, 16, 12, 2, crate::theme::ACCENT_LIGHT);
    // Chân đế Monitor
    canvas.fill_rect(65, 56, 6, 5, crate::theme::NEUTRAL_400);
    canvas.fill_round_rect(57, 61, 22, 3, 1, crate::theme::NEUTRAL_300);
    // Tên Icon
    let label = crate::i18n::tr("Máy tính");
    let label_x = 20 + 96usize.saturating_sub(GuiCanvas::text_width(label)) / 2;
    canvas.draw_text_shadowed(label_x, 72, label, crate::theme::WHITE);

    // 2. Icon 2: Easy Setup tại (20, 116) - thẳng hàng lưới dọc dưới "Máy tính"
    if installer_gui::is_setup_available() {
        let selected_setup = selected_icon == DesktopIcon::InstallSetup;
        if selected_setup {
            canvas.fill_round_rect_alpha(20, 116, 96, 84, crate::theme::RADIUS_CONTROL, crate::theme::WHITE, 28);
            canvas.stroke_round_rect_alpha(20, 116, 96, 84, crate::theme::RADIUS_CONTROL, crate::theme::WHITE, 70);
        }
        canvas.fill_round_rect(46, 122, 44, 34, 4, crate::theme::NEUTRAL_700);
        canvas.stroke_round_rect(46, 122, 44, 34, 4, crate::theme::NEUTRAL_400);
        canvas.fill_round_rect(50, 146, 36, 6, 2, crate::theme::NEUTRAL_900);
        canvas.fill_rect(53, 148, 8, 2, crate::theme::SUCCESS_MINT);
        canvas.fill_rect(65, 127, 6, 10, crate::theme::ACCENT_LIGHT);
        canvas.fill_rect(61, 135, 14, 3, crate::theme::ACCENT_LIGHT);
        canvas.fill_rect(64, 138, 8, 3, crate::theme::ACCENT_LIGHT);
        let setup_lbl = crate::i18n::tr("Cài đặt");
        let setup_lx = 20 + 96usize.saturating_sub(GuiCanvas::text_width(setup_lbl)) / 2;
        canvas.draw_text_shadowed(setup_lx, 166, setup_lbl, crate::theme::WHITE);
    }
    serial_println!("[GUI] draw_desktop_icons done");
}

// Vẽ nền Desktop và Icon: My System
pub fn draw_desktop(
    canvas: &mut GuiCanvas,
    screen_w: usize,
    screen_h: usize,
    selected_icon: DesktopIcon,
) {
    serial_println!("[GUI] draw_desktop start");
    canvas.fill_wallpaper(0, 0, screen_w, screen_h);
    serial_println!("[GUI] fill_rect done");
    draw_desktop_icons(canvas, selected_icon);
    serial_println!("[GUI] draw_desktop_icons done");
}

// Vẽ riêng ô nhập text popup (Dirty-Rect)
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

// ============================================================================
// TRÌNH SOẠN THẢO VĂN BẢN "EASY NOTEPAD"
// ============================================================================
#[derive(PartialEq, Clone, Copy)]
pub enum NotepadAction {
    None,
    RedrawTextOnly,
    RedrawFullWindow,
    Close,
}

pub struct EasyNotepad {
    pub file_idx: NodeId,
    pub title: [u8; MAX_NAME_LEN],
    pub title_len: usize,
    pub buffer: [u8; EDITOR_BUFFER_SIZE],
    pub buffer_len: usize,
    pub cursor_pos: usize,
    scroll_row: usize,
    scroll: crate::scrollbar::ScrollState,
    preferred_column: Option<usize>,
    selection_anchor: Option<usize>,
    pub status_msg: &'static str,
    pub is_modified: bool,
    pub win_x: usize,
    pub win_y: usize,
    pub win_w: usize,
    pub win_h: usize,
}

impl EasyNotepad {
    pub fn open(
        file_idx: NodeId,
        fs: &mut Vfs,
        win_x: usize,
        win_y: usize,
        win_w: usize,
        win_h: usize,
    ) -> Result<Self,&'static str> {
        let node = fs.stat(file_idx)?;
        if node.is_dir{return Err("Không thể soạn thảo thư mục.");}
        if node.size>EDITOR_BUFFER_SIZE as u64{return Err("Tệp vượt bộ đệm 512 byte của Ghi chú.");}
        let mut title = [0u8; MAX_NAME_LEN];
        title[..node.name.text().len()].copy_from_slice(node.name.text().as_bytes());

        let mut buffer = [0u8; EDITOR_BUFFER_SIZE];
        let mut buffer_len = node.size as usize;
        {
            let mut file = fs.open(file_idx)?;
            let mut copied = 0;
            while copied < buffer_len {
                let n = file.read(&mut buffer[copied..buffer_len])?;
                if n == 0 {
                    return Err("Tệp kết thúc sớm khi đọc.");
                }
                copied += n;
            }
        }

        core::str::from_utf8(&buffer[..buffer_len]).map_err(|_| "Tệp không phải văn bản UTF-8 hợp lệ.")?;
        if buffer[..buffer_len].starts_with(&[0xef, 0xbb, 0xbf]) {
            buffer.copy_within(3..buffer_len, 0);
            buffer_len -= 3;
        }

        let mut editor = Self {
            file_idx,
            title,
            title_len: node.name.text().len(),
            buffer,
            buffer_len,
            cursor_pos: buffer_len,
            scroll_row: 0,
            scroll: crate::scrollbar::ScrollState::new(),
            preferred_column: None,
            selection_anchor: None,
            status_msg: "Sẵn sàng. Nhấn Ctrl+S để lưu, [Đóng]/Esc để quay lại.",
            is_modified: false,
            win_x,
            win_y,
            win_w,
            win_h,
        };
        editor.ensure_cursor_visible();
        Ok(editor)
    }

    pub fn save(&mut self, fs: &mut Vfs) {
        if !fs.stat(self.file_idx).is_ok_and(|meta|!meta.is_dir) {
            self.status_msg = "Tệp đã bị xóa/thay thế. Nội dung chưa được lưu.";
            return;
        }
        if let Err(err) = fs.write_file(self.file_idx, &self.buffer[..self.buffer_len]) {
            self.status_msg = err;
            return;
        }
        self.is_modified = false;
        self.status_msg = "Đã lưu tệp thành công! (Ctrl+S)";
    }

    fn text_columns(&self) -> usize {
        (self.win_w.saturating_sub(52) / TEXT_CHAR_WIDTH).max(1)
    }

    fn text_rows(&self) -> usize {
        (self.win_h.saturating_sub(138) / TEXT_LINE_HEIGHT).max(1)
    }

    fn move_cursor_rows(&mut self, up: bool, rows: usize) {
        let text = &self.buffer[..self.buffer_len];
        let columns = self.text_columns();
        let (row, column) = text_navigation::position(text, columns, self.cursor_pos);
        let column = *self.preferred_column.get_or_insert(column);
        self.cursor_pos = if up && rows > row {
            0
        } else {
            let target = if up { row - rows } else { row.saturating_add(rows) };
            text_navigation::index_at(text, columns, target, column)
        };
    }

    fn ensure_cursor_visible(&mut self) {
        let text = &self.buffer[..self.buffer_len];
        let columns = self.text_columns();
        let visible_rows = self.text_rows();
        let row = text_navigation::position(text, columns, self.cursor_pos).0;
        if row < self.scroll_row {
            self.scroll_row = row;
        } else if row >= self.scroll_row + visible_rows {
            self.scroll_row = row + 1 - visible_rows;
        }
        let total_rows = text_navigation::position(text, columns, self.buffer_len).0 + 1;
        self.scroll_row = self.scroll_row.min(total_rows.saturating_sub(visible_rows));
    }

    fn selection_range(&self) -> Option<(usize, usize)> {
        self.selection_anchor.and_then(|anchor| {
            if anchor == self.cursor_pos { None } else {
                Some((anchor.min(self.cursor_pos), anchor.max(self.cursor_pos)))
            }
        })
    }

    fn delete_selection(&mut self) -> bool {
        let range = self.selection_range();
        self.selection_anchor = None;
        if let Some((start, end)) = range {
            self.buffer.copy_within(end..self.buffer_len, start);
            self.buffer_len -= end - start;
            self.cursor_pos = start;
            self.is_modified = true;
            self.status_msg = "Đang chỉnh sửa...";
            true
        } else {
            false
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, fs: &mut Vfs) -> NotepadAction {
        let selection = self.selection_range();
        if matches!(key, KeyEvent::Left | KeyEvent::Right | KeyEvent::Up | KeyEvent::Down
            | KeyEvent::Home | KeyEvent::End | KeyEvent::CtrlHome | KeyEvent::CtrlEnd
            | KeyEvent::PageUp | KeyEvent::PageDown) {
            self.selection_anchor = None;
        }
        if !matches!(key, KeyEvent::Up | KeyEvent::Down | KeyEvent::PageUp | KeyEvent::PageDown) {
            self.preferred_column = None;
        }
        let action = match key {
            KeyEvent::Ctrl('a') => {
                self.selection_anchor = if self.buffer_len > 0 { Some(0) } else { None };
                self.cursor_pos = self.buffer_len;
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::Ctrl('s') => {
                self.save(fs);
                NotepadAction::RedrawFullWindow
            }
            KeyEvent::Ctrl('v') => crate::clipboard::with_text(|text| {
                let removed=selection.map_or(0,|(start,end)|end-start);
                if self.buffer_len-removed+text.len()>EDITOR_BUFFER_SIZE {
                    self.status_msg="Bộ nhớ tạm vượt giới hạn tệp (512 byte).";
                    return NotepadAction::RedrawFullWindow;
                }
                self.delete_selection();
                self.buffer.copy_within(self.cursor_pos..self.buffer_len,self.cursor_pos+text.len());
                self.buffer[self.cursor_pos..self.cursor_pos+text.len()].copy_from_slice(text.as_bytes());
                self.buffer_len+=text.len();self.cursor_pos+=text.len();self.is_modified=true;
                self.status_msg="Đã dán nội dung từ bộ nhớ tạm.";
                NotepadAction::RedrawTextOnly
            }),
            KeyEvent::Esc => {
                if selection.is_some() {
                    self.selection_anchor = None;
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::Close
                }
            }
            KeyEvent::Left => {
                if let Some((start, _)) = selection {
                    self.cursor_pos = start;
                    NotepadAction::RedrawTextOnly
                } else if self.cursor_pos > 0 {
                    self.cursor_pos = crate::text::previous(&self.buffer[..self.buffer_len], self.cursor_pos);
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Right => {
                if let Some((_, end)) = selection {
                    self.cursor_pos = end;
                    NotepadAction::RedrawTextOnly
                } else if self.cursor_pos < self.buffer_len {
                    self.cursor_pos = crate::text::next(&self.buffer[..self.buffer_len], self.cursor_pos);
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Up => {
                self.move_cursor_rows(true, 1);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::Down => {
                self.move_cursor_rows(false, 1);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::Home => {
                self.cursor_pos = text_navigation::line_start(&self.buffer[..self.buffer_len], self.cursor_pos);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::End => {
                self.cursor_pos = text_navigation::line_end(&self.buffer[..self.buffer_len], self.cursor_pos);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::CtrlHome => {
                self.cursor_pos = 0;
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::CtrlEnd => {
                self.cursor_pos = self.buffer_len;
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::PageUp => {
                let rows = self.text_rows();
                self.move_cursor_rows(true, rows);
                self.scroll_row = self.scroll_row.saturating_sub(rows);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::PageDown => {
                let rows = self.text_rows();
                self.move_cursor_rows(false, rows);
                self.scroll_row = self.scroll_row.saturating_add(rows);
                NotepadAction::RedrawTextOnly
            }
            KeyEvent::Backspace => {
                if self.delete_selection() {
                    NotepadAction::RedrawTextOnly
                } else if self.cursor_pos > 0 {
                    let previous = crate::text::previous(&self.buffer[..self.buffer_len], self.cursor_pos);
                    self.buffer.copy_within(self.cursor_pos..self.buffer_len, previous);
                    self.buffer_len -= self.cursor_pos - previous;
                    self.cursor_pos = previous;
                    self.is_modified = true;
                    self.status_msg = "Đang chỉnh sửa...";
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Delete => {
                if self.delete_selection() {
                    NotepadAction::RedrawTextOnly
                } else if self.cursor_pos < self.buffer_len {
                    let next = crate::text::next(&self.buffer[..self.buffer_len], self.cursor_pos);
                    self.buffer.copy_within(next..self.buffer_len, self.cursor_pos);
                    self.buffer_len -= next - self.cursor_pos;
                    self.is_modified = true;
                    self.status_msg = "Đang chỉnh sửa...";
                    NotepadAction::RedrawTextOnly
                } else {
                    NotepadAction::None
                }
            }
            KeyEvent::Enter => {
                self.delete_selection();
                if self.buffer_len < EDITOR_BUFFER_SIZE {
                    for i in (self.cursor_pos..self.buffer_len).rev() {
                        self.buffer[i + 1] = self.buffer[i];
                    }
                    self.buffer[self.cursor_pos] = b'\n';
                    self.cursor_pos += 1;
                    self.buffer_len += 1;
                    self.is_modified = true;
                    self.status_msg = "Đang chỉnh sửa...";
                    NotepadAction::RedrawTextOnly
                } else {
                    self.status_msg = "Đã đạt giới hạn 512 byte!";
                    NotepadAction::RedrawTextOnly
                }
            }
            KeyEvent::Char(c) => {
                let mut encoded = [0u8; 4];
                let bytes = c.encode_utf8(&mut encoded).as_bytes();
                let removed = selection.map_or(0, |(a, b)| b - a);
                if self.buffer_len - removed + bytes.len() <= EDITOR_BUFFER_SIZE {
                    self.delete_selection();
                    self.buffer.copy_within(self.cursor_pos..self.buffer_len, self.cursor_pos + bytes.len());
                    self.buffer[self.cursor_pos..self.cursor_pos + bytes.len()].copy_from_slice(bytes);
                    self.cursor_pos += bytes.len();
                    self.buffer_len += bytes.len();
                    self.is_modified = true;
                    self.status_msg = "Đang chỉnh sửa...";
                    NotepadAction::RedrawTextOnly
                } else {
                    self.status_msg = "Đã đạt giới hạn 512 byte!";
                    NotepadAction::RedrawFullWindow
                }
            }
            _ => NotepadAction::None,
        };
        self.ensure_cursor_visible();
        action
    }

    fn total_text_rows(&self) -> usize {
        text_navigation::position(&self.buffer[..self.buffer_len], self.text_columns(), self.buffer_len).0 + 1
    }

    pub fn handle_mouse_up(&mut self) {
        self.scroll.on_up();
    }

    pub fn clear_hover(&mut self) -> bool {
        self.scroll.clear_hover()
    }

    pub fn poll_hover(&mut self) -> bool {
        let total = self.total_text_rows();
        let rows = self.text_rows();
        if let Some(next) = self.scroll.poll_hover(self.scroll_row, total, rows) {
            self.scroll_row = next;
            true
        } else {
            false
        }
    }

    pub fn handle_mouse_move(&mut self, mx: usize, my: usize) -> bool {
        let total = self.total_text_rows();
        let rows = self.text_rows();
        let sb_x = self.win_x + self.win_w.saturating_sub(29);
        let (moved, hover_changed) = self.scroll.on_move(
            mx, my, sb_x, self.win_y + 76, self.win_h.saturating_sub(118), self.scroll_row, total, rows,
        );
        if let Some(next) = moved {
            self.scroll_row = next;
            return true;
        }
        hover_changed
    }

    pub fn handle_mouse_click(
        &mut self,
        mx: usize,
        my: usize,
        fs: &mut Vfs,
    ) -> NotepadAction {
        let total = self.total_text_rows();
        let rows = self.text_rows();
        let sb_x = self.win_x + self.win_w.saturating_sub(29);
        if let Some(next) = self.scroll.on_click(
            mx, my, sb_x, self.win_y + 76, self.win_h.saturating_sub(118), self.scroll_row, total, rows,
        ) {
            self.scroll_row = next;
            return NotepadAction::RedrawFullWindow;
        }
        let btn_y = self.win_y + 39;
        if my >= btn_y && my <= btn_y + 24 {
            // Nút Lưu [Ctrl+S]
            if mx >= self.win_x + 14 && mx <= self.win_x + 144 {
                self.save(fs);
                return NotepadAction::RedrawFullWindow;
            }
            // Nút Đóng [Esc]
            if mx >= self.win_x + 154 && mx <= self.win_x + 264 {
                return NotepadAction::Close;
            }
        }
        NotepadAction::None
    }

    // Vẽ toàn bộ cửa sổ Notepad
    pub fn render(&self, canvas: &mut GuiCanvas) {
        let win_x = self.win_x;
        let win_y = self.win_y;
        let win_w = self.win_w;
        let win_h = self.win_h;

        canvas.fill_rect(win_x, win_y, win_w, win_h, crate::theme::NEUTRAL_50);
        canvas.draw_border(win_x, win_y, win_w, win_h, crate::theme::TEAL_700);

        // Thanh tiêu đề màu xanh ngọc
        canvas.fill_rect(win_x, win_y, win_w, 34, crate::theme::TEAL_700);
        let fname = core::str::from_utf8(&self.title[..self.title_len]).unwrap_or("Untitled.txt");
        let mut title_buf = [0u8; 64];
        let mut cur = 0;
        let prefix = crate::i18n::tr("Ghi chú - ").as_bytes();
        title_buf[cur..cur + prefix.len()].copy_from_slice(prefix);
        cur += prefix.len();
        let fname_bytes = fname.as_bytes();
        let cp_len = crate::text::prefix_len(fname, title_buf.len() - cur - crate::i18n::tr(" (*Chưa lưu)").len());
        title_buf[cur..cur + cp_len].copy_from_slice(&fname_bytes[..cp_len]);
        cur += cp_len;
        if self.is_modified {
            let mod_tag = crate::i18n::tr(" (*Chưa lưu)").as_bytes();
            title_buf[cur..cur + mod_tag.len()].copy_from_slice(mod_tag);
            cur += mod_tag.len();
        }
        let full_title = core::str::from_utf8(&title_buf[..cur]).unwrap_or(crate::i18n::tr("Ghi chú"));
        canvas.draw_text(win_x + 14, win_y + 9, full_title, crate::theme::WHITE, crate::theme::TEAL_700);

        // Nút Close [X] màu đỏ góc trên bên phải
        let close_x = win_x + win_w - 28;
        let close_y = win_y + 5;
        canvas.fill_rect(close_x, close_y, 22, 22, crate::theme::CRITICAL);
        canvas.draw_text(close_x + 6, close_y + 3, "X", crate::theme::WHITE, crate::theme::CRITICAL);

        // Thanh công cụ
        canvas.fill_rect(win_x + 2, win_y + 34, win_w - 4, 34, crate::theme::NEUTRAL_200);
        let btn_y = win_y + 39;
        draw_button(canvas, win_x + 14, btn_y, 130, crate::i18n::tr("[Lưu] (Ctrl+S)"));
        draw_button(canvas, win_x + 154, btn_y, 110, crate::i18n::tr("[Đóng] (Esc)"));

        // Thông tin dung lượng file
        let mut size_buf = [0u8; 16];
        let sz_str = format_file_size(self.buffer_len, &mut size_buf);
        canvas.draw_text(win_x + 280, win_y + 44, crate::i18n::tr("Dung lượng: "), crate::theme::NEUTRAL_600, crate::theme::NEUTRAL_200);
        canvas.draw_text(win_x + 368, win_y + 44, sz_str, crate::theme::TEAL_700, crate::theme::NEUTRAL_200);
        canvas.draw_text(win_x + 420, win_y + 44, "/ 512 B", crate::theme::NEUTRAL_500, crate::theme::NEUTRAL_200);

        // Vẽ nội dung văn bản và thanh trạng thái
        self.render_text_area_only(canvas);
    }

    // CHỈ vẽ lại khung soạn thảo văn bản + thanh trạng thái (Dirty-Rect)
    pub fn render_text_area_only(&self, canvas: &mut GuiCanvas) -> (usize, usize, usize, usize) {
        let win_x = self.win_x;
        let win_y = self.win_y;
        let win_w = self.win_w;
        let win_h = self.win_h;

        let box_x = win_x + 14;
        let box_y = win_y + 74;
        let box_w = win_w - 28;
        let box_h = win_h - 114;

        canvas.fill_rect(box_x, box_y, box_w, box_h, crate::theme::WHITE);
        canvas.draw_border(box_x, box_y, box_w, box_h, crate::theme::NEUTRAL_400);

        let columns = self.text_columns();
        let visible_rows = self.text_rows();
        let (mut row, mut column) = (0, 0);
        let selection = self.selection_range();
        let text = core::str::from_utf8(&self.buffer[..self.buffer_len]).unwrap_or("");
        for (i, ch) in crate::text::cell_indices(text).chain(core::iter::once((self.buffer_len, '\0'))) {
            if row >= self.scroll_row && row < self.scroll_row + visible_rows {
                let cur_x = box_x + 12 + column * TEXT_CHAR_WIDTH;
                let cur_y = box_y + 12 + (row - self.scroll_row) * TEXT_LINE_HEIGHT;
                let selected = selection.map_or(false, |(start, end)| i >= start && i < end);
                let (foreground, background) = if selected {
                    (crate::theme::WHITE, crate::theme::ACCENT)
                } else {
                    (crate::theme::NEUTRAL_900, crate::theme::WHITE)
                };
                if selected {
                    canvas.fill_rect(cur_x, cur_y, TEXT_CHAR_WIDTH, TEXT_LINE_HEIGHT, background);
                }
                if i < self.buffer_len && self.buffer[i] != b'\n' {
                    let mut encoded = [0u8; 4];
                    canvas.draw_text(cur_x, cur_y, ch.encode_utf8(&mut encoded), foreground, background);
                }
                if i == self.cursor_pos {
                    canvas.fill_rect(cur_x, cur_y + 1, 2, 16, crate::theme::TEAL_700);
                }
            }
            if i < self.buffer_len {
                if self.buffer[i] == b'\n' || column + 1 == columns {
                    row += 1;
                    column = 0;
                } else {
                    column += 1;
                }
            }
        }

        let total_rows = self.total_text_rows();
        crate::scrollbar::draw_with_state(
            canvas,
            win_x + win_w.saturating_sub(29),
            box_y + 2,
            box_h.saturating_sub(4),
            self.scroll_row,
            total_rows,
            visible_rows,
            self.scroll.hover,
        );

        let status_y = win_y + win_h - 34;
        canvas.fill_rect(win_x + 2, status_y, win_w - 4, 32, crate::theme::NEUTRAL_200);
        canvas.draw_text(
            win_x + 14,
            status_y + 8, crate::i18n::tr(self.status_msg),
            crate::theme::NEUTRAL_900,
            crate::theme::NEUTRAL_200,
        );

        (box_x, box_y, box_w, win_h - 76)
    }
}

// ============================================================================
// ỨNG DỤNG "EASY EXPLORER" (KÉO THẢ CỬA SỔ & DESKTOP ICONS)
// ============================================================================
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

const DISK_ROW_H: usize = 56;
const DISK_LIST_Y_OFFSET: usize = 112;

/// Vẽ 1 dòng o dia (hard drive) trong danh sach o dia.
fn render_disk_row(
    canvas: &mut GuiCanvas,
    x: usize,
    y: usize,
    w: usize,
    disk: &DiskInfo,
    drive_number: usize,
    is_selected: bool,
) {
    let (row_bg, text_fg) = if is_selected {
        (crate::theme::ACCENT, crate::theme::WHITE)
    } else {
        (crate::theme::WHITE, crate::theme::NEUTRAL_800)
    };
    canvas.fill_rect(x + 4, y, w - 8, DISK_ROW_H.saturating_sub(4), row_bg);

    // Icon o dia (hinh o cung, khac icon thu muc)
    crate::drive_manager::draw_drive_icon(canvas, x + 13, y + 16);

    // Display detected drives in order as <A1>, <A2>, ... .
    let mut title_buf = [0u8; 64];
    let mut cur = 0;
    title_buf[cur] = b'<';
    cur += 1;
    title_buf[cur] = b'A';
    cur += 1;
    title_buf[cur] = b'0' + drive_number as u8;
    cur += 1;
    title_buf[cur] = b'>';
    cur += 1;
    title_buf[cur..cur + 3].copy_from_slice(b" - ");
    cur += 3;
    let model = disk.model_text();
    if !model.is_empty() {
        title_buf[cur..cur + 1].copy_from_slice(b"(");
        cur += 1;
        let m_len = model.as_bytes().len().min(title_buf.len() - cur - 2);
        title_buf[cur..cur + m_len].copy_from_slice(&model.as_bytes()[..m_len]);
        cur += m_len;
        title_buf[cur..cur + 1].copy_from_slice(b")");
        cur += 1;
    }
    let title = core::str::from_utf8(&title_buf[..cur]).unwrap_or(crate::i18n::tr("Ổ đĩa"));
    canvas.draw_text(x + 44, y + 6, title, text_fg, row_bg);

    // Dung luong (chuyen so sang buf, khong su dung format!)
    let mut size_buf = [0u8; 32];
    let mut sz_cur = 0;
    let mut size_temp = [0u8; 12];
    let mut s = disk.size_mib;
    let mut i = 0;
    while s > 0 && i < size_temp.len() {
        size_temp[i] = b'0' + (s % 10) as u8;
        s /= 10;
        i += 1;
    }
    for j in (0..i).rev() {
        size_buf[sz_cur] = size_temp[j];
        sz_cur += 1;
    }
    if sz_cur == 0 {
        size_buf[sz_cur] = b'0';
        sz_cur += 1;
    }
    let mib_str = b" MiB";
    size_buf[sz_cur..sz_cur + 4].copy_from_slice(mib_str);
    sz_cur += 4;
    let serial = disk.serial_text();
    if !serial.is_empty() {
        size_buf[sz_cur] = b' ';
        sz_cur += 1;
        let s = serial.as_bytes();
        let sl = s.len().min(32 - sz_cur);
        size_buf[sz_cur..sz_cur + sl].copy_from_slice(&s[..sl]);
        sz_cur += sl;
    }
    let sz_text = core::str::from_utf8(&size_buf[..sz_cur]).unwrap_or("");
    canvas.draw_text(x + 44, y + 26, sz_text, crate::theme::NEUTRAL_600, row_bg);

    // Trang thai
    canvas.draw_text(
        x + w - 140,
        y + 6,
        crate::i18n::tr("Sẵn sàng"),
        crate::theme::TEAL_600,
        row_bg,
    );
    canvas.draw_text(
        x + w - 140,
        y + 26,
        "ATA LBA28",
        crate::theme::NEUTRAL_500,
        row_bg,
    );
}

/// Vẽ 1 dòng phan vung trong danh sach phan vung cua mot o dia.
fn render_partition_row(
    canvas: &mut GuiCanvas,
    x: usize,
    y: usize,
    w: usize,
    part: &PartitionEntry,
    is_selected: bool,
    idx: usize,
) {
    let (row_bg, text_fg) = if is_selected {
        (crate::theme::ACCENT, crate::theme::WHITE)
    } else {
        (crate::theme::WHITE, crate::theme::NEUTRAL_800)
    };
    canvas.fill_rect(x + 4, y, w - 8, DISK_ROW_H.saturating_sub(4), row_bg);

    // Icon phan vung
    let icon_x = x + 14;
    let icon_y = y + 4;
    let part_color = if part.existing_fat32 {
        crate::theme::TEAL_600
    } else if !part.fs_name.is_empty() {
        crate::theme::BLUE_500
    } else {
        crate::theme::CAUTION
    };
    canvas.fill_rect(icon_x, icon_y, 20, 16, part_color);
    canvas.fill_rect(icon_x + 6, icon_y + 4, 8, 8, crate::theme::WHITE);
    canvas.fill_rect(icon_x + 8, icon_y + 12, 4, 2, crate::theme::NEUTRAL_800);

    // Ten phan vung (ho tro so thu tu nhieu chu so: Phan vung 1 .. Phan vung 1000+)
    let mut title_buf = [0u8; 64];
    let mut cur = 0;
    let prefix = crate::i18n::tr("Phân vùng ").as_bytes();
    title_buf[cur..cur + prefix.len()].copy_from_slice(prefix);
    cur += prefix.len();
    write_usize_ascii(idx + 1, &mut title_buf, &mut cur);
    let label = part.label_text();
    if !label.is_empty() {
        title_buf[cur..cur + 2].copy_from_slice(b" [");
        cur += 2;
        let l = crate::text::prefix_len(label, title_buf.len().saturating_sub(cur + 1));
        title_buf[cur..cur + l].copy_from_slice(&label.as_bytes()[..l]);
        cur += l;
        title_buf[cur] = b']';
        cur += 1;
    }
    let title = core::str::from_utf8(&title_buf[..cur]).unwrap_or(crate::i18n::tr("Phân vùng"));
    canvas.draw_text(x + 44, y + 6, title, text_fg, row_bg);

    // Loai + dung luong
    let mut info_buf = [0u8; 64];
    let mut icur = 0;
    let type_str = part.type_text();
    info_buf[icur..icur + type_str.len()].copy_from_slice(type_str.as_bytes());
    icur += type_str.len();
    info_buf[icur] = b' ';
    icur += 1;
    info_buf[icur] = b'(';
    icur += 1;
    // Chuyen size_mib sang buf (khong su dung format!)
    let mut size_temp = [0u8; 12];
    let mut sz = part.size_mib();
    let mut si = 0;
    while sz > 0 && si < size_temp.len() {
        size_temp[si] = b'0' + (sz % 10) as u8;
        sz /= 10;
        si += 1;
    }
    for j in (0..si).rev() {
        info_buf[icur] = size_temp[j];
        icur += 1;
    }
    if si == 0 {
        info_buf[icur] = b'0';
        icur += 1;
    }
    let mib_str = b" MiB)";
    info_buf[icur..icur + 5].copy_from_slice(mib_str);
    icur += 5;
    let info_text = core::str::from_utf8(&info_buf[..icur]).unwrap_or("");
    canvas.draw_text(x + 44, y + 26, info_text, crate::theme::NEUTRAL_600, row_bg);

    // Trang thai
    let st = part.status_text();
    let st_color = if part.existing_fat32 {
        crate::theme::TEAL_600
    } else if !part.fs_name.is_empty() {
        crate::theme::BLUE_500
    } else {
        crate::theme::CRITICAL_DARK
    };
    canvas.draw_text(x + w - 140, y + 6, st, st_color, row_bg);
    // Bat dau phan vung (LBA)
    let mut start_buf = [0u8; 12];
    let mut start_temp = [0u8; 12];
    let mut s = part.start;
    let mut i = 0;
    while s > 0 && i < start_temp.len() {
        start_temp[i] = b'0' + (s % 10) as u8;
        s /= 10;
        i += 1;
    }
    let mut out_len = 0;
    for j in (0..i).rev() {
        start_buf[out_len] = start_temp[j];
        out_len += 1;
    }
    if out_len == 0 {
        start_buf[out_len] = b'0';
        out_len = 1;
    }
    canvas.draw_text(
        x + w - 140,
        y + 26,
        core::str::from_utf8(&start_buf[..out_len]).unwrap_or("0"),
        crate::theme::NEUTRAL_500,
        row_bg,
    );
}

/// Vẽ toàn bộ man hinh danh sach o dia (This PC style).
pub fn render_disk_list(
    canvas: &mut GuiCanvas,
    disks: &[Option<DiskInfo>; 4],
    disk_count: usize,
    selected_disk: usize,
    win_x: usize,
    win_y: usize,
    win_w: usize,
    win_h: usize,
    status_msg: &str,
) {
    canvas.fill_rect(win_x, win_y, win_w, win_h, crate::theme::WINDOW_BG);
    canvas.draw_border(win_x, win_y, win_w, win_h, crate::theme::ACCENT_DARK);

    // Thanh tieu de
    canvas.fill_rect(win_x, win_y, win_w, 34, crate::theme::ACCENT_DARK);
    canvas.draw_text(
        win_x + 14,
        win_y + 9,
        crate::i18n::tr("Trình quản lý tệp - Ổ đĩa & Thiết bị"),
        crate::theme::WHITE,
        crate::theme::ACCENT_DARK,
    );
    let close_x = win_x + win_w - 28;
    let close_y = win_y + 5;
    canvas.fill_rect(close_x, close_y, 22, 22, crate::theme::CRITICAL);
    canvas.draw_text(close_x + 6, close_y + 3, "X", crate::theme::WHITE, crate::theme::CRITICAL);

    // Thanh co so
    canvas.fill_rect(win_x + 2, win_y + 34, win_w - 4, 34, crate::theme::TOOLBAR_BG);
    let btn_y = win_y + 39;
    draw_button(canvas, win_x + 14, btn_y, 118, crate::i18n::tr("+ Ổ đĩa mới [N]"));
    draw_button(canvas, win_x + 136, btn_y, 98, crate::i18n::tr("Quét lại [S]"));
    draw_button(canvas, win_x + 238, btn_y, 118, crate::i18n::tr("Thuộc tính [R]"));
    draw_button(canvas, win_x + 360, btn_y, 106, crate::i18n::tr("< Hệ thống RAM [Bksp]"));
    draw_button(canvas, win_x + 470, btn_y, 100, crate::i18n::tr("Đóng [Esc]"));

    // Danh sach o dia
    let list_x = win_x + 14;
    let list_y = win_y + DISK_LIST_Y_OFFSET;
    let list_w = win_w - 28;
    let list_h = win_h - DISK_LIST_Y_OFFSET - 50;
    canvas.fill_rect(list_x, list_y, list_w, list_h, crate::theme::WHITE);
    canvas.draw_border(list_x, list_y, list_w, list_h, crate::theme::NEUTRAL_300);

    if disk_count == 0 {
        canvas.draw_text(
            list_x + 20,
            list_y + 40,
            crate::i18n::tr("(Không phát hiện ổ cứng IDE nào - Nhấn [S] để quét lại)"),
            crate::theme::NEUTRAL_400,
            crate::theme::WHITE,
        );
    } else {
        for i in 0..disk_count {
            if let Some(disk) = disks[i] {
                let row_y = list_y + 12 + i * DISK_ROW_H;
                render_disk_row(canvas, list_x, row_y, list_w, &disk, i + 1, i == selected_disk);
            }
        }
    }

    // Thanh trang thai
    let status_y = win_y + win_h - 36;
    canvas.fill_rect(win_x + 2, status_y, win_w - 4, 34, crate::theme::NEUTRAL_200);
    canvas.draw_text(
        win_x + 14,
        status_y + 9, crate::i18n::tr(status_msg),
        crate::theme::NEUTRAL_900,
        crate::theme::NEUTRAL_200,
    );
}

/// Vẽ man hinh danh sach phan vung cua mot o dia (EBR streaming theo trang, khong gioi han so luong).
pub fn render_disk_partitions(
    canvas: &mut GuiCanvas,
    disk: &DiskInfo,
    page: &DiskPartitionPage,
    selected_part: usize,
    scroll_hover: crate::scrollbar::ArrowHover,
    win_x: usize,
    win_y: usize,
    win_w: usize,
    win_h: usize,
) {
    canvas.fill_rect(win_x, win_y, win_w, win_h, crate::theme::WINDOW_BG);
    canvas.draw_border(win_x, win_y, win_w, win_h, crate::theme::ACCENT_DARK);

    // Thanh tieu de
    canvas.fill_rect(win_x, win_y, win_w, 34, crate::theme::ACCENT_DARK);
    let mut title_buf = [0u8; 64];
    let mut cur = 0;
    let prefix = crate::i18n::tr("Ổ đĩa #").as_bytes();
    title_buf[cur..cur + prefix.len()].copy_from_slice(prefix);
    cur += prefix.len();
    if disk.index >= 10 { title_buf[cur] = b'0' + disk.index / 10; cur += 1; }
    title_buf[cur] = b'0' + disk.index % 10;
    cur += 1;
    title_buf[cur..cur + 3].copy_from_slice(b" - ");
    cur += 3;
    let model = disk.model_text();
    let suffix = crate::i18n::tr(" - Các phân vùng").as_bytes();
    let m_len = model.as_bytes().len().min(title_buf.len() - cur - suffix.len());
    title_buf[cur..cur + m_len].copy_from_slice(&model.as_bytes()[..m_len]);
    cur += m_len;
    title_buf[cur..cur + suffix.len()].copy_from_slice(suffix);
    cur += suffix.len();
    let title = core::str::from_utf8(&title_buf[..cur]).unwrap_or(crate::i18n::tr("Ổ đĩa"));
    canvas.draw_text(win_x + 14, win_y + 9, title, crate::theme::WHITE, crate::theme::ACCENT_DARK);

    let close_x = win_x + win_w - 28;
    let close_y = win_y + 5;
    canvas.fill_rect(close_x, close_y, 22, 22, crate::theme::CRITICAL);
    canvas.draw_text(close_x + 6, close_y + 3, "X", crate::theme::WHITE, crate::theme::CRITICAL);

    // Thanh co so
    canvas.fill_rect(win_x + 2, win_y + 34, win_w - 4, 34, crate::theme::TOOLBAR_BG);
    let btn_y = win_y + 39;
    draw_button(canvas, win_x + 14, btn_y, 118, crate::i18n::tr("Thuộc tính [R]"));
    draw_button(canvas, win_x + 136, btn_y, 106, crate::i18n::tr("Định dạng [F]"));
    draw_button(canvas, win_x + 246, btn_y, 82, crate::i18n::tr("Xóa [D]"));
    draw_button(canvas, win_x + 332, btn_y, 110, crate::i18n::tr("< Ổ đĩa [Bksp]"));
    draw_button(canvas, win_x + 446, btn_y, 100, crate::i18n::tr("Đóng [Esc]"));

    // Anh o dia duoc chon (Visual Disk Map)
    let bar_x = win_x + 14;
    let bar_y = win_y + 78;
    let bar_w = win_w.saturating_sub(28);
    let bar_h = 34;
    canvas.fill_rect(bar_x, bar_y, bar_w, bar_h, crate::theme::NEUTRAL_300);
    canvas.draw_border(bar_x, bar_y, bar_w, bar_h, crate::theme::NEUTRAL_500);

    let total = disk.sectors.max(1);
    let usable_px = bar_w.saturating_sub(2);
    let mut cur_px = bar_x + 1;

    // Vung Boot (dau dia)
    if page.boot_sectors > 0 {
        let seg_w = ((page.boot_sectors as u64 * usable_px as u64) / total)
            .max(24)
            .min(usable_px as u64) as usize;
        if seg_w > 0 {
            canvas.fill_rect(cur_px, bar_y + 1, seg_w, bar_h - 2, crate::theme::ACCENT_DEEP);
            if seg_w >= 44 {
                canvas.draw_text(cur_px + 6, bar_y + 8, crate::i18n::tr("Khởi động"), crate::theme::WHITE, crate::theme::ACCENT_DEEP);
            }
            cur_px += seg_w;
        }
    }

    // Cac phan vung tren trang hien tai (hoac tong quan neu nhieu trang)
    let part_count = page.total;
    if part_count == page.len {
        let min_seg = (usable_px / (page.len * 2).max(1)).clamp(4, 24) as u64;
        for i in 0..page.len {
            let p = &page.items[i];
            let seg_w = ((p.sectors as u64 * usable_px as u64) / total)
                .max(min_seg)
                .min((bar_x + 1 + usable_px).saturating_sub(cur_px) as u64) as usize;
            if seg_w == 0 {
                continue;
            }
            let (seg_color, short_lbl) = if p.start < u64::from(page.boot_sectors) {
                (crate::theme::CRITICAL, crate::i18n::tr("Xung đột"))
            } else if p.existing_fat32 {
                (crate::theme::TEAL_600, "FAT32")
            } else if p.part_type == 0x0c {
                (crate::theme::ACCENT_MID, "FAT32*")
            } else if !p.fs_name.is_empty() {
                (crate::theme::BLUE_500, p.fs_name)
            } else {
                (crate::theme::CAUTION_DARK, crate::i18n::tr("Khác"))
            };
            canvas.fill_rect(cur_px, bar_y + 1, seg_w, bar_h - 2, seg_color);
            if page.page_start + i == selected_part {
                canvas.draw_border(cur_px, bar_y + 1, seg_w, bar_h - 2, crate::theme::YELLOW_300);
            } else if cur_px + seg_w < bar_x + 1 + usable_px {
                canvas.fill_rect(cur_px + seg_w - 1, bar_y + 1, 1, bar_h - 2, crate::theme::WHITE);
            }
            if seg_w >= 54 {
                canvas.draw_text(cur_px + 6, bar_y + 8, short_lbl, crate::theme::WHITE, seg_color);
            }
            cur_px += seg_w;
        }
    } else if part_count > 0 {
        let rem_px = (bar_x + 1 + usable_px).saturating_sub(cur_px);
        let used_px = ((page.used_sectors * rem_px as u64) / total).clamp(64, rem_px as u64) as usize;
        canvas.fill_rect(cur_px, bar_y + 1, used_px, bar_h - 2, crate::theme::TEAL_600);
        let mut bar_lbl = [0u8; 48];
        let mut bl = 0;
        write_usize_ascii(part_count, &mut bar_lbl, &mut bl);
        let tag = crate::i18n::tr(" phân vùng (PgUp/PgDn)").as_bytes();
        let cp = tag.len().min(bar_lbl.len() - bl);
        bar_lbl[bl..bl + cp].copy_from_slice(&tag[..cp]);
        bl += cp;
        if used_px >= 160 {
            if let Ok(s) = core::str::from_utf8(&bar_lbl[..bl]) {
                canvas.draw_text(cur_px + 8, bar_y + 8, s, crate::theme::WHITE, crate::theme::TEAL_600);
            }
        }
    }

    // Danh sach phan vung chi tiet
    let list_x = win_x + 14;
    let list_y = win_y + 128;
    let list_w = win_w - 28;
    // Height is relative to the window, independent of its desktop position.
    let list_h = win_h.saturating_sub(128 + 50);
    canvas.fill_rect(list_x, list_y, list_w, list_h, crate::theme::WHITE);
    canvas.draw_border(list_x, list_y, list_w, list_h, crate::theme::NEUTRAL_300);

    // Header cot
    let rows = disk_partition_rows(win_h);
    canvas.fill_rect(list_x + 1, list_y + 1, list_w - 2, 26, crate::theme::NEUTRAL_200);
    let mut hdr_buf = [0u8; 64];
    let mut hl = 0;
    let hprefix = crate::i18n::tr("Tên phân vùng (").as_bytes();
    hdr_buf[..hprefix.len()].copy_from_slice(hprefix);
    hl += hprefix.len();
    write_usize_ascii(part_count, &mut hdr_buf, &mut hl);
    let hmid = crate::i18n::tr(" PV - Trang ").as_bytes();
    hdr_buf[hl..hl + hmid.len()].copy_from_slice(hmid);
    hl += hmid.len();
    write_usize_ascii(page.page_start / rows + 1, &mut hdr_buf, &mut hl);
    hdr_buf[hl] = b'/';
    hl += 1;
    write_usize_ascii(part_count.div_ceil(rows).max(1), &mut hdr_buf, &mut hl);
    hdr_buf[hl] = b')';
    hl += 1;
    let hdr_text = core::str::from_utf8(&hdr_buf[..hl]).unwrap_or(crate::i18n::tr("Tên phân vùng"));
    canvas.draw_text(list_x + 12, list_y + 5, hdr_text, crate::theme::NEUTRAL_900, crate::theme::NEUTRAL_200);
    canvas.draw_text(list_x + list_w - 300, list_y + 5, crate::i18n::tr("Loại"), crate::theme::NEUTRAL_900, crate::theme::NEUTRAL_200);
    canvas.draw_text(list_x + list_w - 200, list_y + 5, crate::i18n::tr("Dung lượng"), crate::theme::NEUTRAL_900, crate::theme::NEUTRAL_200);
    canvas.draw_text(list_x + list_w - 100, list_y + 5, crate::i18n::tr("Trạng thái"), crate::theme::NEUTRAL_900, crate::theme::NEUTRAL_200);

    if part_count == 0 {
        canvas.draw_text(
            list_x + 20,
            list_y + 44,
            crate::i18n::tr("(Ổ đĩa chưa có phân vùng nào)"),
            crate::theme::NEUTRAL_400,
            crate::theme::WHITE,
        );
    } else {
        for i in 0..page.len {
            let row_y = list_y + 32 + i * DISK_ROW_H;
            if row_y + DISK_ROW_H > list_y + list_h {
                break;
            }
            let global_idx = page.page_start + i;
            render_partition_row(
                canvas,
                list_x,
                row_y,
                list_w.saturating_sub(14),
                &page.items[i],
                global_idx == selected_part,
                global_idx,
            );
        }
    }
    crate::scrollbar::draw_with_state(
        canvas,
        list_x + list_w.saturating_sub(15),
        list_y + 28,
        list_h.saturating_sub(30),
        page.page_start,
        part_count,
        rows,
        scroll_hover,
    );

    // Thanh trang thai
    let status_y = win_y + win_h - 36;
    canvas.fill_rect(win_x + 2, status_y, win_w - 4, 34, crate::theme::NEUTRAL_200);
    canvas.draw_text(
        win_x + 14,
        status_y + 9,
        crate::i18n::tr("Enter/Xem: Thuộc tính phân vùng   |   Nút phải: Menu chức năng   |   Backspace: Quay lại danh sách ổ đĩa"),
        crate::theme::NEUTRAL_900,
        crate::theme::NEUTRAL_200,
    );
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NetLevel {
    Computers,
    Shares,
    Folder,
}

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
    network_view: bool,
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
    pub(crate) is_setup: bool,
    pub(crate) setup_power: Option<Action>,
    item_menu: Option<(usize, usize, bool, usize)>,
    drive_menu: Option<(usize, usize, crate::drive_manager::Drive, usize)>,
    net_menu: Option<(usize, usize, NetMenuTarget, usize)>,
    pub properties: Option<ExplorerProperties>,
    pub drive_properties: Option<DriveVolumeProperties>,
    pub net_properties: Option<NetItemProperties>,
    disk_details_open: bool,
    // --- Easy Explorer: Quan ly o dia ---
    pub view_type: ExplorerView,
    pub disks: [Option<DiskInfo>; 4],
    pub disk_count: usize,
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

#[derive(Clone, Copy)]
enum NetMenuTarget {
    Computer(usize),
    Share(usize),
    Entry(usize),
    CurrentFolder,
}

#[derive(Clone, Copy)]
pub enum NetItemProperties {
    Computer {
        name: [u8; 32],
        name_len: usize,
        ip: [u8; 4],
    },
    Share {
        peer_name: [u8; 32],
        peer_len: usize,
        ip: [u8; 4],
        share: crate::smb::ShareEntry,
        fs_state: crate::smb::ShareFsState,
    },
    Entry {
        entry: crate::smb::RemoteDirEntry,
        unc: [u8; 224],
        unc_len: usize,
        ip: [u8; 4],
    },
    CurrentFolder {
        name: [u8; 48],
        name_len: usize,
        unc: [u8; 224],
        unc_len: usize,
        ip: [u8; 4],
        dirs: usize,
        files: usize,
        file_bytes: u64,
        created: u64,
        accessed: u64,
        modified: u64,
        readonly: bool,
    },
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

impl EasyExplorer {
    pub fn new(screen_w: usize, screen_h: usize) -> Self {
        let win_w = 760.min(screen_w.saturating_sub(40));
        let win_h = 520.min(screen_h.saturating_sub(40));
        let win_x = (screen_w - win_w) / 2;
        let win_y = (screen_h - win_h) / 2;

        let mut disks = [None; 4];
        let mut disk_count = 0;
        // Mở cửa sổ NGAY: không liệt kê/quét đĩa ở đây. Danh sách DiskInfo được
        // nạp từ lõi quét dùng chung qua begin_drive_scan/poll_drive_scan.
        let devices = crate::drive_manager::scan_devices_snapshot();
        for d in devices.iter().flatten() {
            if disk_count < 4 {
                disks[disk_count] = Some(DiskInfo {
                    index: d.index(),
                    present: true,
                    sectors: d.sectors(),
                    size_mib: d.sectors() / SECTORS_PER_MIB as u64,
                    model: match d {
                        DiskSource::Ata(a) => a.model,
                        DiskSource::Ahci(a) => a.model,
                    },
                    serial: match d {
                        DiskSource::Ata(a) => a.serial,
                        DiskSource::Ahci(a) => a.serial,
                    },
                });
                disk_count += 1;
            }
        }

        Self {
            address: crate::address_bar::AddressBar::new(),
            drives: crate::drive_manager::DriveManager::new(devices,win_h),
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
            is_setup: false,
            setup_power: None,
            item_menu: None,
            drive_menu: None,
            net_menu: None,
            properties: None,
            drive_properties: None,
            net_properties: None,
            disk_details_open: false,
            view_type: ExplorerView::Disks,
            disks,
            disk_count,
            selected_disk: 0,
            selected_partition: 0,
            current_part_page: None,
            last_disk_click: None,
            disks_gen: 0,
            scan_progress_shown: false,
        }
    }

    /// Bắt đầu quét ổ nền cho cửa sổ Explorer (gọi lúc mở cửa sổ — chỉ liệt kê
    /// bus, nhanh): cửa sổ hiện lên NGAY, quét từng đĩa chạy qua `poll_drive_scan`
    /// với lớp phủ tiến độ "Đang quét ổ k/x" giữa màn hình.
    pub fn begin_drive_scan(&mut self) {
        crate::drive_manager::ensure_scan();
        self.fill_disk_infos();
        self.disks_gen = crate::drive_manager::scan_generation();
        self.drives.sync_now();
    }

    /// Một bước quét nền mỗi khung hình + đồng bộ kết quả vào cửa sổ; trả true
    /// khi cần vẽ lại (tiến độ đổi, phiên quét hoàn tất / bắt đầu lại).
    pub fn poll_drive_scan(&mut self) -> bool {
        let mut dirty = self.drives.poll_scan();
        let gen = crate::drive_manager::scan_generation();
        if gen != self.disks_gen {
            self.disks_gen = gen;
            self.fill_disk_infos();
            dirty = true;
        }
        dirty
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


    /// Nạp danh sách DiskInfo từ lõi quét dùng chung (không đọc đĩa — chỉ liệt
    /// kê bus đã làm ở ensure_scan) cho cửa sổ phân vùng / thuộc tính ổ.
    fn fill_disk_infos(&mut self) {
        let devices = crate::drive_manager::scan_devices_snapshot();
        let mut disk_count = 0;
        self.disks = [None; 4];
        for d in devices.iter().flatten() {
            if disk_count < 4 {
                self.disks[disk_count] = Some(DiskInfo {
                    index: d.index(),
                    present: true,
                    sectors: d.sectors(),
                    size_mib: d.sectors() / SECTORS_PER_MIB as u64,
                    model: match d {
                        DiskSource::Ata(a) => a.model,
                        DiskSource::Ahci(a) => a.model,
                    },
                    serial: match d {
                        DiskSource::Ata(a) => a.serial,
                        DiskSource::Ahci(a) => a.serial,
                    },
                });
                disk_count += 1;
            }
        }
        self.disk_count = disk_count;
        if self.selected_disk >= disk_count && disk_count > 0 {
            self.selected_disk = disk_count - 1;
        }
    }

    // Quet lai danh sach o dia ATA va SATA/AHCI (nhan nut "Quet lai [S]" o giao dien o dia).
    pub fn rescan_disks(&mut self, ctx: &mut AppContext) {
        self.last_disk_click = None;
        let mut disk_count = 0;
        self.disks = [None; 4];
        let all_devices = crate::ahci::scan_disks();
        for d in all_devices.iter().flatten() {
            if disk_count < 4 {
                self.disks[disk_count] = Some(DiskInfo {
                    index: d.index(),
                    present: true,
                    sectors: d.sectors(),
                    size_mib: d.sectors() / SECTORS_PER_MIB as u64,
                    model: match d {
                        DiskSource::Ata(a) => a.model,
                        DiskSource::Ahci(a) => a.model,
                    },
                    serial: match d {
                        DiskSource::Ata(a) => a.serial,
                        DiskSource::Ahci(a) => a.serial,
                    },
                });
                disk_count += 1;
            }
        }
        self.disk_count = disk_count;
        if self.selected_disk >= disk_count && disk_count > 0 {
            self.selected_disk = disk_count - 1;
        }
        if disk_count == 0 {
            self.status_msg = "Không phát hiện ổ cứng IDE/SATA nào.";
        } else {
            self.status_msg = "Đã quét lại các ổ đĩa.";
            ctx.show_toast("Đã quét lại ổ đĩa", 2);
        }
    }

    // Doc bang phan vung MBR/EBR theo trang streaming (khong gioi han so phan vung).
    fn load_partitions_for_disk(&mut self, disk_idx: usize) {
        self.selected_partition = 0;
        crate::log_info!("Explorer: đang mở thuộc tính ổ đĩa");
        if let Some(disk_info) = self.disks[disk_idx] {
            serial_println!("[EXPLORER] properties disk {}", disk_info.index);
        }
        self.load_partition_page_at(disk_idx, 0);
    }

    fn load_partition_page_at(&mut self, disk_idx: usize, page_start: usize) {
        let Some(disk_info) = self.disks[disk_idx] else {
            self.current_part_page = None;
            return;
        };
        let Some(mut disk) = self.drives.disk_by_index(disk_info.index) else {
            self.current_part_page = None;
            return;
        };
        let rows = disk_partition_rows(self.win_h);
        match stream_disk_partition_page(&mut disk, page_start, rows) {
            Ok(page) => {
                if self.selected_partition >= page.total && page.total > 0 {
                    self.selected_partition = page.total - 1;
                    let clamped_start = self.selected_partition / rows * rows;
                    if clamped_start != page_start {
                        if let Ok(reloaded) = stream_disk_partition_page(&mut disk, clamped_start, rows) {
                            self.current_part_page = Some(reloaded);
                            self.status_msg = "Đã đọc bảng phân vùng.";
                            return;
                        }
                    }
                }
                self.current_part_page = Some(page);
                self.status_msg = "Đã đọc bảng phân vùng.";
            }
            Err(err) => {
                self.current_part_page = None;
                self.status_msg = err;
                self.drives.status = err;
                crate::log::log_raw(LogLevel::Error, err);
            }
        }
    }

    fn select_partition_index(&mut self, disk_idx: usize, new_idx: usize) {
        let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
        if total == 0 {
            self.selected_partition = 0;
            return;
        }
        self.selected_partition = new_idx.min(total - 1);
        let rows = disk_partition_rows(self.win_h);
        let needed_start = self.selected_partition / rows * rows;
        if self.current_part_page.as_ref().map_or(true, |p| p.page_start != needed_start) {
            self.load_partition_page_at(disk_idx, needed_start);
        }
    }

    #[allow(dead_code)]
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

    fn open_file(&mut self, target: NodeId, fs: &mut Vfs) {
        match EasyNotepad::open(target,fs,self.win_x,self.win_y,self.win_w,self.win_h){
            Ok(note)=>self.notepad=Some(note),Err(err)=>self.status_msg=err,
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

    fn mount_drive(fs: &mut Vfs, drive: Drive) -> Result<NodeId, &'static str> {
        match drive.fs {
            DriveFs::Fat32 => {
                let mut label = [0; crate::partitions::CODE_LEN + 2];
                let len = drive.code.label(&mut label);
                let label =
                    core::str::from_utf8(&label[..len]).map_err(|_| "Mã ổ đĩa không hợp lệ.")?;
                fs.mount_fat32(
                    drive.disk,
                    drive.partition.start,
                    drive.partition.sectors,
                    label,
                )
            }
            DriveFs::Ntfs => {
                // Tên họ "NT": VFS tự chọn NT1, NT2, ... trống cho từng phân
                // vùng (trước đây cố định NT1/NT2 nên phân vùng thứ ba báo
                // "Điểm gắn kết đã tồn tại").
                let prefix = "NT";
                fs.mount_ntfs(
                    drive.disk,
                    drive.partition.start,
                    drive.partition.sectors,
                    prefix,
                )
            }
            DriveFs::Btrfs => {
                let prefix = "BT";
                fs.mount_btrfs(
                    drive.disk,
                    drive.partition.start,
                    drive.partition.sectors,
                    prefix,
                )
            }
            DriveFs::Ext => {
                let prefix = "EX";
                fs.mount_ext(
                    drive.disk,
                    drive.partition.start,
                    drive.partition.sectors,
                    prefix,
                )
            }
            DriveFs::Hfs => {
                let prefix = "HF";
                fs.mount_hfs(
                    drive.disk,
                    drive.partition.start,
                    drive.partition.sectors,
                    prefix,
                )
            }
        }
    }

    fn open_drive(&mut self, drive: Drive, fs: &mut Vfs) {
        // Checkpoint bền vững: treo ở bước nào sẽ còn lại trên đĩa để đọc
        // qua Nhật ký hệ thống sau khởi động lại (xem crash_log.rs).
        crate::crash_log::checkpoint(format_args!(
            "CP open_drive mount begin start={} sectors={}",
            drive.partition.start, drive.partition.sectors
        ));
        match Self::mount_drive(fs, drive) {
            Ok(root) => {
                crate::crash_log::checkpoint(format_args!(
                    "CP open_drive mount ok root={}",
                    root
                ));
                self.enter_directory(root, fs);
                if self.current_dir == root {
                    crate::crash_log::checkpoint(format_args!(
                        "CP open_drive readdir ok root={}",
                        root
                    ));
                } else {
                    crate::crash_log::checkpoint(format_args!(
                        "CP open_drive readdir failed root={}",
                        root
                    ));
                }
                self.view_type = ExplorerView::Files;
                self.status_msg = match drive.fs {
                    DriveFs::Ntfs => "NTFS chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.",
                    DriveFs::Btrfs => "Btrfs chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.",
                    DriveFs::Ext => "EXT chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.",
                    DriveFs::Hfs => "HFS+ chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.",
                    DriveFs::Fat32 => "FAT32: N tạo thư mục, F tạo tệp, Ctrl+S lưu xuống đĩa.",
                };
            }
            Err(err) => {
                crate::crash_log::checkpoint(format_args!(
                    "CP open_drive mount failed: {}",
                    err
                ));
                // Máy thật không nối serial: lỗi gắn kết phải vào được Nhật ký
                // hệ thống ngay trong lần chạy này để chụp lại được.
                struct MountLogBuf([u8; 96], usize);
                impl core::fmt::Write for MountLogBuf {
                    fn write_str(&mut self, s: &str) -> core::fmt::Result {
                        let b = s.as_bytes();
                        let n = b.len().min(self.0.len() - self.1);
                        self.0[self.1..self.1 + n].copy_from_slice(&b[..n]);
                        self.1 += n;
                        Ok(())
                    }
                }
                let mut buf = MountLogBuf([0; 96], 0);
                let _ = core::fmt::Write::write_fmt(
                    &mut buf,
                    format_args!(
                        "[MOUNT] lỗi: {} (start={} sectors={})",
                        err, drive.partition.start, drive.partition.sectors
                    ),
                );
                let text = core::str::from_utf8(&buf.0[..buf.1]).unwrap_or("[MOUNT] lỗi gắn kết");
                crate::log::log_raw(LogLevel::Warn, text);
                self.status_msg = err;
                self.drives.status = err;
            }
        }
    }

    fn open_disk_files(&mut self, fs: &mut Vfs) {
        self.last_disk_click = None;
        if let Some(drive) = self.drives.selected_drive() {
            self.open_drive(drive, fs);
        } else {
            self.status_msg = "Chưa chọn ổ đĩa.";
        }
    }

    /// Mở phân vùng chỉ-đọc (đĩa cứu hộ NTFS/BTRFS/EXT): chọn phân vùng trong
    /// danh sách ổ đĩa rồi nhấn Enter.
    fn open_readonly_partition(&mut self, disk_idx: usize, fs: &mut Vfs) {
        let Some(page) = self.current_part_page.as_ref() else {
            return;
        };
        let offset = self.selected_partition.saturating_sub(page.page_start);
        if offset >= page.len {
            return;
        }
        let part = page.items[offset];
        let Some(disk_info) = self.disks[disk_idx] else {
            return;
        };
        let Some(disk) = self.drives.disk_by_index(disk_info.index) else {
            self.status_msg = "Không truy cập được ổ đĩa.";
            return;
        };
        let opened = match part.fs_name {
            "NTFS" => fs
                .mount_ntfs(disk, part.start, part.sectors, "NT")
                .map(|root| (root, "NTFS chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.")),
            "BTRFS" => fs
                .mount_btrfs(disk, part.start, part.sectors, "BT")
                .map(|root| (root, "Btrfs chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.")),
            "EXT" => fs
                .mount_ext(disk, part.start, part.sectors, "EX")
                .map(|root| (root, "EXT chỉ đọc: Enter mở, Esc về trước. Không ghi/xoá được.")),
            _ => {
                self.status_msg =
                    "Chỉ phân vùng NTFS/BTRFS/EXT mở được ở chế độ chỉ đọc.";
                return;
            }
        };
        match opened {
            Ok((root, msg)) => {
                self.enter_directory(root, fs);
                if self.current_dir == root {
                    self.view_type = ExplorerView::Files;
                    self.status_msg = msg;
                }
                // current_dir != root: load_directory đã báo lỗi (vd quá 64 mục).
            }
            Err(err) => self.status_msg = err,
        }
    }

    // Another Explorer can delete this folder and reuse its node before focus returns.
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
        // Quản lý ProgressDialog cho quét ổ nền: hiển thị khi đang quét,
        // cập nhật % mỗi sự kiện, đóng khi quét xong / chưa bắt đầu.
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
            if close { self.system_log = None; }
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
            const EH: usize = 181;
            match event {
                InputEvent::Key(KeyEvent::Esc) => {
                    self.item_menu = None;
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Down) => {
                    self.item_menu = Some((menu_x, menu_y, has_item, (selected_row + 1) % 5));
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::Key(KeyEvent::Up) => {
                    self.item_menu = Some((menu_x, menu_y, has_item, (selected_row + 4) % 5));
                    *need_window_redraw = true;
                    return;
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    self.item_menu = None;
                    *need_window_redraw = true;
                    if (menu_x..menu_x + EW).contains(&mx) && (menu_y + 8..menu_y + EH - 8).contains(&my) {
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
                        let px = mx.min((self.win_x + self.win_w).saturating_sub(204));
                        let py = my.min((self.win_y + self.win_h).saturating_sub(189));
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
                                            self.open_file(target, fs);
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
                                        self.open_file(target, fs);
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
                                    self.open_file(target, fs);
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
        else if let Some(ref notepad) = self.notepad {
            notepad.render(canvas);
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
                const EH: usize = 181;
                canvas.drop_shadow(mx, my, EW, EH);
                canvas.fill_round_rect(mx, my, EW, EH, crate::theme::RADIUS_WINDOW, crate::theme::WHITE);
                canvas.stroke_round_rect(mx, my, EW, EH, crate::theme::RADIUS_WINDOW, crate::theme::NEUTRAL_300);
                let labels = if has_item {
                    [crate::i18n::tr("Mở [Enter]"), crate::i18n::tr("Đổi tên [R]"), crate::i18n::tr("Xóa [D]"), crate::i18n::tr("Sao chép [C]"), crate::i18n::tr("Thuộc tính"), crate::i18n::tr("+ Tạo tệp [F]")]
                } else {
                    [crate::i18n::tr("+ Thư mục [N]"), crate::i18n::tr("+ Tệp mới [F]"), crate::i18n::tr("< Thư mục cha"), crate::i18n::tr("Dán [V]"), crate::i18n::tr("Thuộc tính"), crate::i18n::tr("Làm mới")]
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
        if !self.is_setup && self.notepad.is_none() && self.system_log.is_none() {
            self.drives.render_scan_status(canvas, self.win_x, self.win_y, self.win_w, self.win_h);
        }
    }

    /// Ve cua so theo view_type hien tai (Danh sach o dia hoac Danh sach phan vung).
    fn render_disk_window(&mut self, canvas: &mut GuiCanvas) {
        match self.view_type {
            ExplorerView::Disks => {
                self.tree.set_active_network(self.network_view);
                if self.network_view {
                    self.render_network_window(canvas);
                } else {
                    self.drives.render(canvas,self.win_x,self.win_y,self.win_w,self.win_h,self.status_msg);
                }
            }
            ExplorerView::DiskPartitions { disk_idx } => {
                if let Some(disk) = self.disks[disk_idx] {
                    if let Some(page) = self.current_part_page.as_ref() {
                        render_disk_partitions(
                            canvas,
                            &disk,
                            page,
                            self.selected_partition,
                            self.part_scroll.hover,
                            self.win_x,
                            self.win_y,
                            self.win_w,
                            self.win_h,
                        );
                    } else {
                        // A failed read already set the status. Do not retry/log on
                        // every repaint; return to the drive list with that error.
                        self.view_type = ExplorerView::Disks;
                        self.drives.render(canvas,self.win_x,self.win_y,self.win_w,self.win_h,self.status_msg);
                    }
                } else {
                    self.view_type = ExplorerView::Disks;
                }
            }
            ExplorerView::Files => {}
        }
    }

    /// Xu ly su kien khi o che do xem o dia / phan vung.
    fn handle_disk_event(
        &mut self,
        event: InputEvent,
        fs: &mut Vfs,
        ctx: &mut AppContext,
        need_window_redraw: &mut bool,
        _need_input_only_redraw: &mut bool,
    ) {
        if self.view_type==ExplorerView::Disks {
            if self.network_view {
                self.handle_network_event(event, fs, ctx, need_window_redraw);
                return;
            }
            if let InputEvent::MouseMove(mx,my) = event {
                *need_window_redraw |= self.drives.pointer_move(mx,my,self.win_x,self.win_y,self.win_w,self.win_h);
                return;
            }
            use crate::drive_manager::Action;
            let action=self.drives.handle(event,self.win_x,self.win_y,self.win_w,self.win_h);
            self.status_msg=self.drives.status;
            match action {
                Action::None=>{},
                Action::Close=>self.is_visible=false,
                Action::Ram=>{self.network_view=false;self.view_type=ExplorerView::Files;self.enter_directory(NodeId::ROOT,fs);},
                Action::Properties(index)=>{
                    if let Some(slot)=self.disks.iter().position(|d|d.is_some_and(|d|d.index==index)) {
                        self.selected_disk=slot;self.load_partitions_for_disk(slot);
                        if self.current_part_page.is_some(){self.view_type=ExplorerView::DiskPartitions{disk_idx:slot};self.disk_details_open=true;}
                    }
                },
                Action::Open(drive)=>self.open_drive(drive, fs),
                Action::ContextMenu(drive, mx, my) => self.open_drive_menu(drive, mx, my),
            }
            *need_window_redraw=true;
            return;
        }
        if matches!(event,InputEvent::Key(_)) { self.last_disk_click = None; }
        match event {
            InputEvent::MouseMove(mx, my) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    let rows = disk_partition_rows(self.win_h);
                    let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                    let page_start = self.current_part_page.as_ref().map_or(0, |p| p.page_start);
                    let sb_x = self.win_x + self.win_w.saturating_sub(29);
                    let (moved, hover_changed) = self.part_scroll.on_move(
                        mx, my, sb_x, self.win_y + 156, self.win_h.saturating_sub(208),
                        page_start, total, rows,
                    );
                    if let Some(start) = moved {
                        self.select_partition_index(disk_idx, start);
                        *need_window_redraw = true;
                    } else if hover_changed {
                        *need_window_redraw = true;
                    }
                }
                return;
            }
            InputEvent::MouseWheel(mx, my, delta)
                if (self.win_x + 14..self.win_x + self.win_w - 14).contains(&mx)
                    && (self.win_y + 128..self.win_y + self.win_h - 50).contains(&my) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    let target = self.selected_partition.saturating_add_signed(
                        delta as isize * 3);
                    self.select_partition_index(disk_idx, target);
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::Esc) => {
                match self.view_type {
                    ExplorerView::DiskPartitions { .. } => {
                        self.view_type = ExplorerView::Disks;
                        *need_window_redraw = true;
                    }
                    _ => {
                        // O man hinh Disks, Esc dong cua so Explorer (giong [Dong])
                        self.is_visible = false;
                        *need_window_redraw = true;
                    }
                }
            }
            InputEvent::Key(KeyEvent::Backspace) => {
                match self.view_type {
                    ExplorerView::DiskPartitions { .. } => {
                        self.view_type = ExplorerView::Disks;
                        *need_window_redraw = true;
                        self.status_msg = "Đã quay lại danh sách ổ đĩa.";
                    }
                    ExplorerView::Disks => {
                        self.view_type = ExplorerView::Files;
                        self.status_msg = "Đã quay lại hệ thống tệp RAM.";
                        *need_window_redraw = true;
                    }
                    ExplorerView::Files => {}
                }
            }
            InputEvent::Key(KeyEvent::Up) => {
                match self.view_type {
                    ExplorerView::Disks => {
                        if self.selected_disk > 0 {
                            self.selected_disk -= 1;
                            *need_window_redraw = true;
                        }
                    }
                    ExplorerView::DiskPartitions { disk_idx } => {
                        let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                        if self.selected_partition > 0 {
                            self.select_partition_index(disk_idx, self.selected_partition - 1);
                            *need_window_redraw = true;
                        } else if total > 0 {
                            self.select_partition_index(disk_idx, total - 1);
                            *need_window_redraw = true;
                        }
                    }
                    ExplorerView::Files => {}
                }
            }
            InputEvent::Key(KeyEvent::Down) => {
                match self.view_type {
                    ExplorerView::Disks => {
                        if self.selected_disk + 1 < self.disk_count {
                            self.selected_disk += 1;
                            *need_window_redraw = true;
                        }
                    }
                    ExplorerView::DiskPartitions { disk_idx } => {
                        let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                        if self.selected_partition + 1 < total {
                            self.select_partition_index(disk_idx, self.selected_partition + 1);
                            *need_window_redraw = true;
                        }
                    }
                    ExplorerView::Files => {}
                }
            }
            InputEvent::Key(KeyEvent::PageUp) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    let rows = disk_partition_rows(self.win_h);
                    self.select_partition_index(disk_idx, self.selected_partition.saturating_sub(rows));
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::PageDown) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    let rows = disk_partition_rows(self.win_h);
                    self.select_partition_index(disk_idx, self.selected_partition.saturating_add(rows));
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::Home | KeyEvent::CtrlHome) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    self.select_partition_index(disk_idx, 0);
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::End | KeyEvent::CtrlEnd) => {
                if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                    let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                    if total > 0 {
                        self.select_partition_index(disk_idx, total - 1);
                        *need_window_redraw = true;
                    }
                }
            }
            InputEvent::Key(KeyEvent::Enter) => {
                match self.view_type {
                    ExplorerView::Disks => {
                        if self.disk_count > 0 { self.open_disk_files(fs); }
                        *need_window_redraw = true;
                    }
                    ExplorerView::DiskPartitions { disk_idx } => {
                        if let Some(page) = self.current_part_page.as_ref() {
                            if self.selected_partition < page.total {
                                let offset = self.selected_partition.saturating_sub(page.page_start);
                                let opens = offset < page.len
                                    && matches!(
                                        page.items[offset].fs_name,
                                        "NTFS" | "BTRFS" | "EXT"
                                    );
                                if opens {
                                    self.open_readonly_partition(disk_idx, fs);
                                    *need_window_redraw = true;
                                } else {
                                    self.status_msg = "Đã chọn phân vùng - Nhấn R để tải lại.";
                                    *need_window_redraw = true;
                                }
                            }
                        }
                    }
                    ExplorerView::Files => {}
                }
            }
            InputEvent::Key(KeyEvent::Char('s') | KeyEvent::Char('S')) => {
                if self.view_type == ExplorerView::Disks {
                    self.rescan_disks(ctx);
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::Char('r') | KeyEvent::Char('R')) => {
                match self.view_type {
                    ExplorerView::Disks => {
                        if self.disk_count > 0 {
                            self.load_partitions_for_disk(self.selected_disk);
                            self.view_type = ExplorerView::DiskPartitions {
                                disk_idx: self.selected_disk,
                            };
                            *need_window_redraw = true;
                        }
                    }
                    ExplorerView::DiskPartitions { disk_idx } => {
                        let rows = disk_partition_rows(self.win_h);
                        let start = self.selected_partition / rows * rows;
                        self.load_partition_page_at(disk_idx, start);
                        *need_window_redraw = true;
                        self.status_msg = "Đã tải lại bảng phân vùng.";
                    }
                    ExplorerView::Files => {}
                }
            }
            InputEvent::MouseLeftClick(mx, my) => {
                match self.view_type {
                    ExplorerView::Disks => {
                        // Nut dong [X]
                        let right = self.win_x + self.win_w;
                        if (right - 28..right - 4).contains(&mx)
                            && (self.win_y + 4..self.win_y + 28).contains(&my)
                        {
                            self.is_visible = false;
                            *need_window_redraw = true;
                            return;
                        }
                        // Nut [Dong]
                        if my >= self.win_y + 39 && my <= self.win_y + 63 {
                            if (self.win_x + 470..self.win_x + 570).contains(&mx) {
                                self.is_visible = false;
                                *need_window_redraw = true;
                                return;
                            }
                            // Nut [He thong RAM]
                            if (self.win_x + 360..self.win_x + 466).contains(&mx) {
                                self.view_type = ExplorerView::Files;
                                self.status_msg = "Đã quay lại hệ thống tệp RAM.";
                                *need_window_redraw = true;
                                return;
                            }
                            // Nut [Quet lai]
                            if (self.win_x + 136..self.win_x + 234).contains(&mx) {
                                self.rescan_disks(ctx);
                                *need_window_redraw = true;
                                return;
                            }
                            if (self.win_x + 238..self.win_x + 356).contains(&mx) && self.disk_count > 0 {
                                self.load_partitions_for_disk(self.selected_disk);
                                self.view_type = ExplorerView::DiskPartitions { disk_idx:self.selected_disk };
                                self.last_disk_click = None;
                                *need_window_redraw = true;
                                return;
                            }
                        }
                        // Click vao dong o dia
                        let list_y = self.win_y + DISK_LIST_Y_OFFSET;
                        if mx >= self.win_x + 14 && mx <= self.win_x + self.win_w - 14
                            && my >= list_y + 12 && my < self.win_y + self.win_h - 50
                        {
                            let row = (my - (list_y + 12)) / DISK_ROW_H;
                            if row < self.disk_count {
                                let open = self.last_disk_click == Some(row);
                                self.selected_disk = row;
                                self.last_disk_click = Some(row);
                                if open { self.open_disk_files(fs); }
                                *need_window_redraw = true;
                                return;
                            }
                        }
                        self.last_disk_click = None;
                    }
                    ExplorerView::DiskPartitions { .. } => {
                        // Nut dong [X]
                        let right = self.win_x + self.win_w;
                        if (right - 28..right - 4).contains(&mx)
                            && (self.win_y + 4..self.win_y + 28).contains(&my)
                        {
                            self.is_visible = false;
                            *need_window_redraw = true;
                            return;
                        }
                        // Nut [Dong] / [O dia]
                        if my >= self.win_y + 39 && my <= self.win_y + 63 {
                            if (self.win_x + 446..self.win_x + 546).contains(&mx) {
                                self.is_visible = false;
                                *need_window_redraw = true;
                                return;
                            }
                            if (self.win_x + 332..self.win_x + 442).contains(&mx) {
                                self.view_type = ExplorerView::Disks;
                                *need_window_redraw = true;
                                return;
                            }
                        }
                        // Click thanh cuon hoac dong phan vung
                        let list_y = self.win_y + 128;
                        if let ExplorerView::DiskPartitions { disk_idx } = self.view_type {
                            let rows = disk_partition_rows(self.win_h);
                            let total = self.current_part_page.as_ref().map_or(0, |p| p.total);
                            let page_start = self.current_part_page.as_ref().map_or(0, |p| p.page_start);
                            let sb_x = self.win_x + self.win_w.saturating_sub(29);
                            if let Some(start) = self.part_scroll.on_click(
                                mx, my, sb_x, list_y + 28, self.win_h.saturating_sub(208),
                                page_start, total, rows,
                            ) {
                                self.select_partition_index(disk_idx, start);
                                *need_window_redraw = true;
                                return;
                            }
                        }
                        let mx_in = mx >= self.win_x + 14 && mx <= self.win_x + self.win_w - 28;
                        if mx_in && my >= list_y + 32
                        {
                            let start = self.current_part_page.as_ref().map_or(0, |p| p.page_start);
                            let vis = (my - (list_y + 32)) / DISK_ROW_H;
                            if let Some(page) = self.current_part_page.as_ref() {
                                if vis < page.len && start + vis < page.total {
                                    self.selected_partition = start + vis;
                                    *need_window_redraw = true;
                                }
                            }
                        }
                    }
                    ExplorerView::Files => {}
                }
            }
            InputEvent::MouseRightClick(mx, my) => {
                // Chuot phai o che o dia: mo cua so Thuoc tinh o dia
                match self.view_type {
                    ExplorerView::Disks => {
                        let list_y = self.win_y + DISK_LIST_Y_OFFSET;
                        if mx >= self.win_x + 14 && mx <= self.win_x + self.win_w - 14
                            && my >= list_y + 12 && my < self.win_y + self.win_h - 50
                        {
                            let row = (my - (list_y + 12)) / DISK_ROW_H;
                            if row < self.disk_count {
                                self.selected_disk = row;
                                self.disk_details_open = true;
                                self.status_msg = "Thuộc tính ổ đĩa.";
                                *need_window_redraw = true;
                                return;
                            }
                        }
                        if self.disk_count > 0 {
                            self.status_msg = "Ổ đĩa đã chọn - Nhấn Enter để xem phân vùng.";
                            *need_window_redraw = true;
                        }
                    }
                    ExplorerView::DiskPartitions { .. } => {
                        if let Some(page) = self.current_part_page.as_ref() {
                            let offset = self.selected_partition.saturating_sub(page.page_start);
                            if offset < page.len {
                                let p = page.items[offset];
                                self.status_msg = if p.existing_fat32 {
                                    "Phân vùng FAT32 - Đã định dạng"
                                } else if p.fs_name == "NTFS" {
                                    "Phân vùng NTFS - Enter để duyệt (chỉ đọc)"
                                } else if !p.fs_name.is_empty() {
                                    "Phân vùng exFAT - Đã định dạng (Easy OS chưa đọc được exFAT)"
                                } else {
                                    "Phân vùng - Chưa định dạng"
                                };
                                *need_window_redraw = true;
                            }
                        }
                    }
                    ExplorerView::Files => {}
                }
            }
            _ => {}
        }
    }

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
                        self.open_file(target, fs);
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
                _ => {
                    // "Làm mới": buộc đọc lại listing (xóa toàn bộ cache).
                    for slot in DIR_CACHE.lock().iter_mut() {
                        slot.valid = false;
                    }
                    self.status_msg = "Đã làm mới danh sách.";
                }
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

    fn open_drive_menu(&mut self, drive: crate::drive_manager::Drive, mx: usize, my: usize) {
        const DW: usize = 214;
        const DH: usize = 115;
        let px = mx.min((self.win_x + self.win_w).saturating_sub(DW + 6));
        let py = my.min((self.win_y + self.win_h).saturating_sub(DH + 8));
        self.item_menu = None;
        self.drive_menu = Some((px, py, drive, 0));
        serial_println!("[CTX MENU] drive code={} x={} y={}", drive.code.text(), px, py);
    }

    fn exec_drive_menu_choice(
        &mut self,
        choice: usize,
        drive: crate::drive_manager::Drive,
        fs: &mut Vfs,
    ) {
        match choice {
            0 => {
                self.network_view = false;
                self.tree.set_active_network(false);
                self.open_drive(drive, fs);
            }
            1 => {
                if let Some(slot) = self
                    .disks
                    .iter()
                    .position(|d| d.is_some_and(|d| d.index == drive.disk.index()))
                {
                    self.network_view = false;
                    self.tree.set_active_network(false);
                    self.selected_disk = slot;
                    self.load_partitions_for_disk(slot);
                    if self.current_part_page.is_some() {
                        self.view_type = ExplorerView::DiskPartitions { disk_idx: slot };
                        self.disk_details_open = true;
                    }
                }
            }
            2 => {
                self.open_drive_properties(drive);
            }
            _ => {}
        }
    }

    fn open_drive_properties(&mut self, drive: crate::drive_manager::Drive) {
        let mut disk = drive.disk;
        let created = crate::partitions::read_created(&mut disk, drive.partition);
        // NTFS chỉ đọc: không đo được theo FAT; Btrfs: dung lượng thật từ superblock.
        let space = match drive.fs {
            DriveFs::Fat32 => crate::fat32::Volume::mount(
                &mut disk,
                drive.partition.start,
                drive.partition.sectors,
            )
            .and_then(|vol| vol.space_usage(&mut disk)),
            DriveFs::Btrfs => crate::btrfs::space_usage(&mut disk, drive.partition.start as u64)
                .map(|(total, used)| (total, used, total.saturating_sub(used), 4096u32))
                .ok_or("Btrfs: superblock hỏng (CRC)."),
            DriveFs::Ext => crate::ext::space_usage(&mut disk, drive.partition.start as u64)
                .map(|(total, free)| (total, total.saturating_sub(free), free, 4096u32))
                .ok_or("Không phải phân vùng EXT hợp lệ."),
            DriveFs::Hfs => crate::hfs::space_usage(&mut disk, drive.partition.start as u64)
                .map(|(total, free)| (total, total.saturating_sub(free), free, 4096u32))
                .ok_or("Không phải phân vùng HFS+ hợp lệ."),
            DriveFs::Ntfs => Err("NTFS chỉ đọc"),
        };
        serial_println!(
            "[DRIVE] properties code={} created={} space_ok={}",
            drive.code.text(),
            created,
            space.is_ok()
        );
        self.properties = None;
        self.disk_details_open = false;
        self.drive_properties = Some(DriveVolumeProperties {
            drive,
            created,
            space,
        });
        self.status_msg = "Đang xem thuộc tính ổ đĩa.";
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

    fn open_net_menu(&mut self, target: NetMenuTarget, mx: usize, my: usize) {
        const NW: usize = 214;
        const NH: usize = 115;
        let px = mx.min((self.win_x + self.win_w).saturating_sub(NW + 6));
        let py = my.min((self.win_y + self.win_h).saturating_sub(NH + 8));
        self.item_menu = None;
        self.drive_menu = None;
        self.net_menu = Some((px, py, target, 0));
        serial_println!("[CTX MENU] net x={} y={}", px, py);
    }

    fn build_unc_path(&self, extra_name: Option<&str>, out: &mut [u8; 224]) -> usize {
        let mut p = 0usize;
        let push = |buf: &mut [u8; 224], cur: &mut usize, bytes: &[u8]| {
            let n = crate::text::prefix_len(core::str::from_utf8(bytes).unwrap_or(""), buf.len().saturating_sub(*cur));
            buf[*cur..*cur + n].copy_from_slice(&bytes[..n]);
            *cur += n;
        };
        push(out, &mut p, b"\\\\");
        push(out, &mut p, self.net_peer_name_str().as_bytes());
        if self.net_share_len > 0 {
            push(out, &mut p, b"\\");
            push(out, &mut p, &self.net_share[..self.net_share_len]);
        }
        if self.net_subpath_len > 0 {
            push(out, &mut p, b"\\");
            push(out, &mut p, &self.net_subpath[..self.net_subpath_len]);
        }
        if let Some(extra) = extra_name {
            if !extra.is_empty() {
                push(out, &mut p, b"\\");
                push(out, &mut p, extra.as_bytes());
            }
        }
        p
    }

    fn exec_net_menu_choice(&mut self, choice: usize, target: NetMenuTarget) {
        match target {
            NetMenuTarget::Computer(idx) => match choice {
                0 => self.open_peer_by_index(idx),
                1 => {
                    self.network_view = true;
                    self.net_level = NetLevel::Computers;
                    self.view_type = ExplorerView::Disks;
                    self.tree.set_active_network(true);
                    self.refresh_current_network_level();
                }
                2 => {
                    let mut peers = [([0u8; 32], [0u8; 4]); crate::network::MAX_PEERS];
                    let count = crate::network::peers(&mut peers);
                    if idx < count {
                        let (raw_name, ip) = peers[idx];
                        let name_len = raw_name.iter().position(|&b| b == 0).unwrap_or(raw_name.len());
                        self.properties = None;
                        self.drive_properties = None;
                        self.disk_details_open = false;
                        self.net_properties = Some(NetItemProperties::Computer {
                            name: raw_name,
                            name_len,
                            ip,
                        });
                        serial_println!("[NET] properties computer idx={}", idx);
                    }
                }
                _ => {}
            },
            NetMenuTarget::Share(idx) => match choice {
                0 => {
                    self.selected_peer = idx;
                    self.activate_network_selection();
                }
                1 => {
                    self.open_net_login_dialog();
                }
                2 => {
                    let Some(share) = crate::network::smb_share_at(idx) else {
                        return;
                    };
                    let fs_state = if share.kind == crate::smb::ShareKind::Folder {
                        let mut sbuf = [0u8; crate::smb::MAX_SHARE_NAME];
                        sbuf[..share.name_len].copy_from_slice(&share.name[..share.name_len]);
                        let sname = core::str::from_utf8(&sbuf[..share.name_len]).unwrap_or("");
                        crate::network::smb_request_share_info(self.net_peer_ip, sname);
                        crate::smb::ShareFsState::Loading
                    } else {
                        crate::smb::ShareFsState::Idle
                    };
                    self.properties = None;
                    self.drive_properties = None;
                    self.disk_details_open = false;
                    self.net_properties = Some(NetItemProperties::Share {
                        peer_name: self.net_peer_name,
                        peer_len: self.net_peer_name_len,
                        ip: self.net_peer_ip,
                        share,
                        fs_state,
                    });
                    serial_println!("[NET] properties share={}", share.name_str());
                }
                _ => {}
            },
            NetMenuTarget::Entry(idx) => match choice {
                0 => {
                    self.selected_peer = idx;
                    self.activate_network_selection();
                }
                1 => self.refresh_current_network_level(),
                2 => {
                    let Some(entry) = crate::network::smb_entry_at(idx) else {
                        return;
                    };
                    let mut unc = [0u8; 224];
                    let unc_len = self.build_unc_path(Some(entry.name_str()), &mut unc);
                    self.properties = None;
                    self.drive_properties = None;
                    self.disk_details_open = false;
                    self.net_properties = Some(NetItemProperties::Entry {
                        entry,
                        unc,
                        unc_len,
                        ip: self.net_peer_ip,
                    });
                    serial_println!(
                        "[NET] properties entry={} is_dir={} size={}",
                        entry.name_str(),
                        entry.is_dir,
                        entry.size
                    );
                }
                _ => {}
            },
            NetMenuTarget::CurrentFolder => match choice {
                0 => self.refresh_current_network_level(),
                1 => self.navigate_network_back(),
                2 => {
                    let mut unc = [0u8; 224];
                    let unc_len = self.build_unc_path(None, &mut unc);
                    let mut name = [0u8; 48];
                    let src = if self.net_subpath_len > 0 {
                        let sub = &self.net_subpath[..self.net_subpath_len];
                        if let Some(pos) = sub.iter().rposition(|&b| b == b'\\' || b == b'/') {
                            &sub[pos + 1..]
                        } else {
                            sub
                        }
                    } else {
                        &self.net_share[..self.net_share_len]
                    };
                    let name_len = crate::text::prefix_len(core::str::from_utf8(src).unwrap_or(""), name.len());
                    name[..name_len].copy_from_slice(&src[..name_len]);
                    let count = crate::network::smb_entry_count();
                    let mut dirs = 0usize;
                    let mut files = 0usize;
                    let mut file_bytes = 0u64;
                    for i in 0..count {
                        if let Some(e) = crate::network::smb_entry_at(i) {
                            if e.is_dir {
                                dirs += 1;
                            } else {
                                files += 1;
                                file_bytes = file_bytes.saturating_add(e.size);
                            }
                        }
                    }
                    let (created, accessed, modified, readonly) = crate::network::smb_dir_meta();
                    self.properties = None;
                    self.drive_properties = None;
                    self.disk_details_open = false;
                    self.net_properties = Some(NetItemProperties::CurrentFolder {
                        name,
                        name_len,
                        unc,
                        unc_len,
                        ip: self.net_peer_ip,
                        dirs,
                        files,
                        file_bytes,
                        created,
                        accessed,
                        modified,
                        readonly,
                    });
                    serial_println!("[NET] properties current_folder dirs={} files={}", dirs, files);
                }
                _ => {}
            },
        }
    }

    fn render_net_properties_dialog(&self, canvas: &mut GuiCanvas) {
        let Some(np) = self.net_properties.as_ref() else {
            return;
        };
        let (x, y, w, h) = self.properties_rect();
        let panel = crate::theme::FLYOUT_BG;
        let white = crate::theme::WHITE;
        let bg = crate::theme::NEUTRAL_50;
        let ink = crate::theme::NEUTRAL_900;
        let sub = crate::theme::NEUTRAL_600;
        let val_x = x + 156;
        let val_w = w.saturating_sub(174);

        let title = match np {
            NetItemProperties::Computer { .. } => crate::i18n::tr("Thuộc tính máy tính LAN"),
            NetItemProperties::Share { .. } => crate::i18n::tr("Thuộc tính chia sẻ mạng (SMB2)"),
            NetItemProperties::Entry { entry, .. } => {
                if entry.is_dir {
                    crate::i18n::tr("Thuộc tính thư mục mạng")
                } else {
                    crate::i18n::tr("Thuộc tính tệp mạng")
                }
            }
            NetItemProperties::CurrentFolder { .. } => crate::i18n::tr("Thuộc tính thư mục mạng"),
        };
        let _ = (panel, white);
        canvas.draw_dialog_card(
            x,
            y,
            w,
            h,
            crate::theme::TITLE_BG_ACTIVE,
            crate::theme::TITLE_TEXT,
            bg,
            crate::theme::WINDOW_STROKE_ACTIVE,
            title,
            true,
        );

        match np {
            NetItemProperties::Computer { name, name_len, ip } => {
                let nstr = core::str::from_utf8(&name[..*name_len]).unwrap_or("LAN-PC");
                canvas.fill_rect(x + 18, y + 50, 22, 15, crate::theme::ACCENT_MID);
                canvas.fill_rect(x + 20, y + 52, 18, 11, crate::theme::ACCENT_TINT);
                canvas.fill_rect(x + 25, y + 66, 8, 3, crate::theme::NEUTRAL_500);
                let mut line = PropertiesLine::new();
                let _ = write!(line, "[{}]", nstr);
                canvas.draw_text_clipped(x + 50, y + 51, line.as_str(), ink, bg, w.saturating_sub(68));
                canvas.fill_rect(x + 18, y + 80, w.saturating_sub(36), 1, crate::theme::NEUTRAL_300);

                canvas.draw_text(x + 18, y + 96, crate::i18n::tr("Tên máy tính:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 96, nstr, ink, bg, val_w);

                canvas.draw_text(x + 18, y + 124, crate::i18n::tr("Loại thiết bị:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 124, crate::i18n::tr("Máy tính Windows / LAN"), ink, bg, val_w);

                line.len = 0;
                let _ = write!(line, "{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
                canvas.draw_text(x + 18, y + 152, crate::i18n::tr("Địa chỉ IPv4:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 152, line.as_str(), ink, bg, val_w);

                line.len = 0;
                let _ = write!(line, "\\\\{}", nstr);
                canvas.draw_text(x + 18, y + 180, crate::i18n::tr("Đường dẫn UNC:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 180, line.as_str(), ink, bg, val_w);

                canvas.draw_text(x + 18, y + 208, crate::i18n::tr("Giao thức:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 208, "SMB2 / NTLMv2 (TCP 445)", ink, bg, val_w);

                canvas.draw_text(x + 18, y + 236, crate::i18n::tr("Trạng thái:"), sub, bg);
                canvas.draw_text_clipped(
                    val_x,
                    y + 236,
                    crate::i18n::tr("Trực tuyến"),
                    crate::theme::SUCCESS,
                    bg,
                    val_w,
                );
            }
            NetItemProperties::Share {
                peer_name,
                peer_len,
                ip,
                share,
                fs_state,
            } => {
                let peer = core::str::from_utf8(&peer_name[..*peer_len]).unwrap_or("LAN-PC");
                canvas.fill_rect(x + 18, y + 50, 20, 14, crate::theme::CAUTION);
                canvas.fill_rect(x + 18, y + 47, 9, 3, crate::theme::CAUTION);
                canvas.fill_rect(x + 16, y + 67, 24, 2, crate::theme::ACCENT_MID);

                let kind_str = match share.kind {
                    crate::smb::ShareKind::Folder => crate::i18n::tr("Thư mục chia sẻ"),
                    crate::smb::ShareKind::Printer => crate::i18n::tr("Máy in chia sẻ"),
                    crate::smb::ShareKind::Device => crate::i18n::tr("Thiết bị chia sẻ"),
                };
                let mut top1 = PropertiesLine::new();
                let _ = write!(top1, "{}   |   {}", share.name_str(), kind_str);
                canvas.draw_text_clipped(x + 50, y + 45, top1.as_str(), ink, bg, w.saturating_sub(68));

                let mut top2 = PropertiesLine::new();
                let _ = write!(
                    top2,
                    "UNC: \\\\{}\\{}   |   IP: {}.{}.{}.{}",
                    peer,
                    share.name_str(),
                    ip[0],
                    ip[1],
                    ip[2],
                    ip[3]
                );
                canvas.draw_text_clipped(x + 50, y + 63, top2.as_str(), sub, bg, w.saturating_sub(68));
                canvas.fill_rect(x + 18, y + 85, w.saturating_sub(36), 1, crate::theme::NEUTRAL_300);

                match fs_state {
                    crate::smb::ShareFsState::Loading => {
                        canvas.draw_text(
                            x + 18,
                            y + 112,
                            crate::i18n::tr("Đang truy vấn ngày tạo và dung lượng từ máy LAN..."),
                            crate::theme::ACCENT_MID,
                            bg,
                        );
                    }
                    crate::smb::ShareFsState::Ready(info) => {
                        let mut ts_buf = [0u8; 32];
                        canvas.draw_text(x + 18, y + 96, crate::i18n::tr("Ngày giờ tạo:"), sub, bg);
                        canvas.draw_text_clipped(
                            val_x,
                            y + 96,
                            format_ts(info.created, &mut ts_buf),
                            ink,
                            bg,
                            val_w,
                        );

                        let mut total_line = PropertiesLine::new();
                        format_drive_capacity(info.total_bytes, &mut total_line);
                        canvas.draw_text(x + 18, y + 122, crate::i18n::tr("Dung lượng tổng:"), sub, bg);
                        canvas.draw_text_clipped(val_x, y + 122, total_line.as_str(), ink, bg, val_w);

                        let used_tenths = if info.total_bytes == 0 || info.used_bytes == 0 {
                            0
                        } else if info.used_bytes >= info.total_bytes {
                            1000
                        } else {
                            ((info.used_bytes.saturating_mul(1000)) / info.total_bytes).clamp(1, 999)
                        };
                        let free_tenths = 1000u64.saturating_sub(used_tenths);
                        let used_color = if used_tenths >= 900 {
                            crate::theme::CRITICAL
                        } else {
                            crate::theme::ACCENT
                        };

                        canvas.fill_rect(x + 18, y + 151, 10, 10, used_color);
                        canvas.draw_text(x + 34, y + 148, crate::i18n::tr("Đã sử dụng:"), sub, bg);
                        let mut used_line = PropertiesLine::new();
                        format_drive_capacity(info.used_bytes, &mut used_line);
                        let _ = write!(
                            used_line,
                            " - {}.{}%",
                            used_tenths / 10,
                            used_tenths % 10
                        );
                        canvas.draw_text_clipped(val_x, y + 148, used_line.as_str(), ink, bg, val_w);

                        canvas.fill_rect(x + 18, y + 177, 10, 10, crate::theme::SUCCESS_BRIGHT);
                        canvas.draw_text(x + 34, y + 174, crate::i18n::tr("Còn lại:"), sub, bg);
                        let mut free_line = PropertiesLine::new();
                        format_drive_capacity(info.free_bytes, &mut free_line);
                        let _ = write!(
                            free_line,
                            " - {}.{}%",
                            free_tenths / 10,
                            free_tenths % 10
                        );
                        canvas.draw_text_clipped(val_x, y + 174, free_line.as_str(), ink, bg, val_w);

                        let bar_w = w.saturating_sub(36);
                        let bar_y = y + 202;
                        canvas.fill_rect(x + 18, bar_y, bar_w, 16, crate::theme::NEUTRAL_200);
                        canvas.draw_border(x + 18, bar_y, bar_w, 16, crate::theme::NEUTRAL_400);
                        let inner_w = bar_w.saturating_sub(2);
                        if info.used_bytes > 0 && info.total_bytes > 0 && inner_w > 0 {
                            let fill = (((info.used_bytes as u128 * inner_w as u128)
                                / info.total_bytes as u128)
                                as usize)
                                .clamp(2, inner_w);
                            canvas.fill_rect(x + 19, bar_y + 1, fill, 14, used_color);
                        }

                        let mut unit_line = PropertiesLine::new();
                        if share.remark_len > 0 {
                            let _ = crate::tr_write!(
                                unit_line,
                                "{} B / đơn vị  |  Ghi chú: {}",
                                info.unit_bytes,
                                share.remark_str()
                            );
                        } else {
                            let _ = crate::tr_write!(unit_line, "{} B / đơn vị cấp phát", info.unit_bytes);
                        }
                        canvas.draw_text(x + 18, y + 228, crate::i18n::tr("Chi tiết:"), sub, bg);
                        canvas.draw_text_clipped(val_x, y + 228, unit_line.as_str(), ink, bg, val_w);

                        canvas.draw_text(x + 18, y + 254, crate::i18n::tr("Trạng thái:"), sub, bg);
                        canvas.draw_text_clipped(
                            val_x,
                            y + 254,
                            crate::i18n::tr("Trực tuyến (SMB2)"),
                            crate::theme::SUCCESS,
                            bg,
                            val_w,
                        );
                    }
                    crate::smb::ShareFsState::Idle | crate::smb::ShareFsState::Unavailable(_) => {
                        canvas.draw_text(x + 18, y + 96, crate::i18n::tr("Tên chia sẻ:"), sub, bg);
                        canvas.draw_text_clipped(val_x, y + 96, share.name_str(), ink, bg, val_w);
                        canvas.draw_text(x + 18, y + 124, crate::i18n::tr("Loại:"), sub, bg);
                        canvas.draw_text_clipped(val_x, y + 124, kind_str, ink, bg, val_w);
                        let rem = if share.remark_len > 0 {
                            share.remark_str()
                        } else {
                            crate::i18n::tr("(Không có ghi chú)")
                        };
                        canvas.draw_text(x + 18, y + 152, crate::i18n::tr("Ghi chú:"), sub, bg);
                        canvas.draw_text_clipped(val_x, y + 152, rem, ink, bg, val_w);
                        if let crate::smb::ShareFsState::Unavailable(msg) = fs_state {
                            canvas.draw_text(x + 18, y + 180, crate::i18n::tr("Dung lượng:"), sub, bg);
                            canvas.draw_text_clipped(val_x, y + 180, crate::i18n::tr(msg), sub, bg, val_w);
                        }
                        canvas.draw_text(x + 18, y + 208, crate::i18n::tr("Trạng thái:"), sub, bg);
                        canvas.draw_text_clipped(
                            val_x,
                            y + 208,
                            crate::i18n::tr("Trực tuyến"),
                            crate::theme::SUCCESS,
                            bg,
                            val_w,
                        );
                    }
                }
            }
            NetItemProperties::Entry {
                entry,
                unc,
                unc_len,
                ip,
            } => {
                let unc_str = core::str::from_utf8(&unc[..*unc_len]).unwrap_or("");
                canvas.draw_text(x + 18, y + 48, crate::i18n::tr("Tên:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 48, entry.name_str(), ink, bg, val_w);

                let mut loai = PropertiesLine::new();
                let _ = write!(
                    loai,
                    "{} ({}.{}.{}.{})",
                    if entry.is_dir {
                        crate::i18n::tr("Thư mục mạng SMB2")
                    } else {
                        crate::i18n::tr("Tệp mạng SMB2")
                    },
                    ip[0],
                    ip[1],
                    ip[2],
                    ip[3]
                );
                canvas.draw_text(x + 18, y + 74, crate::i18n::tr("Loại:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 74, loai.as_str(), ink, bg, val_w);

                canvas.draw_text(x + 18, y + 100, crate::i18n::tr("Kích thước:"), sub, bg);
                if entry.is_dir {
                    canvas.draw_text_clipped(
                        val_x,
                        y + 100,
                        crate::i18n::tr("Thư mục chia sẻ trên mạng"),
                        ink,
                        bg,
                        val_w,
                    );
                } else {
                    let mut sz = PropertiesLine::new();
                    format_drive_capacity(entry.size, &mut sz);
                    canvas.draw_text_clipped(val_x, y + 100, sz.as_str(), ink, bg, val_w);
                }

                let mut ts_buf = [0u8; 32];
                canvas.draw_text(x + 18, y + 128, crate::i18n::tr("Ngày tạo:"), sub, bg);
                canvas.draw_text_clipped(
                    val_x,
                    y + 128,
                    format_ts(entry.created, &mut ts_buf),
                    ink,
                    bg,
                    val_w,
                );
                canvas.draw_text(x + 18, y + 156, crate::i18n::tr("Ngày truy cập:"), sub, bg);
                canvas.draw_text_clipped(
                    val_x,
                    y + 156,
                    format_ts(entry.accessed, &mut ts_buf),
                    ink,
                    bg,
                    val_w,
                );
                canvas.draw_text(x + 18, y + 184, crate::i18n::tr("Ngày sửa:"), sub, bg);
                canvas.draw_text_clipped(
                    val_x,
                    y + 184,
                    format_ts(entry.modified, &mut ts_buf),
                    ink,
                    bg,
                    val_w,
                );

                canvas.draw_text(x + 18, y + 212, crate::i18n::tr("Đường dẫn UNC:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 212, unc_str, ink, bg, val_w);

                let mut attr = PropertiesLine::new();
                let _ = write!(
                    attr,
                    "{}{}",
                    if entry.readonly { crate::i18n::tr("Chỉ đọc") } else { crate::i18n::tr("Đọc / Ghi") },
                    if entry.hidden { crate::i18n::tr("  |  Ẩn") } else { "" }
                );
                canvas.draw_text(x + 18, y + 240, crate::i18n::tr("Quyền:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 240, attr.as_str(), ink, bg, val_w);
            }
            NetItemProperties::CurrentFolder {
                name,
                name_len,
                unc,
                unc_len,
                ip,
                dirs,
                files,
                file_bytes,
                created,
                accessed,
                modified,
                readonly,
            } => {
                let nstr = core::str::from_utf8(&name[..*name_len]).unwrap_or(crate::i18n::tr("Chia sẻ"));
                let unc_str = core::str::from_utf8(&unc[..*unc_len]).unwrap_or("");
                canvas.draw_text(x + 18, y + 48, crate::i18n::tr("Tên:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 48, nstr, ink, bg, val_w);

                let mut loai = PropertiesLine::new();
                let _ = crate::tr_write!(
                    loai,
                    "Thư mục mạng ({} tệp, {} thư mục)",
                    files, dirs
                );
                canvas.draw_text(x + 18, y + 74, crate::i18n::tr("Loại:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 74, loai.as_str(), ink, bg, val_w);

                let mut sz = PropertiesLine::new();
                format_drive_capacity(*file_bytes, &mut sz);
                canvas.draw_text(x + 18, y + 100, crate::i18n::tr("Tổng tệp hiện tại:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 100, sz.as_str(), ink, bg, val_w);

                let mut ts_buf = [0u8; 32];
                canvas.draw_text(x + 18, y + 128, crate::i18n::tr("Ngày tạo:"), sub, bg);
                canvas.draw_text_clipped(
                    val_x,
                    y + 128,
                    format_ts(*created, &mut ts_buf),
                    ink,
                    bg,
                    val_w,
                );
                canvas.draw_text(x + 18, y + 156, crate::i18n::tr("Ngày truy cập:"), sub, bg);
                canvas.draw_text_clipped(
                    val_x,
                    y + 156,
                    format_ts(*accessed, &mut ts_buf),
                    ink,
                    bg,
                    val_w,
                );
                canvas.draw_text(x + 18, y + 184, crate::i18n::tr("Ngày sửa:"), sub, bg);
                canvas.draw_text_clipped(
                    val_x,
                    y + 184,
                    format_ts(*modified, &mut ts_buf),
                    ink,
                    bg,
                    val_w,
                );

                canvas.draw_text(x + 18, y + 212, crate::i18n::tr("Đường dẫn UNC:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 212, unc_str, ink, bg, val_w);

                let mut attr = PropertiesLine::new();
                let _ = crate::tr_write!(
                    attr,
                    "{}  |  Máy chủ {}.{}.{}.{}",
                    if *readonly { crate::i18n::tr("Chỉ đọc") } else { crate::i18n::tr("Đọc / Ghi") },
                    ip[0],
                    ip[1],
                    ip[2],
                    ip[3]
                );
                canvas.draw_text(x + 18, y + 240, crate::i18n::tr("Quyền:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 240, attr.as_str(), ink, bg, val_w);
            }
        }

        canvas.draw_primary_button(x + w - 148, y + h - 44, 130, 30, "Đóng [Esc]");
    }

    fn render_drive_properties_dialog(&self, canvas: &mut GuiCanvas) {
        let Some(dp) = self.drive_properties.as_ref() else {
            return;
        };
        let (x, y, w, h) = self.properties_rect();
        let bg = crate::theme::NEUTRAL_50;
        let ink = crate::theme::NEUTRAL_900;
        let sub = crate::theme::NEUTRAL_600;

        let mut hdr = PropertiesLine::new();
        let _ = crate::tr_write!(hdr, "Thuộc tính ổ đĩa <{}>", dp.drive.code.text());
        canvas.draw_dialog_card(
            x,
            y,
            w,
            h,
            crate::theme::TITLE_BG_ACTIVE,
            crate::theme::TITLE_TEXT,
            bg,
            crate::theme::WINDOW_STROKE_ACTIVE,
            hdr.as_str(),
            true,
        );

        // Drive icon + header summary
        crate::drive_manager::draw_drive_icon(canvas, x + 18, y + 48);
        let mut top1 = PropertiesLine::new();
        let _ = crate::tr_write!(
            top1,
            "Ổ đĩa: <{}>   |   Hệ thống tệp: {}",
            dp.drive.code.text(),
            dp.drive.fs.name()
        );
        canvas.draw_text_clipped(x + 52, y + 45, top1.as_str(), ink, bg, w.saturating_sub(70));

        let mut top2 = PropertiesLine::new();
        let model = dp.drive.disk.model_text();
        if model.is_empty() {
            let _ = crate::tr_write!(
                top2,
                "Thiết bị: IDE {}  |  LBA bắt đầu: {}",
                dp.drive.disk.index(), dp.drive.partition.start
            );
        } else {
            let _ = write!(
                top2,
                "IDE {} ({})  |  LBA: {}",
                dp.drive.disk.index(), model, dp.drive.partition.start
            );
        }
        canvas.draw_text_clipped(x + 52, y + 63, top2.as_str(), sub, bg, w.saturating_sub(70));
        canvas.fill_rect(x + 18, y + 85, w.saturating_sub(36), 1, crate::theme::NEUTRAL_300);

        let val_x = x + 156;
        let val_w = w.saturating_sub(174);

        let mut ts_buf = [0u8; 32];
        canvas.draw_text(x + 18, y + 96, crate::i18n::tr("Ngày giờ tạo:"), sub, bg);
        canvas.draw_text_clipped(
            val_x,
            y + 96,
            format_ts(dp.created, &mut ts_buf),
            ink,
            bg,
            val_w,
        );

        match dp.space {
            Ok((total, used, free, cluster_bytes)) => {
                let mut total_line = PropertiesLine::new();
                format_drive_capacity(total, &mut total_line);
                canvas.draw_text(x + 18, y + 122, crate::i18n::tr("Dung lượng tổng:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 122, total_line.as_str(), ink, bg, val_w);

                let used_tenths = if total == 0 || used == 0 {
                    0
                } else if used >= total {
                    1000
                } else {
                    ((used.saturating_mul(1000)) / total).clamp(1, 999)
                };
                let free_tenths = 1000u64.saturating_sub(used_tenths);

                let used_color = if used_tenths >= 900 {
                    crate::theme::CRITICAL
                } else {
                    crate::theme::ACCENT
                };
                canvas.fill_rect(x + 18, y + 151, 10, 10, used_color);
                canvas.draw_text(x + 34, y + 148, crate::i18n::tr("Đã sử dụng:"), sub, bg);
                let mut used_line = PropertiesLine::new();
                format_drive_capacity(used, &mut used_line);
                let _ = write!(
                    used_line,
                    " - {}.{}%",
                    used_tenths / 10,
                    used_tenths % 10
                );
                canvas.draw_text_clipped(val_x, y + 148, used_line.as_str(), ink, bg, val_w);

                canvas.fill_rect(x + 18, y + 177, 10, 10, crate::theme::SUCCESS_BRIGHT);
                canvas.draw_text(x + 34, y + 174, crate::i18n::tr("Còn lại:"), sub, bg);
                let mut free_line = PropertiesLine::new();
                format_drive_capacity(free, &mut free_line);
                let _ = write!(
                    free_line,
                    " - {}.{}%",
                    free_tenths / 10,
                    free_tenths % 10
                );
                canvas.draw_text_clipped(val_x, y + 174, free_line.as_str(), ink, bg, val_w);

                // Visual usage bar
                let bar_w = w.saturating_sub(36);
                let bar_y = y + 202;
                canvas.fill_round_rect(x + 18, bar_y, bar_w, 16, 4, crate::theme::NEUTRAL_200);
                canvas.stroke_round_rect(x + 18, bar_y, bar_w, 16, 4, crate::theme::NEUTRAL_300);
                let inner_w = bar_w.saturating_sub(2);
                if used > 0 && total > 0 && inner_w > 0 {
                    let fill = (((used as u128 * inner_w as u128) / total as u128) as usize)
                        .clamp(4, inner_w);
                    canvas.fill_round_rect(x + 19, bar_y + 1, fill, 14, 3, used_color);
                }

                let mut part_line = PropertiesLine::new();
                let _ = write!(
                    part_line,
                    "{} MiB ({} sector)  |  Cluster: {} B",
                    dp.drive.partition.sectors / 2048,
                    dp.drive.partition.sectors,
                    cluster_bytes
                );
                canvas.draw_text(x + 18, y + 228, crate::i18n::tr("Phân vùng:"), sub, bg);
                canvas.draw_text_clipped(val_x, y + 228, part_line.as_str(), ink, bg, val_w);

                canvas.draw_text(x + 18, y + 254, crate::i18n::tr("Trạng thái:"), sub, bg);
                canvas.draw_text_clipped(
                    val_x,
                    y + 254,
                    if dp.drive.fs == DriveFs::Fat32 {
                        crate::i18n::tr("Sẵn sàng (Đọc / Ghi)")
                    } else {
                        crate::i18n::tr("Chỉ đọc (đĩa cứu hộ)")
                    },
                    crate::theme::SUCCESS,
                    bg,
                    val_w,
                );
            }
            Err(err) => {
                if dp.drive.fs != DriveFs::Fat32 {
                    // Ổ chỉ đọc (NTFS/Btrfs cứu hộ): dung lượng không đo được.
                    canvas.draw_text(x + 18, y + 122, crate::i18n::tr("Dung lượng:"), sub, bg);
                    let mut un = PropertiesLine::new();
                    let _ = crate::tr_write!(
                        un,
                        "Không khả dụng ({} chỉ đọc)",
                        dp.drive.fs.name()
                    );
                    canvas.draw_text_clipped(val_x, y + 122, un.as_str(), ink, bg, val_w);
                    canvas.draw_text(x + 18, y + 254, crate::i18n::tr("Trạng thái:"), sub, bg);
                    canvas.draw_text_clipped(
                        val_x,
                        y + 254,
                        crate::i18n::tr("Chỉ đọc (đĩa cứu hộ)"),
                        crate::theme::SUCCESS,
                        bg,
                        val_w,
                    );
                } else {
                    canvas.draw_text(x + 18, y + 128, crate::i18n::tr("Dung lượng:"), sub, bg);
                    canvas.draw_text_clipped(val_x, y + 128, crate::i18n::tr(err), crate::theme::CRITICAL, bg, val_w);
                }
            }
        }

        canvas.draw_primary_button(x + w - 148, y + h - 44, 130, 30, "Đóng [Esc]");
    }

    fn render_disk_details(&self, canvas: &mut GuiCanvas) {
        let Some(disk) = self.disks[self.selected_disk] else {return;};
        let (x,y,w,h) = self.properties_rect();
        let bg = crate::theme::NEUTRAL_50;
        let ink = crate::theme::NEUTRAL_900;
        canvas.draw_dialog_card(
            x,
            y,
            w,
            h,
            crate::theme::TITLE_BG_ACTIVE,
            crate::theme::TITLE_TEXT,
            bg,
            crate::theme::WINDOW_STROKE_ACTIVE,
            crate::i18n::tr("Thuộc tính ổ đĩa"),
            true,
        );
        let mut line = PropertiesLine::new();
        let bus = if disk.index < 4 { "IDE / ATA LBA28" } else { "SATA / AHCI LBA48" };
        let _ = crate::tr_write!(line,"Thiết bị: Ổ đĩa {}  |  {}  |  512 byte/sector",disk.index,bus);
        canvas.draw_text_clipped(x+18,y+48,line.as_str(),ink,bg,w-36);
        line.len = 0; let _ = crate::tr_write!(line,"Mẫu thiết bị: {}",disk.model_text());
        canvas.draw_text_clipped(x+18,y+76,line.as_str(),ink,bg,w-36);
        line.len = 0; let _ = crate::tr_write!(line,"Số sê-ri: {}",disk.serial_text());
        canvas.draw_text_clipped(x+18,y+104,line.as_str(),ink,bg,w-36);
        line.len = 0; let _ = crate::tr_write!(line,"Dung lượng: {} MiB ({} byte)",disk.size_mib,disk.sectors*512);
        canvas.draw_text_clipped(x+18,y+132,line.as_str(),ink,bg,w-36);
        line.len = 0; let _ = crate::tr_write!(line,"Tổng sector: {}",disk.sectors);
        canvas.draw_text_clipped(x+18,y+160,line.as_str(),ink,bg,w-36);
        if let Some(page) = &self.current_part_page {
            line.len=0; let _=crate::tr_write!(line,"Số phân vùng: {}  |  Đã chia: {} MiB",page.total,page.used_sectors/2048);
            canvas.draw_text_clipped(x+18,y+188,line.as_str(),ink,bg,w-36);
            line.len=0; let _=crate::tr_write!(line,"Chưa chia phân vùng: {} MiB",disk.sectors.saturating_sub(page.used_sectors+page.boot_sectors as u64)/2048);
            canvas.draw_text_clipped(x+18,y+216,line.as_str(),ink,bg,w-36);
        }
        canvas.draw_text(x+18,y+244,crate::i18n::tr("Đóng để xem danh sách phân vùng."),ink,bg);
        canvas.draw_primary_button(x+w-148,y+h-44,130,30,"Đóng [Esc]");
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

    pub(crate) fn open_my_network_pub(&mut self) {
        self.network_view = true;
        self.net_level = NetLevel::Computers;
        self.last_net_click = None;
        self.view_type = ExplorerView::Disks;
        self.tree.set_active_network(true);
        crate::network::refresh_discovery();
        self.status_msg = "Nhấp đúp / Enter: Mở máy tính xem thư mục chia sẻ  |  S: Quét lại  |  N: Đổi tên";
    }

    pub fn clear_all_hovers(&mut self) -> bool {
        let mut changed = false;
        if let Some(ref mut viewer) = self.system_log {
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
        if self.is_setup {
            return false;
        }
        if let Some(ref mut viewer) = self.system_log {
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

    pub fn poll_system_log(&mut self) -> bool {
        let log_dirty = self.system_log.as_ref().map_or(false, |viewer| viewer.poll());
        let setup_dirty = if self.is_setup {
            installer_gui::singleton_mut().poll()
        } else {
            false
        };
        log_dirty || setup_dirty
    }

    fn current_network_item_count(&self) -> usize {
        match self.net_level {
            NetLevel::Computers => {
                let mut peers = [([0u8; 32], [0u8; 4]); crate::network::MAX_PEERS];
                crate::network::peers(&mut peers)
            }
            NetLevel::Shares => {
                if crate::network::smb_target_ip() == self.net_peer_ip
                    && matches!(crate::network::smb_status(), crate::smb::SmbStatus::ReadyShares)
                {
                    crate::network::smb_share_count()
                } else {
                    0
                }
            }
            NetLevel::Folder => {
                if crate::network::smb_target_ip() == self.net_peer_ip
                    && matches!(crate::network::smb_status(), crate::smb::SmbStatus::ReadyDir)
                {
                    crate::network::smb_entry_count()
                } else {
                    0
                }
            }
        }
    }

    fn net_peer_name_str(&self) -> &str {
        core::str::from_utf8(&self.net_peer_name[..self.net_peer_name_len]).unwrap_or("LAN-PC")
    }

    fn net_share_str(&self) -> &str {
        core::str::from_utf8(&self.net_share[..self.net_share_len]).unwrap_or("")
    }

    fn net_subpath_str(&self) -> &str {
        core::str::from_utf8(&self.net_subpath[..self.net_subpath_len]).unwrap_or("")
    }

    fn open_peer_by_index(&mut self, peer_idx: usize) {
        let mut peers = [([0u8; 32], [0u8; 4]); crate::network::MAX_PEERS];
        let count = crate::network::peers(&mut peers);
        if peer_idx >= count {
            return;
        }
        let (raw_name, ip) = peers[peer_idx];
        let n_end = raw_name.iter().position(|&b| b == 0).unwrap_or(raw_name.len());
        self.net_peer_name.fill(0);
        self.net_peer_name[..n_end].copy_from_slice(&raw_name[..n_end]);
        self.net_peer_name_len = n_end;
        self.net_peer_ip = ip;
        self.network_view = true;
        self.view_type = ExplorerView::Disks;
        self.tree.set_active_network(true);
        self.net_level = NetLevel::Shares;
        self.selected_peer = 0;
        self.net_page_start = 0;
        self.last_net_click = None;
        self.net_awaiting_file = false;
        self.net_login_open = false;
        self.net_login_error_open = false;
        self.net_login_attempt_pending = false;
        self.status_msg = "Đang kết nối máy tính LAN (SMB2 cổng 445) để tải thư mục chia sẻ...";
        serial_println!(
            "[NET] opening computer {} ({}.{}.{}.{})",
            self.net_peer_name_str(),
            ip[0],
            ip[1],
            ip[2],
            ip[3]
        );
        crate::network::smb_request_shares(ip);
    }

    fn activate_network_selection(&mut self) {
        match self.net_level {
            NetLevel::Computers => {
                self.open_peer_by_index(self.selected_peer);
            }
            NetLevel::Shares => {
                let Some(share) = crate::network::smb_share_at(self.selected_peer) else {
                    return;
                };
                match share.kind {
                    crate::smb::ShareKind::Folder => {
                        self.net_share = share.name;
                        self.net_share_len = share.name_len;
                        self.net_subpath.fill(0);
                        self.net_subpath_len = 0;
                        self.net_level = NetLevel::Folder;
                        self.selected_peer = 0;
                        self.net_page_start = 0;
                        self.last_net_click = None;
                        self.net_awaiting_file = false;
                        self.status_msg = "Đang mở thư mục chia sẻ trên mạng...";
                        let mut sbuf = [0u8; crate::smb::MAX_SHARE_NAME];
                        sbuf[..self.net_share_len].copy_from_slice(&self.net_share[..self.net_share_len]);
                        let sname = core::str::from_utf8(&sbuf[..self.net_share_len]).unwrap_or("");
                        serial_println!(
                            "[SMB] opened share \\\\{}\\{}",
                            self.net_peer_name_str(),
                            sname
                        );
                        crate::network::smb_request_dir(self.net_peer_ip, sname, "");
                    }
                    crate::smb::ShareKind::Printer => {
                        self.status_msg = "Máy in chia sẻ trên mạng (Máy in chia sẻ) - Trạng thái: Sẵn sàng.";
                    }
                    crate::smb::ShareKind::Device => {
                        self.status_msg = "Thiết bị chia sẻ trên mạng (Thiết bị chia sẻ) - Trạng thái: Trực tuyến.";
                    }
                }
            }
            NetLevel::Folder => {
                let Some(entry) = crate::network::smb_entry_at(self.selected_peer) else {
                    return;
                };
                let mut sbuf = [0u8; crate::smb::MAX_SHARE_NAME];
                sbuf[..self.net_share_len].copy_from_slice(&self.net_share[..self.net_share_len]);
                let sname = core::str::from_utf8(&sbuf[..self.net_share_len]).unwrap_or("");

                let mut next_path = [0u8; crate::smb::MAX_PATH_LEN];
                let mut plen = self.net_subpath_len;
                next_path[..plen].copy_from_slice(&self.net_subpath[..plen]);
                if plen > 0 && plen < next_path.len() {
                    next_path[plen] = b'\\';
                    plen += 1;
                }
                if entry.name_len > next_path.len().saturating_sub(plen) {
                    self.status_msg = "Đường dẫn mạng vượt giới hạn bộ đệm UTF-8.";
                    return;
                }
                let take = entry.name_len;
                next_path[plen..plen + take].copy_from_slice(&entry.name[..take]);
                plen += take;
                let full_sub = core::str::from_utf8(&next_path[..plen]).unwrap_or("");

                if entry.is_dir {
                    self.net_subpath = next_path;
                    self.net_subpath_len = plen;
                    self.selected_peer = 0;
                    self.net_page_start = 0;
                    self.last_net_click = None;
                    self.status_msg = "Đang đọc thư mục con trên mạng...";
                    serial_println!(
                        "[SMB] opened folder \\\\{}\\{}\\{}",
                        self.net_peer_name_str(),
                        sname,
                        full_sub
                    );
                    crate::network::smb_request_dir(self.net_peer_ip, sname, full_sub);
                } else if entry.size > crate::smb::FILE_PREVIEW_CAP as u64 {
                    self.status_msg = "Tệp trên mạng > 512 byte (Ghi chú chỉ xem trước <= 512 B).";
                } else {
                    self.net_file_name.fill(0);
                    let fl = entry.name_len.min(MAX_NAME_LEN);
                    self.net_file_name[..fl].copy_from_slice(&entry.name[..fl]);
                    self.net_file_name_len = fl;
                    self.net_awaiting_file = true;
                    self.status_msg = "Đang tải tập tin từ thư mục chia sẻ...";
                    crate::network::smb_request_file(self.net_peer_ip, sname, full_sub);
                }
            }
        }
    }

    fn navigate_network_back(&mut self) {
        self.last_net_click = None;
        self.net_awaiting_file = false;
        self.net_login_attempt_pending = false;
        match self.net_level {
            NetLevel::Computers => {
                self.network_view = false;
                self.tree.set_active_network(false);
                self.status_msg = self.drives.status;
            }
            NetLevel::Shares => {
                crate::network::smb_cancel();
                self.net_level = NetLevel::Computers;
                self.selected_peer = 0;
                self.net_page_start = 0;
                self.status_msg = "Nhấp đúp / Enter: Mở máy tính xem thư mục chia sẻ  |  S: Quét lại  |  N: Đổi tên";
            }
            NetLevel::Folder => {
                if self.net_subpath_len == 0 {
                    self.net_level = NetLevel::Shares;
                    self.selected_peer = 0;
                    self.net_page_start = 0;
                    self.status_msg = "Đang tải lại danh sách thư mục chia sẻ...";
                    crate::network::smb_request_shares(self.net_peer_ip);
                } else {
                    if let Some(pos) = self.net_subpath[..self.net_subpath_len]
                        .iter()
                        .rposition(|&b| b == b'\\' || b == b'/')
                    {
                        self.net_subpath_len = pos;
                    } else {
                        self.net_subpath_len = 0;
                    }
                    self.selected_peer = 0;
                    self.net_page_start = 0;
                    let mut sbuf = [0u8; crate::smb::MAX_SHARE_NAME];
                    sbuf[..self.net_share_len].copy_from_slice(&self.net_share[..self.net_share_len]);
                    let sname = core::str::from_utf8(&sbuf[..self.net_share_len]).unwrap_or("");
                    let mut pbuf = [0u8; crate::smb::MAX_PATH_LEN];
                    pbuf[..self.net_subpath_len].copy_from_slice(&self.net_subpath[..self.net_subpath_len]);
                    let pstr = core::str::from_utf8(&pbuf[..self.net_subpath_len]).unwrap_or("");
                    self.status_msg = "Đang quay lại thư mục cha trên mạng...";
                    crate::network::smb_request_dir(self.net_peer_ip, sname, pstr);
                }
            }
        }
    }

    fn open_net_login_dialog(&mut self) {
        self.net_login_open = true;
        self.net_login_error_open = false;
        self.net_login_attempt_pending = false;
        self.net_login_field = 0;
        self.net_login_err = "";
        self.net_login_err_detail_len = 0;
    }

    fn set_net_login_error_detail(&mut self, detail: &str) {
        let detail = detail.as_bytes();
        let n = detail.len().min(self.net_login_err_detail.len());
        self.net_login_err_detail[..n].copy_from_slice(&detail[..n]);
        self.net_login_err_detail_len = n;
    }

    fn show_net_login_error_dialog(&mut self) {
        self.net_login_attempt_pending = false;
        self.net_login_open = false;
        self.net_login_error_open = true;
        self.net_login_err = "";
    }

    pub fn sync_smb_state(&mut self, fs: &mut Vfs) -> bool {
        if let Some(NetItemProperties::Share { fs_state, .. }) = self.net_properties.as_mut() {
            let live = crate::network::smb_share_fs_state();
            if *fs_state != live && !matches!(live, crate::smb::ShareFsState::Idle) {
                *fs_state = live;
                return true;
            }
        }
        if !self.network_view
            || self.net_level == NetLevel::Computers
            || crate::network::smb_target_ip() != self.net_peer_ip
        {
            return false;
        }

        // Only a result belonging to the attempt started by Connect may open
        // the error popup. While the login form is merely open for typing,
        // net_login_attempt_pending is false, so a stale status left by an
        // earlier attempt cannot react to keystrokes or mouse movement.
        if self.net_login_attempt_pending {
            match crate::network::smb_status() {
                crate::smb::SmbStatus::Error(err) => {
                    let mut err_line = PropertiesLine::new();
                    let _ = write!(err_line, "{}", crate::i18n::tr(err));
                    if let Some(reply) = crate::network::smb_failure_details() {
                        let _ = crate::tr_write!(
                            err_line,
                            " (NTSTATUS=0x{:08X} ở bước {})",
                            reply.status, reply.stage
                        );
                    }
                    self.set_net_login_error_detail(err_line.as_str());
                    self.show_net_login_error_dialog();
                    return true;
                }
                crate::smb::SmbStatus::AuthRequired => {
                    let mut err_line = PropertiesLine::new();
                    let _ = write!(
                        err_line,
                        "{}",
                        crate::i18n::tr("Máy tính yêu cầu tài khoản Windows để xem chia sẻ.")
                    );
                    if let Some(reply) = crate::network::smb_failure_details() {
                        let _ = crate::tr_write!(
                            err_line,
                            " (NTSTATUS=0x{:08X} ở bước {})",
                            reply.status, reply.stage
                        );
                    }
                    self.set_net_login_error_detail(err_line.as_str());
                    self.show_net_login_error_dialog();
                    return true;
                }
                crate::smb::SmbStatus::ReadyShares
                | crate::smb::SmbStatus::ReadyDir
                | crate::smb::SmbStatus::ReadyFile
                | crate::smb::SmbStatus::Idle => {
                    self.net_login_attempt_pending = false;
                }
                crate::smb::SmbStatus::Connecting => {}
            }
        }

        match crate::network::smb_status() {
            crate::smb::SmbStatus::AuthRequired => {
                if !self.net_login_open && !self.net_login_error_open {
                    self.open_net_login_dialog();
                    let mut err_line = PropertiesLine::new();
                    let _ = write!(err_line, "{}", crate::i18n::tr("Máy tính yêu cầu tài khoản Windows để xem chia sẻ."));
                    if let Some(reply) = crate::network::smb_failure_details() {
                        let _ = crate::tr_write!(
                            err_line,
                            " (NTSTATUS=0x{:08X} ở bước {})",
                            reply.status, reply.stage
                        );
                    }
                    let detail = err_line.as_str().as_bytes();
                    let n = detail.len().min(self.net_login_err_detail.len());
                    self.net_login_err_detail[..n].copy_from_slice(detail);
                    self.net_login_err_detail_len = n;
                    self.status_msg = "Hãy nhập tài khoản Windows của máy tính đích.";
                    return true;
                }
            }
            crate::smb::SmbStatus::ReadyShares if self.net_level == NetLevel::Shares => {
                let msg = if crate::network::smb_share_count() == 0 {
                    "Kết nối thành công nhưng máy tính chưa chia sẻ thư mục nào."
                } else {
                    "Nhấp đúp / Enter vào thư mục chia sẻ để mở  |  L: Đổi tài khoản  |  Bksp: Quay lại"
                };
                if self.status_msg != msg {
                    self.status_msg = msg;
                    return true;
                }
            }
            crate::smb::SmbStatus::ReadyDir if self.net_level == NetLevel::Folder && !self.net_awaiting_file => {
                let msg = "Nhấp đúp / Enter: Mở thư mục con hoặc xem tệp  |  Bksp: Quay lại";
                if self.status_msg != msg {
                    self.status_msg = msg;
                    return true;
                }
            }
            crate::smb::SmbStatus::ReadyFile if self.net_awaiting_file => {
                self.net_awaiting_file = false;
                let mut data = [0u8; crate::smb::FILE_PREVIEW_CAP];
                let n = crate::network::smb_file_data(&mut data);
                let fname = core::str::from_utf8(&self.net_file_name[..self.net_file_name_len])
                    .unwrap_or("lan_file.txt");
                let node_opt = match fs.lookup_path(NodeId::ROOT, fname) {
                    Ok(existing) => {
                        let _ = fs.write_file(existing, &data[..n]);
                        Some(existing)
                    }
                    Err(_) => fs.create_file(NodeId::ROOT, fname, &data[..n]),
                };
                if let Some(node) = node_opt {
                    if let Ok(note) =
                        EasyNotepad::open(node, fs, self.win_x, self.win_y, self.win_w, self.win_h)
                    {
                        self.notepad = Some(note);
                        self.status_msg = "Đã mở tệp từ mạng LAN sang Ghi chú.";
                    }
                }
                // Restore remote directory view in the background
                let mut sbuf = [0u8; crate::smb::MAX_SHARE_NAME];
                sbuf[..self.net_share_len].copy_from_slice(&self.net_share[..self.net_share_len]);
                let sname = core::str::from_utf8(&sbuf[..self.net_share_len]).unwrap_or("");
                let mut pbuf = [0u8; crate::smb::MAX_PATH_LEN];
                pbuf[..self.net_subpath_len].copy_from_slice(&self.net_subpath[..self.net_subpath_len]);
                let pstr = core::str::from_utf8(&pbuf[..self.net_subpath_len]).unwrap_or("");
                crate::network::smb_request_dir(self.net_peer_ip, sname, pstr);
                return true;
            }
            crate::smb::SmbStatus::Error(err) => {
                self.net_awaiting_file = false;
                if self.status_msg != err {
                    if let Some(reply) = crate::network::smb_failure_details() {
                        let mut line = PropertiesLine::new();
                        let _ = write!(line, "SMB2 {} cmd=0x{:04X} NTSTATUS=0x{:08X}", reply.stage, reply.command, reply.status);
                        crate::serial_println!("[SMB] {}",line.as_str());
                        crate::log::log_raw(LogLevel::Error, line.as_str());
                    }
                    self.status_msg = err;
                    return true;
                }
            }
            _ => {}
        }
        false
    }

    fn network_rows(win_h: usize) -> usize {
        (win_h.saturating_sub(222) / 52).max(1)
    }

    fn render_smb_error_details(&self, canvas: &mut GuiCanvas, x: usize, y: usize, width: usize) {
        if let Some(reply) = crate::network::smb_failure_details() {
            let mut line = PropertiesLine::new();
            let _ = write!(line,"{} | cmd {:04X} | NTSTATUS {:08X}",reply.stage,reply.command,reply.status);
            canvas.draw_text_clipped(x,y,line.as_str(),crate::theme::CRITICAL,crate::theme::WHITE,width);
        }
    }

    fn net_login_rect(&self) -> (usize, usize, usize, usize) {
        let dw = 480.min(self.win_w.saturating_sub(24));
        let dh = 236;
        let dx = self.win_x + (self.win_w - dw) / 2;
        let dy = self.win_y + self.win_h.saturating_sub(dh) / 2;
        (dx, dy, dw, dh)
    }

    fn render_net_login_dialog(&self, canvas: &mut GuiCanvas) {
        if !self.net_login_open && !self.net_login_error_open {
            return;
        }
        use core::fmt::Write;
        struct Line {
            buf: [u8; 96],
            len: usize,
        }
        impl Write for Line {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                let n = crate::text::prefix_len(s, self.buf.len() - self.len);
                self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
                self.len += n;
                Ok(())
            }
        }
        let (dx, dy, dw, dh) = self.net_login_rect();
        let panel = crate::theme::FLYOUT_BG;
        let white = crate::theme::WHITE;

        if self.net_login_error_open {
            // Dialog loi dang nhap SMB (nut Xac nhan)
            let mut hdr = Line { buf: [0; 96], len: 0 };
            let _ = write!(hdr, "{}", crate::i18n::tr("Lỗi đăng nhập"));
            let hdr_str = core::str::from_utf8(&hdr.buf[..hdr.len]).unwrap_or("Lỗi đăng nhập");
            canvas.draw_dialog_card(
                dx, dy, dw, dh,
                crate::theme::FLYOUT_DEEP, white, panel,
                crate::theme::NEUTRAL_600, hdr_str, false,
            );
            let detail = core::str::from_utf8(&self.net_login_err_detail[..self.net_login_err_detail_len]).unwrap_or("");
            let detail_width = dw.saturating_sub(40);
            let max_cells = (detail_width / crate::text::FONT_WIDTH).max(1);
            let mut remaining = detail;
            let mut detail_lines = 0usize;
            while !remaining.is_empty() && detail_lines < 3 {
                if detail_lines == 2 {
                    canvas.draw_text_clipped(
                        dx + 20,
                        dy + 90 + detail_lines * 18,
                        remaining,
                        crate::theme::WHITE,
                        panel,
                        detail_width,
                    );
                    detail_lines += 1;
                    break;
                }
                let hard_end = crate::text::cell_end(remaining, max_cells);
                if hard_end >= remaining.len() {
                    canvas.draw_text_clipped(
                        dx + 20,
                        dy + 90 + detail_lines * 18,
                        remaining,
                        crate::theme::WHITE,
                        panel,
                        detail_width,
                    );
                    detail_lines += 1;
                    break;
                }
                let line_end = remaining[..hard_end]
                    .rfind(' ')
                    .filter(|&index| index > 0)
                    .unwrap_or(hard_end);
                let next_start = if remaining.as_bytes().get(line_end) == Some(&b' ') {
                    line_end + 1
                } else {
                    line_end
                };
                canvas.draw_text_clipped(
                    dx + 20,
                    dy + 90 + detail_lines * 18,
                    &remaining[..line_end],
                    crate::theme::WHITE,
                    panel,
                    detail_width,
                );
                detail_lines += 1;
                remaining = &remaining[next_start..];
            }
            canvas.draw_text(
                dx + 20,
                dy + 90 + detail_lines * 18 + 6,
                crate::i18n::tr("Nhập lại tài khoản và mật khẩu để thử lại."),
                crate::theme::NEUTRAL_500, panel,
            );
            draw_button(canvas, dx + dw / 2 - 70, dy + 170, 140, crate::i18n::tr("Xác nhận [Enter]"));
            return;
        }

        // Dialog dang nhap SMB (khong hien thi loi o day, loi duoc hien thi trong dialog rieng)
        let mut hdr = Line { buf: [0; 96], len: 0 };
        let _ = crate::tr_write!(hdr, "Đăng nhập máy tính \\\\{}", self.net_peer_name_str());
        let hdr_str = core::str::from_utf8(&hdr.buf[..hdr.len]).unwrap_or(crate::i18n::tr("Đăng nhập mạng LAN"));
        canvas.draw_dialog_card(
            dx,
            dy,
            dw,
            dh,
            crate::theme::FLYOUT_DEEP,
            white,
            panel,
            crate::theme::NEUTRAL_600,
            hdr_str,
            false,
        );

        let user_str = core::str::from_utf8(&self.net_login_user[..self.net_login_user_len]).unwrap_or("");
        let mut mask_buf = [b'*'; crate::smb::MAX_CRED_LEN];
        let pass_len = self.net_login_pass_len.min(mask_buf.len());
        mask_buf[..pass_len].fill(b'*');
        let pass_str = core::str::from_utf8(&mask_buf[..pass_len]).unwrap_or("");

        for (i, (label, val)) in [(crate::i18n::tr("Tài khoản:"), user_str), (crate::i18n::tr("Mật khẩu:"), pass_str)].iter().enumerate() {
            let ry = dy + 52 + i * 48;
            canvas.draw_text(dx + 20, ry + 8, crate::i18n::tr(label), white, panel);
            let active = self.net_login_field == i;
            let border = if active { crate::theme::ACCENT_LIGHT } else { crate::theme::NEUTRAL_500 };
            let bx = dx + 120;
            let bw = dw.saturating_sub(140);
            canvas.fill_round_rect(bx, ry, bw, 32, crate::theme::RADIUS_CONTROL, crate::theme::NEUTRAL_800);
            canvas.stroke_round_rect(bx, ry, bw, 32, crate::theme::RADIUS_CONTROL, border);
              let count = bw.saturating_sub(28) / 7;
              let start = val.char_indices().rev().nth(count.saturating_sub(1)).map_or(0, |(i,_)| i);
              let visible = &val[start..];
              canvas.draw_text_clipped(bx + 10, ry + 8, visible, white, crate::theme::NEUTRAL_800, bw.saturating_sub(20));
            if active {
                  let cx = bx + 10 + GuiCanvas::text_width(visible);
                if cx + 8 < bx + bw {
                    canvas.draw_text(cx, ry + 8, "_", crate::theme::ACCENT_LIGHT, crate::theme::NEUTRAL_800);
                }
            }
        }
        canvas.draw_text(
            dx + 20,
            dy + 134,
            crate::i18n::tr("Gợi ý: Administrator  |  .\\Administrator  |  TENMAY\\Administrator"),
            crate::theme::WHITE,
            panel,
        );
        canvas.draw_text(
            dx + 20,
            dy + 150,
            crate::i18n::tr("Lên/Xuống: chuyển ô nhập   |   Enter: Kết nối   |   Esc: Hủy"),
            crate::theme::NEUTRAL_400,
            panel,
        );
        draw_button(canvas, dx + 20, dy + 194, 140, crate::i18n::tr("Kết nối [Enter]"));
        draw_button(canvas, dx + dw - 140, dy + 194, 120, crate::i18n::tr("Hủy"));
    }

    fn render_network_window(&mut self, canvas: &mut GuiCanvas) {
        use core::fmt::Write;
        struct Line {
            buf: [u8; 160],
            len: usize,
        }
        impl Line {
            fn new() -> Self {
                Self { buf: [0; 160], len: 0 }
            }
            fn as_str(&self) -> &str {
                core::str::from_utf8(&self.buf[..self.len]).unwrap_or("")
            }
        }
        impl Write for Line {
            fn write_str(&mut self, s: &str) -> core::fmt::Result {
                let n = crate::text::prefix_len(s, self.buf.len() - self.len);
                self.buf[self.len..self.len + n].copy_from_slice(&s.as_bytes()[..n]);
                self.len += n;
                Ok(())
            }
        }

        let (x, y, w, h) = (self.win_x, self.win_y, self.win_w, self.win_h);
        let bg = crate::theme::WINDOW_BG;
        let ink = crate::theme::NEUTRAL_900;
        let white = crate::theme::WHITE;
        canvas.fill_rect(x, y, w, h, bg);
        canvas.draw_border(x, y, w, h, crate::theme::ACCENT_DARK);
        canvas.fill_rect(x + 2, y + 34, w - 4, 34, crate::theme::TOOLBAR_BG);

        match self.net_level {
            NetLevel::Computers => {
                for (offset, bw, label) in [
                    (14, 120, crate::i18n::tr("Quét lại LAN [S]")),
                    (138, 125, crate::i18n::tr("Đổi tên máy [N]")),
                    (267, 105, crate::i18n::tr("< Ổ đĩa [Bksp]")),
                    (376, 95, "< RAM [R]"),
                    (475, 100, crate::i18n::tr("Đóng [Esc]")),
                ] {
                    if offset + bw + 8 < w {
                        draw_button(canvas, x + offset, y + 39, bw, label);
                    }
                }
            }
            NetLevel::Shares | NetLevel::Folder => {
                for (offset, bw, label) in [
                    (14, 105, crate::i18n::tr("Tải lại [S]")),
                    (123, 125, crate::i18n::tr("Tài khoản [L]")),
                    (252, 120, crate::i18n::tr("< Lùi [Bksp]")),
                    (376, 95, "< RAM [R]"),
                    (475, 100, crate::i18n::tr("Đóng [Esc]")),
                ] {
                    if offset + bw + 8 < w {
                        draw_button(canvas, x + offset, y + 39, bw, label);
                    }
                }
            }
        }

        let count = self.current_network_item_count();
        let rows = Self::network_rows(h);
        let max_start = count.saturating_sub(rows);
        if self.net_page_start > max_start {
            self.net_page_start = max_start;
        }
        if self.selected_peer >= count && count > 0 {
            self.selected_peer = count - 1;
        }
        let total_pages = count.div_ceil(rows).max(1);
        let cur_page = if self.net_page_start == 0 {
            1
        } else {
            ((self.net_page_start + rows - 1) / rows + 1).min(total_pages)
        };

        let mut hdr = Line::new();
        match self.net_level {
            NetLevel::Computers => {
                let _ = crate::tr_write!(
                    hdr,
                    "Mạng nội bộ  |  {} máy tính LAN  |  Trang {} / {}",
                    count, cur_page, total_pages
                );
            }
            NetLevel::Shares => {
                let ip = self.net_peer_ip;
                let _ = crate::tr_write!(
                    hdr,
                    "Mạng nội bộ > \\\\{} ({}.{}.{}.{})  |  {} mục chia sẻ",
                    self.net_peer_name_str(),
                    ip[0],
                    ip[1],
                    ip[2],
                    ip[3],
                    count
                );
            }
            NetLevel::Folder => {
                if self.net_subpath_len == 0 {
                    let _ = crate::tr_write!(
                        hdr,
                        "\\\\{}\\{}  |  {} mục",
                        self.net_peer_name_str(),
                        self.net_share_str(),
                        count
                    );
                } else {
                    let _ = write!(
                        hdr,
                        "\\\\{}\\{}\\{}",
                        self.net_peer_name_str(),
                        self.net_share_str(),
                        self.net_subpath_str()
                    );
                }
            }
        }
        canvas.draw_text(x + 16, y + 82, hdr.as_str(), ink, bg);

        let mut cname = [0u8; 40];
        let cn = crate::netwire::write_display_name(&mut cname);
        let cname_str = core::str::from_utf8(&cname[..cn]).unwrap_or("[Easy OS]");
        let detail = crate::network::status_detail();

        if self.net_level == NetLevel::Computers {
            if let Some((_, bound, peer_count, _)) = detail {
                let mut badge = Line::new();
                if peer_count > 0 {
                    let _ = write!(badge, "{}  ({} PC)", cname_str, peer_count);
                } else {
                    let _ = write!(badge, "{}", cname_str);
                }
                let nw = GuiCanvas::text_width(badge.as_str());
                if w > nw + 320 {
                    let net_fg = if bound.is_some() { crate::theme::SUCCESS } else { crate::theme::NEUTRAL_600 };
                    canvas.draw_text(x + w - 16 - nw, y + 82, badge.as_str(), net_fg, bg);
                }
            }
        }

        let sidebar = crate::directory_tree::width(w);
        let pane_x = x + 14 + sidebar;
        let pane_w = w - 28 - sidebar;
        let border = if self.net_pane_hovered || self.net_scroll.active() {
            crate::theme::BLUE_500
        } else {
            crate::theme::NEUTRAL_300
        };
        canvas.fill_rect(pane_x, y + 112, pane_w, h - 162, white);
        canvas.draw_border(pane_x, y + 112, pane_w, h - 162, border);

        let local_bg = crate::theme::NEUTRAL_100;
        canvas.fill_rect(pane_x + 4, y + 116, pane_w.saturating_sub(8), 44, local_bg);
        let mut banner = Line::new();
        match self.net_level {
            NetLevel::Computers => match detail {
                Some((_, Some(_), _, true)) => {
                    let _ = crate::tr_write!(banner, "Máy này: {}   (Đang quét mạng LAN...)", cname_str);
                }
                _ => {
                    let _ = crate::tr_write!(
                        banner,
                        "Máy này: {}   |   Nhấp đúp vào tên máy tính để mở thư mục chia sẻ",
                        cname_str
                    );
                }
            },
            NetLevel::Shares => {
                let ip = self.net_peer_ip;
                let _ = crate::tr_write!(
                    banner,
                    "Máy tính: [{}] ({}.{}.{}.{})   |   Thư mục & Thiết bị chia sẻ",
                    self.net_peer_name_str(),
                    ip[0],
                    ip[1],
                    ip[2],
                    ip[3]
                );
            }
            NetLevel::Folder => {
                if self.net_subpath_len == 0 {
                    let _ = crate::tr_write!(
                        banner,
                        "Đường dẫn UNC: \\\\{}\\{}",
                        self.net_peer_name_str(),
                        self.net_share_str()
                    );
                } else {
                    let _ = crate::tr_write!(
                        banner,
                        "Đường dẫn UNC: \\\\{}\\{}\\{}",
                        self.net_peer_name_str(),
                        self.net_share_str(),
                        self.net_subpath_str()
                    );
                }
            }
        }
        let max_local_chars = pane_w.saturating_sub(24) / 7;
        let local_txt = banner.as_str();
        let local_end = local_txt
            .char_indices()
            .nth(max_local_chars)
            .map_or(local_txt.len(), |(i, _)| i);
        canvas.draw_text(pane_x + 12, y + 129, &local_txt[..local_end], crate::theme::ACCENT_DEEP, local_bg);

        match self.net_level {
            NetLevel::Computers => {
                let mut peers = [([0u8; 32], [0u8; 4]); crate::network::MAX_PEERS];
                let pcount = crate::network::peers(&mut peers);
                if pcount == 0 {
                    let msg = match detail {
                        Some((_, Some(_), _, true)) => {
                            crate::i18n::tr("Đang quét mạng LAN (ARP / NetBIOS / WSD)... Các máy Windows sẽ hiện tự động.")
                        }
                        Some((_, Some(_), _, false)) => {
                            crate::i18n::tr("Chưa phát hiện máy tính khác phản hồi trên LAN. Nhấn [S] để quét lại.")
                        }
                        _ => crate::i18n::tr("Chưa có kết nối mạng LAN (hãy kiểm tra card mạng Bridged / NAT)."),
                    };
                    canvas.draw_text(pane_x + 18, y + 184, crate::i18n::tr(msg), crate::theme::NEUTRAL_500, white);
                } else {
                    for vis in 0..rows {
                        let idx = self.net_page_start + vis;
                        if idx >= pcount {
                            break;
                        }
                        let ry = y + 168 + vis * 52;
                        let selected = idx == self.selected_peer;
                        let hovered = self.net_hovered == Some(idx);
                        let row_bg = if selected {
                            crate::theme::ACCENT
                        } else if hovered {
                            crate::theme::ACCENT_SUBTLE
                        } else {
                            white
                        };
                        let fg = if selected { white } else { ink };
                        let sub_fg = if selected { crate::theme::ACCENT_SUBTLE } else { crate::theme::NEUTRAL_600 };
                        canvas.fill_rect(pane_x + 4, ry, pane_w.saturating_sub(24), 48, row_bg);
                        if hovered && !selected {
                            canvas.draw_border(pane_x + 4, ry, pane_w.saturating_sub(24), 48, crate::theme::BLUE_300);
                        }
                        canvas.fill_rect(pane_x + 14, ry + 8, 20, 14, crate::theme::ACCENT_MID);
                        canvas.fill_rect(pane_x + 16, ry + 10, 16, 10, crate::theme::ACCENT_TINT);
                        canvas.fill_rect(pane_x + 20, ry + 23, 8, 3, crate::theme::NEUTRAL_500);

                        let raw_name = &peers[idx].0;
                        let n_end = raw_name.iter().position(|&b| b == 0).unwrap_or(raw_name.len());
                        let name_str = core::str::from_utf8(&raw_name[..n_end]).unwrap_or("?");
                        let ip = peers[idx].1;

                        let mut title = Line::new();
                        let _ = crate::tr_write!(title, "[{}]   Máy tính Windows / LAN (Nhấp đúp để mở)", name_str);
                        canvas.draw_text(pane_x + 44, ry + 5, title.as_str(), fg, row_bg);

                        let mut sub = Line::new();
                        let _ = crate::tr_write!(
                            sub,
                            "Địa chỉ IPv4: {}.{}.{}.{}   |   Trạng thái: Trực tuyến",
                            ip[0], ip[1], ip[2], ip[3]
                        );
                        canvas.draw_text(pane_x + 44, ry + 26, sub.as_str(), sub_fg, row_bg);
                    }
                }
            }
            NetLevel::Shares => {
                let smb_st = crate::network::smb_status();
                if matches!(smb_st, crate::smb::SmbStatus::Connecting) {
                    canvas.draw_text(
                        pane_x + 18,
                        y + 184,
                        crate::i18n::tr("Đang kết nối SMB2 tới máy tính LAN để lấy danh sách thư mục chia sẻ..."),
                        crate::theme::ACCENT_MID,
                        white,
                    );
                } else if let crate::smb::SmbStatus::Error(err) = smb_st {
                    canvas.draw_text(pane_x + 18, y + 184, crate::i18n::tr(err), crate::theme::CRITICAL, white);
                    self.render_smb_error_details(canvas,pane_x+18,y+236,pane_w.saturating_sub(36));
                    canvas.draw_text(
                        pane_x + 18,
                        y + 210,
                        crate::i18n::tr("Nhấn [S] thu lại, [L] nhập tài khoản Windows, hoặc [Bksp] quay lại."),
                        crate::theme::NEUTRAL_500,
                        white,
                    );
                } else if count == 0 {
                    canvas.draw_text(
                        pane_x + 18,
                        y + 184,
                        crate::i18n::tr("(Máy tính này hiện không có thư mục hoặc thiết bị chia sẻ nào)"),
                        crate::theme::NEUTRAL_500,
                        white,
                    );
                } else {
                    for vis in 0..rows {
                        let idx = self.net_page_start + vis;
                        let Some(share) = crate::network::smb_share_at(idx) else {
                            break;
                        };
                        let ry = y + 168 + vis * 52;
                        let selected = idx == self.selected_peer;
                        let hovered = self.net_hovered == Some(idx);
                        let row_bg = if selected {
                            crate::theme::ACCENT
                        } else if hovered {
                            crate::theme::ACCENT_SUBTLE
                        } else {
                            white
                        };
                        let fg = if selected { white } else { ink };
                        let sub_fg = if selected { crate::theme::ACCENT_SUBTLE } else { crate::theme::NEUTRAL_600 };
                        canvas.fill_rect(pane_x + 4, ry, pane_w.saturating_sub(24), 48, row_bg);
                        if hovered && !selected {
                            canvas.draw_border(pane_x + 4, ry, pane_w.saturating_sub(24), 48, crate::theme::BLUE_300);
                        }

                        match share.kind {
                            crate::smb::ShareKind::Folder => {
                                // Shared folder icon (folder + network pipe bar below)
                                canvas.fill_rect(pane_x + 14, ry + 9, 20, 14, crate::theme::CAUTION);
                                canvas.fill_rect(pane_x + 14, ry + 6, 9, 3, crate::theme::CAUTION);
                                canvas.fill_rect(pane_x + 12, ry + 26, 24, 2, crate::theme::ACCENT_MID);
                                canvas.fill_rect(pane_x + 23, ry + 23, 2, 3, crate::theme::ACCENT_MID);
                            }
                            crate::smb::ShareKind::Printer => {
                                // Shared printer icon
                                canvas.fill_rect(pane_x + 16, ry + 7, 16, 6, crate::theme::NEUTRAL_200);
                                canvas.fill_rect(pane_x + 13, ry + 13, 22, 10, crate::theme::NEUTRAL_600);
                                canvas.fill_rect(pane_x + 16, ry + 21, 16, 6, crate::theme::NEUTRAL_300);
                            }
                            crate::smb::ShareKind::Device => {
                                canvas.fill_rect(pane_x + 14, ry + 9, 20, 16, crate::theme::TEAL_600);
                                canvas.fill_rect(pane_x + 18, ry + 13, 12, 8, crate::theme::SUCCESS_PALE);
                            }
                        }

                        let kind_label = match share.kind {
                            crate::smb::ShareKind::Folder => crate::i18n::tr("<Thư mục chia sẻ>"),
                            crate::smb::ShareKind::Printer => crate::i18n::tr("<Máy in chia sẻ>"),
                            crate::smb::ShareKind::Device => crate::i18n::tr("<Thiết bị chia sẻ>"),
                        };
                        let mut title = Line::new();
                        let _ = write!(title, "{}   {}", share.name_str(), kind_label);
                        canvas.draw_text(pane_x + 44, ry + 5, title.as_str(), fg, row_bg);

                        let mut sub = Line::new();
                        if share.remark_len > 0 {
                            let _ = write!(
                                sub,
                                "\\\\{}\\{}   |   {}",
                                self.net_peer_name_str(),
                                share.name_str(),
                                share.remark_str()
                            );
                        } else {
                            let _ = write!(
                                sub,
                                "\\\\{}\\{}",
                                self.net_peer_name_str(),
                                share.name_str()
                            );
                        }
                        canvas.draw_text(pane_x + 44, ry + 26, sub.as_str(), sub_fg, row_bg);
                    }
                }
            }
            NetLevel::Folder => {
                let smb_st = crate::network::smb_status();
                if matches!(smb_st, crate::smb::SmbStatus::Connecting) {
                    canvas.draw_text(
                        pane_x + 18,
                        y + 184,
                        crate::i18n::tr("Đang đọc nội dung thư mục chia sẻ trên mạng..."),
                        crate::theme::ACCENT_MID,
                        white,
                    );
                } else if let crate::smb::SmbStatus::Error(err) = smb_st {
                    canvas.draw_text(pane_x + 18, y + 184, crate::i18n::tr(err), crate::theme::CRITICAL, white);
                    self.render_smb_error_details(canvas,pane_x+18,y+236,pane_w.saturating_sub(36));
                    canvas.draw_text(
                        pane_x + 18,
                        y + 210,
                        crate::i18n::tr("Nhấn [Bksp] để quay lại danh sách thư mục chia sẻ."),
                        crate::theme::NEUTRAL_500,
                        white,
                    );
                } else if count == 0 {
                    canvas.draw_text(
                        pane_x + 18,
                        y + 184,
                        crate::i18n::tr("(Thư mục chia sẻ đang trống)"),
                        crate::theme::NEUTRAL_500,
                        white,
                    );
                } else {
                    let mut sz_buf = [0u8; 16];
                    for vis in 0..rows {
                        let idx = self.net_page_start + vis;
                        let Some(entry) = crate::network::smb_entry_at(idx) else {
                            break;
                        };
                        let ry = y + 168 + vis * 52;
                        let selected = idx == self.selected_peer;
                        let hovered = self.net_hovered == Some(idx);
                        let row_bg = if selected {
                            crate::theme::ACCENT
                        } else if hovered {
                            crate::theme::ACCENT_SUBTLE
                        } else {
                            white
                        };
                        let fg = if selected { white } else { ink };
                        let sub_fg = if selected { crate::theme::ACCENT_SUBTLE } else { crate::theme::NEUTRAL_600 };
                        canvas.fill_rect(pane_x + 4, ry, pane_w.saturating_sub(24), 48, row_bg);
                        if hovered && !selected {
                            canvas.draw_border(pane_x + 4, ry, pane_w.saturating_sub(24), 48, crate::theme::BLUE_300);
                        }

                        if entry.is_dir {
                            canvas.fill_rect(pane_x + 14, ry + 12, 20, 14, crate::theme::CAUTION);
                            canvas.fill_rect(pane_x + 14, ry + 9, 9, 3, crate::theme::CAUTION);
                        } else {
                            canvas.fill_rect(pane_x + 16, ry + 10, 16, 18, crate::theme::ACCENT_LIGHT);
                            canvas.fill_rect(pane_x + 19, ry + 14, 10, 2, white);
                            canvas.fill_rect(pane_x + 19, ry + 19, 10, 2, white);
                        }
                        canvas.draw_text(pane_x + 44, ry + 6, entry.name_str(), fg, row_bg);
                        if entry.is_dir {
                            canvas.draw_text(pane_x + 44, ry + 26, crate::i18n::tr("<Thư mục mạng>"), sub_fg, row_bg);
                        } else {
                            let sz = format_file_size(entry.size as usize, &mut sz_buf);
                            let mut sub = Line::new();
                            let _ = crate::tr_write!(sub, "Tệp trên mạng   |   Dung lượng: {}", sz);
                            canvas.draw_text(pane_x + 44, ry + 26, sub.as_str(), sub_fg, row_bg);
                        }
                    }
                }
            }
        }

        crate::scrollbar::draw_with_state(
            canvas,
            x + w.saturating_sub(29),
            y + 168,
            h.saturating_sub(220),
            self.net_page_start,
            count,
            rows,
            self.net_scroll.hover,
        );
        canvas.fill_rect(x + 2, y + h - 36, w - 4, 34, crate::theme::NEUTRAL_200);
        canvas.draw_text(x + 14, y + h - 27, crate::i18n::tr(self.status_msg), ink, crate::theme::NEUTRAL_200);
    }

    fn handle_net_login_event(&mut self, event: InputEvent, need_window_redraw: &mut bool) {
        // Dialog loi dang nhap SMB (nut Xac nhan)
        if self.net_login_error_open {
            let (dx, dy, dw, _dh) = self.net_login_rect();
            match event {
                InputEvent::Key(KeyEvent::Esc) | InputEvent::Key(KeyEvent::Enter) => {
                    self.net_login_error_open = false;
                    self.net_login_attempt_pending = false;
                    self.net_login_err_detail_len = 0;
                    self.net_login_open = true; // Quay lai dialog dang nhap de nhap lai
                    *need_window_redraw = true;
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    let bx = dx + dw / 2 - 70;
                    if (dy + 170..dy + 196).contains(&my) && (bx..bx + 140).contains(&mx) {
                        self.net_login_error_open = false;
                        self.net_login_attempt_pending = false;
                        self.net_login_err_detail_len = 0;
                        self.net_login_open = true;
                        *need_window_redraw = true;
                    }
                }
                _ => {}
            }
            return;
        }

        let (dx, dy, dw, _dh) = self.net_login_rect();
        match event {
            InputEvent::Key(KeyEvent::Esc) => {
                self.net_login_open = false;
                self.net_login_error_open = false;
                self.net_login_attempt_pending = false;
                crate::network::smb_cancel();
                if self.net_level == NetLevel::Shares && crate::network::smb_share_count() == 0 {
                    self.net_level = NetLevel::Computers;
                    self.status_msg = "Đã hủy đăng nhập máy tính LAN.";
                }
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Up | KeyEvent::Down) => {
                self.net_login_field = 1 - self.net_login_field;
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Backspace) => {
                if self.net_login_field == 0 {
                    self.net_login_user_len = self.net_login_user_len.saturating_sub(1);
                    while self.net_login_user_len > 0 && self.net_login_user[self.net_login_user_len] & 0xc0 == 0x80 { self.net_login_user_len -= 1; }
                } else {
                    self.net_login_pass_len = self.net_login_pass_len.saturating_sub(1);
                    while self.net_login_pass_len > 0 && self.net_login_pass[self.net_login_pass_len] & 0xc0 == 0x80 { self.net_login_pass_len -= 1; }
                }
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Char(c)) => {
                if c == '\t' {
                    self.net_login_field = 1 - self.net_login_field;
                } else if !c.is_control() {
                    let mut buf = [0u8;4];
                    let bytes = c.encode_utf8(&mut buf).as_bytes();
                    let (dest, len) = if self.net_login_field == 0 {
                        (&mut self.net_login_user, &mut self.net_login_user_len)
                    } else { (&mut self.net_login_pass, &mut self.net_login_pass_len) };
                    if *len + bytes.len() <= dest.len() {
                        dest[*len..*len+bytes.len()].copy_from_slice(bytes);
                        *len += bytes.len();
                    }
                }
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Enter) => {
                self.submit_net_login();
                *need_window_redraw = true;
            }
            InputEvent::MouseLeftClick(mx, my) => {
                for i in 0..2 {
                    let ry = dy + 52 + i * 48;
                    if (dx + 120..dx + dw - 20).contains(&mx) && (ry..ry + 32).contains(&my) {
                        self.net_login_field = i;
                        *need_window_redraw = true;
                        return;
                    }
                }
                if (dy + 194..dy + 220).contains(&my) {
                    if (dx + 20..dx + 160).contains(&mx) {
                        self.submit_net_login();
                        *need_window_redraw = true;
                    } else if (dx + dw - 140..dx + dw - 20).contains(&mx) {
                        self.net_login_open = false;
                        self.net_login_error_open = false;
                        self.net_login_attempt_pending = false;
                        crate::network::smb_cancel();
                        if self.net_level == NetLevel::Shares && crate::network::smb_share_count() == 0 {
                            self.net_level = NetLevel::Computers;
                        }
                        *need_window_redraw = true;
                    }
                }
            }
            _ => {}
        }
    }

    fn submit_net_login(&mut self) {
        let user = core::str::from_utf8(&self.net_login_user[..self.net_login_user_len]).unwrap_or("");
        let pass = core::str::from_utf8(&self.net_login_pass[..self.net_login_pass_len]).unwrap_or("");
        if user.trim().is_empty() {
            self.net_login_err = "Vui lòng nhập tên tài khoản Windows.";
            self.set_net_login_error_detail(crate::i18n::tr(self.net_login_err));
            self.show_net_login_error_dialog();
            return;
        }
        crate::network::smb_save_credentials(self.net_peer_ip, user.trim(), pass);

        // From this point only the terminal result of this Connect attempt may
        // open the error popup. sync_smb_state consumes/clears this flag.
        self.net_login_attempt_pending = true;
        self.net_login_open = false;
        self.net_login_error_open = false;
        self.net_login_err = "";
        self.net_login_err_detail_len = 0;
        self.status_msg = "Đang xác thực NTLMv2 với máy tính LAN...";
        match self.net_level {
            NetLevel::Shares | NetLevel::Computers => {
                self.net_level = NetLevel::Shares;
                crate::network::smb_request_shares(self.net_peer_ip);
            }
            NetLevel::Folder => {
                let mut sbuf = [0u8; crate::smb::MAX_SHARE_NAME];
                sbuf[..self.net_share_len].copy_from_slice(&self.net_share[..self.net_share_len]);
                let sname = core::str::from_utf8(&sbuf[..self.net_share_len]).unwrap_or("");
                let mut pbuf = [0u8; crate::smb::MAX_PATH_LEN];
                pbuf[..self.net_subpath_len].copy_from_slice(&self.net_subpath[..self.net_subpath_len]);
                let pstr = core::str::from_utf8(&pbuf[..self.net_subpath_len]).unwrap_or("");
                crate::network::smb_request_dir(self.net_peer_ip, sname, pstr);
            }
        }
    }

    fn refresh_current_network_level(&mut self) {
        self.last_net_click = None;
        match self.net_level {
            NetLevel::Computers => {
                crate::network::refresh_discovery();
                self.status_msg = "Đang quét lại mạng LAN (ARP / NetBIOS / WSD)...";
            }
            NetLevel::Shares => {
                self.status_msg = "Đang tải lại danh sách thư mục chia sẻ...";
                crate::network::smb_request_shares(self.net_peer_ip);
            }
            NetLevel::Folder => {
                let mut sbuf = [0u8; crate::smb::MAX_SHARE_NAME];
                sbuf[..self.net_share_len].copy_from_slice(&self.net_share[..self.net_share_len]);
                let sname = core::str::from_utf8(&sbuf[..self.net_share_len]).unwrap_or("");
                let mut pbuf = [0u8; crate::smb::MAX_PATH_LEN];
                pbuf[..self.net_subpath_len].copy_from_slice(&self.net_subpath[..self.net_subpath_len]);
                let pstr = core::str::from_utf8(&pbuf[..self.net_subpath_len]).unwrap_or("");
                self.status_msg = "Đang tải lại nội dung thư mục chia sẻ...";
                crate::network::smb_request_dir(self.net_peer_ip, sname, pstr);
            }
        }
    }

    fn handle_network_event(
        &mut self,
        event: InputEvent,
        fs: &mut Vfs,
        ctx: &mut AppContext,
        need_window_redraw: &mut bool,
    ) {
        // sync_smb_state() handles a pending Connect attempt exactly once.
        // Do not inspect SmbStatus here: while the login form is open for
        // typing, a stale terminal status must not react to keys/mouse moves.
        self.sync_smb_state(fs);

        if self.net_login_open || self.net_login_error_open {
            self.handle_net_login_event(event, need_window_redraw);
            return;
        }

        let (x, y, w, h) = (self.win_x, self.win_y, self.win_w, self.win_h);
        let sidebar = crate::directory_tree::width(w);
        let pane_x = x + 14 + sidebar;
        let sb_x = x + w.saturating_sub(29);
        let rows = Self::network_rows(h);
        let count = self.current_network_item_count();

        match event {
            InputEvent::MouseLeftUp(_, _) => {
                self.net_scroll.on_up();
            }
            InputEvent::MouseMove(mx, my) => {
                let in_pane = (pane_x..x + w - 14).contains(&mx) && (y + 112..y + h - 50).contains(&my);
                let (moved, hover_changed) = self.net_scroll.on_move(
                    mx, my, sb_x, y + 168, h.saturating_sub(220), self.net_page_start, count, rows,
                );
                if let Some(start) = moved {
                    self.net_page_start = start;
                    self.net_pane_hovered = in_pane;
                    *need_window_redraw = true;
                    return;
                }
                if self.net_scroll.dragging {
                    if self.net_pane_hovered != in_pane || hover_changed {
                        self.net_pane_hovered = in_pane;
                        *need_window_redraw = true;
                    }
                    return;
                }
                let hovered = if (pane_x..sb_x.saturating_sub(1)).contains(&mx) && (y + 168..y + h - 50).contains(&my) {
                    let vis = (my - (y + 168)) / 52;
                    let idx = self.net_page_start + vis;
                    (vis < rows && idx < count).then_some(idx)
                } else {
                    None
                };
                if self.net_hovered != hovered || self.net_pane_hovered != in_pane || hover_changed {
                    self.net_hovered = hovered;
                    self.net_pane_hovered = in_pane;
                    *need_window_redraw = true;
                }
            }
            InputEvent::MouseWheel(mx, my, delta)
                if (pane_x..x + w - 14).contains(&mx) && (y + 112..y + h - 50).contains(&my) =>
            {
                self.net_page_start = crate::scrollbar::wheel(self.net_page_start, delta, count, rows);
                self.last_net_click = None;
                *need_window_redraw = true;
            }
            InputEvent::MouseLeftClick(mx, my) => {
                if let Some(start) = self.net_scroll.on_click(
                    mx, my, sb_x, y + 168, h.saturating_sub(220), self.net_page_start, count, rows,
                ) {
                    self.net_page_start = start;
                    self.last_net_click = None;
                    *need_window_redraw = true;
                    return;
                }
                if (y + 39..y + 64).contains(&my) {
                    self.last_net_click = None;
                    if self.net_level == NetLevel::Computers {
                        if (x + 14..x + 134).contains(&mx) {
                            self.refresh_current_network_level();
                        } else if (x + 138..x + 263).contains(&mx) {
                            self.network_view = false;
                            self.view_type = ExplorerView::Files;
                            self.begin_rename_computer(ctx);
                        } else if (x + 267..x + 372).contains(&mx) {
                            self.navigate_network_back();
                        } else if (x + 376..x + 471).contains(&mx) {
                            self.network_view = false;
                            self.tree.set_active_network(false);
                            self.view_type = ExplorerView::Files;
                            self.enter_directory(NodeId::ROOT, fs);
                        } else if (x + 475..x + 575).contains(&mx) {
                            self.is_visible = false;
                        }
                    } else {
                        if (x + 14..x + 119).contains(&mx) {
                            self.refresh_current_network_level();
                        } else if (x + 123..x + 248).contains(&mx) {
                            self.open_net_login_dialog();
                        } else if (x + 252..x + 372).contains(&mx) {
                            self.navigate_network_back();
                        } else if (x + 376..x + 471).contains(&mx) {
                            crate::network::smb_cancel();
                            self.network_view = false;
                            self.net_level = NetLevel::Computers;
                            self.tree.set_active_network(false);
                            self.view_type = ExplorerView::Files;
                            self.enter_directory(NodeId::ROOT, fs);
                        } else if (x + 475..x + 575).contains(&mx) {
                            crate::network::smb_cancel();
                            self.is_visible = false;
                        }
                    }
                    *need_window_redraw = true;
                    return;
                }
                if (pane_x..sb_x.saturating_sub(1)).contains(&mx) && (y + 168..y + h - 50).contains(&my) {
                    let vis = (my - (y + 168)) / 52;
                    let idx = self.net_page_start + vis;
                    if vis < rows && idx < count {
                        let is_double = self.last_net_click == Some(idx);
                        self.selected_peer = idx;
                        if is_double {
                            self.last_net_click = None;
                            self.activate_network_selection();
                        } else {
                            self.last_net_click = Some(idx);
                            if self.net_level == NetLevel::Computers {
                                self.status_msg = "Đã chọn máy tính. Nhấp đúp chuột hoặc nhấn Enter để mở chia sẻ!";
                            }
                        }
                        *need_window_redraw = true;
                        return;
                    }
                }
                self.last_net_click = None;
            }
            InputEvent::MouseRightClick(mx, my) => {
                self.last_net_click = None;
                if (pane_x..sb_x.saturating_sub(1)).contains(&mx) && (y + 112..y + h - 50).contains(&my) {
                    if my >= y + 168 {
                        let vis = (my - (y + 168)) / 52;
                        let idx = self.net_page_start + vis;
                        if vis < rows && idx < count {
                            self.selected_peer = idx;
                            let target = match self.net_level {
                                NetLevel::Computers => NetMenuTarget::Computer(idx),
                                NetLevel::Shares => NetMenuTarget::Share(idx),
                                NetLevel::Folder => NetMenuTarget::Entry(idx),
                            };
                            self.open_net_menu(target, mx, my);
                            *need_window_redraw = true;
                            return;
                        }
                    }
                    if self.net_level == NetLevel::Folder
                        && matches!(crate::network::smb_status(), crate::smb::SmbStatus::ReadyDir)
                    {
                        self.open_net_menu(NetMenuTarget::CurrentFolder, mx, my);
                        *need_window_redraw = true;
                        return;
                    }
                }
            }
            InputEvent::Key(KeyEvent::Enter) => {
                if count > 0 {
                    self.last_net_click = None;
                    self.activate_network_selection();
                    *need_window_redraw = true;
                }
            }
            InputEvent::Key(KeyEvent::Char('s' | 'S')) => {
                self.refresh_current_network_level();
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Char('l' | 'L')) if self.net_level != NetLevel::Computers => {
                self.open_net_login_dialog();
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Char('n' | 'N')) if self.net_level == NetLevel::Computers => {
                self.network_view = false;
                self.view_type = ExplorerView::Files;
                self.begin_rename_computer(ctx);
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Backspace) => {
                self.navigate_network_back();
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Char('r' | 'R')) => {
                crate::network::smb_cancel();
                self.network_view = false;
                self.net_level = NetLevel::Computers;
                self.tree.set_active_network(false);
                self.view_type = ExplorerView::Files;
                self.enter_directory(NodeId::ROOT, fs);
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Esc) => {
                crate::network::smb_cancel();
                self.is_visible = false;
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Home | KeyEvent::CtrlHome) => {
                self.last_net_click = None;
                self.selected_peer = 0;
                self.net_page_start = 0;
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::End | KeyEvent::CtrlEnd) => {
                self.last_net_click = None;
                if count > 0 {
                    self.selected_peer = count - 1;
                    self.net_page_start = count.saturating_sub(rows);
                }
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Up) => {
                self.last_net_click = None;
                self.selected_peer = self.selected_peer.saturating_sub(1);
                if self.selected_peer < self.net_page_start {
                    self.net_page_start = self.selected_peer;
                }
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::Down) => {
                self.last_net_click = None;
                if count > 0 {
                    self.selected_peer = (self.selected_peer + 1).min(count - 1);
                    if self.selected_peer >= self.net_page_start + rows {
                        self.net_page_start = self.selected_peer + 1 - rows;
                    }
                }
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::PageUp) => {
                self.last_net_click = None;
                self.selected_peer = self.selected_peer.saturating_sub(rows);
                self.net_page_start = self.net_page_start.saturating_sub(rows);
                *need_window_redraw = true;
            }
            InputEvent::Key(KeyEvent::PageDown) => {
                self.last_net_click = None;
                if count > 0 {
                    self.selected_peer = (self.selected_peer + rows).min(count - 1);
                    self.net_page_start = (self.net_page_start + rows).min(count.saturating_sub(rows));
                }
                *need_window_redraw = true;
            }
            _ => {}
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
