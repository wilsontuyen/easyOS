//! Tầng trừu tượng mạng không dây IEEE 802.11 (`crate::net::wifi`) cho laptop trên Easy OS.
//!
//! Kiến trúc đầy đủ thuần `#![no_std]`, không dùng `alloc` (xem `docs/ADR-008-wifi-architecture.md`):
//! 1. `frame`: Chuyển đổi khung truyền hai chiều `IEEE 802.11 Data (LLC/SNAP)` <-> `Ethernet II (802.3)`.
//! 2. `firmware` & `iwl_tlv`: Phân họ silicon mờ (`HW_REV`) và nạp tệp `.ucode`/`.bin` từ `Vfs`.
//! 3. `mlme`: Phân tích `Beacon`/`Probe Response`, dựng `ProbeReq`/`Auth`/`AssocReq`/`Deauth`.
//! 4. `wpa2`: Mật mã `PBKDF2-SHA1`, `EAPOL 4-Way Handshake` và mã hóa/giải mã gói tin `AES-CCMP`.
//! 5. `WifiPhy` & `WifiNetAdapter<P>`: Bọc phần cứng Wi-Fi bất kỳ (Intel AC 8265 `iwlwifi`, Realtek,
//!    hoặc `MockWifiPhy`) thành một `trait NetDevice` chuẩn cho `kernel/src/network.rs`.

#![allow(dead_code)]

pub mod ar9002_initvals;
pub mod ar9485_initvals;
pub mod ar9003_initvals;
#[cfg(not(test))]
pub mod ath9k;
pub mod bundled_fw;
pub mod firmware;
pub mod frame;
pub mod iwl_tlv;
#[cfg(not(test))]
pub mod iwlwifi;
#[cfg(not(test))]
pub mod iwlwifi_gen2;
#[cfg(not(test))]
pub mod iwlwifi_gen3;
pub mod mlme;
pub mod wpa2;
pub mod wifi_dialog;
use self::{
    frame::{
        classify_dot11, dot11_to_ether, ether_to_dot11, Dot11FrameKind, FrameConvertError,
        ETH_MAX_FRAME_LEN, ETH_P_PAE, MAX_DOT11_FRAME_LEN, fmt_mac,
    },
    mlme::{
        build_assoc_request, build_auth_open_seq1, build_deauth, build_null_data,
        build_probe_request, parse_assoc_response, parse_auth_seq2, parse_beacon_or_probe_resp,
        DUAL_BAND_SCAN_CHANNELS, MGMT_SUBTYPE_ASSOC_RESP, MGMT_SUBTYPE_AUTH, MGMT_SUBTYPE_BEACON,
        MGMT_SUBTYPE_DEAUTH, MGMT_SUBTYPE_DISASSOC, MGMT_SUBTYPE_PROBE_RESP,
    },
    wpa2::{
        ccmp_decrypt_dot11, ccmp_encrypt_dot11, pbkdf2_wpa2_pmk, EapolStepResult, Wpa2Handshake,
        Wpa2SessionKeys,
    },
};

#[cfg(not(test))]
use crate::net::device::{NetDevice, NetError};
#[cfg(not(test))]
use crate::{log_info, log_warn, pcnet, serial_println};
use core::sync::atomic::{AtomicUsize, Ordering};
#[cfg(not(test))]
pub type PciHandle = crate::pci::Device;

/// So lan thu tu dong ket noi lai sau Deauth/Disassoc tu AP (nguoi dung khong chu dong ngat).
const RECONNECT_MAX_RETRIES: u8 = 5;
/// Do tre giua cac lan thu ket noi lai (~1,5 giay tai PIT 100 Hz = 150 tick, trong khoang 1-2s).
const RECONNECT_DELAY_TICKS: u64 = 150;

#[cfg(test)]
macro_rules! serial_println {
    ($($arg:tt)*) => {};
}
#[cfg(test)]
macro_rules! log_info {
    ($($arg:tt)*) => {};
}
#[cfg(test)]
macro_rules! log_warn {
    ($($arg:tt)*) => {};
}

#[cfg(test)]
pub use self::test_shim::{NetDevice, NetError, PciHandle};

#[cfg(test)]
mod test_shim {
    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub struct PciHandle {
        pub bus: u8,
        pub slot: u8,
        pub function: u8,
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    pub enum NetError {
        WouldBlock,
        TxBusy,
        LinkDown,
        InvalidFrame,
        Hardware(&'static str),
    }

    pub trait NetDevice {
        fn driver_name(&self) -> &'static str;
        fn mac_address(&self) -> [u8; 6];
        fn is_link_up(&self) -> bool;
        fn stop(&mut self, dev: PciHandle);
        fn transmit(&mut self, frame: &[u8]) -> Result<(), NetError>;
        fn receive(&mut self, buf: &mut [u8]) -> Result<usize, NetError>;
        fn rx_packets(&self) -> u64;
        fn tx_packets(&self) -> u64;
    }
}

pub const MAX_SSID_LEN: usize = 32;
pub const MAX_SCANNED_NETWORKS: usize = 24;

/// Bộ đếm chẩn đoán cho quét phần mềm (software sweep) — hiển thị trên màn hình VGA.
pub static SWEEP_CHANNEL_TRIED: AtomicUsize = AtomicUsize::new(0);
pub static SWEEP_BEACON_SEEN: AtomicUsize = AtomicUsize::new(0);
pub static SWEEP_PROBE_SENT: AtomicUsize = AtomicUsize::new(0);
pub static SWEEP_RX_PKTS: AtomicUsize = AtomicUsize::new(0);

/// Trả về (kênh đã quét, beacon nhận, probe đã gửi, gói RX đã nhận) cho log trên màn hình VGA.
pub fn sweep_debug() -> (usize, usize, usize, usize) {
    (
        SWEEP_CHANNEL_TRIED.load(Ordering::Relaxed),
        SWEEP_BEACON_SEEN.load(Ordering::Relaxed),
        SWEEP_PROBE_SENT.load(Ordering::Relaxed),
        SWEEP_RX_PKTS.load(Ordering::Relaxed),
    )
}

/// Bộ đếm chẩn đoán cho UMAC scan notif và RX MPDU (Intel iwlwifi).
pub static UMAC_SCAN_COMPLETE: AtomicUsize = AtomicUsize::new(0);
pub static UMAC_SCAN_ITER_COMPLETE: AtomicUsize = AtomicUsize::new(0);
pub static RX_MPDU_RECEIVED: AtomicUsize = AtomicUsize::new(0);
pub static UMAC_SCAN_CMD_SENT: AtomicUsize = AtomicUsize::new(0);
pub static UMAC_SCAN_CMD_OK: AtomicUsize = AtomicUsize::new(0);
pub static HOST_CMD_TIMEOUTS: AtomicUsize = AtomicUsize::new(0);

/// Trả về (scan complete, scan iter complete, RX MPDU, scan cmd sent, scan cmd ok, host cmd timeouts) cho chẩn đoán Intel UMAC.
pub fn umac_debug() -> (usize, usize, usize, usize, usize, usize) {
    (
        UMAC_SCAN_COMPLETE.load(Ordering::Relaxed),
        UMAC_SCAN_ITER_COMPLETE.load(Ordering::Relaxed),
        RX_MPDU_RECEIVED.load(Ordering::Relaxed),
        UMAC_SCAN_CMD_SENT.load(Ordering::Relaxed),
        UMAC_SCAN_CMD_OK.load(Ordering::Relaxed),
        HOST_CMD_TIMEOUTS.load(Ordering::Relaxed),
    )
}

/// Tên mạng không dây (SSID, tối đa 32 octets theo chuẩn IEEE 802.11).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ssid {
    bytes: [u8; MAX_SSID_LEN],
    len: u8,
}

impl Ssid {
    pub const EMPTY: Self = Self {
        bytes: [0; MAX_SSID_LEN],
        len: 0,
    };

    pub fn from_bytes(raw: &[u8]) -> Self {
        let copy_len = raw.len().min(MAX_SSID_LEN);
        let mut bytes = [0u8; MAX_SSID_LEN];
        bytes[..copy_len].copy_from_slice(&raw[..copy_len]);
        Self {
            bytes,
            len: copy_len as u8,
        }
    }

    pub fn from_str(s: &str) -> Self {
        Self::from_bytes(s.as_bytes())
    }

    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len as usize]
    }

    pub fn as_str(&self) -> &str {
        core::str::from_utf8(self.as_bytes()).unwrap_or("<SSID nhị phân>")
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Chuẩn bảo mật của điểm phát sóng (Access Point).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WifiSecurity {
    Open,
    Wep,
    WpaPsk,
    Wpa2Psk,
    Wpa3Sae,
}

impl WifiSecurity {
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Wep => "WEP",
            Self::WpaPsk => "WPA",
            Self::Wpa2Psk => "WPA2",
            Self::Wpa3Sae => "WPA3",
        }
    }

    pub const fn requires_password(self) -> bool {
        !matches!(self, Self::Open)
    }
}

/// Thông tin một mạng Wi-Fi thu được trong quá trình quét (Beacon / Probe Response).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ScannedNetwork {
    pub ssid: Ssid,
    pub bssid: [u8; 6],
    pub channel: u8,
    pub rssi_dbm: i8,
    pub security: WifiSecurity,
}

impl ScannedNetwork {
    pub const EMPTY: Self = Self {
        ssid: Ssid::EMPTY,
        bssid: [0; 6],
        channel: 0,
        rssi_dbm: -127,
        security: WifiSecurity::Open,
    };
}

/// Máy trạng thái kết nối Wi-Fi (802.11 MLME + WPA2).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WifiState {
    /// Phần cứng vừa dò thấy trên PCIe, chưa nạp firmware.
    Uninitialized,
    /// Thiếu tệp firmware trên các ổ đĩa `Vfs`.
    FirmwareMissing,
    /// Đã nạp firmware, radio sẵn sàng quét hoặc kết nối.
    Idle,
    /// Đang quét các kênh tần số 2.4 GHz / 5 GHz.
    Scanning,
    /// Đang gửi/chờ 802.11 Authentication.
    Authenticating,
    /// Đang gửi/chờ 802.11 Association.
    Associating,
    /// Đã Associated, đang thực hiện EAPOL 4-Way Handshake (WPA2-PSK).
    HandshakingWpa2,
    /// Đã kết nối hoàn tất (Open hoặc đã cài khóa PTK/GTK WPA2) — `NetDevice::is_link_up() == true`.
    Connected,
    /// Gặp lỗi phần cứng hoặc xác thực thất bại.
    Failed(&'static str),
}

/// Giao diện phần cứng Wi-Fi cấp thấp chung cho mọi hãng (Intel `iwlwifi`, Realtek `rtw88`, ...).
pub trait WifiPhy {
    fn driver_name(&self) -> &'static str;
    fn mac_address(&self) -> [u8; 6];
    fn needs_firmware(&self) -> bool;
    fn firmware_candidates(&self) -> &'static [&'static str];
    fn load_firmware(&mut self, image: &[u8]) -> Result<(), NetError>;
    fn start_scan(&mut self) -> Result<(), NetError>;
    fn poll_scanned_network(&mut self) -> Option<ScannedNetwork>;
    fn set_channel(&mut self, channel: u8) -> Result<(), NetError>;
    fn transmit_80211(&mut self, dot11_frame: &[u8]) -> Result<(), NetError>;
    fn receive_80211(&mut self, buf: &mut [u8]) -> Result<usize, NetError>;
    fn stop_hw(&mut self, dev: PciHandle);

    /// Cường độ tín hiệu (dBm) của khung 802.11 vừa nhận gần nhất (mặc định `-60 dBm` nếu PHY không báo riêng).
    fn last_rx_rssi_dbm(&self) -> i8 {
        -60
    }

    /// Kênh tần số phần cứng ghi nhận trên khung 802.11 vừa nhận gần nhất (`0` nếu PHY không báo riêng).
    fn last_rx_channel(&self) -> u8 {
        0
    }

    /// `true` nếu phần cứng tự quét toàn bộ kênh 2.4/5 GHz bằng vi mã (như UMAC Scan trên Intel 8000/8265+).
    fn uses_firmware_scan(&self) -> bool {
        false
    }

    /// `true` khi bộ quét vi mã UMAC vẫn đang chạy trên phần cứng.
    fn is_firmware_scan_active(&self) -> bool {
        false
    }

    /// `true` nếu phần cứng tự chèn/gỡ CCMP ở tầng silicon; `false` (mặc định) để `WifiNetAdapter` chạy AES-CCMP phần mềm.
    fn uses_hw_ccmp(&self) -> bool {
        false
    }

    /// Tắt quét firmware UMAC, cho phép `WifiNetAdapter` fallback sang quét phần mềm từng kênh
    /// (Probe Request + Beacon/Probe Response) khi UMAC scan không trả về danh sách BSS.
    fn disable_firmware_scan(&mut self) {
        // Mặc định: không làm gì (dùng cho card không có UMAC scan).
    }

    /// Khởi động lại yêu cầu quét UMAC trên phần cứng (dùng khi lượt quét trước không có kết quả).
    fn restart_umac_scan(&mut self) -> Result<(), NetError> {
        let _ = self.start_scan();
        Ok(())
    }

    /// Hook thông báo cho phần cứng chuẩn bị MAC/PHY/Station context trước khi gửi Auth/Assoc tới `bssid`.
    fn prepare_station_context(&mut self, _bssid: [u8; 6], _channel: u8) -> Result<(), NetError> {
        Ok(())
    }

    /// Hook thông báo đã nhận `Association Response` thành công với `aid`.
    fn on_associated(&mut self, _bssid: [u8; 6], _aid: u16) {}

    /// Dọn toàn bộ ngữ cảnh trạm/PHY/MAC/STA cũ khi ngắt kết nối (mặc định không làm gì).
    fn clear_station_context(&mut self) {}
}

/// Bộ điều hợp bọc `WifiPhy` thành `trait NetDevice` chuẩn (`802.3` Ethernet II).
pub struct WifiNetAdapter<P: WifiPhy> {
    pub phy: P,
    state: WifiState,
    current_ssid: Ssid,
    current_bssid: [u8; 6],
    current_channel: u8,
    current_security: WifiSecurity,
    qos_tid: Option<u8>,
    tx_seq: u16,
    // Trạng thái quét kênh chủ động
    scan_chan_idx: usize,
    scan_next_tick: u64,
    scanned: [ScannedNetwork; MAX_SCANNED_NETWORKS],
    scanned_count: usize,
    scan_revision: u64,
    // Số lượt UMAC scan hoàn thành liên tiếp không có kết quả BSS (dùng để quyết định fallback quét phần mềm).
    umac_empty_scans: u8,
    // Trạng thái MLME & bảo mật WPA2-PSK
    pmk: [u8; 32],
    wpa2_hs: Option<Wpa2Handshake>,
    wpa2_keys: Option<Wpa2SessionKeys>,
    ccmp_tx_pn: u64,
    mlme_deadline_tick: u64,
    mlme_retries_left: u8,
    keepalive_next_tick: u64,
    // Các bộ đệm khung tĩnh (không cấp phát trên stack khi poll)
    dot11_tx: [u8; MAX_DOT11_FRAME_LEN],
    dot11_tx_ccmp: [u8; MAX_DOT11_FRAME_LEN],
    dot11_rx: [u8; MAX_DOT11_FRAME_LEN],
    dot11_rx_clear: [u8; MAX_DOT11_FRAME_LEN],
    rx_eth_scratch: [u8; ETH_MAX_FRAME_LEN],
    eapol_rx_eth: [u8; 512],
    eapol_tx_eth: [u8; 512],
    rx_ok: u64,
    tx_ok: u64,
    mgmt_rx_count: u64,
    // Tu dong ket noi lai sau Deauth/Disassoc tu AP (neu nguoi dung khong chu dong ngat).
    reconnect_retries_left: u8,
    reconnect_next_tick: u64,
}

impl<P: WifiPhy> WifiNetAdapter<P> {
    pub fn new(phy: P) -> Self {
        let initial_state = if phy.needs_firmware() {
            WifiState::Uninitialized
        } else {
            WifiState::Idle
        };
        Self {
            phy,
            state: initial_state,
            current_ssid: Ssid::EMPTY,
            current_bssid: [0; 6],
            current_channel: 0,
            current_security: WifiSecurity::Open,
            qos_tid: None,
            tx_seq: 0,
            scan_chan_idx: 0,
            scan_next_tick: 0,
            scanned: [ScannedNetwork::EMPTY; MAX_SCANNED_NETWORKS],
            scanned_count: 0,
            scan_revision: 0,
            umac_empty_scans: 0,
            pmk: [0; 32],
            wpa2_hs: None,
            wpa2_keys: None,
            ccmp_tx_pn: 1,
            mlme_deadline_tick: 0,
            mlme_retries_left: 0,
            keepalive_next_tick: 0,
            dot11_tx: [0; MAX_DOT11_FRAME_LEN],
            dot11_tx_ccmp: [0; MAX_DOT11_FRAME_LEN],
            dot11_rx: [0; MAX_DOT11_FRAME_LEN],
            dot11_rx_clear: [0; MAX_DOT11_FRAME_LEN],
            rx_eth_scratch: [0; ETH_MAX_FRAME_LEN],
            eapol_rx_eth: [0; 512],
            eapol_tx_eth: [0; 512],
            rx_ok: 0,
            tx_ok: 0,
            mgmt_rx_count: 0,
            reconnect_retries_left: 0,
            reconnect_next_tick: 0,
        }
    }

    pub const fn state(&self) -> WifiState {
        self.state
    }

    pub const fn current_bssid(&self) -> [u8; 6] {
        self.current_bssid
    }

    pub const fn current_ssid(&self) -> &Ssid {
        &self.current_ssid
    }

    pub const fn current_channel(&self) -> u8 {
        self.current_channel
    }

    pub const fn current_security(&self) -> WifiSecurity {
        self.current_security
    }

    pub const fn mgmt_frames_seen(&self) -> u64 {
        self.mgmt_rx_count
    }

    pub fn scanned_networks(&self) -> &[ScannedNetwork] {
        &self.scanned[..self.scanned_count]
    }

    pub const fn scan_revision(&self) -> u64 {
        self.scan_revision
    }

    pub fn sync_state_after_fw_boot(&mut self) {
        if !self.phy.needs_firmware()
            && matches!(self.state, WifiState::Uninitialized | WifiState::FirmwareMissing)
        {
            self.state = if self.phy.uses_firmware_scan() && self.phy.is_firmware_scan_active() {
                WifiState::Scanning
            } else {
                WifiState::Idle
            };
        }
    }

    fn next_seq(&mut self) -> u16 {
        let s = self.tx_seq;
        self.tx_seq = (s + 1) & 0x0FFF;
        s
    }

    /// Nạp firmware cho chip từ nguồn tệp (`Vfs` hoặc nguồn giả lập) bằng danh sách ứng viên mờ (`HW_REV`).
    pub fn load_firmware_from<S: firmware::FirmwareBlobSource>(
        &mut self,
        source: &mut S,
        staging_buf: &mut [u8],
    ) -> Result<usize, firmware::FirmwareError> {
        if !self.phy.needs_firmware() {
            self.sync_state_after_fw_boot();
            return Ok(0);
        }

        let candidates = self.phy.firmware_candidates();
        match firmware::load_first_matching_firmware(source, candidates, staging_buf) {
            Ok((len, _idx)) => {
                if let Err(_e) = self.phy.load_firmware(&staging_buf[..len]) {
                    self.state = WifiState::Failed("Nạp firmware vào chip Wi-Fi thất bại.");
                    return Err(firmware::FirmwareError::IoError(
                        "Thiết bị từ chối firmware.",
                    ));
                }
                self.state = WifiState::Idle;
                Ok(len)
            }
            Err(err) => {
                if err == firmware::FirmwareError::NotFound {
                    self.state = WifiState::FirmwareMissing;
                }
                Err(err)
            }
        }
    }

    /// Bắt đầu quét danh sách mạng Wi-Fi xung quanh (2.4 GHz + 5 GHz).
    pub fn trigger_scan(&mut self) -> Result<(), NetError> {
        if self.phy.needs_firmware() {
            return Err(NetError::Hardware("Chưa nạp firmware Wi-Fi."));
        }
        self.disconnect();
        self.scanned_count = 0;
        self.umac_empty_scans = 0;
        self.scan_chan_idx = 0;
        self.scan_next_tick = 0;
        self.scan_revision = self.scan_revision.wrapping_add(1);
        self.phy.start_scan()?;
        self.state = WifiState::Scanning;
        Ok(())
    }

    /// Thu thập kết quả quét mới từ hàng đợi `WifiPhy` vào bảng `scanned`.
    pub fn drain_scan_results(&mut self) -> usize {
        let mut added_or_updated = 0usize;
        while let Some(net) = self.phy.poll_scanned_network() {
            self.upsert_scanned(net);
            added_or_updated += 1;
        }
        // KHÔNG tự chuyển Idle ở đây khi uses_firmware_scan(); để poll_mlme() quyết định
        // kết thúc Scanning chỉ khi !is_firmware_scan_active() (đã nhận SCAN_COMPLETE 0x0F)
        // hoặc hết timeout scan_next_tick.
        added_or_updated
    }

    fn upsert_scanned(&mut self, net: ScannedNetwork) {
        for slot in &mut self.scanned[..self.scanned_count] {
            if slot.bssid == net.bssid {
                if net.rssi_dbm >= slot.rssi_dbm || slot.ssid.is_empty() {
                    if *slot != net {
                        *slot = net;
                        self.scan_revision = self.scan_revision.wrapping_add(1);
                    }
                }
                return;
            }
        }
        if self.scanned_count < MAX_SCANNED_NETWORKS {
            self.scanned[self.scanned_count] = net;
            self.scanned_count += 1;
            self.scan_revision = self.scan_revision.wrapping_add(1);
        } else {
            let mut weakest_idx = 0usize;
            for i in 1..MAX_SCANNED_NETWORKS {
                if self.scanned[i].rssi_dbm < self.scanned[weakest_idx].rssi_dbm {
                    weakest_idx = i;
                }
            }
            if net.rssi_dbm > self.scanned[weakest_idx].rssi_dbm {
                self.scanned[weakest_idx] = net;
                self.scan_revision = self.scan_revision.wrapping_add(1);
            }
        }
        // Sắp xếp giảm dần theo cường độ sóng RSSI để mạng mạnh nhất luôn đứng đầu danh sách.
        for i in 1..self.scanned_count {
            let mut j = i;
            while j > 0 && self.scanned[j].rssi_dbm > self.scanned[j - 1].rssi_dbm {
                self.scanned.swap(j, j - 1);
                j -= 1;
            }
        }
    }

    /// Khởi tạo quy trình kết nối tới mạng `target` (Open hoặc WPA2-PSK).
    pub fn begin_connect(
        &mut self,
        target: ScannedNetwork,
        passphrase: &str,
        now_tick: u64,
    ) -> Result<(), &'static str> {
        if self.phy.needs_firmware() {
            return Err("Chưa nạp firmware cho card Wi-Fi.");
        }
        let effective_sec = match target.security {
            WifiSecurity::Open => WifiSecurity::Open,
            WifiSecurity::Wpa2Psk | WifiSecurity::WpaPsk => {
                if passphrase.len() < 8 || passphrase.len() > 63 {
                    return Err("Mật khẩu Wi-Fi WPA2 phải từ 8 đến 63 ký tự.");
                }
                self.pmk = pbkdf2_wpa2_pmk(passphrase.as_bytes(), target.ssid.as_bytes());
                log_info!(
                    "[WPA2] PMK ssid_len={} pass_len={} pmk_head=0x{:02x}{:02x}{:02x}{:02x}",
                    target.ssid.as_bytes().len(),
                    passphrase.len(),
                    self.pmk[0],
                    self.pmk[1],
                    self.pmk[2],
                    self.pmk[3]
                );
                WifiSecurity::Wpa2Psk
            }
            WifiSecurity::Wpa3Sae => {
                return Err("Mạng chỉ bật WPA3-SAE thuần (hãy bật chế độ WPA2/WPA3 trên Router).");
            }
            WifiSecurity::Wep => {
                return Err("Chuẩn WEP cổ không còn được hỗ trợ.");
            }
        };

        self.wpa2_hs = None;
        self.wpa2_keys = None;
        self.ccmp_tx_pn = 1;

        // Nếu đang ở trạng thái kết nối cũ, dọn sạch ngữ cảnh trạm TRƯỚC khi gán
        // thông tin mạng mới — tránh disconnect() gửi Deauth nhầm sang BSSID mới
        // và xóa trắng current_ssid/current_bssid/current_channel vừa gán.
        if matches!(
            self.state,
            WifiState::Authenticating
                | WifiState::Associating
                | WifiState::HandshakingWpa2
                | WifiState::Connected
        ) {
            self.disconnect();
        }

        self.current_ssid = target.ssid;
        self.current_bssid = target.bssid;
        self.current_channel = target.channel.max(1);
        self.current_security = effective_sec;
        self.qos_tid = None;

        self.mlme_deadline_tick = 0;
        self.keepalive_next_tick = 0;

        // Log sớm để dễ đối chiếu với log máy thật.
        log_info!(
            "[WIFI] Ket noi ch={} sec={} ssid={}",
            self.current_channel,
            self.current_security.short_label(),
            self.current_ssid.as_str()
        );

        // prepare_station_context() đã tự gọi program_radio_channel() để đổi kênh,
        // nên KHÔNG gọi set_channel() trùng ở đây (tránh hai lần PHY_CONTEXT gây crash LMAC).
        // Với PHY không tự đổi kênh (ath9k), prepare_station_context() là no-op nên vẫn cần set_channel().
        if !self.phy.uses_firmware_scan() {
            self.phy
                .set_channel(self.current_channel)
                .map_err(|_| "Không thể chuyển kênh tần số trên card Wi-Fi.")?;
        }
        match self.phy.prepare_station_context(self.current_bssid, self.current_channel) {
            Ok(()) => {}
            Err(NetError::Hardware(msg)) => {
                self.state = WifiState::Failed(msg);
                return Err(msg);
            }
            Err(_) => {
                let msg = "Không thể cấu hình ngữ cảnh trạm (Station Context) trên card Wi-Fi.";
                self.state = WifiState::Failed(msg);
                return Err(msg);
            }
        }

        self.send_auth_seq1()?;
        self.state = WifiState::Authenticating;
        self.mlme_retries_left = 3;
        self.mlme_deadline_tick = now_tick.wrapping_add(80); // ~800 ms mỗi lần thử ở PIT 100 Hz
        Ok(())
    }

    fn send_auth_seq1(&mut self) -> Result<(), &'static str> {
        let mac = self.phy.mac_address();
        let seq = self.next_seq();
        let len = build_auth_open_seq1(mac, self.current_bssid, seq, &mut self.dot11_tx)
            .ok_or("Lỗi tạo khung 802.11 Auth.")?;
        self.phy
            .transmit_80211(&self.dot11_tx[..len])
            .map_err(|e| match e {
                NetError::Hardware(msg) => msg,
                _ => "Card Wi-Fi đang bận, không gửi được 802.11 Auth.",
            })
    }

    fn send_assoc_req(&mut self) -> Result<(), &'static str> {
        let mac = self.phy.mac_address();
        let seq = self.next_seq();
        let mut ssid_copy = [0u8; MAX_SSID_LEN];
        let s_len = self.current_ssid.as_bytes().len();
        ssid_copy[..s_len].copy_from_slice(self.current_ssid.as_bytes());

        let len = build_assoc_request(
            mac,
            self.current_bssid,
            &ssid_copy[..s_len],
            self.current_security,
            seq,
            &mut self.dot11_tx,
        )
        .ok_or("Lỗi tạo khung 802.11 Association Request.")?;
        self.phy
            .transmit_80211(&self.dot11_tx[..len])
            .map_err(|e| match e {
                NetError::Hardware(msg) => msg,
                _ => "Card Wi-Fi không gửi được 802.11 Assoc Request.",
            })
    }

    /// Tiến trình nền gọi ở mỗi chu kỳ `network::poll` để nhảy kênh quét sóng và xử lý timeout Auth/Assoc/WPA2.
    pub fn poll_mlme(&mut self, now_tick: u64) {
        // Với driver quét phần mềm (ath9k), `poll_scanned_network()` rút thẳng khung từ
        // RX ring và vứt mọi thứ không phải Beacon/ProbeResp — nên KHÔNG bao giờ gọi
        // `drain_scan_results()` khi đang Authenticating / Associating / HandshakingWpa2 /
        // Connected / Idle, vì nó sẽ nuốt mất khung Auth/Assoc/EAPOL/Data mà `receive()`
        // Chỉ drain_scan_results() khi đang Scanning; KHÔNG gọi khi Authenticating/Associating/
        // Connected để tránh nuốt mất khung Auth/Assoc/EAPOL mà receive() cần xử lý.
        if self.state == WifiState::Scanning {
            let _ = self.drain_scan_results();
        }

        // Tu dong ket noi lai sau Deauth/Disassoc tu AP (neu con lan thu va den thoi gian thu thu).
        // Chay truoc pump_mlme_rx de neu chuyen sang Authenticating thi luong Auth duoc xu ly ngay cung luc.
        if self.reconnect_retries_left > 0 && now_tick >= self.reconnect_next_tick {
            let _ = self.reconnect_attempt(now_tick);
        }

        // Bơm trực tiếp khung Management/EAPOL từ RX ring khi đang trong chuỗi kết nối,
        // giúp Auth -> Assoc -> WPA2 4-Way Handshake chạy ngay cả khi NetDevice::receive()
        // chưa được gọi (is_link_up() == false). Dùng lại các buffer có sẵn, không cấp phát
        // thêm trên stack.
        if matches!(
            self.state,
            WifiState::Authenticating | WifiState::Associating | WifiState::HandshakingWpa2
        ) {
            self.pump_mlme_rx(now_tick);
        }

        match self.state {
            WifiState::Scanning => {
                if self.phy.uses_firmware_scan() {
                    if self.scan_next_tick == 0 {
                        // Giới hạn an toàn ~7.5 giây (750 tick PIT 100 Hz) cho một lượt quét UMAC 2.4G + 5G.
                        self.scan_next_tick = now_tick.wrapping_add(750);
                    }
                    if !self.phy.is_firmware_scan_active() || now_tick >= self.scan_next_tick {
                        if self.scanned_count == 0 {
                            // UMAC scan hoàn thành nhưng không trả về danh sách BSS nào.
                            self.umac_empty_scans = self.umac_empty_scans.saturating_add(1);
                            if self.umac_empty_scans >= 2 {
                                // Fallback sang quét phần mềm từng kênh (Probe Request + Beacon/Probe Response)
                                // khi UMAC scan vonges lần hai vẫn không có kết quả.
                                self.phy.disable_firmware_scan();
                                self.umac_empty_scans = 0;
                                self.scan_chan_idx = 0;
                                self.scan_next_tick = now_tick;
                                self.current_channel = 1;
                                log_warn!("Wi-Fi: quét UMAC không trả kết quả, chuyển sang quét kênh phần mềm");
                                serial_println!(
                                    "[WIFI] UMAC scan không trả kết quả; fallback về quét kênh phần mềm"
                                );
                            } else {
                                // Gửi lại yêu cầu quét UMAC thay vì tắt firmware scan.
                                log_warn!("Wi-Fi: không tìm thấy mạng nào sau quét UMAC, thử lại");
                                self.scan_next_tick = now_tick.wrapping_add(750);
                                let _ = self.phy.restart_umac_scan();
                            }
                        } else {
                            self.umac_empty_scans = 0;
                            log_info!("Wi-Fi: tìm thấy {} mạng sau quét", self.scanned_count);
                            self.state = WifiState::Idle;
                        }
                    }
                } else if now_tick >= self.scan_next_tick {
                    let mut tuned_ch: Option<u8> = None;
                    while self.scan_chan_idx < DUAL_BAND_SCAN_CHANNELS.len() {
                        let ch = DUAL_BAND_SCAN_CHANNELS[self.scan_chan_idx];
                        self.scan_chan_idx += 1;
                        if self.phy.set_channel(ch).is_ok() {
                            tuned_ch = Some(ch);
                            break;
                        }
                    }
                    if let Some(ch) = tuned_ch {
                        self.current_channel = ch;
                        // Ở lại mỗi kênh ~450 ms (45 tick PIT 100 Hz) để đủ thời gian gửi
                        // Probe Request và chờ Beacon / Probe Response từ AP (beacon interval
                        // thông thường 100 ms, nên cần vài chu kỳ beacon trước khi sang kênh mới).
                        self.scan_next_tick = now_tick.wrapping_add(45);
                        let mac = self.phy.mac_address();
                        let seq = self.next_seq();
                        SWEEP_CHANNEL_TRIED.fetch_add(1, Ordering::Relaxed);
                        // Gửi 2 Probe Request trên mỗi kênh để tăng cơ hội nhận phản hồi.
                        for _ in 0..2 {
                            SWEEP_PROBE_SENT.fetch_add(1, Ordering::Relaxed);
                            serial_println!(
                                "[WIFI] Software sweep: tune channel {}, tx Probe Request",
                                ch
                            );
                            if let Some(n) = build_probe_request(mac, None, seq, &mut self.dot11_tx)
                            {
                                let _ = self.phy.transmit_80211(&self.dot11_tx[..n]);
                            }
                            #[cfg(not(test))]
                            let _ = crate::net::device::delay_ms(50);
                        }
                    } else {
                        self.state = WifiState::Idle;
                    }
                }
            }
            WifiState::Authenticating => {
                if self.mlme_deadline_tick != 0 && now_tick >= self.mlme_deadline_tick {
                    if self.mlme_retries_left > 0 {
                        self.mlme_retries_left -= 1;
                        if let Err(e) = self.send_auth_seq1() {
                            self.state = WifiState::Failed(e);
                        } else {
                            self.mlme_deadline_tick = now_tick.wrapping_add(80);
                        }
                    } else {
                        self.state = WifiState::Failed("Quá thời gian chờ phản hồi 802.11 Auth.");
                    }
                }
            }
            WifiState::Associating => {
                if self.mlme_deadline_tick != 0 && now_tick >= self.mlme_deadline_tick {
                    if self.mlme_retries_left > 0 {
                        self.mlme_retries_left -= 1;
                        if let Err(e) = self.send_assoc_req() {
                            self.state = WifiState::Failed(e);
                        } else {
                            self.mlme_deadline_tick = now_tick.wrapping_add(80);
                        }
                    } else {
                        self.state =
                            WifiState::Failed("Quá thời gian chờ phản hồi 802.11 Association.");
                    }
                }
            }
            WifiState::HandshakingWpa2 => {
                if self.mlme_deadline_tick != 0 && now_tick >= self.mlme_deadline_tick {
                    self.state =
                        WifiState::Failed("Quá thời gian bắt tay mật khẩu WPA2 (4-Way Handshake).");
                }
            }
            WifiState::Connected => {
                // Phát khung 802.11 Null Data (PM=0) mỗi ~5 giây (500 tick PIT 100 Hz)
                // để giữ phiên Associated luôn sống trên các hệ thống Router / Wi-Fi Mesh.
                if self.keepalive_next_tick == 0 {
                    self.keepalive_next_tick = now_tick.wrapping_add(500);
                } else if now_tick >= self.keepalive_next_tick {
                    self.keepalive_next_tick = now_tick.wrapping_add(500);
                    if self.current_bssid != [0; 6] {
                        let mac = self.phy.mac_address();
                        let seq = self.next_seq();
                        if let Some(n) =
                            build_null_data(mac, self.current_bssid, seq, &mut self.dot11_tx)
                        {
                            let _ = self.phy.transmit_80211(&self.dot11_tx[..n]);
                        }
                    }
                }
                // Da ket noi lai thanh cong: huy bo viec tu dong ket noi lai dang cho (neu co).
                self.reconnect_retries_left = 0;
            }
            _ => {}
        }
    }

    fn handle_rx_management(&mut self, subtype: u8, len: usize, now_tick: u64) {
        self.mgmt_rx_count += 1;
        let rssi = self.phy.last_rx_rssi_dbm();

        match subtype {
            MGMT_SUBTYPE_BEACON | MGMT_SUBTYPE_PROBE_RESP => {
                let phy_ch = self.phy.last_rx_channel();
                let fallback_ch = if phy_ch != 0 {
                    phy_ch
                } else {
                    self.current_channel
                };
                if let Some(net) =
                    parse_beacon_or_probe_resp(&self.dot11_rx[..len], fallback_ch, rssi)
                {
                    SWEEP_BEACON_SEEN.fetch_add(1, Ordering::Relaxed);
                    serial_println!(
                        "[WIFI] RX Beacon/ProbeResp ch={} ssid={} rssi={} bssid={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                        net.channel,
                        net.ssid.as_str(),
                        net.rssi_dbm,
                        net.bssid[0], net.bssid[1], net.bssid[2], net.bssid[3], net.bssid[4], net.bssid[5]
                    );
                    self.upsert_scanned(net);
                } else {
                    serial_println!(
                        "[WIFI] RX Beacon/ProbeResp ch={} parse failed",
                        fallback_ch
                    );
                }
            }
            MGMT_SUBTYPE_AUTH if self.state == WifiState::Authenticating => {
                if let Some(status) = parse_auth_seq2(&self.dot11_rx[..len], self.current_bssid) {
                    log_info!("[WIFI] Nhan Auth seq2 status={} ch={}", status, self.current_channel);
                    if status == 0 {
                        if self.send_assoc_req().is_ok() {
                            self.state = WifiState::Associating;
                            self.mlme_retries_left = 3;
                            self.mlme_deadline_tick = now_tick.wrapping_add(80);
                        } else {
                            self.state = WifiState::Failed("Không gửi được 802.11 Assoc Request.");
                        }
                    } else {
                        self.state = WifiState::Failed("Access Point từ chối 802.11 Auth.");
                    }
                } else {
                    log_warn!("[WIFI] Bo qua Auth len={} st={}", len, self.dot11_rx[0]);
                }
            }
            MGMT_SUBTYPE_ASSOC_RESP if self.state == WifiState::Associating => {
                if let Some((status, aid)) =
                    parse_assoc_response(&self.dot11_rx[..len], self.current_bssid)
                {
                    log_info!("[WIFI] Nhan AssocResp status={} aid={}", status, aid);
                    if status == 0 {
                        self.phy.on_associated(self.current_bssid, aid);
                        if self.current_security == WifiSecurity::Open {
                            self.state = WifiState::Connected;
                        } else {
                            let sta_mac = self.phy.mac_address();
                            self.wpa2_hs = Some(Wpa2Handshake::new(
                                self.pmk,
                                sta_mac,
                                self.current_bssid,
                                now_tick ^ ((self.tx_seq as u64) << 16) ^ 0x8265_CAFE,
                            ));
                            self.state = WifiState::HandshakingWpa2;
                            self.mlme_deadline_tick = now_tick.wrapping_add(500);
                        }
                    } else {
                        self.state = WifiState::Failed("Access Point từ chối 802.11 Association.");
                    }
                }
            }
            MGMT_SUBTYPE_DEAUTH | MGMT_SUBTYPE_DISASSOC => {
                if matches!(
                    self.state,
                    WifiState::Associating | WifiState::HandshakingWpa2 | WifiState::Connected
                ) && len >= 16
                    && self.dot11_rx[10..16] == self.current_bssid
                {
                    let my_mac = self.phy.mac_address();
                    let da = &self.dot11_rx[4..10];
                    let sa = &self.dot11_rx[10..16];
                    // Chap chuan neu Addr2 == BSSID va (Addr1 == MAC cua may hoac khoi truyen).
                    let bcast = [0xFFu8; 6];
                    let da_ok = da == my_mac.as_slice() || da == bcast.as_slice();
                    let reason = if len >= 26 {
                        u16::from_le_bytes([self.dot11_rx[24], self.dot11_rx[25]])
                    } else {
                        0
                    };
                    let was_connected = self.state == WifiState::Connected;
                    if !da_ok {
                        // Khung Deauth/Disassoc tu AP khac hoac DA khong phai may/bo qua: bo qua va canh bao.
                        let mut da_buf = [0u8; 18];
                        let mut sa_buf = [0u8; 18];
                        let da_n = fmt_mac(&mut da_buf, da);
                        let sa_n = fmt_mac(&mut sa_buf, sa);
                        log_warn!(
                            "[WIFI] Bo qua Deauth/Disassoc da={} sa={} reason={} khong trung khop",
                            core::str::from_utf8(&da_buf[..da_n]).unwrap_or("?"),
                            core::str::from_utf8(&sa_buf[..sa_n]).unwrap_or("?"),
                            reason
                        );
                    } else if was_connected {
                        // AP yeu cau ngat ket noi va nguoi dung khong chu dong bam ngat:
                        // tu dong ket noi lai sau mot khoang tre (1-2s), gioi han so lan thu.
                        log_warn!(
                            "[WIFI] Nhan Deauth/Disassoc tu AP reason={}, bo ngat ket noi, se ket noi lai",
                            reason
                        );
                        self.wpa2_hs = None;
                        self.wpa2_keys = None;
                        self.state = WifiState::Failed("Access Point đã ngắt kết nối (Deauth).");
                        self.reconnect_retries_left = RECONNECT_MAX_RETRIES;
                        self.reconnect_next_tick = now_tick.wrapping_add(RECONNECT_DELAY_TICKS);
                    } else {
                        log_warn!(
                            "[WIFI] Nhan Deauth/Disassoc tu AP reason={}, bo ngat ket noi",
                            reason
                        );
                        self.wpa2_hs = None;
                        self.wpa2_keys = None;
                        self.state = WifiState::Failed("Access Point đã ngắt kết nối (Deauth).");
                    }
                }
            }
            _ => {}
        }
    }

    /// Đọc và xử lý trực tiếp khung Management/EAPOL từ RX ring trong `poll_mlme()`,
    /// giúp chuỗi Auth -> Assoc -> WPA2 4-Way Handshake chạy ngay cả khi `NetDevice::receive()`
    /// chưa được gọi (`is_link_up() == false`). Dùng lại các bộ đệm có sẵn
    /// (`self.dot11_rx`, `self.rx_eth_scratch`, `self.eapol_rx_eth`), không cấp phát thêm
    /// trên stack. Dừng sớm khi RX ring trống (`NetError::WouldBlock`). Tối đa 32 khung mỗi lượt.
    fn pump_mlme_rx(&mut self, now_tick: u64) {
        for _ in 0..32 {
            let dot11_len = match self.phy.receive_80211(&mut self.dot11_rx) {
                Ok(n) => n,
                Err(NetError::WouldBlock) => return,
                Err(NetError::Hardware(msg)) => {
                    self.state = WifiState::Failed(msg);
                    return;
                }
                Err(_) => continue,
            };
            let kind = classify_dot11(&self.dot11_rx[..dot11_len]);

            match kind {
                Dot11FrameKind::Management { subtype } => {
                    self.handle_rx_management(subtype, dot11_len, now_tick);
                }
                Dot11FrameKind::Control { .. } | Dot11FrameKind::Invalid => {
                    continue;
                }
                Dot11FrameKind::Data { protected, .. } => {
                    if self.state != WifiState::Connected
                        && self.state != WifiState::HandshakingWpa2
                    {
                        continue;
                    }

                    let clear_slice: &[u8] = if protected {
                        let Some(keys) = self.wpa2_keys.as_ref() else {
                            continue;
                        };
                        let is_group = (self.dot11_rx[4] & 1) != 0;
                        let key = if is_group && keys.has_gtk {
                            &keys.gtk
                        } else {
                            &keys.ptk.tk
                        };
                        let Ok((clear_len, _pn)) = ccmp_decrypt_dot11(
                            key,
                            &self.dot11_rx[..dot11_len],
                            &mut self.dot11_rx_clear,
                        ) else {
                            continue;
                        };
                        &self.dot11_rx_clear[..clear_len]
                    } else {
                        &self.dot11_rx[..dot11_len]
                    };

                    let expected_bssid =
                        (self.current_bssid != [0; 6]).then_some(self.current_bssid);

                    match dot11_to_ether(clear_slice, expected_bssid, &mut self.rx_eth_scratch) {
                        Ok(eth_len) => {
                            let ethertype = u16::from_be_bytes([
                                self.rx_eth_scratch[12],
                                self.rx_eth_scratch[13],
                            ]);
                            if ethertype == ETH_P_PAE && eth_len <= self.eapol_rx_eth.len() {
                                self.eapol_rx_eth[..eth_len]
                                    .copy_from_slice(&self.rx_eth_scratch[..eth_len]);
                                let _ = self.handle_eapol_frame(eth_len);
                            }
                        }
                        Err(_) => continue,
                    }
                }
            }
        }
    }

    fn handle_eapol_frame(&mut self, eth_len: usize) -> bool {
        if eth_len < 18 {
            return false;
        }
        let ethertype = u16::from_be_bytes([self.eapol_rx_eth[12], self.eapol_rx_eth[13]]);
        if ethertype != ETH_P_PAE {
            return false;
        }
        let Some(mut hs) = self.wpa2_hs else {
            return true; // Tiêu thụ khung EAPOL lẻ khi chưa ở pha handshake
        };

        let step = hs.process_eapol_ether(&self.eapol_rx_eth[..eth_len], &mut self.eapol_tx_eth);
        self.wpa2_hs = Some(hs);

        match step {
            EapolStepResult::Ignored => {}
            EapolStepResult::SentMessage2 { reply_eth_len } => {
                log_info!("[WIFI] EAPOL gui Msg 2/4 len={}", reply_eth_len);
                let seq = self.next_seq();
                if let Ok(dlen) = ether_to_dot11(
                    &self.eapol_tx_eth[..reply_eth_len],
                    self.current_bssid,
                    seq,
                    self.qos_tid,
                    &mut self.dot11_tx,
                ) {
                    let _ = self.phy.transmit_80211(&self.dot11_tx[..dlen]);
                }
            }
            EapolStepResult::Completed {
                reply_eth_len,
                keys,
            } => {
                // Theo chuẩn IEEE 802.11i, EAPOL Msg 4/4 lần đầu phải phát không mã hóa trước khi bật khóa PTK!
                let seq = self.next_seq();
                if let Ok(dlen) = ether_to_dot11(
                    &self.eapol_tx_eth[..reply_eth_len],
                    self.current_bssid,
                    seq,
                    self.qos_tid,
                    &mut self.dot11_tx,
                ) {
                    let _ = self.phy.transmit_80211(&self.dot11_tx[..dlen]);
                }
                log_info!("[WIFI] EAPOL Msg 4/4 xong, ket noi WPA2 da duoc");
                // Msg 3/4 phát lại (retransmit): KHÔNG đặt lại PN CCMP, nếu không AP sẽ
                // coi các gói kế tiếp là replay và bỏ (DHCP ACK không bao giờ về).
                if self.wpa2_keys.is_none() {
                    self.ccmp_tx_pn = 1;
                }
                self.wpa2_keys = Some(keys);
                self.state = WifiState::Connected;
            }
            EapolStepResult::GroupKeyUpdated {
                reply_eth_len,
                gtk,
                gtk_key_id,
                has_gtk,
            } => {
                log_info!("[WIFI] Group Key Handshake: cap nhat GTK id={}", gtk_key_id);
                if let Some(k) = self.wpa2_keys.as_mut() {
                    if has_gtk {
                        k.gtk = gtk;
                        k.gtk_key_id = gtk_key_id;
                        k.has_gtk = true;
                    }
                }
                let seq = self.next_seq();
                if let Ok(dlen) = ether_to_dot11(
                    &self.eapol_tx_eth[..reply_eth_len],
                    self.current_bssid,
                    seq,
                    self.qos_tid,
                    &mut self.dot11_tx,
                ) {
                    // Group Msg 2/2 phải được mã hóa CCMP bằng PTK (PTK đã cài xong).
                    if let (Some(keys), false) = (self.wpa2_keys.as_ref(), self.phy.uses_hw_ccmp()) {
                        let pn = self.ccmp_tx_pn;
                        if let Ok(enc) = ccmp_encrypt_dot11(
                            &keys.ptk.tk,
                            pn,
                            0,
                            &self.dot11_tx[..dlen],
                            &mut self.dot11_tx_ccmp,
                        ) {
                            let _ = self.phy.transmit_80211(&self.dot11_tx_ccmp[..enc]);
                            self.ccmp_tx_pn = pn.wrapping_add(1);
                        }
                    } else {
                        let _ = self.phy.transmit_80211(&self.dot11_tx[..dlen]);
                    }
                }
            }
            EapolStepResult::Failed(reason) => {
                log_warn!("[WIFI] EAPOL that bai: {}", reason);
                self.wpa2_hs = None;
                self.wpa2_keys = None;
                self.state = WifiState::Failed(reason);
            }
        }
        true
    }

    /// Thiết lập trực tiếp trạng thái đã kết nối tới một AP Open (hoặc phục vụ kiểm thử nhanh).
    pub fn mark_connected(
        &mut self,
        ssid: Ssid,
        bssid: [u8; 6],
        channel: u8,
        qos_tid: Option<u8>,
    ) -> Result<(), NetError> {
        if self.phy.needs_firmware() {
            return Err(NetError::Hardware("Chưa nạp firmware Wi-Fi."));
        }
        self.phy.set_channel(channel)?;
        self.current_ssid = ssid;
        self.current_bssid = bssid;
        self.current_channel = channel;
        self.current_security = WifiSecurity::Open;
        self.qos_tid = qos_tid;
        self.wpa2_hs = None;
        self.wpa2_keys = None;
        self.state = WifiState::Connected;
        Ok(())
    }

    /// Ngắt kết nối khỏi Access Point hiện tại (phát khung Deauth lịch sự nếu đang kết nối).
    pub fn disconnect(&mut self) {
        // Phát khung Deauth TRƯỚC khi dọn ngữ cảnh trạm (theo if_iwx.c iwx_deauth):
        // cần ngữ cảnh trạm/PHY/MAC/STA còn hoạt động để truyền khung đi.
        if matches!(
            self.state,
            WifiState::Connected | WifiState::HandshakingWpa2 | WifiState::Associating
        ) && self.current_bssid != [0; 6]
        {
            let mac = self.phy.mac_address();
            let seq = self.next_seq();
            if let Some(n) = build_deauth(mac, self.current_bssid, 3, seq, &mut self.dot11_tx) {
                let _ = self.phy.transmit_80211(&self.dot11_tx[..n]);
            }
        }
        // Sau khi đã gửi Deauth (nếu có), dọn ngữ cảnh trạm/PHY/MAC/STA cũ.
        self.phy.clear_station_context();

        self.current_bssid = [0; 6];
        self.current_ssid = Ssid::EMPTY;
        self.current_channel = 0;
        self.qos_tid = None;
        self.wpa2_hs = None;
        self.wpa2_keys = None;
        self.keepalive_next_tick = 0;
        // Nguoi dung chu dong ngat ket noi: huy bo viec tu dong ket noi lai neu dang cho.
        self.reconnect_retries_left = 0;
        self.reconnect_next_tick = 0;
        if !self.phy.needs_firmware() {
            self.state = WifiState::Idle;
        }
    }

    /// Thu ket noi lai den AP hien tai sau Deauth/Disassoc. PMK da duoc tinh luu trong
    /// `self.pmk`, nen KHONG can nhap lai mat khau. Chi gui Auth (Seq 1) va chuyen sang
    /// Authenticating; cac buoc tiep theo (Assoc, 4-Way Handshake) duoc xu ly bang poll_mlme.
    /// Tra ve Ok neu da bat dau chuoi Auth moi; Err neu het lan thu / khong co BSSID / that bao gui Auth.
    fn reconnect_attempt(&mut self, now_tick: u64) -> Result<(), &'static str> {
        if self.reconnect_retries_left == 0 {
            self.state = WifiState::Failed("Het lan thu ket noi lai sau Deauth/Disassoc tu AP.");
            return Err("Het lan thu ket noi lai.");
        }
        if self.current_bssid == [0; 6] {
            self.reconnect_retries_left = 0;
            self.state = WifiState::Failed("Khong co BSSID de ket noi lai.");
            return Err("Khong co BSSID de ket noi lai.");
        }
        self.reconnect_retries_left -= 1;
        if self.phy.prepare_station_context(self.current_bssid, self.current_channel).is_err() {
            self.reconnect_next_tick = now_tick.wrapping_add(RECONNECT_DELAY_TICKS);
            return Err("Khong the khoi phuc Station Context de ket noi lai.");
        }
        if let Err(e) = self.send_auth_seq1() {
            self.reconnect_next_tick = now_tick.wrapping_add(RECONNECT_DELAY_TICKS);
            return Err(e);
        }
        self.state = WifiState::Authenticating;
        self.mlme_retries_left = 3;
        self.mlme_deadline_tick = now_tick.wrapping_add(80);
        if self.reconnect_retries_left > 0 {
            self.reconnect_next_tick = now_tick.wrapping_add(RECONNECT_DELAY_TICKS);
        }
        let mut bssid_buf = [0u8; 18];
        let bssid_n = fmt_mac(&mut bssid_buf, &self.current_bssid);
        log_info!(
            "[WIFI] Tu dong ket noi lai ch={} bssid={} con_lan={}",
            self.current_channel,
            core::str::from_utf8(&bssid_buf[..bssid_n]).unwrap_or("?"),
            self.reconnect_retries_left
        );
        Ok(())
    }
}

impl<P: WifiPhy> NetDevice for WifiNetAdapter<P> {
    fn driver_name(&self) -> &'static str {
        self.phy.driver_name()
    }

    fn mac_address(&self) -> [u8; 6] {
        self.phy.mac_address()
    }

    fn is_link_up(&self) -> bool {
        self.state == WifiState::Connected
    }

    fn stop(&mut self, dev: PciHandle) {
        self.disconnect();
        self.phy.stop_hw(dev);
    }

    fn transmit(&mut self, eth_frame: &[u8]) -> Result<(), NetError> {
        if self.state != WifiState::Connected {
            return Err(NetError::LinkDown);
        }
        let seq = self.next_seq();
        let dot11_len = ether_to_dot11(
            eth_frame,
            self.current_bssid,
            seq,
            self.qos_tid,
            &mut self.dot11_tx,
        )
        .map_err(|_| NetError::InvalidFrame)?;

        if let (Some(keys), false) = (self.wpa2_keys.as_ref(), self.phy.uses_hw_ccmp()) {
            let pn = self.ccmp_tx_pn;
            let enc_len = ccmp_encrypt_dot11(
                &keys.ptk.tk,
                pn,
                0,
                &self.dot11_tx[..dot11_len],
                &mut self.dot11_tx_ccmp,
            )
            .map_err(|_| NetError::InvalidFrame)?;
            self.phy.transmit_80211(&self.dot11_tx_ccmp[..enc_len])?;
            self.ccmp_tx_pn = pn.wrapping_add(1);
        } else {
            self.phy.transmit_80211(&self.dot11_tx[..dot11_len])?;
        }

        self.tx_ok += 1;
        pcnet::note_tx();
        Ok(())
    }

    fn receive(&mut self, eth_out: &mut [u8]) -> Result<usize, NetError> {
        #[cfg(not(test))]
        let now_tick = crate::timer::ticks();
        #[cfg(test)]
        let now_tick = 100u64;

        for _ in 0..32 {
            let dot11_len = self.phy.receive_80211(&mut self.dot11_rx)?;
            let kind = classify_dot11(&self.dot11_rx[..dot11_len]);

            match kind {
                Dot11FrameKind::Management { subtype } => {
                    self.handle_rx_management(subtype, dot11_len, now_tick);
                    continue;
                }
                Dot11FrameKind::Control { .. } | Dot11FrameKind::Invalid => {
                    continue;
                }
                Dot11FrameKind::Data { protected, .. } => {
                    if self.state != WifiState::Connected
                        && self.state != WifiState::HandshakingWpa2
                    {
                        continue;
                    }

                    let clear_slice: &[u8] = if protected {
                        let Some(keys) = self.wpa2_keys.as_ref() else {
                            continue;
                        };
                        let is_group = (self.dot11_rx[4] & 1) != 0;
                        let key = if is_group && keys.has_gtk {
                            &keys.gtk
                        } else {
                            &keys.ptk.tk
                        };
                        let Ok((clear_len, _pn)) = ccmp_decrypt_dot11(
                            key,
                            &self.dot11_rx[..dot11_len],
                            &mut self.dot11_rx_clear,
                        ) else {
                            continue;
                        };
                        &self.dot11_rx_clear[..clear_len]
                    } else {
                        // Khi đã kết nối mạng WPA2, chỉ chấp nhận khung không mã hóa nếu là EAPOL (0x888E).
                        &self.dot11_rx[..dot11_len]
                    };

                    let expected_bssid =
                        (self.current_bssid != [0; 6]).then_some(self.current_bssid);

                    // Bóc thử ra khung Ethernet tạm (trong struct, 0 byte stack) để kiểm tra EAPOL (0x888E).
                    match dot11_to_ether(clear_slice, expected_bssid, &mut self.rx_eth_scratch) {
                        Ok(eth_len) => {
                            let ethertype = u16::from_be_bytes([
                                self.rx_eth_scratch[12],
                                self.rx_eth_scratch[13],
                            ]);
                            if ethertype == ETH_P_PAE && eth_len <= self.eapol_rx_eth.len() {
                                self.eapol_rx_eth[..eth_len]
                                    .copy_from_slice(&self.rx_eth_scratch[..eth_len]);
                                let _ = self.handle_eapol_frame(eth_len);
                                continue;
                            }
                            if self.current_security == WifiSecurity::Wpa2Psk
                                && !protected
                                && !self.phy.uses_hw_ccmp()
                            {
                                // Chặn gói dữ liệu giả mạo không mã hóa trên kết nối WPA2.
                                continue;
                            }
                            if self.state != WifiState::Connected {
                                continue;
                            }
                            if eth_out.len() < eth_len {
                                return Err(NetError::InvalidFrame);
                            }
                            eth_out[..eth_len].copy_from_slice(&self.rx_eth_scratch[..eth_len]);
                            self.rx_ok += 1;
                            if self.is_link_up() {
                                pcnet::note_rx();
                            }
                            return Ok(eth_len);
                        }
                        Err(FrameConvertError::NullDataFrame | FrameConvertError::BssidMismatch) => {
                            continue;
                        }
                        Err(_) => return Err(NetError::InvalidFrame),
                    }
                }
            }
        }
        Err(NetError::WouldBlock)
    }

    fn rx_packets(&self) -> u64 {
        self.rx_ok
    }

    fn tx_packets(&self) -> u64 {
        self.tx_ok
    }
}

/// Tính checksum 16-bit bắt buộc cho 10 từ DMA đầu của `struct ar9003_txc` (`ar9003_calc_ptr_chksum`).
pub const fn ar9003_ptr_checksum_words(words: &[u32; 10]) -> u16 {
    let mut sum = 0u32;
    let mut i = 0;
    while i < 10 {
        sum = sum.wrapping_add(words[i]);
        i += 1;
    }
    (((sum & 0xFFFF) + (sum >> 16)) & 0xFFFF) as u16
}

/// Tính hệ số tổng hợp tần số `channelSel` 2.4 GHz (40 MHz refclk, `div = 120`) của Qualcomm AR9485.
pub const fn ar9485_channel_sel_2g(freq_mhz: u32) -> u32 {
    let div = 120u32;
    let chan_int = (freq_mhz * 4) / div;
    let chan_frac = (((freq_mhz * 4) % div) * 0x20000) / div;
    (chan_int << 17) | chan_frac
}

/// Tính hệ số tổng hợp tần số `CHANSEL_2G` (`(freq * 0x10000) / 15`) của họ Qualcomm AR9002 (`AR9280/AR9285/AR9287`).
pub const fn ar9002_channel_sel_2g(freq_mhz: u32) -> u32 {
    (freq_mhz * 0x10000) / 15
}

/// Giải mã thanh ghi `AR_SREV (0x4020)` thành `(mac_version, mac_rev)` khớp `ath9k_hw_read_revisions`.
pub const fn decode_ath9k_srev_pair(srev: u32) -> (u32, u32) {
    if (srev & 0xFF) == 0xFF {
        ((srev & 0xFFFC_0000) >> 12, (srev >> 8) & 0x0F)
    } else {
        ((srev >> 4) & 0x0F, srev & 0x07)
    }
}

/// Bộ điều hợp phần cứng Wi-Fi PCIe đa hãng (Intel `iwlwifi` Gen 1/Gen 2 + Qualcomm Atheros `ath9k`).
#[cfg(not(test))]
pub enum AnyWifiCard {
    Intel(iwlwifi::IwlWifiCard),
    IntelGen2(iwlwifi_gen2::IwlWifiGen2Card),
    IntelGen3(iwlwifi_gen3::IwlWifiGen3Card),
    Atheros(ath9k::Ath9kCard),
}

#[cfg(not(test))]
impl AnyWifiCard {
    pub fn pci_dev(&self) -> PciHandle {
        match self {
            Self::Intel(c) => c.pci_dev,
            Self::IntelGen2(c) => c.pci_dev,
            Self::IntelGen3(c) => c.pci_dev,
            Self::Atheros(c) => c.pci_dev,
        }
    }

    pub fn vendor_id(&self) -> u16 {
        match self {
            Self::Intel(c) => c.vendor_id,
            Self::IntelGen2(c) => c.vendor_id,
            Self::IntelGen3(c) => c.vendor_id,
            Self::Atheros(c) => c.vendor_id,
        }
    }

    pub fn device_id(&self) -> u16 {
        match self {
            Self::Intel(c) => c.device_id,
            Self::IntelGen2(c) => c.device_id,
            Self::IntelGen3(c) => c.device_id,
            Self::Atheros(c) => c.device_id,
        }
    }

    pub fn hw_rev(&self) -> u32 {
        match self {
            Self::Intel(c) => c.hw_rev,
            Self::IntelGen2(c) => c.hw_rev,
            Self::IntelGen3(c) => c.hw_rev,
            Self::Atheros(c) => c.srev,
        }
    }

    pub fn model_label(&self) -> &'static str {
        match self {
            Self::Intel(c) => c.family.label(),
            Self::IntelGen2(c) => c.family.label(),
            Self::IntelGen3(c) => c.family.label(),
            Self::Atheros(c) => c.model_label(),
        }
    }

    pub fn bringup_stage(&self) -> iwlwifi::IwlBringupStage {
        match self {
            Self::Intel(c) => c.stage,
            Self::IntelGen2(c) => match c.stage {
                iwlwifi_gen2::IwlGen2BringupStage::HwInitialized
                | iwlwifi_gen2::IwlGen2BringupStage::FirmwareStaged
                | iwlwifi_gen2::IwlGen2BringupStage::CpuStarted => {
                    iwlwifi::IwlBringupStage::AwaitingFirmware
                }
                iwlwifi_gen2::IwlGen2BringupStage::FirmwareAlive
                | iwlwifi_gen2::IwlGen2BringupStage::RuntimeReady => {
                    iwlwifi::IwlBringupStage::FirmwareAlive
                }
                iwlwifi_gen2::IwlGen2BringupStage::RfKillBlocked => {
                    iwlwifi::IwlBringupStage::RfKillBlocked
                }
                iwlwifi_gen2::IwlGen2BringupStage::HardwareInitFailed(msg)
                | iwlwifi_gen2::IwlGen2BringupStage::FirmwareLoadFailed(msg) => {
                    iwlwifi::IwlBringupStage::FirmwareLoadFailed(msg)
                }
            },
            Self::IntelGen3(c) => match c.stage {
                iwlwifi_gen3::IwlGen3BringupStage::HwInitialized
                | iwlwifi_gen3::IwlGen3BringupStage::FirmwareStaged
                | iwlwifi_gen3::IwlGen3BringupStage::CpuStarted => {
                    iwlwifi::IwlBringupStage::AwaitingFirmware
                }
                iwlwifi_gen3::IwlGen3BringupStage::FirmwareAlive
                | iwlwifi_gen3::IwlGen3BringupStage::RuntimeReady => {
                    iwlwifi::IwlBringupStage::FirmwareAlive
                }
                iwlwifi_gen3::IwlGen3BringupStage::RfKillBlocked => {
                    iwlwifi::IwlBringupStage::RfKillBlocked
                }
                iwlwifi_gen3::IwlGen3BringupStage::HardwareInitFailed(msg)
                | iwlwifi_gen3::IwlGen3BringupStage::FirmwareLoadFailed(msg) => {
                    iwlwifi::IwlBringupStage::FirmwareLoadFailed(msg)
                }
            },
            Self::Atheros(c) => match c.stage {
                ath9k::AthBringupStage::RadioReady => iwlwifi::IwlBringupStage::DirectHardwareReady,
                ath9k::AthBringupStage::RfKillBlocked => iwlwifi::IwlBringupStage::RfKillBlocked,
                ath9k::AthBringupStage::UnsupportedGeneration(msg)
                | ath9k::AthBringupStage::HardwareInitFailed(msg) => {
                    iwlwifi::IwlBringupStage::FirmwareLoadFailed(msg)
                }
            },
        }
    }

    pub fn loaded_fw_file(&self) -> &'static str {
        match self {
            Self::Intel(c) => c.loaded_fw_name,
            Self::IntelGen2(c) => c.loaded_fw_name,
            Self::IntelGen3(c) => c.loaded_fw_name,
            Self::Atheros(_) => "",
        }
    }

    pub fn expected_fw_file(&self) -> &'static str {
        match self {
            Self::Intel(c) => c
                .family
                .firmware_candidates()
                .first()
                .copied()
                .unwrap_or(""),
            Self::IntelGen2(c) => c
                .family
                .firmware_candidates()
                .first()
                .copied()
                .unwrap_or(""),
            Self::IntelGen3(c) => c
                .family
                .firmware_candidates()
                .first()
                .copied()
                .unwrap_or(""),
            Self::Atheros(_) => "",
        }
    }

    pub fn needs_vfs_firmware_scan(&self) -> bool {
        matches!(
            self,
            Self::Intel(c)
                if c.stage == iwlwifi::IwlBringupStage::AwaitingFirmware && c.loaded_fw_name.is_empty()
        ) || matches!(
            self,
            Self::IntelGen2(c)
                if c.stage != iwlwifi_gen2::IwlGen2BringupStage::RuntimeReady
                    && c.loaded_fw_name.is_empty()
        ) || matches!(
            self,
            Self::IntelGen3(c)
                if c.stage != iwlwifi_gen3::IwlGen3BringupStage::RuntimeReady
                    && c.loaded_fw_name.is_empty()
        )
    }

    pub fn load_and_boot_from_vfs(
        &mut self,
        vfs: &mut crate::vfs::Vfs,
    ) -> Result<&'static str, &'static str> {
        match self {
            Self::Intel(c) => c.load_and_boot_from_vfs(vfs),
            Self::IntelGen2(c) => c.load_and_boot_from_vfs(vfs),
            Self::IntelGen3(c) => c.load_and_boot_from_vfs(vfs),
            Self::Atheros(c) => match c.stage {
                ath9k::AthBringupStage::RadioReady => Ok("ath9k"),
                ath9k::AthBringupStage::RfKillBlocked => {
                    Err("Công tắc phần cứng RF-Kill đang khóa Wi-Fi Qualcomm.")
                }
                ath9k::AthBringupStage::UnsupportedGeneration(msg)
                | ath9k::AthBringupStage::HardwareInitFailed(msg) => Err(msg),
            },
        }
    }
}

#[cfg(not(test))]
impl WifiPhy for AnyWifiCard {
    fn driver_name(&self) -> &'static str {
        match self {
            Self::Intel(c) => c.driver_name(),
            Self::IntelGen2(c) => c.driver_name(),
            Self::IntelGen3(c) => c.driver_name(),
            Self::Atheros(c) => c.driver_name(),
        }
    }

    fn mac_address(&self) -> [u8; 6] {
        match self {
            Self::Intel(c) => c.mac_address(),
            Self::IntelGen2(c) => c.mac_address(),
            Self::IntelGen3(c) => c.mac_address(),
            Self::Atheros(c) => c.mac_address(),
        }
    }

    fn needs_firmware(&self) -> bool {
        match self {
            Self::Intel(c) => c.needs_firmware(),
            Self::IntelGen2(c) => c.needs_firmware(),
            Self::IntelGen3(c) => c.needs_firmware(),
            Self::Atheros(c) => c.needs_firmware(),
        }
    }

    fn firmware_candidates(&self) -> &'static [&'static str] {
        match self {
            Self::Intel(c) => c.firmware_candidates(),
            Self::IntelGen2(c) => c.firmware_candidates(),
            Self::IntelGen3(c) => c.firmware_candidates(),
            Self::Atheros(c) => c.firmware_candidates(),
        }
    }

    fn load_firmware(&mut self, image: &[u8]) -> Result<(), NetError> {
        match self {
            Self::Intel(c) => c.load_firmware(image),
            Self::IntelGen2(c) => c.load_firmware(image),
            Self::IntelGen3(c) => c.load_firmware(image),
            Self::Atheros(c) => c.load_firmware(image),
        }
    }

    fn start_scan(&mut self) -> Result<(), NetError> {
        match self {
            Self::Intel(c) => c.start_scan(),
            Self::IntelGen2(c) => c.start_scan(),
            Self::IntelGen3(c) => c.start_scan(),
            Self::Atheros(c) => c.start_scan(),
        }
    }

    fn poll_scanned_network(&mut self) -> Option<ScannedNetwork> {
        match self {
            Self::Intel(c) => c.poll_scanned_network(),
            Self::IntelGen2(c) => c.poll_scanned_network(),
            Self::IntelGen3(c) => c.poll_scanned_network(),
            Self::Atheros(c) => c.poll_scanned_network(),
        }
    }

    fn set_channel(&mut self, channel: u8) -> Result<(), NetError> {
        match self {
            Self::Intel(c) => c.set_channel(channel),
            Self::IntelGen2(c) => c.set_channel(channel),
            Self::IntelGen3(c) => c.set_channel(channel),
            Self::Atheros(c) => c.set_channel(channel),
        }
    }

    fn transmit_80211(&mut self, dot11_frame: &[u8]) -> Result<(), NetError> {
        match self {
            Self::Intel(c) => c.transmit_80211(dot11_frame),
            Self::IntelGen2(c) => c.transmit_80211(dot11_frame),
            Self::IntelGen3(c) => c.transmit_80211(dot11_frame),
            Self::Atheros(c) => c.transmit_80211(dot11_frame),
        }
    }

    fn receive_80211(&mut self, buf: &mut [u8]) -> Result<usize, NetError> {
        match self {
            Self::Intel(c) => c.receive_80211(buf),
            Self::IntelGen2(c) => c.receive_80211(buf),
            Self::IntelGen3(c) => c.receive_80211(buf),
            Self::Atheros(c) => c.receive_80211(buf),
        }
    }

    fn stop_hw(&mut self, dev: PciHandle) {
        match self {
            Self::Intel(c) => c.stop_hw(dev),
            Self::IntelGen2(c) => c.stop_hw(dev),
            Self::IntelGen3(c) => c.stop_hw(dev),
            Self::Atheros(c) => c.stop_hw(dev),
        }
    }

    fn last_rx_rssi_dbm(&self) -> i8 {
        match self {
            Self::Intel(c) => c.last_rx_rssi_dbm(),
            Self::IntelGen2(c) => c.last_rx_rssi_dbm(),
            Self::IntelGen3(c) => c.last_rx_rssi_dbm(),
            Self::Atheros(c) => c.last_rx_rssi_dbm(),
        }
    }

    fn last_rx_channel(&self) -> u8 {
        match self {
            Self::Intel(c) => c.last_rx_channel(),
            Self::IntelGen2(c) => c.last_rx_channel(),
            Self::IntelGen3(c) => c.last_rx_channel(),
            Self::Atheros(c) => c.last_rx_channel(),
        }
    }

    fn uses_firmware_scan(&self) -> bool {
        match self {
            Self::Intel(c) => c.uses_firmware_scan(),
            Self::IntelGen2(c) => c.uses_firmware_scan(),
            Self::IntelGen3(c) => c.uses_firmware_scan(),
            Self::Atheros(c) => c.uses_firmware_scan(),
        }
    }

    fn is_firmware_scan_active(&self) -> bool {
        match self {
            Self::Intel(c) => c.is_firmware_scan_active(),
            Self::IntelGen2(c) => c.is_firmware_scan_active(),
            Self::IntelGen3(c) => c.is_firmware_scan_active(),
            Self::Atheros(c) => c.is_firmware_scan_active(),
        }
    }

    fn disable_firmware_scan(&mut self) {
        match self {
            Self::Intel(c) => c.disable_firmware_scan(),
            Self::IntelGen2(c) => c.disable_firmware_scan(),
            Self::IntelGen3(c) => c.disable_firmware_scan(),
            Self::Atheros(c) => c.disable_firmware_scan(),
        }
    }

    fn restart_umac_scan(&mut self) -> Result<(), NetError> {
        match self {
            Self::Intel(c) => c.restart_umac_scan(),
            Self::IntelGen2(c) => c.restart_umac_scan(),
            Self::IntelGen3(c) => c.restart_umac_scan(),
            Self::Atheros(c) => c.restart_umac_scan(),
        }
    }

    fn uses_hw_ccmp(&self) -> bool {
        match self {
            Self::Intel(c) => c.uses_hw_ccmp(),
            Self::IntelGen2(c) => c.uses_hw_ccmp(),
            Self::IntelGen3(c) => c.uses_hw_ccmp(),
            Self::Atheros(c) => c.uses_hw_ccmp(),
        }
    }

    fn prepare_station_context(&mut self, bssid: [u8; 6], channel: u8) -> Result<(), NetError> {
        match self {
            Self::Intel(c) => c.prepare_station_context(bssid, channel),
            Self::IntelGen2(c) => c.prepare_station_context(bssid, channel),
            Self::IntelGen3(c) => c.prepare_station_context(bssid, channel),
            Self::Atheros(c) => c.prepare_station_context(bssid, channel),
        }
    }

    fn on_associated(&mut self, bssid: [u8; 6], aid: u16) {
        match self {
            Self::Intel(c) => c.on_associated(bssid, aid),
            Self::IntelGen2(c) => c.on_associated(bssid, aid),
            Self::IntelGen3(c) => c.on_associated(bssid, aid),
            Self::Atheros(c) => c.on_associated(bssid, aid),
        }
    }

    fn clear_station_context(&mut self) {
        match self {
            Self::Intel(c) => c.clear_station_context(),
            Self::IntelGen2(c) => c.clear_station_context(),
            Self::IntelGen3(c) => c.clear_station_context(),
            Self::Atheros(c) => c.clear_station_context(),
        }
    }
}
