//! Viewer for the RAM log, including recovered fatal records from disk.
use core::fmt::{self, Write};
use alloc::vec::Vec;
use crate::ahci::DiskSource;
use crate::canvas::GuiCanvas;
use crate::drive_manager::{scan_drives_vec, Drive, DriveFs};
use crate::log::{self, ExportResult, LogLevel, LOG_CAPACITY};
use crate::ntfs::ntfs_export_log;
use crate::ps2::KeyEvent;
use crate::text;
use crate::ui::geom::Rect;
use crate::ui::widgets::{Button, ButtonKind, ButtonState};

/// Yêu cầu xuất nhật ký đã được lưu ở bước 1 (dialog chọn ổ); bước 2 thực thi
/// ở khung hình kế tiếp qua SystemLog::run_pending_export, để ProgressDialog
/// có thời gian vẽ trước khi I/O ổ USB bắt đầu (GUI không bị đóng băng).
struct ExportPending {
    disk: DiskSource,
    part_start: u64,
    part_sectors: u64,
    /// Mã ổ (ví dụ "A1"), kết thúc bằng '\0'.
    drive_code: [u8; 8],
    drive_code_len: usize,
}

impl ExportPending {
    fn drive_code_str(&self) -> &str {
        core::str::from_utf8(&self.drive_code[..self.drive_code_len]).unwrap_or("")
    }
}

/// Trạng thái chọn ổ xuất log (hiện khi nhấn X / nút "Xuất [X]").
/// Danh sách o duoc lay toan bo (khong gioi han so luong) va khong tốn stack
/// GUI 16 KiB nhu mang static [Option<Drive>; 64] cu.
pub(crate) struct DrivePicker {
    pub(crate) drives: Vec<Drive>,
    pub(crate) selected: usize,
    pub(crate) scroll_offset: usize,
    pub(crate) scroll: crate::scrollbar::ScrollState,
}

/// So luong o hien thi cung luc trong dialog (cao dialog duoc giu nguyen dh = 220).
pub(crate) const PICKER_VISIBLE_ROWS: usize = 3;

impl DrivePicker {
    /// Quét danh sách tất cả các phân vùng đã quét (FAT32, NTFS, Btrfs, Ext, HFS…)
    /// để người dùng chọn nơi xuất log. Chỉ phân vùng FAT32 mới ghi được.
    pub(crate) fn new() -> Self {
        // begin_rescan chay start_locked, da bao gom xhci.poll_hotplug() + usb_msd::poll_and_register().
        crate::drive_manager::begin_rescan();
        // Cho quet chay den khi khong con trang thai Scanning
        while matches!(
            crate::drive_manager::scan_state(),
            crate::drive_manager::ScanState::Scanning { .. }
        ) {
            crate::drive_manager::scan_step();
        }
        let drives = scan_drives_vec();
        Self {
            drives,
            selected: 0,
            scroll_offset: 0,
            scroll: crate::scrollbar::ScrollState::new(),
        }
    }

    /// ổ hiện đang được chọn (None nếu danh sách trống).
    pub(crate) fn selected_drive(&self) -> Option<Drive> {
        self.drives.get(self.selected).copied()
    }

    /// Đảm bảo mục đang chọn nằm trong khung hiển thị PICKER_VISIBLE_ROWS dòng;
    /// cuon scroll_offset khi can de luon duoc thay o.
    pub(crate) fn ensure_selected_visible(&mut self) {
        let total = self.drives.len();
        if total == 0 {
            self.scroll_offset = 0;
            return;
        }
        self.selected = self.selected.min(total - 1);
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + PICKER_VISIBLE_ROWS {
            self.scroll_offset = self.selected + 1 - PICKER_VISIBLE_ROWS;
        }
    }

}
/// Geometrie chung cho dialog chon o: kich thước khong thay doi
/// (dw = (w-80).min(520), dh = 220). Tra ve (dx, dy, dw, row_w, co_thanh_cuon).
/// Khi qua 3 o: thu nghien row_w bo con cho thanh cuon doc ben phai.
pub(crate) fn picker_layout(picker: &DrivePicker, x: usize, y: usize, w: usize, h: usize) -> (usize, usize, usize, usize, bool) {
    let dw = w.saturating_sub(80).min(520);
    let dh = 220;
    let dx = x + (w.saturating_sub(dw)) / 2;
    let dy = y + (h.saturating_sub(dh)) / 2;
    let has_scrollbar = picker.drives.len() > PICKER_VISIBLE_ROWS;
    let row_w = if has_scrollbar {
        dw.saturating_sub(54)
    } else {
        dw.saturating_sub(36)
    };
    (dx, dy, dw, row_w, has_scrollbar)
}

struct Label { bytes: [u8; 160], len: usize }
impl Label {
    fn new() -> Self { Self { bytes: [0; 160], len: 0 } }
    fn text(&self) -> &str { core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("") }
}
impl Write for Label {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if self.len + value.len() > self.bytes.len() { return Err(fmt::Error); }
        self.bytes[self.len..self.len + value.len()].copy_from_slice(value.as_bytes());
        self.len += value.len();
        Ok(())
    }
}

/// Thông tin xác nhận ghi đè file nhật ký đã tồn tại.
struct ExportConfirmInfo {
    disk: DiskSource,
    part_start: u64,
    part_sectors: u64,
    /// Mã ổ (ví dụ "A1"), kết thúc bằng '\0'.
    drive_code: [u8; 8],
    drive_code_len: usize,
    /// Tên file, kết thúc bằng '\0'.
    filename: [u8; 32],
    filename_len: usize,
    /// Dung lượng file cũ (MiB).
    size_mib: u64,
}

impl ExportConfirmInfo {
    fn drive_code_str(&self) -> &str {
        core::str::from_utf8(&self.drive_code[..self.drive_code_len]).unwrap_or("")
    }
    fn filename_str(&self) -> &str {
        core::str::from_utf8(&self.filename[..self.filename_len]).unwrap_or("")
    }
}

pub struct SystemLog {
    filter: Option<LogLevel>,
    offset: usize,
    follow: bool,
    seen_revision: u64,
    focused: Option<usize>,   // Chi so nut dang focus bang Tab (None = chua focus)
    scroll: crate::scrollbar::ScrollState,
    export_msg: Option<&'static str>,       // Thong bao ket qua xuat nhat ky (hien tam tren man hinh)
    export_picker: Option<DrivePicker>,     // Dialog chon o xuat (None = chua mo)
    export_confirm: Option<ExportConfirmInfo>, // Dialog xac nhan ghi de file ton tai
    export_pending: Option<ExportPending>,  // Yeu cau xuat o buoc 1, thuc thi o buoc 2 (poll_system_log)
}

const BTN_COUNT: usize = 4; // Chi trong 4 nut loc: Tat ca / Tin / Bao / Loi

impl SystemLog {
    pub fn new() -> Self {
        crate::log_info!("Trình xem Nhật ký hệ thống đã mở");
        Self {
            filter: None,
            offset: 0,
            follow: true,
            seen_revision: u64::MAX,
            focused: None,
            scroll: crate::scrollbar::ScrollState::new(),
            export_msg: None,
            export_picker: None,
            export_confirm: None,
            export_pending: None,
        }
    }

    fn columns(width: usize) -> usize {
        (width.saturating_sub(314 + 29 + 8) / text::FONT_WIDTH).max(1)
    }
    /// So dong van ban cua mot message sau khi bi chuyen dong (giong vong lap ve o duoi).
    fn msg_line_count(text: &str, width: usize) -> usize {
        let cols = Self::columns(width);
        if text.is_empty() { return 1; }
        let mut count = 0usize;
        let mut remaining = text;
        while !remaining.is_empty() {
            let end = text::cell_end(remaining, cols);
            remaining = &remaining[end..];
            count += 1;
        }
        count
    }

    /// Chieu cao mot hang log thuc te (it nhat 26 px: 1 dong x 18 + 8 padding).
    fn msg_row_height(text: &str, width: usize) -> usize {
        Self::msg_line_count(text, width) * 18 + 8
    }

    /// Toi da so hang co the hien (dung chieu cao it nhat 26 px de tinh trang thai cuot).
    /// Khoang trong duoc ve la tu y + 132 den content_bottom = y + h - 92, nen h - 224.
    fn rows(width: usize, height: usize) -> usize {
        (height.saturating_sub(224) / 26).clamp(1, log::LOG_PAGE_SIZE)
    }

    pub fn poll(&self) -> bool {
        #[cfg(feature = "log-self-test")]
        log::test_live_update();
        self.seen_revision != log::revision()
    }

    /// Tra true neu buoc 1 da luu yeu cau xuat (o dialog chon o), can hien
    /// ProgressDialog o khung hien tai truoc khi buoc 2 chay I/O.
    pub fn export_requested(&self) -> bool {
        self.export_pending.is_some()
    }

    /// Thuc thi yeu cau xuat da luu (buoc 2): goi export_log_to_file_ex, luu
    /// ket qua vao export_msg hoac mo dialog xac nhan ghi de neu FileExists.
    /// Tra ket qua de WindowManager dong ProgressDialog / hien toast.
    pub(crate) fn run_pending_export(&mut self) -> Option<Result<(), &'static str>> {
        let pending = self.export_pending.take()?;
        let result = (|| {
            let mut disk = pending.disk;
            crate::log::export_log_to_file_ex(
                &mut disk,
                pending.part_start,
                pending.part_sectors,
                pending.drive_code_str(),
                false, // chua ghi de; xac nang nguoi dung qua dialog export_confirm
            )
        })();
        match result {
            ExportResult::Ok => {
                self.export_msg = Some("Đã xuất nhật ký ra ổ đã chọn.");
                Some(Ok(()))
            }
            ExportResult::Error(e) => {
                self.export_msg = Some(e);
                Some(Err(e))
            }
            ExportResult::FileExists {
                drive_code,
                drive_code_len,
                filename,
                filename_len,
                size_mib,
            } => {
                self.export_confirm = Some(ExportConfirmInfo {
                    disk: pending.disk,
                    part_start: pending.part_start,
                    part_sectors: pending.part_sectors,
                    drive_code,
                    drive_code_len,
                    filename,
                    filename_len,
                    size_mib,
                });
                None
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, width: usize, height: usize) -> bool {
        // Khi dialog xac nhan ghi de dang mo: chi xu ly Enter (xac nhan) / Esc (huy).
        if self.export_confirm.is_some() {
            match key {
                KeyEvent::Esc => {
                    self.export_confirm = None;
                    self.export_msg = Some("Hủy ghi đè file nhật ký.");
                    return false;
                }
                KeyEvent::Enter => {
                    if let Some(confirm) = self.export_confirm.take() {
                        let mut disk = confirm.disk;
                        match crate::log::export_log_to_file_ex(
                            &mut disk,
                            confirm.part_start,
                            confirm.part_sectors,
                            confirm.drive_code_str(),
                            true, // overwrite
                        ) {
                            ExportResult::Ok => {
                                self.export_msg = Some("Đã ghi đè file nhật ký.");
                            }
                            ExportResult::Error(e) => self.export_msg = Some(e),
                            ExportResult::FileExists { .. } => {
                                self.export_msg = Some("Không thể ghi đè file.");
                            }
                        }
                    }
                    return false;
                }
                _ => return false,
            }
        }

        // Khi dialog chon o dang mo: chi xu ly phim chon o, khong lan xuong log viewer.
        if self.export_picker.is_some() {
            match key {
                KeyEvent::Esc => {
                    self.export_picker = None;
                    self.export_msg = Some("Hủy chọn ổ xuất nhật ký.");
                    return false;
                }
                KeyEvent::Up => {
                    if let Some(p) = self.export_picker.as_mut() {
                        p.selected = p.selected.saturating_sub(1);
                        p.ensure_selected_visible();
                    }
                    return false;
                }
                KeyEvent::Down => {
                    if let Some(p) = self.export_picker.as_mut() {
                        let last = p.drives.len().saturating_sub(1);
                        p.selected = (p.selected + 1).min(last);
                        p.ensure_selected_visible();
                    }
                    return false;
                }
                KeyEvent::PageUp => {
                    if let Some(p) = self.export_picker.as_mut() {
                        p.selected = p.selected.saturating_sub(PICKER_VISIBLE_ROWS);
                        p.ensure_selected_visible();
                    }
                    return false;
                }
                KeyEvent::PageDown => {
                    if let Some(p) = self.export_picker.as_mut() {
                        let last = p.drives.len().saturating_sub(1);
                        p.selected = (p.selected + PICKER_VISIBLE_ROWS).min(last);
                        p.ensure_selected_visible();
                    }
                    return false;
                }
                KeyEvent::Home | KeyEvent::CtrlHome => {
                    if let Some(p) = self.export_picker.as_mut() {
                        p.selected = 0;
                        p.ensure_selected_visible();
                    }
                    return false;
                }
                KeyEvent::End | KeyEvent::CtrlEnd => {
                    if let Some(p) = self.export_picker.as_mut() {
                        p.selected = p.drives.len().saturating_sub(1);
                        p.ensure_selected_visible();
                    }
                    return false;
                }
                KeyEvent::Enter => {
                    if let Some(picker) = self.export_picker.take() {
                        self.export_selected_drive(picker);
                    }
                    return false;
                }
                _ => return false,
            }
        }

        let rows = Self::rows(width, height);
        let mut page = const { log::LogPage::empty() };
        log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
        self.offset = page.start;

        // Xoa thong bao xuat cu khi co thao tac moi (trung gian phim xuat duoc luu ben duoi)
        let is_export = matches!(key, KeyEvent::Char('x') | KeyEvent::Char('X'));
        if !is_export {
            self.export_msg = None;
        }

        match key {
            KeyEvent::Esc => return true,
            KeyEvent::Char('a') | KeyEvent::Char('A') => self.set_filter(None),
            KeyEvent::Char('i') | KeyEvent::Char('I') => self.set_filter(Some(LogLevel::Info)),
            KeyEvent::Char('w') | KeyEvent::Char('W') => self.set_filter(Some(LogLevel::Warn)),
            KeyEvent::Char('e') | KeyEvent::Char('E') => self.set_filter(Some(LogLevel::Error)),
            KeyEvent::Char('x') | KeyEvent::Char('X') => {
                // Luon mo dialog chon o de nguoi dung co phan hoi trinh quan sat.
                let picker = DrivePicker::new();
                self.export_picker = Some(picker);
                if self.export_picker.as_ref().unwrap().drives.is_empty() {
                    self.export_msg = Some("Không tìm thấy phân vùng nào để xuất log.");
                }
            }
            KeyEvent::Home | KeyEvent::CtrlHome => { self.follow = false; self.offset = 0; }
            KeyEvent::End | KeyEvent::CtrlEnd => self.follow = true,
            KeyEvent::Up | KeyEvent::PageUp => {
                self.follow = false;
                self.offset = self.offset.saturating_sub(if key == KeyEvent::Up { 1 } else { rows });
            }
            KeyEvent::Down | KeyEvent::PageDown => {
                self.follow = false;
                self.offset = self.offset.saturating_add(if key == KeyEvent::Down { 1 } else { rows })
                    .min(page.matching.saturating_sub(rows));
            }
            KeyEvent::Char('f') | KeyEvent::Char('F') => self.follow = !self.follow,
            KeyEvent::Char('r') | KeyEvent::Char('R') => {} // Force a fresh snapshot at render time.
            KeyEvent::Char('\t') => {
                let i = match self.focused {
                    None => 0,
                    Some(i) => (i + 1) % BTN_COUNT,
                };
                self.focused = Some(i);
                Self::activate_button(self, i, width, height);
            }
            _ => {}
        }
        false
    }

    fn set_filter(&mut self, filter: Option<LogLevel>) {
        self.filter = filter;
        self.offset = 0;
    }

    /// Kich hoat nut dang focus (giong nhan nut bo phim tuong ung).
    fn activate_button(&mut self, index: usize, width: usize, height: usize) {
        match index {
            0 => self.set_filter(None),           // Tất cả [A]
            1 => self.set_filter(Some(LogLevel::Info)),   // Tin [I]
            2 => self.set_filter(Some(LogLevel::Warn)),   // Báo [W]
            3 => self.set_filter(Some(LogLevel::Error)),  // Lỗi [E]
            4 => {}                                // Làm mới [R] — doc lai trang
            5 => {                                 // Trước [PgUp]
                let rows = Self::rows(width, height);
                self.follow = false;
                self.offset = self.offset.saturating_sub(rows);
            }
            6 => {                                 // Sau [PgDn]
                let rows = Self::rows(width, height);
                let mut page = const { log::LogPage::empty() };
                log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
                self.follow = false;
                self.offset = self.offset.saturating_add(rows).min(page.matching.saturating_sub(rows));
            }
            7 => self.follow = !self.follow,       // Theo dõi [F]
            _ => {}
        }
    }

    /// Thuc hien xuat nhat ky cho o duoc chon (duoc goi ca tu phim Enter va tu
    /// click chuot vao dong o trong dialog chon o).
    fn export_selected_drive(&mut self, picker: DrivePicker) {
        if let Some(drive) = picker.selected_drive() {
            let part_start = drive.partition.start;
            let drive_code = drive.code.text();
            match drive.fs {
                DriveFs::Fat32 => {
                    // Buoc 1: luu yeu cau xuat, hien ProgressDialog o khung
                    // ke tiep (poll_background) truoc khi I/O o USB bat dau.
                    let part_sectors = drive.partition.sectors;
                    let mut code_buf = [0u8; 8];
                    let code_bytes = drive_code.as_bytes();
                    let n = code_bytes.len().min(8);
                    code_buf[..n].copy_from_slice(&code_bytes[..n]);
                    self.export_pending = Some(ExportPending {
                        disk: drive.disk,
                        part_start,
                        part_sectors,
                        drive_code: code_buf,
                        drive_code_len: n,
                    });
                }
                DriveFs::Ntfs => {
                    let mut disk = drive.disk;
                    let mut log_buf = [0u8; 4096];
                    let written = crate::log::format_log_entries(&mut log_buf);
                    match ntfs_export_log(
                        &mut disk, part_start, drive_code, &log_buf[..written],
                    ) {
                        Ok(()) => {
                            self.export_msg = Some("Đã xuất nhật ký ra ổ NTFS được chọn.");
                        }
                        Err(e) => self.export_msg = Some(e),
                    }
                }
                _ => {
                    self.export_msg = Some("Chỉ có thể xuất nhật ký ra ổ FAT32 hoặc NTFS.");
                }
            }
        } else {
            self.export_msg = Some("Không có ổ để chọn.");
        }
    }

    pub fn handle_up(&mut self) {
        if let Some(picker) = self.export_picker.as_mut() {
            picker.scroll.on_up();
            return;
        }
        self.scroll.on_up();
    }

    pub fn clear_hover(&mut self) -> bool {
        if let Some(picker) = self.export_picker.as_mut() {
            return picker.scroll.clear_hover();
        }
        self.scroll.clear_hover()
    }

    pub fn poll_hover(&mut self, w: usize, h: usize) -> bool {
        if let Some(picker) = self.export_picker.as_mut() {
            if let Some(next) = picker.scroll.poll_hover(picker.scroll_offset, picker.drives.len(), PICKER_VISIBLE_ROWS) {
                picker.scroll_offset = next;
                return true;
            }
            return false;
        }
        let rows = Self::rows(w, h);
        let mut page = const { log::LogPage::empty() };
        log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
        if let Some(next) = self.scroll.poll_hover(page.start, page.matching, rows) {
            self.follow = false;
            self.offset = next;
            true
        } else {
            false
        }
    }

    pub fn handle_move(&mut self, mx: usize, my: usize, x: usize, y: usize, w: usize, h: usize) -> bool {
        // Khi dialog xac nhan ghi de dang mo: khong lan su kien chuot xuong log viewer.
        if self.export_confirm.is_some() { return false; }
        // Khi dialog chon o dang mo: xu ly cuon thanh cuon, khong lan xuong log viewer.
        if self.export_picker.is_some() {
            let (dx, dy, dw, _row_w, has_scrollbar) = {
                let picker = self.export_picker.as_ref().unwrap();
                picker_layout(picker, x, y, w, h)
            };
            if has_scrollbar {
                let sb_x = dx + dw.saturating_sub(29);
                let sb_h = 220usize.saturating_sub(120);
                let (moved, hover_changed) = {
                    let picker = self.export_picker.as_mut().unwrap();
                    picker.scroll.on_move(
                        mx, my, sb_x, dy + 80, sb_h,
                        picker.scroll_offset, picker.drives.len(), PICKER_VISIBLE_ROWS,
                    )
                };
                if let Some(next) = moved {
                    self.export_picker.as_mut().unwrap().scroll_offset = next;
                    return true;
                }
                return hover_changed;
            }
            return false;
        }
        let rows = Self::rows(w, h);
        let mut page = const { log::LogPage::empty() };
        log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
        let sb_x = x + w.saturating_sub(29);
        let (moved, hover_changed) = self.scroll.on_move(
            mx, my, sb_x, y + 104, h.saturating_sub(196), page.start, page.matching, rows,
        );
        if let Some(next) = moved {
            self.follow = false;
            self.offset = next;
            return true;
        }
        hover_changed
    }

    pub fn handle_click(&mut self, mx: usize, my: usize, x: usize, y: usize, w: usize, h: usize) -> bool {
        // Khi dialog xac nhan ghi de dang mo: chi xu ly nut X, khong lan xuong log viewer.
        if self.export_confirm.is_some() {
            let dw = w.saturating_sub(80).min(520);
            let dh = 180;
            let dx = x + (w.saturating_sub(dw)) / 2;
            let dy = y + (h.saturating_sub(dh)) / 2;
            // Nut X o goc tren phai cua dialog xac nhan (giong render_confirm).
            if (dx + dw - 28..dx + dw - 6).contains(&mx) && (dy + 5..dy + 27).contains(&my) {
                self.export_confirm = None;
                self.export_msg = Some("Hủy ghi đè file nhật ký.");
            }
            return false;
        }
        // Khi dialog chon o dang mo: xu ly nut X, thanh cuon + chon o, khong lan xuong log viewer.
        if self.export_picker.is_some() {
            let (dx, dy, dw, row_w, has_scrollbar) = {
                let picker = self.export_picker.as_ref().unwrap();
                picker_layout(picker, x, y, w, h)
            };
            // Nut X o goc tren phai cua dialog chon o (giong render_picker).
            if (dx + dw - 28..dx + dw - 6).contains(&mx) && (dy + 5..dy + 27).contains(&my) {
                self.export_picker = None;
                self.export_msg = Some("Hủy chọn ổ xuất nhật ký.");
                return false;
            }
            // Click vao thanh cuon doc (neu co).
            let dh: usize = 220;
            if has_scrollbar {
                let sb_x = dx + dw.saturating_sub(29);
                let sb_h = dh.saturating_sub(120);
                let (scroll_offset, drive_count) = {
                    let picker = self.export_picker.as_ref().unwrap();
                    (picker.scroll_offset, picker.drives.len())
                };
                if let Some(next) = self.export_picker.as_mut().unwrap().scroll.on_click(
                    mx, my, sb_x, dy + 80, sb_h, scroll_offset, drive_count, PICKER_VISIBLE_ROWS,
                ) {
                    self.export_picker.as_mut().unwrap().scroll_offset = next;
                    return false; // thanh cuon da xu ly click -> khong chon duoc dong o
                }
                // click khong o tren thanh cuon -> tiep tuc kiem tra chon dong o duoi day
            }
            // Click vao mot dong o: chi hien PICKER_VISIBLE_ROWS dong tu scroll_offset,
            // chi so o bam chua = picker.scroll_offset + slot (giong phim Enter).
            let mut clicked_idx: Option<usize> = None;
            let mut ly = dy + 80;
            {
                let picker = self.export_picker.as_ref().unwrap();
                // `enumerate()` sau `skip(scroll_offset)` đã đếm từ scroll_offset,
                // nên `slot` chính là chỉ số tuyệt đối của o — KHÔNG được cộng thêm
                // `picker.scroll_offset` (tránh gấp đôi offset).
                for (idx, _d) in picker.drives.iter().enumerate().skip(picker.scroll_offset).take(PICKER_VISIBLE_ROWS) {
                    if (dx + 18..dx + 18 + row_w).contains(&mx) && (ly..ly + 30).contains(&my) {
                        clicked_idx = Some(idx);
                        break;
                    }
                    ly += 34;
                    if ly > dy + dh - 40 { break; }
                }
            }
            if let Some(idx) = clicked_idx {
                if let Some(mut picker) = self.export_picker.take() {
                    picker.selected = idx;
                    self.export_selected_drive(picker);
                }
            }
            return false;
        }
        if mx < x || my < y || mx >= x + w || my >= y + h { return false; }
        let rows = Self::rows(w, h);
        let mut page = const { log::LogPage::empty() };
        log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
        let sb_x = x + w.saturating_sub(29);
        if let Some(next) = self.scroll.on_click(
            mx, my, sb_x, y + 104, h.saturating_sub(196), page.start, page.matching, rows,
        ) {
            self.follow = false;
            self.offset = next;
            return false;
        }
        let (rx, ry) = (mx - x, my - y);
        let key = if rx >= w.saturating_sub(28) && ry >= 5 && ry <= 27 {
            Some(KeyEvent::Esc)
        } else if ry >= 42 && ry <= 68 {
            match rx {
                14..=96 => Some(KeyEvent::Char('a')),
                104..=186 => Some(KeyEvent::Char('i')),
                194..=276 => Some(KeyEvent::Char('w')),
                284..=376 => Some(KeyEvent::Char('e')),
                _ if rx >= w.saturating_sub(116) && rx <= w.saturating_sub(16) => Some(KeyEvent::Char('r')),
                _ => None,
            }
        } else if ry >= h.saturating_sub(74) && ry <= h.saturating_sub(48) {
            match rx {
                14..=134 => Some(KeyEvent::PageUp),
                144..=264 => Some(KeyEvent::PageDown),
                _ if rx >= w.saturating_sub(340) && rx <= w.saturating_sub(190) => Some(KeyEvent::Char('x')),
                _ if rx >= w.saturating_sub(174) && rx <= w.saturating_sub(16) => Some(KeyEvent::Char('f')),
                _ => None,
            }
        } else { None };
        key.map_or(false, |key| self.handle_key(key, w, h))
    }

    pub fn render(&mut self, canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, h: usize) {
        // Khi dialog xac nhan ghi de dang mo: ve dialog xac nhan.
        if let Some(confirm) = &self.export_confirm {
            self.render_confirm(canvas, confirm, x, y, w, h);
            return;
        }
        // Khi dialog chon o dang mo: ve dialog chon o thay thanh log viewer.
        if let Some(picker) = &self.export_picker {
            Self::render_picker(canvas, picker, x, y, w, h);
            return;
        }

        let rows = Self::rows(w, h);
        let mut page = const { log::LogPage::empty() };
        log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
        self.offset = page.start;
        self.seen_revision = page.revision;
        let ink = crate::theme::NEUTRAL_800;
        let white = crate::theme::WHITE;
        canvas.fill_rect(x, y, w, h, crate::theme::NEUTRAL_100);
        canvas.draw_border(x, y, w, h, crate::theme::NEUTRAL_600);
        canvas.fill_rect(x, y, w, 34, crate::theme::NEUTRAL_700);
        canvas.draw_text(x + 14, y + 9, crate::i18n::tr("Nhật ký hệ thống - Easy OS"), white, crate::theme::NEUTRAL_700);
        canvas.fill_rect(x + w - 28, y + 5, 22, 22, crate::theme::CRITICAL);
        canvas.draw_text(x + w - 22, y + 8, "X", white, crate::theme::CRITICAL);
        let btn_h = 26;
        for (i, (offset, width, label, filter)) in [
            (14, 82, crate::i18n::tr("Tất cả [A]"), None), (104, 82, "Tin [I]", Some(LogLevel::Info)),
            (194, 82, crate::i18n::tr("Báo [W]"), Some(LogLevel::Warn)), (284, 92, crate::i18n::tr("Lỗi [E]"), Some(LogLevel::Error)),
        ].into_iter().enumerate() {
            let active = self.filter == filter || self.focused == Some(i);
            Button::new(i as u32, label, if active { ButtonKind::Primary } else { ButtonKind::Secondary })
                .with_state(if active { ButtonState::Hover } else { ButtonState::Normal })
                .render(canvas, Rect::new(x + offset, y + 42, width, btn_h));
        }
        Button::new(4, crate::i18n::tr("Làm mới[R]"), ButtonKind::Secondary)
            .with_state(if self.focused == Some(4) { ButtonState::Hover } else { ButtonState::Normal })
            .render(canvas, Rect::new(x + w - 116, y + 42, 100, btn_h));
        let mut drawn_count = 0usize;
        canvas.fill_rect(x + 14, y + 102, w - 28, h - 192, white);
        canvas.draw_border(x + 14, y + 102, w - 28, h - 192, crate::theme::NEUTRAL_300);
        for (offset, heading) in [(22, crate::i18n::tr("Ngày / Giờ")), (206, "STT"), (262, crate::i18n::tr("Mức")), (314, crate::i18n::tr("Nội dung"))] {
            canvas.draw_text(x + offset, y + 108, crate::i18n::tr(heading), crate::theme::NEUTRAL_500, white);
        }
        if page.count == 0 {
            canvas.draw_text(x + 28, y + 150, crate::i18n::tr("Không có sự kiện phù hợp."), crate::theme::NEUTRAL_500, white);
        }
        let content_bottom = y + h - 92;
        let mut row_y = y + 132;
        for (index, entry) in page.entries[..page.count].iter().enumerate() {
            let mut message = Label::new();
            // Dich o render time: tr(template) + thay the tham so tu args_buf.
            let _ = entry.render_into(&mut message);
            let msg_text = message.text();
            let rh = Self::msg_row_height(msg_text, w);
            if row_y + 18 > content_bottom { break; }
            let background = if index % 2 == 0 { crate::theme::NEUTRAL_50 } else { white };
            let fill_rh = rh.min(content_bottom.saturating_sub(row_y - 4));
            canvas.fill_rect(x + 18, row_y - 4, w.saturating_sub(48), fill_rh, background);
            let mut ts = Label::new();
            let t = entry.timestamp;
            let _ = write!(
                ts,
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                t.year, t.month, t.day, t.hour, t.minute, t.second
            );
            canvas.draw_text(x + 22, row_y, ts.text(), crate::theme::NEUTRAL_700, background);
            let mut sequence = Label::new();
            let _ = write!(sequence, "#{}", entry.seq);
            canvas.draw_text(x + 206, row_y, sequence.text(), ink, background);
            let color = match entry.level {
                LogLevel::Info => crate::theme::SKY_700, LogLevel::Warn => crate::theme::CAUTION_TEXT,
                LogLevel::Error => crate::theme::CRITICAL_DARK,
            };
            let level = match entry.level {
            LogLevel::Info => crate::i18n::tr("Tin"), LogLevel::Warn => crate::i18n::tr("Báo"), LogLevel::Error => crate::i18n::tr("Lỗi"),
            };
            canvas.draw_text(x + 262, row_y, level, color, background);
            let mut remaining = msg_text;
            let mut line = 0;
            let max_lines = if row_y + rh > content_bottom {
                (content_bottom.saturating_sub(row_y)) / 18
            } else {
                Self::msg_line_count(&msg_text, w)
            };
            while line < max_lines && !remaining.is_empty() {
                let end = text::cell_end(remaining, Self::columns(w));
                canvas.draw_text(x + 314, row_y + line * 18, &remaining[..end], ink, background);
                remaining = &remaining[end..];
                line += 1;
            }
            row_y += rh;
            drawn_count += 1;
        }
        // Lap kin khoang con lai duoi hang cuoi cung neu co.
        if row_y < content_bottom {
            canvas.fill_rect(x + 18, row_y, w.saturating_sub(48), content_bottom.saturating_sub(row_y), white);
        }
        // Ve chuoi tom tato sau khi biet drawn_count thuc te.
        let mut summary = Label::new();
        let first = if drawn_count == 0 { 0 } else { page.start + 1 };
        let last = if drawn_count == 0 { 0 } else { page.start + drawn_count };
        let _ = crate::tr_write!(summary, "Tin {}  Báo {}  Lỗi {}   Xem {}-{} / {}   Lưu {}/{}",
            page.levels[0], page.levels[1], page.levels[2], first, last,
            page.matching, page.total, LOG_CAPACITY);
        canvas.draw_text(x + 14, y + 78, summary.text(), ink, crate::theme::NEUTRAL_100);
        crate::scrollbar::draw_with_state(
            canvas,
            x + w.saturating_sub(29),
            y + 104,
            h.saturating_sub(196),
            self.offset,
            page.matching,
            rows,
            self.scroll.hover,
        );
        let btn_y = y + h - 74;
        let btn_h = 26;
        let btn_state = |focused: Option<usize>, idx: usize| {
            if focused == Some(idx) { ButtonState::Hover } else { ButtonState::Normal }
        };
        Button::new(1, crate::i18n::tr("Trước [PgUp]"), ButtonKind::Secondary)
            .with_state(btn_state(self.focused, 5))
            .render(canvas, Rect::new(x + 14, btn_y, 120, btn_h));
        Button::new(2, "Sau [PgDn]", ButtonKind::Secondary)
            .with_state(btn_state(self.focused, 6))
            .render(canvas, Rect::new(x + 144, btn_y, 120, btn_h));
        if w >= 700 {
            Button::new(8, crate::i18n::tr("Xuất [X]"), ButtonKind::Secondary)
                .with_state(btn_state(self.focused, 8))
                .render(canvas, Rect::new(x + w - 340, btn_y, 150, btn_h));
        }
        let follow_label = if self.follow {
            crate::i18n::tr("Theo dõi [F]: Bật")
        } else {
            crate::i18n::tr("Theo dõi [F]: Tắt")
        };
        Button::new(3, follow_label, if self.follow { ButtonKind::Primary } else { ButtonKind::Secondary })
            .with_state(btn_state(self.focused, 7))
            .render(canvas, Rect::new(x + w - 174, btn_y, 158, btn_h));
        let status_text: &str = if let Some(msg) = self.export_msg {
            crate::i18n::tr(msg)
        } else if crate::crash_log::available() {
            crate::i18n::tr("256 sự kiện RAM; có bộ lưu lỗi trên đĩa. Home/End: đầu/cuối. Esc: đóng.")
        } else {
            crate::i18n::tr("256 sự kiện RAM; chưa có ổ FAT32 Easy OS để lưu lỗi. Esc: đóng.")
        };
        canvas.draw_text(x + 14, y + h - 34, status_text,
            crate::theme::NEUTRAL_500, crate::theme::NEUTRAL_100);
    }

/// Ve dialog chon o xuat nhat ky (overlay tren cua so Nhat ky he thong).
/// Kich thước dialog giu nguyen (dw, dh = 220); chi ve toi da 3 dong o,
/// ke thanh cuon doc ben phai khi qua 3 o.
fn render_picker(canvas: &mut GuiCanvas, picker: &DrivePicker, x: usize, y: usize, w: usize, h: usize) {
        let ink = crate::theme::NEUTRAL_800;
        let white = crate::theme::WHITE;
        canvas.fill_rect(x, y, w, h, crate::theme::NEUTRAL_100);
        let (dx, dy, dw, row_w, has_scrollbar) = picker_layout(picker, x, y, w, h);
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
        // `enumerate()` sau `skip(scroll_offset)` đã đếm từ scroll_offset,
        // nên `slot` chính là chỉ số tuyệt đối của o — KHÔNG được cộng thêm
        // `picker.scroll_offset` (tránh gấp đôi offset).
        for (idx, drive) in picker.drives.iter().enumerate().skip(picker.scroll_offset).take(PICKER_VISIBLE_ROWS) {
            let selected = idx == picker.selected;
            let row_bg = if selected { crate::theme::ACCENT } else { white };
            let fg = if selected { white } else { ink };
            canvas.fill_rect(dx + 18, ly, row_w, 30, row_bg);
            let mut line = Label::new();
            let _ = crate::tr_write!(line, "<{}>  {}  |  {} MiB  |  LBA {}",
                drive.code.text(), drive.fs.name(),
                drive.partition.sectors / 2048,
                drive.partition.start);
            canvas.draw_text(dx + 24, ly + 6, line.text(), fg, row_bg);
            ly += 34;
            if ly > dy + dh - 40 { break; }
        }
        // Thanh cuon doc ben phai khi so o qua 3 (khoang trong da duoc bo trong row_w).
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

    /// Ve dialog xac nhan ghi de file nhat ky da ton tai (overlay tren cua so Nhat ky he thong).
    fn render_confirm(&self, canvas: &mut GuiCanvas, confirm: &ExportConfirmInfo, x: usize, y: usize, w: usize, h: usize) {
        let ink = crate::theme::NEUTRAL_800;
        let white = crate::theme::WHITE;
        canvas.fill_rect(x, y, w, h, crate::theme::NEUTRAL_100);
        let dw = w.saturating_sub(80).min(520);
        let dh = 180;
        let dx = x + (w.saturating_sub(dw)) / 2;
        let dy = y + (h.saturating_sub(dh)) / 2;
        canvas.fill_rect(dx, dy, dw, dh, crate::theme::NEUTRAL_200);
        canvas.draw_border(dx, dy, dw, dh, crate::theme::NEUTRAL_600);
        canvas.fill_rect(dx, dy, dw, 34, crate::theme::NEUTRAL_700);
        canvas.draw_text(dx + 14, dy + 9, crate::i18n::tr("Xác nhận ghi đè"), white, crate::theme::NEUTRAL_700);
        canvas.fill_rect(dx + dw - 28, dy + 5, 22, 22, crate::theme::CRITICAL);
        canvas.draw_text(dx + dw - 22, dy + 8, "X", white, crate::theme::CRITICAL);
        let mut line = Label::new();
        let _ = crate::tr_write!(line, "Ổ đĩa: {}  |  Tên file: {}  |  Dung lượng cũ: {} MiB",
            confirm.drive_code_str(), confirm.filename_str(), confirm.size_mib);
        canvas.draw_text(dx + 14, dy + 60, line.text(), ink, crate::theme::NEUTRAL_200);
        let mut line2 = Label::new();
        let _ = write!(line2, "{}", crate::i18n::tr("File đã tồn tại. Bạn có muốn ghi đè không?"));
        canvas.draw_text(dx + 14, dy + 90, line2.text(), ink, crate::theme::NEUTRAL_200);
        canvas.draw_text(dx + 14, dy + 120,
            crate::i18n::tr("Enter: Xác nhận ghi đè  Esc: Hủy"),
            crate::theme::NEUTRAL_500, crate::theme::NEUTRAL_200);
    }
}
