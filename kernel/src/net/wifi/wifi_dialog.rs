//! Giao diện quản lý **Mạng Wi-Fi** (quét SSID 2.4/5 GHz, vẽ cột sóng, chọn mạng & nhập mật khẩu WPA2-PSK)
//! thuần `#![no_std]`, không dùng `alloc`, tối ưu < 256 byte trạng thái cho stack 16 KiB của GUI.
//! Chạy bên trong vùng client của cửa sổ chuẩn (Kind::Network): vẽ và hit-test đều dùng gốc
//! `(client_x, client_y)`, WindowManager::decorate() lo thanh tiêu đề, nút X, bo góc, bóng đổ.

use crate::{
    canvas::GuiCanvas,
    net::wifi::{
        iwlwifi::IwlBringupStage, ScannedNetwork, WifiSecurity, WifiState, MAX_SCANNED_NETWORKS,
    },
    network,
    ps2::{InputEvent, KeyEvent},
};
use core::fmt::{self, Write};

const WIDTH: usize = 600;
const VISIBLE_ROWS: usize = 7;
const LIST_Y_OFF: usize = 96;
const ROW_H: usize = 34;

const WIFI_BUTTONS: [&str; 4] = ["Quét sóng", "Kết nối", "Ngắt Wi-Fi", "Quay lại"];

pub enum WifiUiAction {
    None,
    BackToOverview,
    CloseAll,
    EnsureFirmwareAndScan,
}

struct Line {
    bytes: [u8; 160],
    len: usize,
}

impl Line {
    fn new() -> Self {
        Self {
            bytes: [0; 160],
            len: 0,
        }
    }

    fn clear(&mut self) {
        self.len = 0;
    }

    fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}

impl Write for Line {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        let take = s.len().min(self.bytes.len().saturating_sub(self.len));
        self.bytes[self.len..self.len + take].copy_from_slice(&s.as_bytes()[..take]);
        self.len += take;
        Ok(())
    }
}

pub struct WifiManagerView {
    selected_row: usize,
    scroll_top: usize,
    selected_btn: usize,
    focus_on_buttons: bool,
    notice: &'static str,
    // Trạng thái hộp nhập mật khẩu WPA2
    entering_password: bool,
    pw_target: ScannedNetwork,
    pw_bytes: [u8; 64],
    pw_len: usize,
    show_password: bool,
}

impl WifiManagerView {
    pub const fn new() -> Self {
        Self {
            selected_row: 0,
            scroll_top: 0,
            selected_btn: 0,
            focus_on_buttons: false,
            notice: "",
            entering_password: false,
            pw_target: ScannedNetwork::EMPTY,
            pw_bytes: [0; 64],
            pw_len: 0,
            show_password: false,
        }
    }

    pub fn set_notice(&mut self, msg: &'static str) {
        self.notice = msg;
    }

    fn password_str(&self) -> &str {
        core::str::from_utf8(&self.pw_bytes[..self.pw_len]).unwrap_or("")
    }

    fn clamp_selection(&mut self, count: usize) {
        if count == 0 {
            self.selected_row = 0;
            self.scroll_top = 0;
            return;
        }
        if self.selected_row >= count {
            self.selected_row = count - 1;
        }
        if self.selected_row < self.scroll_top {
            self.scroll_top = self.selected_row;
        } else if self.selected_row >= self.scroll_top + VISIBLE_ROWS {
            self.scroll_top = self.selected_row + 1 - VISIBLE_ROWS;
        }
    }

    fn initiate_connect_selected(&mut self) {
        let mut nets = [ScannedNetwork::EMPTY; MAX_SCANNED_NETWORKS];
        let count = network::wifi_scanned_networks(&mut nets);
        if count == 0 {
            self.notice = "Chưa có mạng Wi-Fi nào trong danh sách. Hãy bấm Quét sóng.";
            return;
        }
        self.clamp_selection(count);
        let target = nets[self.selected_row];
        if target.security.requires_password() {
            self.pw_target = target;
            self.pw_len = 0;
            self.entering_password = true;
            self.notice = "";
        } else {
            match network::wifi_connect(target, "") {
                Ok(()) => self.notice = "Đang kết nối vào mạng Wi-Fi mở...",
                Err(err) => self.notice = err,
            }
        }
    }

    fn submit_password_connect(&mut self) {
        if self.pw_len < 8 {
            self.notice = "Mật khẩu Wi-Fi WPA2 phải từ 8 đến 63 ký tự.";
            return;
        }
        let mut pw_copy = [0u8; 64];
        let plen = self.pw_len;
        pw_copy[..plen].copy_from_slice(&self.pw_bytes[..plen]);
        let pw_text = core::str::from_utf8(&pw_copy[..plen]).unwrap_or("");
        match network::wifi_connect(self.pw_target, pw_text) {
            Ok(()) => {
                self.entering_password = false;
                self.pw_bytes.fill(0);
                self.pw_len = 0;
                self.notice = "Đang xác thực 802.11 & bắt tay mật khẩu WPA2...";
            }
            Err(err) => {
                self.notice = err;
            }
        }
    }

    fn activate_button(&mut self, btn: usize) -> WifiUiAction {
        self.selected_btn = btn;
        match btn {
            0 => {
                self.notice = "";
                self.notice = "Đang yêu cầu quét mạng Wi-Fi...";
                return WifiUiAction::EnsureFirmwareAndScan;
            }
            1 => self.initiate_connect_selected(),
            2 => {
                self.notice = "";
                network::wifi_disconnect();
                self.notice = "Đã ngắt kết nối Wi-Fi.";
            }
            _ => return WifiUiAction::BackToOverview,
        }
        WifiUiAction::None
    }

    pub fn handle(
        &mut self,
        event: InputEvent,
        client_x: usize,
        client_y: usize,
        _client_w: usize,
        _client_h: usize,
        _rescue: bool,
    ) -> WifiUiAction {
        let x = client_x;
        let y = client_y;

        // --- Xử lý khi hộp nhập mật khẩu WPA2 đang mở ---
        if self.entering_password {
            match event {
                InputEvent::Key(KeyEvent::Esc) => {
                    self.entering_password = false;
                    self.pw_bytes.fill(0);
                    self.pw_len = 0;
                }
                InputEvent::Key(KeyEvent::AltF4) => return WifiUiAction::CloseAll,
                InputEvent::Key(KeyEvent::Enter) => self.submit_password_connect(),
                InputEvent::Key(KeyEvent::Backspace) => {
                    if self.pw_len > 0 {
                        self.pw_len -= 1;
                        self.pw_bytes[self.pw_len] = 0;
                    }
                }
                InputEvent::Key(KeyEvent::Char('\t')) => {
                    self.show_password = !self.show_password;
                }
                InputEvent::Key(KeyEvent::Char(ch)) => {
                    if (' '..='~').contains(&ch) && self.pw_len < 63 {
                        self.pw_bytes[self.pw_len] = ch as u8;
                        self.pw_len += 1;
                    }
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    let px = 64;
                    let py = 136;
                    // Chuyển chuột tuyệt đối sang vùng client.
                    let lx = mx.saturating_sub(x);
                    let ly = my.saturating_sub(y);
                    // Nút Hiện/Ẩn mật khẩu
                    if (px + 360..px + 452).contains(&lx) && (py + 66..py + 98).contains(&ly) {
                        self.show_password = !self.show_password;
                    }
                    // Nút Kết nối
                    else if (px + 116..px + 236).contains(&lx)
                        && (py + 134..py + 166).contains(&ly)
                    {
                        self.submit_password_connect();
                    }
                    // Nút Hủy
                    else if (px + 252..px + 364).contains(&lx)
                        && (py + 134..py + 166).contains(&ly)
                    {
                        self.entering_password = false;
                        self.pw_bytes.fill(0);
                        self.pw_len = 0;
                    }
                }
                _ => {}
            }
            return WifiUiAction::None;
        }

        // --- Xử lý trên màn hình danh sách mạng Wi-Fi ---
        let snap = network::wifi_status_snapshot();
        let count = snap.scanned_count;
        self.clamp_selection(count);

        match event {
            InputEvent::Key(KeyEvent::Esc) => return WifiUiAction::BackToOverview,
            InputEvent::Key(KeyEvent::AltF4) => return WifiUiAction::CloseAll,
            InputEvent::Key(KeyEvent::Char('\t')) => {
                self.focus_on_buttons = !self.focus_on_buttons;
            }
            InputEvent::Key(KeyEvent::Up) => {
                if self.focus_on_buttons {
                    self.focus_on_buttons = false;
                } else if self.selected_row > 0 {
                    self.selected_row -= 1;
                    self.clamp_selection(count);
                }
            }
            InputEvent::Key(KeyEvent::Down) => {
                if !self.focus_on_buttons && self.selected_row + 1 < count {
                    self.selected_row += 1;
                    self.clamp_selection(count);
                } else {
                    self.focus_on_buttons = true;
                }
            }
            InputEvent::Key(KeyEvent::Left) => {
                self.focus_on_buttons = true;
                self.selected_btn = (self.selected_btn + WIFI_BUTTONS.len() - 1) % WIFI_BUTTONS.len();
            }
            InputEvent::Key(KeyEvent::Right) => {
                self.focus_on_buttons = true;
                self.selected_btn = (self.selected_btn + 1) % WIFI_BUTTONS.len();
            }
            InputEvent::Key(KeyEvent::Enter | KeyEvent::Char(' ')) => {
                if self.focus_on_buttons || count == 0 {
                    return self.activate_button(self.selected_btn);
                } else {
                    self.initiate_connect_selected();
                }
            }
            InputEvent::MouseWheel(_, _, delta) => {
                if delta < 0 && self.selected_row + 1 < count {
                    self.selected_row += 1;
                    self.clamp_selection(count);
                } else if delta > 0 && self.selected_row > 0 {
                    self.selected_row -= 1;
                    self.clamp_selection(count);
                }
            }
            InputEvent::MouseLeftClick(mx, my) => {
                // Chuyển chuột tuyệt đối sang vùng client (không còn hit-test nút X riêng).
                let lx = mx.saturating_sub(x);
                let ly = my.saturating_sub(y);
                // Click chọn một dòng mạng Wi-Fi
                let list_top = LIST_Y_OFF;
                if (18..WIDTH - 18).contains(&lx)
                    && (list_top..list_top + VISIBLE_ROWS * ROW_H).contains(&ly)
                {
                    let vis_idx = (ly - list_top) / ROW_H;
                    let target_idx = self.scroll_top + vis_idx;
                    if target_idx < count {
                        self.focus_on_buttons = false;
                        if self.selected_row == target_idx {
                            self.initiate_connect_selected();
                        } else {
                            self.selected_row = target_idx;
                        }
                    }
                    return WifiUiAction::None;
                }
                // Click các nút dưới đáy
                for i in 0..WIFI_BUTTONS.len() {
                    let bx = 18 + i * 142;
                    if (bx..bx + 132).contains(&lx) && (424..456).contains(&ly) {
                        self.focus_on_buttons = true;
                        return self.activate_button(i);
                    }
                }
            }
            _ => {}
        }

        WifiUiAction::None
    }

    pub fn render(
        &self,
        canvas: &mut GuiCanvas,
        client_x: usize,
        client_y: usize,
        _client_w: usize,
        _client_h: usize,
        _rescue: bool,
    ) {
        let x = client_x;
        let y = client_y;
        let bg = crate::theme::FLYOUT_BG;
        let deep = crate::theme::FLYOUT_DEEP;
        let fg = crate::theme::NEUTRAL_100;
        let muted = crate::theme::NEUTRAL_400;

        // Tô nền vùng client (không vẽ khung tiêu đề, nút X, bo góc —
        // WindowManager::decorate() lo phần đó).
        canvas.fill_rect(client_x, client_y, _client_w, _client_h, bg);

        let snap = network::wifi_status_snapshot();
        let mut line = Line::new();

        // Dòng 1: Tên phần cứng Wi-Fi
        if snap.present {
            let _ = write!(line, "{}", snap.model);
        } else {
            let _ = write!(
                line,
                "{}",
                crate::i18n::tr("Không tìm thấy card Wi-Fi PCIe trên máy.")
            );
        }
        canvas.draw_text(x + 18, y + 40, line.text(), fg, bg);

        // Dòng 2: Trạng thái kết nối thời gian thực
        line.clear();
        let mut state_color = crate::theme::AMBER_400;
        match (snap.stage, snap.state) {
            (Some(IwlBringupStage::RfKillBlocked), _) => {
                let _ = write!(
                    line,
                    "{}",
                    crate::i18n::tr("Công tắc phần cứng RF-Kill (Chế độ máy bay) đang khóa Wi-Fi.")
                );
            }
            (Some(IwlBringupStage::AwaitingFirmware), _) | (_, WifiState::FirmwareMissing) => {
                let _ = write!(
                    line,
                    "{}",
                    crate::i18n::tr("Chưa tìm thấy tệp firmware .ucode trong /firmware/wifi.")
                );
            }
            (Some(IwlBringupStage::FirmwareLoadFailed(err)), _) => {
                let _ = write!(line, "{}", crate::i18n::tr(err));
            }
            (_, WifiState::Scanning) => {
                let _ = crate::tr_write!(
                    line,
                    "Đang quét sóng 2.4/5 GHz... ({} mạng tìm thấy)",
                    snap.scanned_count
                );
                state_color = crate::theme::ACCENT_LIGHT;
            }
            (_, WifiState::Authenticating) => {
                let _ = crate::tr_write!(
                    line,
                    "Đang xác thực 802.11 với {}...",
                    snap.current_ssid.as_str()
                );
            }
            (_, WifiState::Associating) => {
                let _ = crate::tr_write!(
                    line,
                    "Đang liên kết (Association) với {}...",
                    snap.current_ssid.as_str()
                );
            }
            (_, WifiState::HandshakingWpa2) => {
                let _ = crate::tr_write!(
                    line,
                    "Đang bắt tay mật khẩu WPA2 với {}...",
                    snap.current_ssid.as_str()
                );
            }
            (_, WifiState::Connected) => {
                state_color = crate::theme::ACCENT_LIGHT;
                if let Some(ip) = snap.ipv4 {
                    let _ = crate::tr_write!(
                        line,
                        "Đã kết nối: {} (Kênh {}, IP {}.{}.{}.{})",
                        snap.current_ssid.as_str(),
                        snap.current_channel,
                        ip[0],
                        ip[1],
                        ip[2],
                        ip[3]
                    );
                } else {
                    let _ = crate::tr_write!(
                        line,
                        "Đã kết nối: {} (Kênh {})",
                        snap.current_ssid.as_str(),
                        snap.current_channel
                    );
                }
            }
            (_, WifiState::Failed(err)) => {
                let _ = write!(line, "{}", crate::i18n::tr(err));
            }
            (_, WifiState::Idle | WifiState::Uninitialized) => {
                if snap.present {
                    let (ch, beacon, probe, rx) = network::wifi_sweep_debug();
                    let (sc, sic, rxmpdu, scmd_sent, scmd_ok, hcmd_timeout) =
                        network::wifi_umac_debug();
                    if ch > 0 || scmd_sent > 0 {
                        let _ = write!(
                            line,
                            "Quét: {}k {}b {}p {}rx | UMAC: {} {} {} {} {} T{} | {} mạng",
                            ch,
                            beacon,
                            probe,
                            rx,
                            sc,
                            sic,
                            rxmpdu,
                            scmd_sent,
                            scmd_ok,
                            hcmd_timeout,
                            snap.scanned_count
                        );
                    } else {
                        let _ = crate::tr_write!(
                            line,
                            "Sẵn sàng ({} mạng Wi-Fi trong vùng phủ sóng)",
                            snap.scanned_count
                        );
                    }
                    state_color = muted;
                }
            }
        }
        canvas.draw_text(x + 18, y + 64, line.text(), state_color, bg);

        // Khung danh sách mạng Wi-Fi
        let list_x = x + 18;
        let list_y = y + LIST_Y_OFF;
        let list_w = WIDTH - 36;
        let list_h = VISIBLE_ROWS * ROW_H + 6;
        canvas.fill_round_rect(list_x, list_y, list_w, list_h, crate::theme::RADIUS_CONTROL, deep);

        let mut nets = [ScannedNetwork::EMPTY; MAX_SCANNED_NETWORKS];
        let count = network::wifi_scanned_networks(&mut nets);

        if count == 0 {
            let empty_msg = if snap.state == WifiState::Scanning {
                crate::i18n::tr("Đang dò các kênh tần số 2.4 GHz & 5 GHz...")
            } else {
                crate::i18n::tr("Chưa có danh sách mạng. Bấm 'Quét sóng' để tìm Wi-Fi.")
            };
            canvas.draw_text(list_x + 16, list_y + 104, empty_msg, muted, deep);
        } else {
            for vis in 0..VISIBLE_ROWS {
                let idx = self.scroll_top + vis;
                if idx >= count {
                    break;
                }
                let item = &nets[idx];
                let ry = list_y + 3 + vis * ROW_H;
                let is_sel = !self.focus_on_buttons && idx == self.selected_row;
                let row_bg = if is_sel {
                    crate::theme::ACCENT
                } else {
                    deep
                };
                if is_sel {
                    canvas.fill_round_rect(
                        list_x + 3,
                        ry,
                        list_w - 6,
                        ROW_H - 2,
                        crate::theme::RADIUS_CONTROL,
                        row_bg,
                    );
                }

                // Vẽ 4 cột sóng trực quan dựa trên RSSI dBm
                let bars = if item.rssi_dbm >= -55 {
                    4
                } else if item.rssi_dbm >= -67 {
                    3
                } else if item.rssi_dbm >= -78 {
                    2
                } else {
                    1
                };
                for b in 0..4usize {
                    let bh = 5 + b * 4;
                    let bx = list_x + 14 + b * 5;
                    let by = ry + 23 - bh;
                    let bcol = if b < bars {
                        if is_sel {
                            fg
                        } else {
                            crate::theme::ACCENT_LIGHT
                        }
                    } else {
                        crate::theme::NEUTRAL_600
                    };
                    canvas.fill_rect(bx, by, 3, bh, bcol);
                }

                // Tên SSID
                let is_curr = snap.state == WifiState::Connected && snap.current_bssid == item.bssid;
                line.clear();
                if is_curr {
                    let _ = write!(line, "* {}", item.ssid.as_str());
                } else {
                    let _ = write!(line, "{}", item.ssid.as_str());
                }
                canvas.draw_text(list_x + 42, ry + 8, line.text(), fg, row_bg);

                // Nhãn băng tần, kênh, dBm và chuẩn bảo mật bên phải
                line.clear();
                let band = if item.channel > 14 { "5G" } else { "2.4G" };
                let sec_txt = if item.security == WifiSecurity::Open {
                    crate::i18n::tr("Mở")
                } else {
                    item.security.short_label()
                };
                let _ = write!(
                    line,
                    "{} CH{:>3}  {:>4}dBm  [{}]",
                    band,
                    item.channel,
                    item.rssi_dbm,
                    sec_txt
                );
                let meta_col = if is_sel { fg } else { muted };
                let mw = GuiCanvas::text_width(line.text());
                canvas.draw_text(
                    (list_x + list_w).saturating_sub(mw + 14),
                    ry + 8,
                    line.text(),
                    meta_col,
                    row_bg,
                );
            }
        }

        // Khi đã kết nối hoặc đã ngắt (Idle), ẩn thông báo tiến trình cũ để
        // không treo dòng "Đang xác thực..." ở đáy cửa sổ — khung trên (dòng 2)
        // đã hiển thị đầy đủ trạng thái, tên SSID và IP.
        let notice_display = if snap.state == WifiState::Connected
            || (snap.state == WifiState::Idle && !self.entering_password)
        {
            ""
        } else {
            self.notice
        };

        // Dòng thông báo & hướng dẫn phím tắt
        if !notice_display.is_empty() {
            canvas.draw_text(
                x + 18,
                y + 356,
                crate::i18n::tr(notice_display),
                crate::theme::AMBER_400,
                bg,
            );
        }
        canvas.draw_text(
            x + 18,
            y + 384,
            crate::i18n::tr("Lên/Xuống: chọn mạng   Enter: kết nối   Tab: nút   Esc: quay lại"),
            muted,
            bg,
        );

        // Các nút điều khiển dưới đáy
        for (i, label) in WIFI_BUTTONS.iter().enumerate() {
            let bx = x + 18 + i * 142;
            let active = self.focus_on_buttons && i == self.selected_btn;
            let color = if active {
                crate::theme::ACCENT
            } else {
                crate::theme::FLYOUT_HOVER
            };
            canvas.fill_round_rect(bx, y + 424, 132, 32, crate::theme::RADIUS_CONTROL, color);
            let text = crate::i18n::tr(label);
            canvas.draw_text(
                bx + 132usize.saturating_sub(GuiCanvas::text_width(text)) / 2,
                y + 432,
                text,
                fg,
                color,
            );
        }

        // --- Lớp phủ nhập mật khẩu Wi-Fi WPA2 ---
        if self.entering_password {
            let px = x + 64;
            let py = y + 136;
            let pw = WIDTH - 128;
            let ph = 186;
            canvas.draw_dialog_card(
                px,
                py,
                pw,
                ph,
                deep,
                fg,
                bg,
                crate::theme::ACCENT,
                crate::i18n::tr("Nhập mật khẩu Wi-Fi"),
                false,
            );

            line.clear();
            let _ = crate::tr_write!(
                line,
                "Mạng: {} ({})",
                self.pw_target.ssid.as_str(),
                self.pw_target.security.short_label()
            );
            canvas.draw_text(px + 18, py + 40, line.text(), fg, bg);

            // Ô nhập mật khẩu
            canvas.fill_round_rect(
                px + 18,
                py + 66,
                332,
                32,
                crate::theme::RADIUS_CONTROL,
                deep,
            );
            line.clear();
            if self.show_password {
                let _ = write!(line, "{}_", self.password_str());
            } else {
                for _ in 0..self.pw_len.min(36) {
                    let _ = write!(line, "*");
                }
                let _ = write!(line, "_");
            }
            canvas.draw_text(px + 28, py + 74, line.text(), fg, deep);

            // Nút Hiện / Ẩn (Tab / F2)
            let toggle_lbl = if self.show_password {
                crate::i18n::tr("Ẩn [Tab]")
            } else {
                crate::i18n::tr("Hiện [Tab]")
            };
            canvas.fill_round_rect(
                px + 360,
                py + 66,
                92,
                32,
                crate::theme::RADIUS_CONTROL,
                crate::theme::FLYOUT_HOVER,
            );
            canvas.draw_text(
                px + 360 + 92usize.saturating_sub(GuiCanvas::text_width(toggle_lbl)) / 2,
                py + 74,
                toggle_lbl,
                fg,
                crate::theme::FLYOUT_HOVER,
            );

            if !self.notice.is_empty() {
                canvas.draw_text(
                    px + 18,
                    py + 106,
                    crate::i18n::tr(self.notice),
                    crate::theme::AMBER_400,
                    bg,
                );
            } else {
                canvas.draw_text(
                    px + 18,
                    py + 106,
                    crate::i18n::tr("Nhập 8-63 ký tự, Enter để kết nối, Esc để hủy."),
                    muted,
                    bg,
                );
            }

            // Nút Kết nối & Hủy
            let ok_txt = crate::i18n::tr("Kết nối");
            canvas.fill_round_rect(
                px + 116,
                py + 134,
                120,
                32,
                crate::theme::RADIUS_CONTROL,
                crate::theme::ACCENT,
            );
            canvas.draw_text(
                px + 116 + 120usize.saturating_sub(GuiCanvas::text_width(ok_txt)) / 2,
                py + 142,
                ok_txt,
                fg,
                crate::theme::ACCENT,
            );

            let cancel_txt = crate::i18n::tr("Hủy");
            canvas.fill_round_rect(
                px + 252,
                py + 134,
                112,
                32,
                crate::theme::RADIUS_CONTROL,
                crate::theme::FLYOUT_HOVER,
            );
            canvas.draw_text(
                px + 252 + 112usize.saturating_sub(GuiCanvas::text_width(cancel_txt)) / 2,
                py + 142,
                cancel_txt,
                fg,
                crate::theme::FLYOUT_HOVER,
            );
        }
    }
}
