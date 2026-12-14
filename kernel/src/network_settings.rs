//! Allocation-free network diagnostics and actions for the System menu.
use crate::canvas::GuiCanvas;
use crate::net::wifi::iwlwifi::IwlBringupStage;
use crate::network::{self, IpMode};
use crate::ps2::{InputEvent, KeyEvent};
use crate::wifi_dialog::{WifiManagerView, WifiUiAction};
use core::fmt::{self, Write};

const WIDTH: usize = 600;
const HEIGHT: usize = 472;
const BUTTONS: [&str; 5] = ["Xin lại IP", "Quét LAN", "Máy trong LAN", "Mạng Wi-Fi", "Đóng"];

pub enum Action {
    None,
    Close,
    Browse,
    OpenWifi,
    RescanWifi,
}

pub struct NetworkSettings {
    selected: usize,
    notice: &'static str,
    rescue: bool,
    in_wifi_view: bool,
    pub wifi_view: WifiManagerView,
    last_seen_gen: u64,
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
    fn text(&self) -> &str {
        core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("")
    }
}
impl Write for Line {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if self.len + value.len() > self.bytes.len() {
            return Err(fmt::Error);
        }
        self.bytes[self.len..self.len + value.len()].copy_from_slice(value.as_bytes());
        self.len += value.len();
        Ok(())
    }
}

impl NetworkSettings {
    pub fn new(rescue: bool) -> Self {
        crate::serial_println!("[NETWORK SETTINGS] opened");
        Self {
            selected: 0,
            notice: "",
            rescue,
            in_wifi_view: false,
            wifi_view: WifiManagerView::new(),
            last_seen_gen: network::generation(),
        }
    }

    pub fn set_notice(&mut self, msg: &'static str) {
        self.notice = msg;
        self.wifi_view.set_notice(msg);
    }

    pub fn enter_wifi_view(&mut self) {
        self.in_wifi_view = true;
    }

    /// Kiểm tra xem tầng mạng/Wi-Fi nền có thay đổi (thêm mạng quét được, tiến triển WPA2, cấp DHCP...) để vẽ lại trực tiếp.
    pub fn poll_live_updates(&mut self) -> bool {
        let cur = network::generation();
        if cur != self.last_seen_gen {
            self.last_seen_gen = cur;
            true
        } else {
            false
        }
    }

    fn origin(&self, w: usize, h: usize) -> (usize, usize) {
        let (w, h) = if self.rescue {
            (w.min(800), h.min(600))
        } else {
            (w, h)
        };
        (
            w.saturating_sub(WIDTH) / 2,
            h.saturating_sub(32 + HEIGHT) / 2,
        )
    }

    fn activate(&mut self, button: usize) -> Action {
        self.selected = button;
        match button {
            0 => {
                self.notice = match network::renew_dhcp() {
                    Ok(()) => "Đã yêu cầu cấp lại IP qua DHCP.",
                    Err(error) => error,
                };
            }
            1 => {
                self.notice = match network::request_lan_scan() {
                    Ok(()) => "Đã yêu cầu quét LAN.",
                    Err(error) => error,
                };
            }
            2 => return Action::Browse,
            3 => {
                self.in_wifi_view = true;
                return Action::OpenWifi;
            }
            _ => return Action::Close,
        }
        Action::None
    }

    pub fn handle(&mut self, event: InputEvent, w: usize, h: usize) -> Action {
        if self.in_wifi_view {
            return match self.wifi_view.handle(event, w, h, self.rescue) {
                WifiUiAction::None => Action::None,
                WifiUiAction::BackToOverview => {
                    self.in_wifi_view = false;
                    Action::None
                }
                WifiUiAction::CloseAll => Action::Close,
                WifiUiAction::EnsureFirmwareAndScan => Action::RescanWifi,
            };
        }
        let n_btns = BUTTONS.len();
        match event {
            InputEvent::Key(KeyEvent::Esc | KeyEvent::AltF4) => return Action::Close,
            InputEvent::Key(KeyEvent::Left | KeyEvent::Up) => {
                self.selected = (self.selected + n_btns - 1) % n_btns
            }
            InputEvent::Key(KeyEvent::Right | KeyEvent::Down | KeyEvent::Char('\t')) => {
                self.selected = (self.selected + 1) % n_btns
            }
            InputEvent::Key(KeyEvent::Home) => self.selected = 0,
            InputEvent::Key(KeyEvent::End) => self.selected = n_btns - 1,
            InputEvent::Key(KeyEvent::Enter | KeyEvent::Char(' ')) => {
                return self.activate(self.selected)
            }
            InputEvent::MouseLeftClick(mx, my) => {
                let (x, y) = self.origin(w, h);
                if (x + WIDTH - 30..x + WIDTH - 6).contains(&mx) && (y + 5..y + 29).contains(&my) {
                    return Action::Close;
                }
                for i in 0..n_btns {
                    let bx = x + 18 + i * 114;
                    if (bx..bx + 106).contains(&mx) && (y + 424..y + 456).contains(&my) {
                        return self.activate(i);
                    }
                }
            }
            _ => {}
        }
        Action::None
    }

    pub fn render(&self, canvas: &mut GuiCanvas) {
        if self.in_wifi_view {
            self.wifi_view.render(canvas, self.rescue);
            return;
        }
        let (x, y) = self.origin(canvas.info.width, canvas.info.height);
        let bg = crate::theme::FLYOUT_BG;
        let fg = crate::theme::NEUTRAL_100;
        let muted = crate::theme::NEUTRAL_400;
        canvas.draw_dialog_card(
            x,
            y,
            WIDTH,
            HEIGHT,
            crate::theme::FLYOUT_DEEP,
            fg,
            bg,
            crate::theme::NEUTRAL_600,
            crate::i18n::tr("Mạng"),
            true,
        );
        let d = network::diagnostics();
        let status = match d.mode {
            IpMode::NoAdapter => "Không tìm thấy card mạng PCI.",
            IpMode::LinkDown => "Cáp mạng chưa kết nối (Link DOWN).",
            IpMode::DhcpAcquiring => "Đang chờ DHCP (dùng IP dự phòng).",
            IpMode::DhcpBound => "Đã kết nối (DHCP).",
        };
        canvas.draw_text(
            x + 18,
            y + 44,
            crate::i18n::tr(status),
            if d.link_up {
                crate::theme::ACCENT_LIGHT
            } else {
                crate::theme::AMBER_400
            },
            bg,
        );
        let mut row = |index: usize, label: &str, value: &str| {
            let ry = y + 72 + index * 22;
            canvas.draw_text(x + 18, ry, crate::i18n::tr(label), muted, bg);
            canvas.draw_text(x + 200, ry, value, fg, bg);
        };
        row(
            0,
            "Trình điều khiển:",
            if d.has_adapter { d.driver } else { "—" },
        );
        let mut line = Line::new();
        if let (Some((bus, slot, function)), Some((vendor, device))) = (d.pci_slot, d.pci_ids) {
            let _ = write!(
                line,
                "{:02x}:{:02x}.{}  [{:04x}:{:04x}]",
                bus, slot, function, vendor, device
            );
        } else {
            let _ = write!(line, "—");
        }
        row(1, "Thiết bị PCI:", line.text());
        line.len = 0;
        if d.has_adapter {
            let m = d.mac;
            let _ = write!(
                line,
                "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                m[0], m[1], m[2], m[3], m[4], m[5]
            );
        } else {
            let _ = write!(line, "—");
        }
        row(2, "Địa chỉ MAC:", line.text());
        for (index, label, ip) in [
            (3, "Địa chỉ IPv4:", d.ip),
            (4, "Mặt nạ mạng:", d.mask),
            (5, "Cổng mặc định:", d.gateway),
            (6, "Máy chủ DHCP:", d.dhcp_server),
        ] {
            line.len = 0;
            if let Some(ip) = ip {
                let _ = write!(line, "{}.{}.{}.{}", ip[0], ip[1], ip[2], ip[3]);
            } else {
                let _ = write!(line, "—");
            }
            row(index, label, line.text());
        }
        line.len = 0;
        if d.mode == IpMode::DhcpBound {
            let _ = crate::tr_write!(line, "{} giây", d.lease_secs);
        } else {
            let _ = write!(line, "—");
        }
        row(7, "Thời hạn IP còn lại:", line.text());
        line.len = 0;
        let _ = crate::tr_write!(line, "Gửi: {}   Nhận: {}", d.tx_packets, d.rx_packets);
        row(8, "Gói tin:", line.text());
        line.len = 0;
        let _ = crate::tr_write!(line, "{} máy", d.peer_count);
        if d.scanning {
            let _ = write!(line, "  ({})", crate::i18n::tr("Đang quét..."));
        }
        row(9, "Máy trong LAN:", line.text());

        // Hàng 10 & 11: Thông tin phần cứng Wi-Fi PCIe trên laptop (ví dụ Intel Wireless-AC 8265)
        line.len = 0;
        if d.wifi_present {
            if let Some((vid, did)) = d.wifi_pci_ids {
                let _ = write!(line, "{} [{:04x}:{:04x}]", d.wifi_model, vid, did);
            } else {
                let _ = write!(line, "{}", d.wifi_model);
            }
        } else {
            let _ = write!(line, "—");
        }
        row(10, "Card Wi-Fi:", line.text());

        line.len = 0;
        match d.wifi_stage {
            Some(IwlBringupStage::FirmwareAlive) => {
                let _ = write!(line, "ALIVE ({})", d.wifi_fw_file);
            }
            Some(IwlBringupStage::DirectHardwareReady) => {
                let _ = write!(
                    line,
                    "{}",
                    crate::i18n::tr("Sẵn sàng (Phần cứng gốc)")
                );
            }
            Some(IwlBringupStage::AwaitingFirmware) => {
                let _ = crate::tr_write!(line, "Chờ nạp ({})", d.wifi_expected_fw);
            }
            Some(IwlBringupStage::RfKillBlocked) => {
                let _ = write!(line, "{}", crate::i18n::tr("Khóa công tắc RF-Kill"));
            }
            Some(IwlBringupStage::Gen2TfhPending) => {
                let _ = write!(line, "{}", crate::i18n::tr("Đã nhận diện Gen 2 TFH"));
            }
            Some(IwlBringupStage::FirmwareLoadFailed(reason)) => {
                let _ = write!(line, "{}", crate::i18n::tr(reason));
            }
            None if d.wifi_present => {
                let _ = write!(line, "{}", crate::i18n::tr("Đã nhận diện PCIe"));
            }
            None => {
                let _ = write!(line, "—");
            }
        }
        row(11, "Firmware Wi-Fi:", line.text());

        canvas.draw_text(
            x + 18,
            y + 356,
            crate::i18n::tr(self.notice),
            crate::theme::AMBER_400,
            bg,
        );
        canvas.draw_text(
            x + 18,
            y + 384,
            crate::i18n::tr("Tab/Mũi tên: chọn   Enter: thực hiện   Esc: đóng"),
            muted,
            bg,
        );
        for (i, label) in BUTTONS.iter().enumerate() {
            let bx = x + 18 + i * 114;
            let color = if i == self.selected {
                crate::theme::ACCENT
            } else {
                crate::theme::FLYOUT_HOVER
            };
            canvas.fill_round_rect(bx, y + 424, 106, 32, crate::theme::RADIUS_CONTROL, color);
            let text = crate::i18n::tr(label);
            canvas.draw_text(
                bx + 106usize.saturating_sub(GuiCanvas::text_width(text)) / 2,
                y + 432,
                text,
                fg,
                color,
            );
        }
    }
}
