use core::fmt::Write;

use crate::canvas::GuiCanvas;
use crate::i18n;
use crate::log::LogLevel;
use crate::network;
use crate::ps2::{InputEvent, KeyEvent};
use crate::serial_println;
use crate::smb;
use crate::text;
use crate::ui::app::AppContext;
use crate::ui::dialogs::InputDialogResult;
use crate::vfs::{NAME_CAPACITY as MAX_NAME_LEN, NodeId, Vfs};

use super::{draw_button, EasyExplorer, EasyNotepad, ExplorerView, format_drive_capacity, format_file_size, format_ts, PropertiesLine};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum NetLevel {
    Computers,
    Shares,
    Folder,
}

#[derive(Clone, Copy)]
pub(super) enum NetMenuTarget {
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

impl EasyExplorer {

    pub(crate) fn open_my_network_pub(&mut self) {
        self.network_view = true;
        self.net_level = NetLevel::Computers;
        self.last_net_click = None;
        self.view_type = ExplorerView::Disks;
        self.tree.set_active_network(true);
        crate::network::refresh_discovery();
        self.status_msg = "Nhấp đúp / Enter: Mở máy tính xem thư mục chia sẻ  |  S: Quét lại  |  N: Đổi tên";
    }

    pub(super) fn current_network_item_count(&self) -> usize {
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

    pub(super) fn open_peer_by_index(&mut self, peer_idx: usize) {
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

    pub(super) fn network_rows(win_h: usize) -> usize {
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

    pub(super) fn render_net_login_dialog(&self, canvas: &mut GuiCanvas) {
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

    pub(super) fn render_network_window(&mut self, canvas: &mut GuiCanvas) {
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

    pub(super) fn handle_network_event(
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

    pub(super) fn open_net_menu(&mut self, target: NetMenuTarget, mx: usize, my: usize) {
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

    pub(super) fn exec_net_menu_choice(&mut self, choice: usize, target: NetMenuTarget) {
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

    pub(super) fn render_net_properties_dialog(&self, canvas: &mut GuiCanvas) {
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
}

