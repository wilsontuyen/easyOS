//! Tầng mạng hợp nhất dựa trên `crate::net::device::NetDevice` (`#![no_std]`, không dùng `alloc`):
//! - Bước 1 & 2: Quét PCI `Class = 0x02` (`pci_scan_network`) và nạp mờ (fuzzy) theo họ phần cứng
//!   (Realtek PCIe/PCI GbE/2.5G/FE, Intel GbE `e1000/e1000e/I217/I218/I219`, AMD `PCnet`).
//! - Bước 3: `poll_network(dev: &mut dyn NetDevice, ...)` log khung Ethernet thô nhận được
//!   (MAC nguồn, MAC đích, EtherType, độ dài) + phát gói ARP Broadcast Probe kiểm tra đường truyền.
//! - Bước 4: Phản hồi ARP & ICMP Echo Reply (Ping) ngay trên IP tĩnh mặc định `10.0.2.15`,
//!   đồng thời tự động xin/nâng cấp IP thật qua DHCP khi cắm vào router LAN và hỗ trợ SMB2/WSD/NetBIOS.

use crate::{
    log::LogLevel,
    net::{
        device::{
            pci_scan_network, wait_link_up_ms, NetDevice, NetError, PciNetInfo,
            MAX_PCI_NET_DEVICES,
        },
        intel::IntelCard,
        wifi::{
            ath9k::Ath9kCard,
            iwlwifi::{IwlBringupStage, IwlWifiCard},
            iwlwifi_gen2::IwlWifiGen2Card,
            iwlwifi_gen3::IwlWifiGen3Card,
            AnyWifiCard, ScannedNetwork, Ssid, WifiNetAdapter, WifiPhy, WifiSecurity, WifiState,
        },
    },
    netwire::{self, FRAME_SIZE},
    pcnet::Card,
    realtek::RealtekCard,
    scheduler,
    usb_net::{self, UsbNetDevice},
};
use core::{
    fmt::{self, Write},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};
use spin::Mutex;
use x86_64::structures::paging::OffsetPageTable;

pub const MAX_PEERS: usize = 32;
pub const MAX_WIFI_CANDIDATES: usize = 4;
pub const STATIC_FALLBACK_IP: [u8; 4] = [10, 0, 2, 15];
pub const STATIC_FALLBACK_MASK: [u8; 4] = [255, 255, 255, 0];
pub const STATIC_FALLBACK_GW: [u8; 4] = [10, 0, 2, 2];

static NET_GENERATION: AtomicU64 = AtomicU64::new(1);
static HAS_ADAPTER: AtomicBool = AtomicBool::new(false);
static IS_BOUND: AtomicBool = AtomicBool::new(false);
static SMB: Mutex<crate::smb::SmbClient> = Mutex::new(crate::smb::SmbClient::new());
/// Dem so goi RX dau tien duoc log vao System Log (chan gioi han 5 goi).
static mut USB_NET_RX_LOGGED: u8 = 0;
/// Dem so goi RX dau tien sau khi DHCP bound (chi log UDP hoac DNS src_ip) vao System Log (chan gioi han 10 goi).
static mut USB_NET_POST_DHCP_UDP_LOGGED: u8 = 0;
/// Lan cap nhat trang thai lien cua the USB dang active cuoi (don vi ticks PIT, ~100 Hz).
static mut USB_NET_LAST_LINK_TICK: u64 = 0;
/// Dem so lan da log goi tu may chu DNS (192.168.10.1, 1.1.1.1, 8.8.8.8), gioi han 10 lan.
static mut USB_NET_DNS_RX_LOGGED: u8 = 0;
/// Hook nhận frame TCP đến địa chỉ của chúng ta, dùng bởi module signaling
/// (Giai đoạn 3) và module phiên relay (Giai đoạn 4). Đăng ký qua
/// `register_tcp_hook`. Mỗi hook phải không chặn và không gọi lại
/// `network::poll` (tránh khóa lại STATE).
///
/// Giới hạn tối đa 4 hook cùng lúc (không alloc).
/// Tham số: `src_mac`, `src_ip`, `dst_ip`, `src_port`, `dst_port`,
/// `tcp_seq`, `tcp_ack`, `tcp_flags`, `payload`.
const MAX_TCP_HOOKS: usize = 4;
static TCP_HOOKS: Mutex<[Option<
    fn([u8; 6], [u8; 4], [u8; 4], u16, u16, u32, u32, u8, &[u8]),
>; MAX_TCP_HOOKS]> = Mutex::new([None; MAX_TCP_HOOKS]);

/// Đăng ký callback nhận frame TCP. Thêm vào slot trống đầu tiên.
/// Trả về `true` nếu đăng ký thành công, `false` nếu đã đầy MAX_TCP_HOOKS.
/// Tham số: `src_mac`, `src_ip`, `dst_ip`, `src_port`, `dst_port`,
/// `tcp_seq`, `tcp_ack`, `tcp_flags`, `payload`.
pub fn register_tcp_hook(
    f: fn([u8; 6], [u8; 4], [u8; 4], u16, u16, u32, u32, u8, &[u8]),
) -> bool {
    let mut hooks = TCP_HOOKS.lock();
    for slot in hooks.iter_mut() {
        if slot.is_none() {
            *slot = Some(f);
            return true;
        }
    }
    false
}

/// Giới hạn số socket TCP cùng lúc (không cấp phát Kernel Heap).
pub const MAX_TCP_SOCKETS: usize = 16;

/// Trạng thái socket TCP tối giản (không alloc, không retransmit, không window management).
#[derive(Clone, Copy)]
pub struct TcpSocket {
    /// CR3 của tiến trình sở hữu socket (cô lập theo tiến trình).
    pub cr3: u64,
    /// Đã kết nối chưa.
    pub connected: bool,
    /// Địa chỉ IP đích.
    pub remote_ip: [u8; 4],
    /// Cổng đích.
    pub remote_port: u16,
    /// Cổng cục bộ.
    pub local_port: u16,
    /// Buffer nhận (tối đa 512 byte).
    pub rx_buf: [u8; 512],
    /// Số byte đang có trong rx_buf.
    pub rx_len: usize,
    /// Vị trí đọc tiếp theo trong rx_buf.
    pub rx_head: usize,
    /// Số thứ tự gửi tiếp theo.
    pub tx_seq: u32,
    /// Số thứ tự nhận mong đợi.
    pub rx_seq: u32,
}

/// Bảng socket TCP cố định (tương tự VFS_HANDLES, không cấp phát tràn Kernel Heap).
static TCP_SOCKETS: Mutex<[Option<TcpSocket>; MAX_TCP_SOCKETS]> =
    Mutex::new([None; MAX_TCP_SOCKETS]);

/// Bộ đếm cổng cục bộ đơn giản (không chia sẻ với các module khác).
static NEXT_LOCAL_PORT: AtomicU64 = AtomicU64::new(49152);

/// Đăng ký callback nhận TCP dữ liệu cho module socket (gọi từ `poll_network`).
/// Chỉ được đăng ký một lần; hook này chép dữ liệu vào `rx_buf` của socket khớp.
fn register_tcp_rx_hook() {
    let f: fn([u8; 6], [u8; 4], [u8; 4], u16, u16, u32, u32, u8, &[u8]) =
        |_src_mac, src_ip, _dst_ip, _src_port, dst_port, seq, _ack, _flags, payload| {
            // Chỉ xử lý gói đến cổng của một socket đã kết nối.
            if payload.is_empty() {
                return;
            }
            let mut sockets = TCP_SOCKETS.lock();
            for slot in sockets.iter_mut() {
                if let Some(s) = slot {
                    if s.connected
                        && s.remote_ip == src_ip
                        && s.remote_port == _src_port
                        && s.local_port == dst_port
                    {
                        // Chép payload vào rx_buf (đơn giản: ghi đè, không khung tròn).
                        let space = s.rx_buf.len() - s.rx_len;
                        let n = payload.len().min(space);
                        if n > 0 {
                            let start = (s.rx_head + s.rx_len) % s.rx_buf.len();
                            if start + n <= s.rx_buf.len() {
                                s.rx_buf[start..start + n].copy_from_slice(&payload[..n]);
                            } else {
                                let part1 = s.rx_buf.len() - start;
                                s.rx_buf[start..].copy_from_slice(&payload[..part1]);
                                s.rx_buf[..n - part1].copy_from_slice(&payload[part1..n]);
                            }
                            s.rx_len += n;
                            s.rx_seq = seq.wrapping_add(n as u32);
                        }
                    }
                }
            }
            drop(sockets);
        };
    let _ = register_tcp_hook(f);
}

/// Tạo một socket TCP mới, trả về chỉ số trong bảng (0-based) hoặc `None` nếu bảng đầy.
pub fn tcp_socket() -> Option<usize> {
    let mut sockets = TCP_SOCKETS.lock();
    for (i, slot) in sockets.iter_mut().enumerate() {
        if slot.is_none() {
            let local_port = NEXT_LOCAL_PORT.fetch_add(1, Ordering::Relaxed) as u16;
            *slot = Some(TcpSocket {
                cr3: scheduler::current_cr3(),
                connected: false,
                remote_ip: [0; 4],
                remote_port: 0,
                local_port,
                rx_buf: [0; 512],
                rx_len: 0,
                rx_head: 0,
                tx_seq: 1000,
                rx_seq: 0,
            });
            return Some(i);
        }
    }
    None
}

/// Kết nối TCP đến `ip:port` (gửi SYN, đánh dấu socket đã kết nối).
pub fn tcp_connect(idx: usize, ip: [u8; 4], port: u16) -> bool {
    let (local_port, tx_seq) = {
        let mut sockets = TCP_SOCKETS.lock();
        let Some(s) = sockets.get_mut(idx).and_then(|slot| slot.as_mut()) else {
            return false;
        };
        if s.connected {
            return true; // đã kết nối
        }
        if s.cr3 != scheduler::current_cr3() {
            return false; // socket thuộc tiến trình khác
        }
        (s.local_port, s.tx_seq)
    };

    // Gửi SYN qua thiết bị mạng (không chờ SYN-ACK — đơn giản hóa cho OS giáo dục).
    let mut tx = [0u8; crate::netwire::FRAME_SIZE];
    let (src_ip, dst_mac) = {
        let state = STATE.lock();
        let src_ip = state.bound.unwrap_or(STATIC_FALLBACK_IP);
        let dst_mac = lookup_next_hop_in_state(&state, ip, src_ip);
        (src_ip, dst_mac)
    };
    {
        let mut state = STATE.lock();
        let Some(dev) = state.active_dev_mut() else {
            return false;
        };
        let card_mac = dev.mac_address();
        let frame_len = crate::netwire::tcp_build_frame(
            &mut tx,
            card_mac,
            src_ip,
            dst_mac,
            ip,
            local_port,
            port,
            tx_seq,
            0,
            0x02, // SYN
            &[],
        );
        if frame_len == 0 {
            return false;
        }
        let _ = dev.transmit(&tx[..frame_len]);
    }

    let mut sockets = TCP_SOCKETS.lock();
    let Some(s) = sockets.get_mut(idx).and_then(|slot| slot.as_mut()) else {
        return false;
    };
    s.remote_ip = ip;
    s.remote_port = port;
    s.connected = true;
    s.tx_seq = tx_seq.wrapping_add(1);
    true
}

/// Gửi `data` qua socket `idx`. Trả về số byte đã gửi.
pub fn tcp_send_data(idx: usize, data: &[u8]) -> usize {
    if data.is_empty() {
        return 0;
    }
    let (remote_ip, remote_port, local_port, tx_seq, rx_seq) = {
        let mut sockets = TCP_SOCKETS.lock();
        let Some(s) = sockets.get_mut(idx).and_then(|slot| slot.as_mut()) else {
            return 0;
        };
        if !s.connected {
            return 0;
        }
        if s.cr3 != scheduler::current_cr3() {
            return 0;
        }
        (s.remote_ip, s.remote_port, s.local_port, s.tx_seq, s.rx_seq)
    };

    // Gửi TCP segment qua thiết bị mạng.
    let mut tx = [0u8; crate::netwire::FRAME_SIZE];
    let (src_ip, dst_mac) = {
        let state = STATE.lock();
        let src_ip = state.bound.unwrap_or(STATIC_FALLBACK_IP);
        let dst_mac = lookup_next_hop_in_state(&state, remote_ip, src_ip);
        (src_ip, dst_mac)
    };
    {
        let mut state = STATE.lock();
        let Some(dev) = state.active_dev_mut() else {
            return 0;
        };
        let card_mac = dev.mac_address();
        let len = crate::netwire::tcp_build_frame(
            &mut tx,
            card_mac,
            src_ip,
            dst_mac,
            remote_ip,
            local_port,
            remote_port,
            tx_seq,
            rx_seq,
            0x18, // PSH | ACK
            data,
        );
        if len == 0 {
            return 0;
        }
        let _ = dev.transmit(&tx[..len]);
    }

    let mut sockets = TCP_SOCKETS.lock();
    let Some(s) = sockets.get_mut(idx).and_then(|slot| slot.as_mut()) else {
        return 0;
    };
    s.tx_seq = tx_seq.wrapping_add(data.len() as u32);
    data.len()
}

/// Nhận dữ liệu từ socket `idx` vào `buf`. Trả về số byte đã đọc.
pub fn tcp_recv(idx: usize, buf: &mut [u8]) -> usize {
    if buf.is_empty() {
        return 0;
    }
    let mut sockets = TCP_SOCKETS.lock();
    let Some(s) = sockets.get_mut(idx).and_then(|slot| slot.as_mut()) else {
        return 0;
    };
    if !s.connected {
        return 0;
    }
    let cr3 = scheduler::current_cr3();
    if s.cr3 != cr3 {
        return 0;
    }
    let n = s.rx_len.min(buf.len());
    if n == 0 {
        return 0;
    }
    // Đọc từ rx_buf theo kiểu vòng tròn đơn giản.
    for i in 0..n {
        let src = (s.rx_head + i) % s.rx_buf.len();
        buf[i] = s.rx_buf[src];
    }
    s.rx_head = (s.rx_head + n) % s.rx_buf.len();
    s.rx_len -= n;
    n
}

/// Đóng socket `idx` (gửi FIN, giải phóng slot).
pub fn tcp_close(idx: usize) -> bool {
    let (remote_ip, remote_port, local_port, tx_seq, rx_seq, cr3) = {
        let mut sockets = TCP_SOCKETS.lock();
        let Some(slot) = sockets.get_mut(idx) else {
            return false;
        };
        let Some(s) = slot.as_mut() else {
            return false;
        };
        if !s.connected {
            *slot = None;
            return true;
        }
        if s.cr3 != scheduler::current_cr3() {
            return false;
        }
        (s.remote_ip, s.remote_port, s.local_port, s.tx_seq, s.rx_seq, s.cr3)
    };
    let _ = cr3;

    // Gửi FIN qua thiết bị mạng.
    let mut tx = [0u8; crate::netwire::FRAME_SIZE];
    let (src_ip, dst_mac) = {
        let state = STATE.lock();
        let src_ip = state.bound.unwrap_or(STATIC_FALLBACK_IP);
        let dst_mac = lookup_next_hop_in_state(&state, remote_ip, src_ip);
        (src_ip, dst_mac)
    };
    {
        let mut state = STATE.lock();
        let Some(dev) = state.active_dev_mut() else {
            return false;
        };
        let card_mac = dev.mac_address();
        let len = crate::netwire::tcp_build_frame(
            &mut tx,
            card_mac,
            src_ip,
            dst_mac,
            remote_ip,
            local_port,
            remote_port,
            tx_seq,
            rx_seq,
            0x11, // FIN | ACK
            &[],
        );
        if len == 0 {
            return false;
        }
        let _ = dev.transmit(&tx[..len]);
    }

    let mut sockets = TCP_SOCKETS.lock();
    let Some(slot) = sockets.get_mut(idx) else {
        return false;
    };
    *slot = None;
    true
}

/// Đóng mọi socket thuộc tiến trình có CR3 `cr3` (gọi khi tiến trình kết thúc).
pub fn tcp_close_process(cr3: u64) {
    let mut sockets = TCP_SOCKETS.lock();
    for slot in sockets.iter_mut() {
        if let Some(s) = slot {
            if s.cr3 == cr3 {
                *slot = None;
            }
        }
    }
}

/// Gọi từ `poll_network` để đăng ký hook nhận TCP (chỉ gọi một lần).
pub fn tcp_init_rx() {
    static REGISTERED: AtomicBool = AtomicBool::new(false);
    if REGISTERED.compare_exchange(false, true, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
        register_tcp_rx_hook();
    }
}

/// Hook nhận frame UDP đến cổng của chúng ta (dùng bởi DNS client).
/// Tham số: `src_mac`, `src_ip`, `dst_ip`, `src_port`, `dst_port`, `payload`.
static UDP_HOOK: Mutex<
    Option<fn([u8; 6], [u8; 4], [u8; 4], u16, u16, &[u8])>,
> = Mutex::new(None);

/// Đăng ký callback nhận frame UDP.
pub fn register_udp_hook(f: fn([u8; 6], [u8; 4], [u8; 4], u16, u16, &[u8])) {
    *UDP_HOOK.lock() = Some(f);
}

/// Gửi một khung Ethernet TCP thô đã xây dựng (dùng bởi `remote_signaling`).
/// Chỉ được gọi NGOÀI `network::poll` (không giữ lock STATE).
pub fn tcp_send(frame: &[u8]) -> bool {
    let mut state = STATE.lock();
    let Some(dev) = state.active_dev_mut() else {
        return false;
    };
    dev.transmit(frame).is_ok()
}

/// Gửi một khung Ethernet UDP thô đã xây dựng (dùng bởi DNS client).
/// Chỉ được gọi NGOÀI `network::poll` (không giữ lock STATE).
pub fn udp_send(frame: &[u8]) -> bool {
    let mut state = STATE.lock();
    let Some(dev) = state.active_dev_mut() else {
        return false;
    };
    dev.transmit(frame).is_ok()
}

/// Trả về địa chỉ IP đang hoạt động (DHCP-bound hoặc fallback tĩnh) và MAC.
pub fn active_ip() -> Option<[u8; 4]> {
    let state = STATE.lock();
    let dev = state.active_dev()?;
    if !dev.is_link_up() {
        return None;
    }
    state.bound.or_else(|| Some(STATIC_FALLBACK_IP))
}

/// Tra next-hop MAC cho `dst_ip` từ trạng thái `state` (truyền trực tiếp, KHÔNG gọi `STATE.lock()`).
/// - Cùng subnet với `our_ip` (dùng `state.mask`) → tra ARP theo `dst_ip`.
/// - Khác subnet → tra ARP theo `state.router` (default gateway).
/// Trả `[255; 6]` nếu chưa có ARP (caller sẽ gửi broadcast).
fn lookup_next_hop_in_state(state: &State, dst_ip: [u8; 4], our_ip: [u8; 4]) -> [u8; 6] {
    let dst = u32::from_be_bytes(dst_ip);
    let me = u32::from_be_bytes(our_ip);
    let m = u32::from_be_bytes(state.mask);
    let target = if dst & m == me & m {
        dst_ip
    } else {
        state.router
    };
    if target == [0; 4] {
        return [255; 6];
    }
    for i in 0..state.arp_count {
        if state.arp_table[i].0 == target {
            return state.arp_table[i].1;
        }
    }
    [255; 6]
}

pub fn smb_request_shares(ip: [u8; 4]) {
    SMB.lock().request_shares(ip, crate::timer::ticks());
    bump_generation();
}

pub fn smb_request_dir(ip: [u8; 4], share: &str, subpath: &str) {
    SMB.lock().request_dir(ip, share, subpath, crate::timer::ticks());
    bump_generation();
}

pub fn smb_request_file(ip: [u8; 4], share: &str, subpath: &str) {
    SMB.lock().request_file(ip, share, subpath, crate::timer::ticks());
    bump_generation();
}

pub fn smb_request_share_info(ip: [u8; 4], share: &str) {
    SMB.lock().request_share_info(ip, share, crate::timer::ticks());
    bump_generation();
}

pub fn smb_share_fs_state() -> crate::smb::ShareFsState {
    SMB.lock().share_fs_state
}

pub fn smb_dir_meta() -> (u64, u64, u64, bool) {
    let smb = SMB.lock();
    (
        smb.dir_created,
        smb.dir_accessed,
        smb.dir_modified,
        smb.dir_readonly,
    )
}

pub fn smb_save_credentials(ip: [u8; 4], user: &str, pass: &str) {
    SMB.lock().save_credentials(ip, user, pass);
}

pub fn smb_cancel() {
    SMB.lock().cancel();
}

pub fn smb_status() -> crate::smb::SmbStatus {
    SMB.lock().status()
}

pub fn smb_failure_details() -> Option<crate::smb::ProtocolReply> {
    SMB.lock().failure_details()
}

pub fn smb_target_ip() -> [u8; 4] {
    SMB.lock().target_ip()
}

pub fn smb_share_count() -> usize {
    SMB.lock().share_count
}

pub fn smb_share_at(idx: usize) -> Option<crate::smb::ShareEntry> {
    let smb = SMB.lock();
    (idx < smb.share_count).then(|| smb.shares[idx])
}

pub fn smb_entry_count() -> usize {
    SMB.lock().entry_count
}

pub fn smb_entry_at(idx: usize) -> Option<crate::smb::RemoteDirEntry> {
    let smb = SMB.lock();
    (idx < smb.entry_count).then(|| smb.entries[idx])
}

pub fn smb_file_data(out: &mut [u8]) -> usize {
    let smb = SMB.lock();
    let n = smb.file_len.min(out.len());
    out[..n].copy_from_slice(&smb.file_data[..n]);
    n
}

pub fn tray_status() -> (bool, bool, crate::pcnet::ActivityLed) {
    (
        HAS_ADAPTER.load(Ordering::Relaxed),
        IS_BOUND.load(Ordering::Relaxed),
        crate::pcnet::activity_led(),
    )
}

pub fn generation() -> u64 {
    NET_GENERATION.load(Ordering::Relaxed)
}

pub fn bump_generation() {
    NET_GENERATION.fetch_add(1, Ordering::Relaxed);
}

enum NicBackend {
    Realtek(RealtekCard),
    Intel(IntelCard),
    Pcnet(Card),
    UsbNet(UsbNetDevice),
}

impl NicBackend {
    fn as_dev(&self) -> &dyn NetDevice {
        match self {
            Self::Realtek(c) => c,
            Self::Intel(c) => c,
            Self::Pcnet(c) => c,
            Self::UsbNet(c) => c,
        }
    }

    fn as_dev_mut(&mut self) -> &mut dyn NetDevice {
        match self {
            Self::Realtek(c) => c,
            Self::Intel(c) => c,
            Self::Pcnet(c) => c,
            Self::UsbNet(c) => c,
        }
    }

    fn hw_rev(&self) -> Option<u32> {
        match self {
            Self::Realtek(c) => Some(c.hw_rev),
            _ => None,
        }
    }
}

/// Kich hoat mot the mang USB (ASIX AX88772 / CDC-ECM) khi chua co bo dieu dieu chinh PCI/Wi-Fi.
fn activate_usb_backend(state: &mut State, mut dev: UsbNetDevice, link_up: bool) {
    let m = dev.mac_address();
    let drv = dev.driver_name();
    let t = crate::rtc::now();
    state.xid = u32::from_be_bytes([m[2], m[3], m[4], m[5]])
        ^ ((t.hour as u32 * 3600 + t.minute as u32 * 60 + t.second as u32) << 8)
        ^ 0x45535901;
    state.ticks = 4;
    state.last_link_up = link_up;
    if link_up {
        let _ = send_arp_probe(&mut dev, &mut state.tx, STATIC_FALLBACK_IP, STATIC_FALLBACK_GW);
    }
    state.card = Some(NicBackend::UsbNet(dev));
    state.pci_slot = None;
    state.pci_ids = None;
    HAS_ADAPTER.store(true, Ordering::Relaxed);
    IS_BOUND.store(link_up, Ordering::Relaxed);
    crate::serial_println!(
        "[NET] Selected USB {} ({:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}) link={}",
        drv,
        m[0],
        m[1],
        m[2],
        m[3],
        m[4],
        m[5],
        if link_up { "UP" } else { "DOWN" }
    );
    crate::log_info!(
        "USB {} {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} link={}",
        drv,
        m[0],
        m[1],
        m[2],
        m[3],
        m[4],
        m[5],
        if link_up { "UP" } else { "DOWN" }
    );
}

struct State {
    card: Option<NicBackend>,
    pci_slot: Option<(u8, u8, u8)>,
    pci_ids: Option<(u16, u16)>,
    wifi_candidates: [PciNetInfo; MAX_WIFI_CANDIDATES],
    wifi_candidate_count: usize,
    wifi: Option<WifiNetAdapter<AnyWifiCard>>,
    wifi_selected: bool,
    rx: [u8; FRAME_SIZE],
    tx: [u8; FRAME_SIZE],
    xid: u32,
    offered: Option<([u8; 4], [u8; 4])>,
    bound: Option<[u8; 4]>,
    lease: u32,
    ticks: u32,
    discovery_ticks: u32,
    discovery_id: u32,
    mask: [u8; 4],
    router: [u8; 4],
    dns_ip: [u8; 4],
    /// Bảng ARP tối giản: (IP, MAC, tick lần cập nhật gần nhất).
    arp_table: [([u8; 4], [u8; 6], u64); 32],
    arp_count: usize,
    scan_cursor: u16,
    scan_poll_div: u8,
    last_second: Option<u32>,
    peers: [([u8; 32], [u8; 4]); MAX_PEERS],
    peer_count: usize,
    arp_probe_sent: bool,
    raw_rx_logged: u8,
    last_link_up: bool,
    /// MAC của tất cả card mạng phần cứng đã probe (LAN + Wi-Fi) trong `init()`,
    /// dùng để sinh ID cứng cho module điều khiển từ xa (không phụ thuộc card nào đang active).
    net_macs: [[u8; 6]; 4],
    net_mac_count: usize,
}

static STATE: Mutex<State> = Mutex::new(State {
    card: None,
    pci_slot: None,
    pci_ids: None,
    wifi_candidates: [PciNetInfo::empty(); MAX_WIFI_CANDIDATES],
    wifi_candidate_count: 0,
    wifi: None,
    wifi_selected: false,
    rx: [0; FRAME_SIZE],
    tx: [0; FRAME_SIZE],
    xid: 0,
    offered: None,
    bound: None,
    lease: 0,
    ticks: 0,
    discovery_ticks: 30,
    discovery_id: 0,
    mask: [0; 4],
    router: [0; 4],
    dns_ip: [0; 4],
    arp_table: [([0; 4], [0; 6], 0); 32],
    arp_count: 0,
    scan_cursor: 0,
    scan_poll_div: 0,
    last_second: None,
    peers: [([0; 32], [0; 4]); MAX_PEERS],
    peer_count: 0,
    arp_probe_sent: false,
    raw_rx_logged: 0,
    last_link_up: false,
    net_macs: [[0; 6]; 4],
    net_mac_count: 0,
});

impl State {
    fn active_dev(&self) -> Option<&dyn NetDevice> {
        if self.wifi_selected {
            if let Some(w) = self.wifi.as_ref() {
                return Some(w);
            }
        }
        self.card
            .as_ref()
            .map(|c| c.as_dev())
            .or_else(|| self.wifi.as_ref().map(|w| w as &dyn NetDevice))
    }

    fn active_dev_mut(&mut self) -> Option<&mut dyn NetDevice> {
        if self.wifi_selected {
            if let Some(w) = self.wifi.as_mut() {
                return Some(w);
            }
        }
        if let Some(c) = self.card.as_mut() {
            Some(c.as_dev_mut())
        } else {
            self.wifi.as_mut().map(|w| w as &mut dyn NetDevice)
        }
    }
}

struct Text {
    bytes: [u8; 96],
    len: usize,
}

impl Write for Text {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if self.len + s.len() > 96 {
            return Err(fmt::Error);
        }
        self.bytes[self.len..self.len + s.len()].copy_from_slice(s.as_bytes());
        self.len += s.len();
        Ok(())
    }
}

macro_rules! info {
    ($fmt:literal) => {{
        crate::log::log_template(crate::log::LogLevel::Info, $fmt, &[], 0);
    }};
    ($fmt:literal $(, $args:expr)+ $(,)?) => {{
        use core::fmt::Write;
        let mut args_buf = [0u8; crate::log::LOG_MSG_MAX];
        let mut args_len = 0usize;
        $({
            if args_len > 0 {
                args_buf[args_len] = b'\0';
                args_len += 1;
            }
            let mut arg_buf = crate::log::LogBuf::new();
            let _ = write!(arg_buf, "{}", $args);
            let s = arg_buf.text();
            let s_bytes = s.as_bytes();
            let copy_len = s_bytes.len().min(args_buf.len() - args_len);
            args_buf[args_len..args_len + copy_len].copy_from_slice(&s_bytes[..copy_len]);
            args_len += copy_len;
        })+
        crate::log::log_template(crate::log::LogLevel::Info, $fmt, &args_buf, args_len);
    }};
}

macro_rules! warn {
    ($fmt:literal) => {{
        crate::log::log_template(crate::log::LogLevel::Warn, $fmt, &[], 0);
    }};
    ($fmt:literal $(, $args:expr)+ $(,)?) => {{
        use core::fmt::Write;
        let mut args_buf = [0u8; crate::log::LOG_MSG_MAX];
        let mut args_len = 0usize;
        $({
            if args_len > 0 {
                args_buf[args_len] = b'\0';
                args_len += 1;
            }
            let mut arg_buf = crate::log::LogBuf::new();
            let _ = write!(arg_buf, "{}", $args);
            let s = arg_buf.text();
            let s_bytes = s.as_bytes();
            let copy_len = s_bytes.len().min(args_buf.len() - args_len);
            args_buf[args_len..args_len + copy_len].copy_from_slice(&s_bytes[..copy_len]);
            args_len += copy_len;
        })+
        crate::log::log_template(crate::log::LogLevel::Warn, $fmt, &args_buf, args_len);
    }};
}

/// Bước 3: Phát gói tin Broadcast ARP Request mẫu để kiểm tra phát tín hiệu thô trên dây mạng.
pub fn send_arp_probe(
    dev: &mut dyn NetDevice,
    tx: &mut [u8; FRAME_SIZE],
    src_ip: [u8; 4],
    target_ip: [u8; 4],
) -> bool {
    let n = crate::discovery::arp_request(tx, dev.mac_address(), src_ip, target_ip);
    if dev.transmit(&tx[..n]).is_ok() {
        crate::serial_println!(
            "[NET] ARP broadcast probe transmitted ({} bytes) {}.{}.{}.{} -> {}.{}.{}.{}",
            n,
            src_ip[0],
            src_ip[1],
            src_ip[2],
            src_ip[3],
            target_ip[0],
            target_ip[1],
            target_ip[2],
            target_ip[3]
        );
        true
    } else {
        false
    }
}

fn probe_candidate(
    item: &PciNetInfo,
    mapper: &mut OffsetPageTable<'_>,
) -> Result<Option<NicBackend>, &'static str> {
    match RealtekCard::probe_fuzzy(item, mapper) {
        Ok(Some(c)) => Ok(Some(NicBackend::Realtek(c))),
        Ok(None) => match IntelCard::probe_fuzzy(item, mapper) {
            Ok(Some(c)) => Ok(Some(NicBackend::Intel(c))),
            Ok(None) => Card::probe_fuzzy(item, mapper).map(|opt| opt.map(NicBackend::Pcnet)),
            Err(e) => Err(e),
        },
        Err(e) => Err(e),
    }
}

fn activate_backend(item: &PciNetInfo, mut backend: NicBackend, link_up: bool, is_fallback: bool) {
    let m = backend.as_dev().mac_address();
    let drv = backend.as_dev().driver_name();
    let mut state = STATE.lock();
    let t = crate::rtc::now();
    state.xid = u32::from_be_bytes([m[2], m[3], m[4], m[5]])
        ^ ((t.hour as u32 * 3600 + t.minute as u32 * 60 + t.second as u32) << 8)
        ^ 0x45535901;
    state.ticks = 4;
    state.last_link_up = link_up;
    if link_up {
        state.arp_probe_sent = send_arp_probe(
            backend.as_dev_mut(),
            &mut state.tx,
            STATIC_FALLBACK_IP,
            STATIC_FALLBACK_GW,
        );
    }
    state.card = Some(backend);
    state.pci_slot = Some((item.dev.bus, item.dev.slot, item.dev.function));
    state.pci_ids = Some((item.vendor_id, item.device_id));
    HAS_ADAPTER.store(true, Ordering::Relaxed);
    IS_BOUND.store(link_up, Ordering::Relaxed);
    let tag = if is_fallback { "Fallback" } else { "Selected" };
    crate::serial_println!(
        "[NET] {} {:02x}:{:02x}.{} {} MAC={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} link={}",
        tag,
        item.dev.bus,
        item.dev.slot,
        item.dev.function,
        drv,
        m[0], m[1], m[2], m[3], m[4], m[5],
        if link_up { "UP" } else { "DOWN" }
    );
    // Format MAC thành 1 chuỗi gọn `XX:XX:XX:XX:XX:XX` (1 tham số) thay vì 6 byte riêng lẻ:
    // `log_template` giới hạn 8 tham số, truyền 6 byte MAC riêng lẻ làm bị cụt 3 byte cuối
    // MAC (ví dụ `84:191:100:::`).
    let mut mac_buf = [0u8; 18];
    let mut pos = 0usize;
    for (i, &byte) in m.iter().enumerate() {
        if i > 0 {
            mac_buf[pos] = b':';
            pos += 1;
        }
        mac_buf[pos] = b"0123456789ABCDEF"[(byte as usize) >> 4];
        mac_buf[pos + 1] = b"0123456789ABCDEF"[(byte as usize) & 0x0F];
        pos += 2;
    }
    let mac_str = core::str::from_utf8(&mac_buf[..pos]).unwrap_or("");
    info!(
        "{} {:02x}:{:02x}.{} {} {} link={}",
        tag,
        item.dev.bus,
        item.dev.slot,
        item.dev.function,
        drv,
        mac_str,
        if link_up { "UP" } else { "DOWN" }
    );
}

/// Thử probes một ứng viên card Wi-Fi PCIe với mọi trình điều khiển có hỗ trợ.
/// Trả về adapter đã probe thành công (chưa nạp firmware / chưa chọn làm chính),
/// hoặc `None` nếu không trình điều khiển nào khớp phần cứng này.
fn probe_wifi_candidate(
    item: &PciNetInfo,
    mapper: &mut OffsetPageTable<'_>,
) -> Option<WifiNetAdapter<AnyWifiCard>> {
    if item.vendor_id == 0x8086 {
        // Gen 3 (AX210/AX211/22560+) được probe trước Gen 2/Gen 1 vì dma_gen() phân biệt rõ ràng.
        match IwlWifiGen3Card::probe_fuzzy(item, mapper) {
            Ok(Some(gen3)) => {
                return Some(WifiNetAdapter::new(AnyWifiCard::IntelGen3(gen3)));
            }
            Ok(None) => {}
            Err(err) => {
                crate::serial_println!("[IWLWIFI-GEN3] Probe error: {}", err);
            }
        }
        match IwlWifiGen2Card::probe_fuzzy(item, mapper) {
            Ok(Some(gen2)) => {
                return Some(WifiNetAdapter::new(AnyWifiCard::IntelGen2(gen2)));
            }
            Ok(None) => match IwlWifiCard::probe_fuzzy(item, mapper) {
                Ok(Some(iwl)) => {
                    return Some(WifiNetAdapter::new(AnyWifiCard::Intel(iwl)));
                }
                Ok(None) => return None,
                Err(err) => {
                    crate::serial_println!("[IWLWIFI] Probe error: {}", err);
                    return None;
                }
            },
            Err(err) => {
                crate::log_warn!("[IWL2] probe_fuzzy err: {}", err);
                crate::serial_println!("[IWLWIFI-GEN2] Probe error: {}", err);
                return None;
            }
        }
    } else if item.vendor_id == 0x168C || item.vendor_id == 0x17CB {
        match Ath9kCard::probe_fuzzy(item, mapper) {
            Ok(Some(ath)) => {
                return Some(WifiNetAdapter::new(AnyWifiCard::Atheros(ath)));
            }
            Ok(None) => return None,
            Err(err) => {
                crate::serial_println!("[ATH9K] Probe error: {}", err);
                return None;
            }
        }
    }
    None
}

pub fn init(mapper: &mut OffsetPageTable<'_>) {
    let mut found = [PciNetInfo::empty(); MAX_PCI_NET_DEVICES];
    let count = pci_scan_network(&mut found);
    if count == 0 {
        crate::log_info!("Mạng: không có bộ điều khiển PCI lớp 0x02");
        return;
    }

    let mut eth_total = 0usize;
    let mut wifi_found = [PciNetInfo::empty(); MAX_WIFI_CANDIDATES];
    let mut wifi_total = 0usize;
    for i in 0..count {
        let item = &found[i];
        if item.is_ethernet() {
            eth_total += 1;
        } else if let Some(family) = item.wifi_vendor_family() {
            if wifi_total < MAX_WIFI_CANDIDATES {
                wifi_found[wifi_total] = *item;
                wifi_total += 1;
            }
            crate::serial_println!(
                "[PCI WIFI] {:02x}:{:02x}.{} family=\"{}\" vid:did={:04x}:{:04x} rev={:02x} mmio={:?} irq={}",
                item.dev.bus,
                item.dev.slot,
                item.dev.function,
                family.label(),
                item.vendor_id,
                item.device_id,
                item.revision,
                item.mmio_base,
                item.irq
            );
        }
        crate::serial_println!(
            "[PCI NET] {:02x}:{:02x}.{} class={:02x}:{:02x} vid:did={:04x}:{:04x} rev={:02x} bar0=0x{:08x} mmio={:?} io={:?} irq={}",
            item.dev.bus,
            item.dev.slot,
            item.dev.function,
            item.class_code,
            item.subclass,
            item.vendor_id,
            item.device_id,
            item.revision,
            item.bar0,
            item.mmio_base,
            item.io_base,
            item.irq
        );
        info!(
            "PCI Net {:02x}:{:02x}.{} {:02x}:{:02x} {:04x}:{:04x} irq={}",
            item.dev.bus,
            item.dev.slot,
            item.dev.function,
            item.class_code,
            item.subclass,
            item.vendor_id,
            item.device_id,
            item.irq
        );
    }

    // Đọc MAC của TẤT CẢ ứng viên Wi-Fi (không chỉ card đầu tiên probe thành công)
    // để `all_macs()` trả về danh sách cố định, không phụ thuộc card nào đang active.
    // Chỉ giữ lại ứng viên đầu tiên probe thành công làm kết nối Wi-Fi chính.
    let mut probed_wifi: Option<WifiNetAdapter<AnyWifiCard>> = None;
    let mut wifi_macs: [[u8; 6]; MAX_WIFI_CANDIDATES] = [[0; 6]; MAX_WIFI_CANDIDATES];
    let mut wifi_mac_count = 0usize;
    for i in 0..wifi_total {
        let witem = &wifi_found[i];
        if let Some(mut adapter) = probe_wifi_candidate(witem, mapper) {
            let mac = adapter.phy.mac_address();
            if mac != [0; 6] && wifi_mac_count < wifi_macs.len() {
                wifi_macs[wifi_mac_count] = mac;
                wifi_mac_count += 1;
            }
            if probed_wifi.is_none() {
                adapter.sync_state_after_fw_boot();
                if !adapter.phy.needs_firmware() && adapter.state() == WifiState::Idle {
                    let _ = adapter.trigger_scan();
                }
                probed_wifi = Some(adapter);
            }
        }
    }

    let mut fallback_idx: Option<usize> = None;
    let mut chosen_idx: Option<usize> = None;
    let mut eth_macs: [[u8; 6]; MAX_PCI_NET_DEVICES] = [[0; 6]; MAX_PCI_NET_DEVICES];
    let mut eth_mac_count = 0usize;
    // Chỉ lưu chỉ số card: card Ethernet đầu tiên có link-up (chosen_idx) và
    // card hợp lệ đầu tiên chưa cắm dây làm dự phòng (fallback_idx).
    // Tất cả card đã dừng DMA/Bus Master trước khi dò card tiếp theo.

    for i in 0..count {
        let item = &found[i];
        if !item.is_ethernet() {
            continue;
        }
        match probe_candidate(item, mapper) {
            Ok(Some(mut backend)) => {
                // Ghi lại MAC của card Ethernet đã probe (dùng cho all_macs()).
                let mac = backend.as_dev().mac_address();
                if mac != [0; 6] && eth_mac_count < eth_macs.len() {
                    eth_macs[eth_mac_count] = mac;
                    eth_mac_count += 1;
                }

                // Chờ ~220ms để PHY ổn định (hoặc tới 1800ms cho card rời kế tiếp nếu vừa tự đàm phán Gigabit;
                // trả về ngay ở 0ms nếu BIOS đã có link=UP sẵn!).
                let settle_ms = if eth_total > 1 && fallback_idx.is_some() {
                    1800
                } else {
                    220
                };
                let link_up = wait_link_up_ms(backend.as_dev(), settle_ms);
                let drv = backend.as_dev().driver_name();
                if let Some(hw) = backend.hw_rev() {
                    crate::serial_println!(
                        "[NET PROBE] {:02x}:{:02x}.{} {} ({:04x}:{:04x} hw_rev={:08x}) link={}",
                        item.dev.bus,
                        item.dev.slot,
                        item.dev.function,
                        drv,
                        item.vendor_id,
                        item.device_id,
                        hw,
                        if link_up { "UP" } else { "DOWN" }
                    );
                    info!(
                        "Probe {:02x}:{:02x}.{} {:04x}:{:04x} hw={:08x} link={}",
                        item.dev.bus,
                        item.dev.slot,
                        item.dev.function,
                        item.vendor_id,
                        item.device_id,
                        hw,
                        if link_up { "UP" } else { "DOWN" }
                    );
                } else {
                    crate::serial_println!(
                        "[NET PROBE] {:02x}:{:02x}.{} {} ({:04x}:{:04x}) link={}",
                        item.dev.bus,
                        item.dev.slot,
                        item.dev.function,
                        drv,
                        item.vendor_id,
                        item.device_id,
                        if link_up { "UP" } else { "DOWN" }
                    );
                    info!(
                        "Probe {:02x}:{:02x}.{} {} {:04x}:{:04x} link={}",
                        item.dev.bus,
                        item.dev.slot,
                        item.dev.function,
                        drv,
                        item.vendor_id,
                        item.device_id,
                        if link_up { "UP" } else { "DOWN" }
                    );
                }

                if link_up {
                    // Chỉ ghi chỉ số card đầu tiên có link-up; backend sẽ được nạp lại (probe)
                    // sau khi dò hết, tránh 2 cổng LAN chạy DMA cùng lúc trên 1 cặp rings tĩnh.
                    if chosen_idx.is_none() {
                        chosen_idx = Some(i);
                    }
                } else {
                    if fallback_idx.is_none() {
                        fallback_idx = Some(i);
                    }
                }
                // Dừng hoàn toàn DMA & Bus Master trước khi dò card PCI kế tiếp:
                // tránh 2 cổng LAN (ví dụ 0:31.6 I219-LM và 2:0.0 I210) ghi đè vòng DMA tĩnh
                // INTEL_RX_RING/INTEL_TX_RING của nhau.
                backend.as_dev_mut().stop(item.dev);
            }
            Ok(None) => {
                warn!(
                    "Unsupported Ethernet {:04x}:{:04x} at {:02x}:{:02x}.{}",
                    item.vendor_id,
                    item.device_id,
                    item.dev.bus,
                    item.dev.slot,
                    item.dev.function
                );
            }
            Err(error) => crate::log::log_raw(LogLevel::Error, error),
        }
    }

    // Kích hoạt card Ethernet đầu tiên có link-up; nếu không có card nào link-up,
    // bật lại card hợp lệ đầu tiên làm dự phòng (chờ cắm cáp sau).
    // Mọi card đã được dừng DMA/Bus Master trong vòng lặp trên, nên chỉ nạp lại (probe) 1 lần
    // card được chọn rồi mới activate_backend.
    let target_idx = chosen_idx.or(fallback_idx);
    if let Some(target) = target_idx {
        let item = &found[target];
        if let Ok(Some(backend)) = probe_candidate(item, mapper) {
            let link_up = wait_link_up_ms(backend.as_dev(), 220);
            activate_backend(item, backend, link_up, chosen_idx.is_none());
        }
    }

    {
        let mut state = STATE.lock();
        state.wifi_candidates = wifi_found;
        state.wifi_candidate_count = wifi_total;
        state.wifi = probed_wifi;
        if eth_total == 0 {
            let wifi_pci = state.wifi.as_ref().map(|w| {
                let d = w.phy.pci_dev();
                ((d.bus, d.slot, d.function), (w.phy.vendor_id(), w.phy.device_id()))
            });
            if let Some((slot, ids)) = wifi_pci {
                state.wifi_selected = true;
                state.pci_slot = Some(slot);
                state.pci_ids = Some(ids);
                HAS_ADAPTER.store(true, Ordering::Relaxed);
            }
        }
        // Gộp MAC LAN + Wi-Fi vào bảng tra cứu của all_macs() (tối đa 4 mục).
        let mut total = 0usize;
        for m in eth_macs.iter().take(eth_mac_count) {
            if total < state.net_macs.len() {
                state.net_macs[total] = *m;
                total += 1;
            }
        }
        for m in wifi_macs.iter().take(wifi_mac_count) {
            if total < state.net_macs.len() {
                state.net_macs[total] = *m;
                total += 1;
            }
        }
        state.net_mac_count = total;
    }
}

/// Trả về MAC của tất cả card mạng phần cứng đã phát hiện (LAN + Wi-Fi):
/// đã bỏ qua `[0; 6]`, lọc trùng và sắp xếp tăng dần theo thứ tự byte.
/// Kết quả cố định không phụ thuộc thứ tự probe hay card đang active.
/// Không dùng `alloc`.
pub fn all_macs() -> ([[u8; 6]; 4], usize) {
    let state = STATE.lock();
    let mut macs = [[0u8; 6]; 4];
    let n = state.net_mac_count.min(macs.len());
    macs[..n].copy_from_slice(&state.net_macs[..n]);
    drop(state);

    // Bỏ qua [0; 6] và lọc trùng.
    let mut uniq: [[u8; 6]; 4] = [[0u8; 6]; 4];
    let mut k = 0usize;
    for m in macs.iter().take(n) {
        if *m == [0u8; 6] {
            continue;
        }
        let mut dup = false;
        for u in uniq.iter().take(k) {
            if *u == *m {
                dup = true;
                break;
            }
        }
        if dup {
            continue;
        }
        uniq[k] = *m;
        k += 1;
    }
    // Sắp xếp tăng dần theo từng byte → kết quả cố định bất kể thứ tự probe.
    uniq[..k].sort_unstable();
    (uniq, k)
}

pub fn summary(out: &mut [u8; 48]) -> Option<(&str, bool)> {
    let state = STATE.lock();
    let dev = state.active_dev()?;
    let mac = dev.mac_address();
    let driver = dev.driver_name();
    let mut text = Text {
        bytes: [0; 96],
        len: 0,
    };
    let bound = if let Some(ip) = state.bound {
        if state.peer_count > 0 {
            let _ = crate::tr_write!(
                text,
                "Mạng: {}.{}.{}.{} ({} máy)",
                ip[0], ip[1], ip[2], ip[3], state.peer_count
            );
        } else {
            let _ = crate::tr_write!(
                text,
                "Mạng: {}.{}.{}.{} ({})",
                ip[0], ip[1], ip[2], ip[3], driver
            );
        }
        true
    } else if dev.is_link_up() {
        let _ = crate::tr_write!(
            text,
            "Mạng: 10.0.2.15 ({} DHCP...)",
            driver
        );
        true
    } else {
        let _ = crate::tr_write!(
            text,
            "Mạng: {} {:02x}:{:02x}:{:02x} (Chưa kết nối)",
            driver, mac[3], mac[4], mac[5]
        );
        false
    };
    let value = core::str::from_utf8(&text.bytes[..text.len]).unwrap_or("");
    let len = crate::text::prefix_len(value, out.len());
    out[..len].copy_from_slice(&text.bytes[..len]);
    core::str::from_utf8(&out[..len]).ok().map(|s| (s, bound))
}

pub fn peers(out: &mut [([u8; 32], [u8; 4])]) -> usize {
    let state = STATE.lock();
    let n = state.peer_count.min(out.len());
    out[..n].copy_from_slice(&state.peers[..n]);
    n
}

/// Trả về danh sách các bộ điều khiển Wi-Fi PCIe đã phát hiện được khi quét bus PCI.
pub fn detected_wifi_controllers(out: &mut [PciNetInfo]) -> usize {
    let state = STATE.lock();
    let n = state.wifi_candidate_count.min(out.len());
    out[..n].copy_from_slice(&state.wifi_candidates[..n]);
    n
}

pub fn status_detail() -> Option<([u8; 6], Option<([u8; 4], [u8; 4])>, usize, bool)> {
    let state = STATE.lock();
    let dev = state.active_dev()?;
    let ip_mask = if let Some(ip) = state.bound {
        Some((ip, state.mask))
    } else if dev.is_link_up() {
        Some((STATIC_FALLBACK_IP, STATIC_FALLBACK_MASK))
    } else {
        None
    };
    let scanning = state.bound.is_some() && state.scan_cursor < 254;
    Some((dev.mac_address(), ip_mask, state.peer_count, scanning))
}

/// Trả về subnet mask hiện tại (từ DHCP hoặc fallback).
pub fn subnet_mask() -> Option<[u8; 4]> {
    let state = STATE.lock();
    let Some(dev) = state.active_dev() else {
        return None;
    };
    if state.bound.is_some() {
        Some(state.mask)
    } else if dev.is_link_up() {
        Some(STATIC_FALLBACK_MASK)
    } else {
        None
    }
}

/// Trả về default gateway (từ DHCP option 3 hoặc fallback).
pub fn gateway_ip() -> Option<[u8; 4]> {
    let state = STATE.lock();
    let Some(dev) = state.active_dev() else {
        return None;
    };
    if state.bound.is_some() && state.router != [0; 4] {
        Some(state.router)
    } else if dev.is_link_up() {
        Some(STATIC_FALLBACK_GW)
    } else {
        None
    }
}

/// Trả về DNS server (từ DHCP option 6, fallback 8.8.8.8 / 1.1.1.1).
pub fn dns_ip() -> Option<[u8; 4]> {
    let state = STATE.lock();
    let Some(dev) = state.active_dev() else {
        return None;
    };
    if state.bound.is_some() && state.dns_ip != [0; 4] {
        Some(state.dns_ip)
    } else if dev.is_link_up() {
        Some([8, 8, 8, 8])
    } else {
        None
    }
}

/// Tra bảng ARP: trả về MAC đã biết cho `ip`, hoặc `None` nếu chưa có.
pub fn arp_lookup(ip: [u8; 4]) -> Option<[u8; 6]> {
    let state = STATE.lock();
    for i in 0..state.arp_count {
        if state.arp_table[i].0 == ip {
            return Some(state.arp_table[i].1);
        }
    }
    None
}

/// Chèn / cập nhật một mục vào bảng ARP (thuần: KHÔNG khóa `STATE.lock()`).
/// Trả về `true` nếu bảng thay đổi (mục mới hoặc MAC đổi) — caller dùng để log.
fn arp_table_insert(
    table: &mut [([u8; 4], [u8; 6], u64)],
    count: &mut usize,
    ip: [u8; 4],
    mac: [u8; 6],
    tick: u64,
) -> bool {
    if ip == [0; 4] || mac == [0; 6] {
        return false;
    }
    // Cập nhật nếu IP đã có.
    for i in 0..*count {
        if table[i].0 == ip {
            if table[i].1 != mac {
                table[i] = (ip, mac, tick);
                return true; // đổi MAC -> cần log
            }
            table[i].2 = tick; // cùng MAC: refresh tick, không cần log
            return false;
        }
    }
    // Chèn mới nếu còn chỗ.
    if *count < table.len() {
        table[*count] = (ip, mac, tick);
        *count += 1;
        return true;
    }
    // Đã đầy 32 mục: ghi đè mục cũ nhất (tick nhỏ nhất).
    let mut oldest = 0usize;
    for i in 1..*count {
        if table[i].2 < table[oldest].2 {
            oldest = i;
        }
    }
    table[oldest] = (ip, mac, tick);
    true
}

/// Tra MAC next-hop cho `dst_ip`:
/// - Cùng subnet: tra ARP bảng theo `dst_ip`.
/// - Khác subnet: tra ARP bảng theo `gateway_ip`.
/// Trả về `None` nếu chưa biết MAC (caller cần gửi ARP Request trước).
pub fn resolve_next_hop(
    dst_ip: [u8; 4],
    our_ip: [u8; 4],
    mask: [u8; 4],
    gateway: [u8; 4],
) -> Option<[u8; 6]> {
    let dst = u32::from_be_bytes(dst_ip);
    let me = u32::from_be_bytes(our_ip);
    let m = u32::from_be_bytes(mask);
    let target = if dst & m == me & m {
        dst_ip // Cùng LAN -> tra ARP theo dst_ip
    } else {
        gateway // Khác LAN -> tra ARP theo gateway
    };
    if target == [0; 4] {
        return None; // Chưa có next-hop hợp lệ
    }
    arp_lookup(target)
}

/// Gửi ARP Request broadcast cho `target_ip` (khóa `STATE.lock()` một lần duy nhất;
/// không cấp phát bộ đệm TX thêm trên stack).
pub fn arp_send_request(target_ip: [u8; 4]) -> bool {
    let mut state = STATE.lock();
    let src_mac = {
        let Some(dev) = state.active_dev() else {
            return false;
        };
        dev.mac_address()
    };
    let src_ip = state.bound.unwrap_or(STATIC_FALLBACK_IP);
    let n = crate::discovery::arp_request(&mut state.tx, src_mac, src_ip, target_ip);
    let len = n.max(60);
    let mut buf = [0u8; 60];
    buf[..len].copy_from_slice(&state.tx[..len]);
    let Some(dev) = state.active_dev_mut() else {
        return false;
    };
    dev.transmit(&buf[..len]).is_ok()
}

// ============================================================================
// DNS client tối giản (chỉ query bản ghi A qua UDP port 53)
// ============================================================================

const DNS_PORT: u16 = 53;

/// Mã hóa một DNS Standard Query cho `hostname` vào `out`.
/// Trả về độ dài gói DNS (không tính Ethernet/IP/UDP header).
/// Ví dụ: `"homed.auavn.com"` -> `\x05homed\x05auavn\x03com\x00` + type A + class IN.
pub fn dns_encode_query(hostname: &str, tx_id: u16, out: &mut [u8]) -> usize {
    if out.len() < 12 {
        return 0;
    }
    let mut n = 0;
    // Transaction ID
    out[0..2].copy_from_slice(&tx_id.to_be_bytes());
    n += 2;
    // Flags: 0x0100 (standard query, recursion desired)
    out[2..4].copy_from_slice(&0x0100u16.to_be_bytes());
    n += 2;
    // Questions = 1, Answer/Authority/Additional = 0
    out[4..6].copy_from_slice(&1u16.to_be_bytes());
    n += 2;
    out[6..12].fill(0);
    n += 6;
    // Query name: labels separated by '.', each label = length byte + chars, ends with 0x00
    for label in hostname.split('.') {
        let bytes = label.as_bytes();
        if bytes.len() > 63 {
            return 0;
        }
        if n + 1 + bytes.len() > out.len() {
            return 0;
        }
        out[n] = bytes.len() as u8;
        n += 1;
        out[n..n + bytes.len()].copy_from_slice(bytes);
        n += bytes.len();
    }
    if n + 1 > out.len() {
        return 0;
    }
    out[n] = 0;
    n += 1;
    // Query type = A (1)
    if n + 2 > out.len() {
        return 0;
    }
    out[n..n + 2].copy_from_slice(&1u16.to_be_bytes());
    n += 2;
    // Query class = IN (1)
    if n + 2 > out.len() {
        return 0;
    }
    out[n..n + 2].copy_from_slice(&1u16.to_be_bytes());
    n += 2;
    n
}

/// Xác định xem một byte có phải là con trỏ nén DNS (0xC0xx) không.
fn is_dns_pointer(b: u8) -> bool {
    b & 0xc0 == 0xc0
}

/// Bỏ qua một tên DNS (có hỗ trợ con trỏ nén) bắt đầu tại `i`, trả về chỉ số sau tên.
fn dns_skip_name(response: &[u8], mut i: usize) -> Option<usize> {
    for _ in 0..128 {
        let b = *response.get(i)?;
        i += 1;
        if b == 0 {
            return Some(i);
        }
        if is_dns_pointer(b) {
            // Con trỏ nén: 2 byte (b|0x40) + next byte = offset.
            response.get(i)?;
            return Some(i + 1);
        }
        if b > 63 {
            return None;
        }
        response.get(i..i + b as usize)?;
        i += b as usize;
    }
    None
}

/// Trích xuất địa chỉ IPv4 đầu tiên từ bản ghi TYPE=A, CLASS=IN trong DNS Response.
/// Trả về `None` nếu không có bản ghi A hợp lệ.
pub fn dns_parse_a_record(response: &[u8]) -> Option<[u8; 4]> {
    if response.len() < 12 {
        return None;
    }
    // Phải là response (QR=1) và không có lỗi (RCODE=0).
    if response[2] & 0x80 == 0 || response[3] & 0x0f != 0 {
        return None;
    }
    let qdcount = u16::from_be_bytes([response[4], response[5]]) as usize;
    let ancount = u16::from_be_bytes([response[6], response[7]]) as usize;
    if ancount == 0 {
        return None;
    }

    // Bỏ qua phần Question (tên + type + class của mỗi câu hỏi).
    let mut i = 12;
    for _ in 0..qdcount {
        i = dns_skip_name(response, i)?;
        i += 4; // type (2) + class (2)
        if i > response.len() {
            return None;
        }
    }

    // Duyệt các Answer RR (bỏ qua các bản ghi khác, như CNAME rtype=5).
    for _ in 0..ancount {
        i = dns_skip_name(response, i)?; // name (có thể là con trỏ)
        if i + 10 > response.len() {
            return None;
        }
        let rtype = u16::from_be_bytes([response[i], response[i + 1]]);
        let _rclass = u16::from_be_bytes([response[i + 2], response[i + 3]]);
        let _ttl = u32::from_be_bytes([response[i + 4], response[i + 5], response[i + 6], response[i + 7]]);
        let rdlength = u16::from_be_bytes([response[i + 8], response[i + 9]]) as usize;
        i += 10;
        if rtype == 1 && _rclass == 1 && rdlength == 4 {
            if let Some(bytes) = response.get(i..i + 4) {
                return Some([bytes[0], bytes[1], bytes[2], bytes[3]]);
            }
        }
        i += rdlength;
        if i > response.len() {
            return None;
        }
    }
    None
}

/// Xây dựng khung Ethernet/IP/UDP chứa DNS query vào `out` (KHÔNG gọi `crate::discovery::packet`).
/// Trả về độ dài khung (dùng để gọi `network::udp_send`).
pub fn dns_build_frame(
    out: &mut [u8; crate::netwire::FRAME_SIZE],
    src_mac: [u8; 6],
    src_ip: [u8; 4],
    dst_mac: [u8; 6],
    dst_ip: [u8; 4],
    src_port: u16,
    dns_id: u16,
    hostname: &str,
) -> usize {
    let mut dns_buf = [0u8; 128];
    let dns_len = dns_encode_query(hostname, dns_id, &mut dns_buf);
    if dns_len == 0 {
        return 0;
    }
    let total = 42 + dns_len;
    let frame_len = total.max(60);
    if frame_len > out.len() {
        return 0;
    }
    // Ethernet (14B).
    out[0..6].copy_from_slice(&dst_mac);
    out[6..12].copy_from_slice(&src_mac);
    out[12..14].copy_from_slice(&0x0800u16.to_be_bytes());
    // IPv4 (20B).
    out[14] = 0x45; // version_ihl
    out[15] = 0; // dscp_ecn
    out[16..18].copy_from_slice(&((20 + 8 + dns_len) as u16).to_be_bytes()); // total_len
    out[18..20].copy_from_slice(&dns_id.to_be_bytes()); // ident
    out[20..22].copy_from_slice(&0x4000u16.to_be_bytes()); // flags_frag (don't fragment)
    out[22] = 64; // ttl
    out[23] = 17; // protocol = UDP
    out[24..26].fill(0); // checksum placeholder
    out[26..30].copy_from_slice(&src_ip);
    out[30..34].copy_from_slice(&dst_ip);
    let c = crate::netwire::checksum(&out[14..34]);
    out[24..26].copy_from_slice(&c.to_be_bytes());
    // UDP (8B).
    out[34..36].copy_from_slice(&src_port.to_be_bytes());
    out[36..38].copy_from_slice(&DNS_PORT.to_be_bytes());
    out[38..40].copy_from_slice(&((8 + dns_len) as u16).to_be_bytes());
    out[40..42].fill(0); // udp_checksum = 0 (hợp lệ theo RFC 768 cho IPv4)
    // Payload DNS.
    out[42..42 + dns_len].copy_from_slice(&dns_buf[..dns_len]);
    // Pad lên khung Ethernet tối thiểu 60 byte.
    if total < 60 {
        out[total..60].fill(0);
    }
    frame_len
}

pub fn refresh_discovery() {
    let mut state = STATE.lock();
    state.discovery_ticks = 30;
    state.scan_cursor = 0;
    state.scan_poll_div = 6;
    state.ticks = 4;
    bump_generation();
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum IpMode {
    NoAdapter,
    LinkDown,
    DhcpAcquiring,
    DhcpBound,
}

#[derive(Clone, Copy)]
pub struct NetworkDiagnostics {
    pub has_adapter: bool,
    pub driver: &'static str,
    pub pci_slot: Option<(u8, u8, u8)>,
    pub pci_ids: Option<(u16, u16)>,
    pub mac: [u8; 6],
    pub link_up: bool,
    pub mode: IpMode,
    pub ip: Option<[u8; 4]>,
    pub mask: Option<[u8; 4]>,
    pub gateway: Option<[u8; 4]>,
    pub dhcp_server: Option<[u8; 4]>,
    pub lease_secs: u32,
    pub tx_packets: u64,
    pub rx_packets: u64,
    pub peer_count: usize,
    pub scanning: bool,
    pub wifi_present: bool,
    pub wifi_model: &'static str,
    pub wifi_pci_slot: Option<(u8, u8, u8)>,
    pub wifi_pci_ids: Option<(u16, u16)>,
    pub wifi_hw_rev: Option<u32>,
    pub wifi_mac: Option<[u8; 6]>,
    pub wifi_stage: Option<IwlBringupStage>,
    pub wifi_fw_file: &'static str,
    pub wifi_expected_fw: &'static str,
}

fn fill_wifi_diagnostics(state: &State) -> (
    bool,
    &'static str,
    Option<(u8, u8, u8)>,
    Option<(u16, u16)>,
    Option<u32>,
    Option<[u8; 6]>,
    Option<IwlBringupStage>,
    &'static str,
    &'static str,
) {
    if let Some(w) = state.wifi.as_ref() {
        let card = &w.phy;
        let d = card.pci_dev();
        return (
            true,
            card.model_label(),
            Some((d.bus, d.slot, d.function)),
            Some((card.vendor_id(), card.device_id())),
            Some(card.hw_rev()),
            Some(card.mac_address()),
            Some(card.bringup_stage()),
            card.loaded_fw_file(),
            card.expected_fw_file(),
        );
    }
    if state.wifi_candidate_count > 0 {
        let w = &state.wifi_candidates[0];
        let label = w
            .wifi_vendor_family()
            .map(|f| f.label())
            .unwrap_or("Generic PCIe Wireless");
        return (
            true,
            label,
            Some((w.dev.bus, w.dev.slot, w.dev.function)),
            Some((w.vendor_id, w.device_id)),
            None,
            None,
            None,
            "",
            "",
        );
    }
    (false, "", None, None, None, None, None, "", "")
}

/// Tự động gắn các phân vùng FAT32 vào `Vfs` (chỉ khi card cần nạp firmware rời) và sẵn sàng phần cứng Wi-Fi.
pub fn try_load_wifi_firmware(fs: &mut crate::vfs::Vfs) -> Result<&'static str, &'static str> {
    let needs_vfs = {
        let state = STATE.lock();
        state
            .wifi
            .as_ref()
            .is_some_and(|w| w.phy.needs_vfs_firmware_scan())
    };
    if needs_vfs {
        crate::drive_manager::ensure_scan();
        for _ in 0..64 {
            if !crate::drive_manager::scan_step() {
                break;
            }
        }
        let mut drives = [None; crate::drive_manager::DRIVE_CACHE_LEN];
        let drive_count = crate::drive_manager::scan_drives_snapshot(&mut drives);
        for slot in &drives[..drive_count] {
            let Some(d) = slot else { continue };
            if d.fs == crate::drive_manager::DriveFs::Fat32 {
                let mut label = [0u8; crate::partitions::CODE_LEN + 2];
                let len = d.code.label(&mut label);
                if let Ok(prefix) = core::str::from_utf8(&label[..len]) {
                    let _ = fs.mount_fat32(d.disk, d.partition.start, d.partition.sectors, prefix);
                }
            }
        }
    }

    let res = {
        let mut state = STATE.lock();
        if let Some(w) = state.wifi.as_mut() {
            let r = w.phy.load_and_boot_from_vfs(fs);
            w.sync_state_after_fw_boot();
            r
        } else if state.wifi_candidate_count > 0 {
            Err("Card Wi-Fi PCIe thuộc hãng chưa có trình điều khiển (hiện hỗ trợ Intel & Qualcomm).")
        } else {
            Err("Không tìm thấy card Wi-Fi PCIe trên máy.")
        }
    };
    bump_generation();
    res
}

/// Ảnh chụp trạng thái giao diện quản lý Wi-Fi (không cấp phát động).
#[derive(Clone, Copy)]
pub struct WifiStatusSnapshot {
    pub present: bool,
    pub model: &'static str,
    pub stage: Option<IwlBringupStage>,
    pub state: WifiState,
    pub current_ssid: Ssid,
    pub current_bssid: [u8; 6],
    pub current_channel: u8,
    pub current_security: WifiSecurity,
    pub scanned_count: usize,
    pub active_as_primary: bool,
    pub ipv4: Option<[u8; 4]>,
}

pub fn wifi_status_snapshot() -> WifiStatusSnapshot {
    let state = STATE.lock();
    if let Some(w) = state.wifi.as_ref() {
        let ip = if state.wifi_selected && w.is_link_up() {
            state.bound.or(Some(STATIC_FALLBACK_IP))
        } else {
            None
        };
        WifiStatusSnapshot {
            present: true,
            model: w.phy.model_label(),
            stage: Some(w.phy.bringup_stage()),
            state: w.state(),
            current_ssid: *w.current_ssid(),
            current_bssid: w.current_bssid(),
            current_channel: w.current_channel(),
            current_security: w.current_security(),
            scanned_count: w.scanned_networks().len(),
            active_as_primary: state.wifi_selected,
            ipv4: ip,
        }
    } else if state.wifi_candidate_count > 0 {
        let label = state.wifi_candidates[0]
            .wifi_vendor_family()
            .map(|f| f.label())
            .unwrap_or("Generic PCIe Wireless");
        WifiStatusSnapshot {
            present: true,
            model: label,
            stage: None,
            state: WifiState::Uninitialized,
            current_ssid: Ssid::EMPTY,
            current_bssid: [0; 6],
            current_channel: 0,
            current_security: WifiSecurity::Open,
            scanned_count: 0,
            active_as_primary: false,
            ipv4: None,
        }
    } else {
        WifiStatusSnapshot {
            present: false,
            model: "",
            stage: None,
            state: WifiState::Uninitialized,
            current_ssid: Ssid::EMPTY,
            current_bssid: [0; 6],
            current_channel: 0,
            current_security: WifiSecurity::Open,
            scanned_count: 0,
            active_as_primary: false,
            ipv4: None,
        }
    }
}

/// Gọi `f` với tham chiếu trực tiếp đến `IwlWifiGen2Card` đã được khởi tạo lúc boot
/// (nếu có), không tạo instance mới trên stack. Dùng cho module `network_probling`
/// để tái sử dụng DMA regions đã cấp phát, tránh rò rỉ DMA và tràn stack.
pub fn with_gen2_card<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut IwlWifiGen2Card) -> R,
{
    let mut state = STATE.lock();
    let Some(w) = state.wifi.as_mut() else {
        return None;
    };
    match &mut w.phy {
        AnyWifiCard::IntelGen2(card) => Some(f(card)),
        _ => None,
    }
}

/// Gọi `f` với tham chiếu trực tiếp đến `IwlWifiGen3Card` đã được khởi tạo lúc boot
/// (nếu có), không tạo instance mới trên stack. Dùng cho module `network_probling`
/// để tái sử dụng DMA regions đã cấp phát, tránh rò rỉ DMA và tràn stack.
pub fn with_gen3_card<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut IwlWifiGen3Card) -> R,
{
    let mut state = STATE.lock();
    let Some(w) = state.wifi.as_mut() else {
        return None;
    };
    match &mut w.phy {
        AnyWifiCard::IntelGen3(card) => Some(f(card)),
        _ => None,
    }
}

pub fn wifi_scanned_networks(out: &mut [ScannedNetwork]) -> usize {
    let state = STATE.lock();
    let Some(w) = state.wifi.as_ref() else {
        return 0;
    };
    let list = w.scanned_networks();
    let n = list.len().min(out.len());
    out[..n].copy_from_slice(&list[..n]);
    n
}

pub fn wifi_start_scan() -> Result<(), &'static str> {
    {
        let mut state = STATE.lock();
        let Some(w) = state.wifi.as_mut() else {
            return Err("Không tìm thấy card Wi-Fi PCIe hỗ trợ quét sóng.");
        };
        w.trigger_scan().map_err(|e| match e {
            crate::net::device::NetError::Hardware(m) => m,
            _ => "Chưa nạp firmware Wi-Fi (ALIVE) hoặc radio đang bận.",
        })?;
    }
    bump_generation();
    Ok(())
}

/// Trả về (kênh đã quét, beacon nhận, probe đã gửi, gói RX đã nhận) để hiển thị chẩn đoán trên VGA.
pub fn wifi_sweep_debug() -> (usize, usize, usize, usize) {
    crate::net::wifi::sweep_debug()
}

/// Trả về (scan complete, scan iter complete, RX MPDU, scan cmd sent, scan cmd ok, host cmd timeouts) cho chẩn đoán Intel UMAC trên VGA.
pub fn wifi_umac_debug() -> (usize, usize, usize, usize, usize, usize) {
    crate::net::wifi::umac_debug()
}

/// Khi mở cửa sổ **Mạng Wi-Fi**: giữ nguyên danh sách mạng đã quét ở nền lúc khởi động, chỉ tự phát lệnh quét nếu danh sách đang trống và chưa quét.
pub fn wifi_ensure_scan_on_open() -> Result<bool, &'static str> {
    let started = {
        let mut state = STATE.lock();
        let Some(w) = state.wifi.as_mut() else {
            return Err("Không tìm thấy card Wi-Fi PCIe hỗ trợ quét sóng.");
        };
        if !w.scanned_networks().is_empty()
            || matches!(
                w.state(),
                WifiState::Scanning
                    | WifiState::Authenticating
                    | WifiState::Associating
                    | WifiState::HandshakingWpa2
                    | WifiState::Connected
            )
        {
            false
        } else {
            w.trigger_scan().map_err(|e| match e {
                crate::net::device::NetError::Hardware(m) => m,
                _ => "Chưa nạp firmware Wi-Fi (ALIVE) hoặc radio đang bận.",
            })?;
            true
        }
    };
    bump_generation();
    Ok(started)
}

pub fn wifi_connect(target: ScannedNetwork, passphrase: &str) -> Result<(), &'static str> {
    let now_tick = crate::timer::ticks();
    {
        let mut state = STATE.lock();
        let Some(w) = state.wifi.as_mut() else {
            return Err("Không tìm thấy card Wi-Fi PCIe hỗ trợ kết nối.");
        };
        w.begin_connect(target, passphrase, now_tick)?;
        let mac = w.mac_address();
        let pci_dev = w.phy.pci_dev();
        let vid = w.phy.vendor_id();
        let did = w.phy.device_id();

        if !state.wifi_selected {
            state.wifi_selected = true;
            state.bound = None;
            state.offered = None;
            state.lease = 0;
            state.ticks = 4;
            state.arp_count = 0;
            state.peer_count = 0;
            state.arp_probe_sent = false;
            state.last_link_up = false;
            state.pci_slot = Some((pci_dev.bus, pci_dev.slot, pci_dev.function));
            state.pci_ids = Some((vid, did));
            state.xid = u32::from_be_bytes([mac[2], mac[3], mac[4], mac[5]]) ^ 0x5749_4649;
            HAS_ADAPTER.store(true, Ordering::Relaxed);
        }
    }
    bump_generation();
    Ok(())
}

pub fn wifi_disconnect() {
    {
        let mut state = STATE.lock();
        if let Some(w) = state.wifi.as_mut() {
            w.disconnect();
        }
        if state.wifi_selected {
            state.bound = None;
            state.offered = None;
            state.lease = 0;
            state.ticks = 4;
            state.arp_probe_sent = false;
            state.last_link_up = false;
            if state.card.is_some() {
                state.wifi_selected = false;
            } else {
                IS_BOUND.store(false, Ordering::Relaxed);
            }
        }
    }
    bump_generation();
}

pub fn diagnostics() -> NetworkDiagnostics {
    let state = STATE.lock();
    let (
        wifi_present,
        wifi_model,
        wifi_pci_slot,
        wifi_pci_ids,
        wifi_hw_rev,
        wifi_mac,
        wifi_stage,
        wifi_fw_file,
        wifi_expected_fw,
    ) = fill_wifi_diagnostics(&state);
    let Some(dev) = state.active_dev() else {
        return NetworkDiagnostics {
            has_adapter: false,
            driver: "",
            pci_slot: None,
            pci_ids: None,
            mac: [0; 6],
            link_up: false,
            mode: IpMode::NoAdapter,
            ip: None,
            mask: None,
            gateway: None,
            dhcp_server: None,
            lease_secs: 0,
            tx_packets: 0,
            rx_packets: 0,
            peer_count: 0,
            scanning: false,
            wifi_present,
            wifi_model,
            wifi_pci_slot,
            wifi_pci_ids,
            wifi_hw_rev,
            wifi_mac,
            wifi_stage,
            wifi_fw_file,
            wifi_expected_fw,
        };
    };
    let link_up = dev.is_link_up();
    let (mode, ip, mask, gateway, dhcp_server, lease_secs) = if !link_up {
        (IpMode::LinkDown, None, None, None, None, 0)
    } else if let Some(ip) = state.bound {
        let srv = state.offered.and_then(|(_, s)| (s != [0; 4]).then_some(s));
        (
            IpMode::DhcpBound,
            Some(ip),
            Some(state.mask),
            (state.router != [0; 4]).then_some(state.router),
            srv,
            state.lease,
        )
    } else {
        (
            IpMode::DhcpAcquiring,
            Some(STATIC_FALLBACK_IP),
            Some(STATIC_FALLBACK_MASK),
            Some(STATIC_FALLBACK_GW),
            None,
            0,
        )
    };
    NetworkDiagnostics {
        has_adapter: true,
        driver: dev.driver_name(),
        pci_slot: state.pci_slot,
        pci_ids: state.pci_ids,
        mac: dev.mac_address(),
        link_up,
        mode,
        ip,
        mask,
        gateway,
        dhcp_server,
        lease_secs,
        tx_packets: dev.tx_packets(),
        rx_packets: dev.rx_packets(),
        peer_count: state.peer_count,
        scanning: state.bound.is_some() && state.scan_cursor < 254,
        wifi_present,
        wifi_model,
        wifi_pci_slot,
        wifi_pci_ids,
        wifi_hw_rev,
        wifi_mac,
        wifi_stage,
        wifi_fw_file,
        wifi_expected_fw,
    }
}

pub fn renew_dhcp() -> Result<(), &'static str> {
    {
        let mut state = STATE.lock();
        let State {
            card,
            wifi,
            wifi_selected,
            tx,
            xid,
            offered,
            bound,
            lease,
            ticks,
            discovery_ticks,
            scan_cursor,
            scan_poll_div,
            peer_count,
            ..
        } = &mut *state;
        let dev: &mut dyn NetDevice = if *wifi_selected {
            let Some(w) = wifi.as_mut() else {
                return Err("Không tìm thấy card mạng PCI.");
            };
            w
        } else if let Some(backend) = card.as_mut() {
            backend.as_dev_mut()
        } else if let Some(w) = wifi.as_mut() {
            w
        } else {
            return Err("Không tìm thấy card mạng PCI.");
        };
        if !dev.is_link_up() {
            return Err("Cáp mạng chưa kết nối (Link DOWN).");
        }
        *bound = None;
        *offered = None;
        *lease = 0;
        *peer_count = 0;
        *xid = xid.wrapping_add(1);
        *ticks = 0;
        *discovery_ticks = 30;
        *scan_cursor = 0;
        *scan_poll_div = 6;
        let mac = dev.mac_address();
        let len = netwire::dhcp_request(tx, mac, *xid, None);
        if dev.transmit(&tx[..len]).is_err() {
            *ticks = 4; // Retry on the next poll when the TX ring is available.
        }
    }
    crate::serial_println!("[NET] DHCP renew requested");
    crate::log_info!("Mạng: yêu cầu gia hạn DHCP");
    bump_generation();
    Ok(())
}

pub fn request_lan_scan() -> Result<(), &'static str> {
    {
        let mut state = STATE.lock();
        let State {
            card,
            wifi,
            wifi_selected,
            tx,
            bound,
            ticks,
            discovery_ticks,
            scan_cursor,
            scan_poll_div,
            ..
        } = &mut *state;
        let dev: &mut dyn NetDevice = if *wifi_selected {
            let Some(w) = wifi.as_mut() else {
                return Err("Không tìm thấy card mạng PCI.");
            };
            w
        } else if let Some(backend) = card.as_mut() {
            backend.as_dev_mut()
        } else if let Some(w) = wifi.as_mut() {
            w
        } else {
            return Err("Không tìm thấy card mạng PCI.");
        };
        if !dev.is_link_up() {
            return Err("Cáp mạng chưa kết nối (Link DOWN).");
        }
        *discovery_ticks = 30;
        *scan_cursor = 0;
        *scan_poll_div = 6;
        if bound.is_none() {
            *ticks = 4;
            let _ = send_arp_probe(dev, tx, STATIC_FALLBACK_IP, STATIC_FALLBACK_GW);
        }
    }
    crate::serial_println!("[NET] LAN scan requested");
    crate::log_info!("Mạng: yêu cầu quét LAN");
    bump_generation();
    Ok(())
}

/// Bước 3 & Bước 4: Poll gói tin qua `&mut dyn NetDevice` (log raw frame, ARP + ICMP Ping 10.0.2.15 + DHCP + SMB2).
#[allow(clippy::too_many_arguments)]
fn poll_network(
    dev: &mut dyn NetDevice,
    rx: &mut [u8; FRAME_SIZE],
    tx: &mut [u8; FRAME_SIZE],
    xid: &mut u32,
    offered: &mut Option<([u8; 4], [u8; 4])>,
    bound: &mut Option<[u8; 4]>,
    lease: &mut u32,
    ticks: &mut u32,
    discovery_ticks: &mut u32,
    discovery_id: &mut u32,
    mask: &mut [u8; 4],
    router: &mut [u8; 4],
    dns_ip: &mut [u8; 4],
    scan_cursor: &mut u16,
    scan_poll_div: &mut u8,
    peers: &mut [([u8; 32], [u8; 4]); MAX_PEERS],
    peer_count: &mut usize,
    arp_table: &mut [([u8; 4], [u8; 6], u64); 32],
    arp_count: &mut usize,
    arp_probe_sent: &mut bool,
    raw_rx_logged: &mut u8,
    last_link_up: &mut bool,
    now: Option<crate::rtc::DateTime>,
    now_tick: u64,
) -> bool {
    let mut changed = false;
    let link_up = dev.is_link_up();
    if link_up != *last_link_up {
        *last_link_up = link_up;
        changed = true;
        info!(
            "{} link {}",
            dev.driver_name(),
            if link_up { "UP" } else { "DOWN" }
        );
        if link_up {
            *ticks = 4; // Gửi ngay DHCP DISCOVER khi vừa cắm dây mạng
        }
    }
    if link_up && !*arp_probe_sent {
        *arp_probe_sent = send_arp_probe(dev, tx, STATIC_FALLBACK_IP, STATIC_FALLBACK_GW);
    }

    let card_mac = dev.mac_address();
    // Fixed budget keeps a busy link from starving mouse/keyboard processing.
    for _ in 0..8 {
        let n = match dev.receive(rx) {
            Ok(len) => len,
            Err(NetError::WouldBlock) => break,
            Err(e) => {
                static mut USB_NET_RX_ERR_LOGGED: u8 = 0;
                unsafe {
                    if USB_NET_RX_ERR_LOGGED < 5 {
                        USB_NET_RX_ERR_LOGGED += 1;
                        let err_str = match e {
                            NetError::WouldBlock => "WouldBlock",
                            NetError::TxBusy => "TxBusy",
                            NetError::LinkDown => "LinkDown",
                            NetError::InvalidFrame => "InvalidFrame",
                            NetError::Hardware(s) => s,
                        };
                        crate::log_warn!("[NET] RX err: {}", err_str);
                    }
                }
                continue;
            }
        };
        if n < 14 {
            continue;
        }

        // USB-NET diagnostic: log 5 goi RX dau tien vao System Log.
        unsafe {
            if USB_NET_RX_LOGGED < 5 {
                USB_NET_RX_LOGGED += 1;
                let ethertype = u16::from_be_bytes([rx[12], rx[13]]);
                crate::log_info!("[NET] RX len={} type=0x{:04x}", n, ethertype);
            }
        }

        // USB-NET: log 10 goi RX dau tien sau khi DHCP bound (chi UDP proto==17 hoac src_ip la DNS server), vao System Log.
        if bound.is_some() && unsafe { USB_NET_POST_DHCP_UDP_LOGGED } < 10 {
            let ethertype = u16::from_be_bytes([rx[12], rx[13]]);
            let is_udp = ethertype == 0x0800 && n >= 34 && rx[23] == 17;
            let is_dns_src = ethertype == 0x0800 && n >= 34
                && ([rx[26], rx[27], rx[28], rx[29]] == [192, 168, 10, 1]
                    || [rx[26], rx[27], rx[28], rx[29]] == [1, 1, 1, 1]
                    || [rx[26], rx[27], rx[28], rx[29]] == [8, 8, 8, 8]);
            if is_udp || is_dns_src {
                unsafe { USB_NET_POST_DHCP_UDP_LOGGED += 1; }
                let proto = if ethertype == 0x0800 && n >= 34 { rx[23] } else { 255 };
                let src_ip = if ethertype == 0x0800 && n >= 34 { [rx[26], rx[27], rx[28], rx[29]] } else { [0; 4] };
                let dst_ip = if ethertype == 0x0800 && n >= 34 { [rx[30], rx[31], rx[32], rx[33]] } else { [0; 4] };
                crate::log_info!(
                    "[NET] post-dhcp RX len={} ethertype=0x{:04x} proto={} src_ip={}.{}.{}.{} dst_ip={}.{}.{}.{}",
                    n,
                    ethertype,
                    proto,
                    src_ip[0], src_ip[1], src_ip[2], src_ip[3],
                    dst_ip[0], dst_ip[1], dst_ip[2], dst_ip[3],
                );
            }
        }

        // Bước 3: Log chi tiết gói tin Ethernet thô (giới hạn 16 gói đầu để không nghẽn serial/GUI).
        if *raw_rx_logged < 16 {
            *raw_rx_logged += 1;
            let ethertype = u16::from_be_bytes([rx[12], rx[13]]);
            crate::serial_println!(
                "[NET RAW RX] #{} src={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} dst={:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x} ethertype=0x{:04x} len={}",
                *raw_rx_logged,
                rx[6], rx[7], rx[8], rx[9], rx[10], rx[11],
                rx[0], rx[1], rx[2], rx[3], rx[4], rx[5],
                ethertype,
                n
            );
            if *raw_rx_logged == 1 {
                info!(
                    "RX #1 len={} type=0x{:04x} from {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                    n, ethertype, rx[6], rx[7], rx[8], rx[9], rx[10], rx[11]
                );
            }
        }

        // Bước 4: IP hoạt động cho ARP / ICMP Ping / SMB2: ưu tiên IP DHCP, dự phòng tĩnh 10.0.2.15!
        let active_ip = (*bound).or_else(|| link_up.then_some(STATIC_FALLBACK_IP));

        // --- Học ARP ngay đầu dòng (trước arp_neighbor, trước mọi `continue`) ---
        let ethertype = u16::from_be_bytes([rx[12], rx[13]]);
        let src_mac: [u8; 6] =
            rx.get(6..12).and_then(|s| s.try_into().ok()).unwrap_or([0; 6]);

        if ethertype == 0x0806 && n >= 42 {
            // ARP qua IPv4: HTYPE=1, PTYPE=0x0800, HLEN=6, PLEN=4, OPER=1 (Request) || 2 (Reply).
            if u16::from_be_bytes([rx[14], rx[15]]) == 1
                && u16::from_be_bytes([rx[16], rx[17]]) == 0x0800
                && rx.get(18).copied() == Some(6)
                && rx.get(19).copied() == Some(4)
            {
                let oper = u16::from_be_bytes([rx[20], rx[21]]);
                if oper == 1 || oper == 2 {
                    let sender_mac: [u8; 6] =
                        rx.get(22..28).and_then(|s| s.try_into().ok()).unwrap_or([0; 6]);
                    let sender_ip: [u8; 4] =
                        rx.get(28..32).and_then(|s| s.try_into().ok()).unwrap_or([0; 4]);
                    if arp_table_insert(arp_table, arp_count, sender_ip, sender_mac, now_tick) {
                        crate::serial_println!(
                            "[ARP] Learned {}.{}.{}.{} -> {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                            sender_ip[0],
                            sender_ip[1],
                            sender_ip[2],
                            sender_ip[3],
                            sender_mac[0],
                            sender_mac[1],
                            sender_mac[2],
                            sender_mac[3],
                            sender_mac[4],
                            sender_mac[5]
                        );
                    }
                }
            }
        } else if ethertype == 0x0800 && n >= 34 {
            // Học thụ động MAC từ gói IPv4 (DHCP ACK và lưu lượng LAN bình thường).
            let src_ip: [u8; 4] =
                rx.get(26..30).and_then(|s| s.try_into().ok()).unwrap_or([0; 4]);
            if src_ip != [0; 4] && src_mac != card_mac {
                let same_router = src_ip == *router;
                let same_lan = active_ip.is_some_and(|my_ip| {
                    let m = if bound.is_some() { *mask } else { STATIC_FALLBACK_MASK };
                    u32::from_be_bytes(src_ip) & u32::from_be_bytes(m)
                        == u32::from_be_bytes(my_ip) & u32::from_be_bytes(m)
                });
                if same_router || same_lan {
                    if arp_table_insert(arp_table, arp_count, src_ip, src_mac, now_tick) {
                        crate::serial_println!(
                            "[ARP] Learned {}.{}.{}.{} -> {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
                            src_ip[0],
                            src_ip[1],
                            src_ip[2],
                            src_ip[3],
                            src_mac[0],
                            src_mac[1],
                            src_mac[2],
                            src_mac[3],
                            src_mac[4],
                            src_mac[5]
                        );
                    }
                }
            }
        }

        if let Some(ip) = active_ip {
            // Giai đoạn 3: giao frame TCP đến chúng ta với signaling hook.
            // `ip` là [u8;4] địa chỉ của chúng ta; protocol byte của IP header
            // nằm ở rx[23] (IP header bắt đầu tại rx[14], protocol là byte thứ 9).
            if u16::from_be_bytes([rx[12], rx[13]]) == 0x0800
                && rx.get(23).copied() == Some(6)
            {
                if let Some(parsed) = crate::smb::parse_tcp_frame(&rx[..n], ip) {
                    let hooks = TCP_HOOKS.lock();
                    for hook in hooks.iter() {
                        if let Some(f) = hook {
                            f(
                                parsed.src_mac,
                                parsed.src_ip,
                                ip,
                                parsed.src_port,
                                parsed.dst_port,
                                parsed.seq,
                                parsed.ack,
                                parsed.flags,
                                parsed.payload,
                            );
                        }
                    }
                    drop(hooks);
                }
            }

            // Giai đoạn 3: giao frame UDP đến chúng ta với hook (DNS v.v.).
            // Parse trực tiếp IPv4/UDP (KHÔNG gọi crate::discovery::udp).
            if u16::from_be_bytes([rx[12], rx[13]]) == 0x0800
                && n >= 42
                && rx.get(23).copied() == Some(17)
            {
                let ihl = ((rx[14] & 0x0f) as usize) * 4;
                if ihl >= 20 && 14 + ihl + 8 <= n {
                    let src_ip: [u8; 4] =
                        rx.get(26..30).and_then(|s| s.try_into().ok()).unwrap_or([0; 4]);
                    let dst_ip: [u8; 4] =
                        rx.get(30..34).and_then(|s| s.try_into().ok()).unwrap_or([0; 4]);
                    if dst_ip == ip {
                        // Log goi tu may chu DNS (192.168.10.1, 1.1.1.1, 8.8.8.8), gioi han 10 lan.
                        let is_dns_server = src_ip == [192, 168, 10, 1]
                            || src_ip == [1, 1, 1, 1]
                            || src_ip == [8, 8, 8, 8];
                        if is_dns_server {
                            unsafe {
                                if USB_NET_DNS_RX_LOGGED < 10 {
                                    USB_NET_DNS_RX_LOGGED += 1;
                                    let proto = rx.get(23).copied().unwrap_or(0);
                                    crate::log_info!(
                                        "[NET] IPv4 RX proto={} len={} src_ip={}.{}.{}.{} dst_ip={}.{}.{}.{}",
                                        proto,
                                        n,
                                        src_ip[0], src_ip[1], src_ip[2], src_ip[3],
                                        ip[0], ip[1], ip[2], ip[3]
                                    );
                                }
                            }
                        }
                        let udp_off = 14 + ihl;
                        let src_port = u16::from_be_bytes([rx[udp_off], rx[udp_off + 1]]);
                        let dst_port = u16::from_be_bytes([rx[udp_off + 2], rx[udp_off + 3]]);
                        let udp_len = u16::from_be_bytes([rx[udp_off + 4], rx[udp_off + 5]]) as usize;
                        if udp_len >= 8 && udp_off + udp_len <= n {
                            let src_mac: [u8; 6] =
                                rx.get(6..12).and_then(|s| s.try_into().ok()).unwrap_or([0; 6]);
                            let payload = &rx[udp_off + 8..udp_off + udp_len];
                            if src_port == 53 {
                                let hook_guard = UDP_HOOK.lock();
                                let hook_is_some = hook_guard.is_some();
                                let f = *hook_guard; // copy con tro ham, thi drop lock
                                drop(hook_guard);
                                let my_ip = bound.unwrap_or([0; 4]);
                                crate::log_info!(
                                    "[NET] DNS RX len={} src_ip={}.{}.{}.{} dst_ip={}.{}.{}.{} dst_port={} my_ip={}.{}.{}.{} hook={} udp_len={}",
                                    udp_len,
                                    src_ip[0], src_ip[1], src_ip[2], src_ip[3],
                                    ip[0], ip[1], ip[2], ip[3],
                                    dst_port,
                                    my_ip[0], my_ip[1], my_ip[2], my_ip[3],
                                    hook_is_some,
                                    udp_len
                                );
                                if let Some(f) = f {
                                    f(src_mac, src_ip, dst_ip, src_port, dst_port, payload);
                                }
                            } else {
                                let f = *UDP_HOOK.lock();
                                if let Some(f) = f {
                                    f(src_mac, src_ip, dst_ip, src_port, dst_port, payload);
                                }
                            }
                        }
                    }
                }
            }

            let mut smb = SMB.lock();
            if smb.is_busy() {
                let (smb_tx, smb_changed) = smb.on_frame(&rx[..n], card_mac, ip, tx, now_tick);
                if let Some(tx_len) = smb_tx {
                    let _ = dev.transmit(&tx[..tx_len]);
                }
                if smb_changed {
                    changed = true;
                }
            }
        }

        if let Some(reply) = netwire::dhcp_reply(&rx[..n], card_mac, *xid) {
            if reply.kind == 2 && bound.is_none() && offered.is_none() {
                *offered = Some((reply.ip, reply.server));
                *ticks = 4;
                crate::log_info!("[NET] DHCP OFFER");
            } else if reply.kind == 5
                && *offered == Some((reply.ip, reply.server))
                && bound.is_none()
                && reply.lease > 0
            {
                *bound = Some(reply.ip);
                IS_BOUND.store(true, Ordering::Relaxed);
                *lease = reply.lease.min(86400);
                *mask = reply.mask;
                *router = reply.router;
                *dns_ip = reply.dns;
                *scan_cursor = 0;
                *discovery_ticks = 30;
                changed = true;
                info!(
                    "Network DHCP bound {}.{}.{}.{}",
                    reply.ip[0], reply.ip[1], reply.ip[2], reply.ip[3]
                );
                crate::log_info!("[NET] DHCP ACK");
            } else if reply.kind == 6 && offered.is_some_and(|(_, server)| server == reply.server) {
                if bound.is_some() {
                    changed = true;
                }
                *bound = None;
                IS_BOUND.store(false, Ordering::Relaxed);
                *offered = None;
                *ticks = 0;
                crate::log_warn!("Mạng DHCP NAK; đang quét lại");
            }
        } else if let Some(ip) = active_ip {
            let active_mask = if bound.is_some() { *mask } else { STATIC_FALLBACK_MASK };
            if bound.is_some() {
                if let Some((peer_mac, peer_ip)) =
                    crate::discovery::arp_neighbor(&rx[..n], card_mac, ip, active_mask)
                {
                    let len = crate::discovery::nbstat_query(tx, card_mac, ip, peer_mac, peer_ip);
                    let _ = dev.transmit(&tx[..len]);
                    crate::serial_println!(
                        "[NET] ARP neighbor {}.{}.{}.{}; unicast NBSTAT",
                        peer_ip[0], peer_ip[1], peer_ip[2], peer_ip[3]
                    );
                    continue;
                }
            }
            if let Some(len) = netwire::arp_reply(&rx[..n], card_mac, ip, tx) {
                let _ = dev.transmit(&tx[..len]);
                crate::serial_println!(
                    "[NET] ARP reply sent for {}.{}.{}.{}",
                    ip[0], ip[1], ip[2], ip[3]
                );
            } else if let Some(len) = netwire::icmp_echo_reply(&rx[..n], card_mac, ip, tx) {
                let _ = dev.transmit(&tx[..len]);
                crate::serial_println!("[NET] ICMP echo reply");
            } else if let Some(len) = netwire::nbns_reply(&rx[..n], card_mac, ip, tx) {
                let _ = dev.transmit(&tx[..len]);
                crate::serial_println!("[NET] NetBIOS name query answered");
            } else if let Some(len) = netwire::nbstat_reply(&rx[..n], card_mac, ip, tx) {
                let _ = dev.transmit(&tx[..len]);
                crate::serial_println!("[NET] NetBIOS node status answered");
            } else if let Some((name, peer_ip)) = crate::discovery::node_status(&rx[..n])
                .or_else(|| crate::discovery::announcement(&rx[..n]))
                .or_else(|| crate::discovery::windows_host(&rx[..n], *discovery_id))
            {
                if peer_ip == ip || peer_ip == [0; 4] || peer_ip[0] >= 224 {
                    continue;
                }
                let wsd = crate::discovery::windows_host(&rx[..n], *discovery_id).is_some();
                if let Some(slot) = peers[..*peer_count].iter().position(|(_, p)| *p == peer_ip) {
                    if !wsd && peers[slot].0 != name {
                        peers[slot] = (name, peer_ip);
                        changed = true;
                    }
                } else if *peer_count < peers.len() {
                    peers[*peer_count] = (name, peer_ip);
                    *peer_count += 1;
                    changed = true;
                    info!(
                        "Máy tính LAN {} tại {}.{}.{}.{}",
                        core::str::from_utf8(&name).unwrap_or("?").trim_end_matches('\0'),
                        peer_ip[0],
                        peer_ip[1],
                        peer_ip[2],
                        peer_ip[3]
                    );
                }
                if wsd {
                    let len = crate::discovery::nbstat_query(
                        tx,
                        card_mac,
                        ip,
                        rx[6..12].try_into().unwrap(),
                        peer_ip,
                    );
                    let _ = dev.transmit(&tx[..len]);
                }
            }
        }
    }

    let active_ip_for_smb = (*bound).or_else(|| link_up.then_some(STATIC_FALLBACK_IP));
    let smb_busy = if let Some(ip) = active_ip_for_smb {
        let m = if bound.is_some() { *mask } else { STATIC_FALLBACK_MASK };
        let gw = if bound.is_some() { *router } else { STATIC_FALLBACK_GW };
        let mut smb = SMB.lock();
        let (smb_tx, smb_changed) = smb.poll_tx(card_mac, Some(ip), m, gw, tx, now_tick);
        if let Some(tx_len) = smb_tx {
            let _ = dev.transmit(&tx[..tx_len]);
        }
        if smb_changed {
            changed = true;
        }
        smb.is_busy()
    } else {
        false
    };

    if let Some(ip) = *bound {
        if !smb_busy && *discovery_ticks >= 30 {
            *discovery_id = discovery_id.wrapping_add(1);
            let len = crate::discovery::wsd_probe(tx, card_mac, ip, *discovery_id);
            let _ = dev.transmit(&tx[..len]);
            let dest = crate::discovery::broadcast(ip, *mask).unwrap_or([255; 4]);
            let len = crate::discovery::nbstat_query(tx, card_mac, ip, [255; 6], dest);
            let _ = dev.transmit(&tx[..len]);
            *discovery_ticks = 0;
            if *scan_cursor >= 254 {
                *scan_cursor = 0;
            }
            *scan_poll_div = 6;
            crate::serial_println!("[NET] LAN discovery: WSD Probe + NBSTAT query");
        }
        if !smb_busy && *scan_cursor < 254 && *mask != [0; 4] {
            *scan_poll_div = scan_poll_div.saturating_add(1);
            if *scan_poll_div >= 6 || now.is_some() {
                *scan_poll_div = 0;
                for _ in 0..8 {
                    if *scan_cursor >= 254 {
                        break;
                    }
                    if let Some(target) = crate::discovery::scan_target(ip, *mask, *scan_cursor) {
                        let len = crate::discovery::arp_request(tx, card_mac, ip, target);
                        if dev.transmit(&tx[..len]).is_err() {
                            break;
                        }
                    }
                    *scan_cursor += 1;
                }
                if *scan_cursor == 254 {
                    changed = true;
                    info!("Quét LAN hoàn tất: {} máy tìm được, ARP học được {} địa chỉ", *peer_count, *arp_count);
                }
            }
        }
    }

    if bound.is_none() && link_up && *ticks >= 4 {
        let len = netwire::dhcp_request(tx, card_mac, *xid, *offered);
        if dev.transmit(&tx[..len]).is_ok() {
            *ticks = 0;
            crate::log_info!(
                "[NET] DHCP {} tx_ok=true tx_cnt={}",
                if offered.is_some() {
                    "REQUEST"
                } else {
                    "DISCOVER"
                },
                dev.tx_packets()
            );
        } else {
            // Back off bo timer DHCP tranh spam het nhat ky khi xHCI endpoint loi.
            *ticks = 0;
            crate::log_warn!("[NET] DHCP tx err");
        }
    }

    IS_BOUND.store(bound.is_some() || link_up, Ordering::Relaxed);
    changed
}

pub fn poll(now: Option<crate::rtc::DateTime>) -> bool {
    // Đảm bảo hook nhận TCP cho module socket đã được đăng ký (chỉ một lần).
    crate::network::tcp_init_rx();
    let mut state = STATE.lock();
    let now_tick = crate::timer::ticks();
    let mut wifi_mlme_changed = false;

    // Quet va dang ky thiet bi mang USB moi (ASIX AX88772 / CDC-ECM) neu xHCI da khoi tao;
    // cap nhat trang thai lien cac card da bind (1 lan/giay, khong block GUI).
    // `xhci` lay tu `XHCI.as_mut()` o diem goi ngoai cung; khong lay alias lai ben trong driver.
    if let Some(xhci) = crate::xhci::xhci_mut() {
        usb_net::poll_and_register(xhci);
        usb_net::poll_links(xhci);
    }

    // Neu chua co bo dieu dieu chinh LAN (PCI/Wi-Fi) va co thiet bi USB net: khoi dong cai tien lien.
    // Cho phep kich hoat USB LAN ngay khi dang chon Wi-Fi (neu chua co PCI LAN), de ưu tiên mang day.
    if state.card.is_none() {
        let wifi_connected = state
            .wifi
            .as_ref()
            .is_some_and(|w| w.state() == WifiState::Connected);
        if let Some(idx) = usb_net::first_link_up_index() {
            if let Some(mut dev) = usb_net::take_device(idx) {
                // Neu dang chon Wi-Fi nhung chua ket noi, tam bo chon Wi-Fi de uu tien mang day USB LAN.
                if state.wifi_selected && !wifi_connected {
                    state.wifi_selected = false;
                    crate::log_info!(
                        "[USB-NET] tam bo chon Wi-Fi de uu tien mang day USB LAN."
                    );
                }
                activate_usb_backend(&mut state, dev, true);
            }
        } else if let Some(idx) = usb_net::first_index() {
            if let Some(mut dev) = usb_net::take_device(idx) {
                if state.wifi_selected && !wifi_connected {
                    state.wifi_selected = false;
                    crate::log_info!(
                        "[USB-NET] tam bo chon Wi-Fi de uu tien mang day USB LAN."
                    );
                }
                activate_usb_backend(&mut state, dev, false);
            }
        }
    }

    let State {
        card,
        wifi,
        wifi_selected,
        rx,
        tx,
        xid,
        offered,
        bound,
        lease,
        ticks,
        discovery_ticks,
        discovery_id,
        mask,
        router,
        dns_ip,
        scan_cursor,
        scan_poll_div,
        last_second,
        peers,
        peer_count,
        arp_table,
        arp_count,
        arp_probe_sent,
        raw_rx_logged,
        last_link_up,
        ..
    } = &mut *state;

    // Cap nhat trang thai lien cua the USB dang active (~1 Hz = 100 ticks PIT).
    // The duoc lay khoi ra khoi `DEVICES` boi `take_device()`, nen `poll_links()` khong cap nhat no nua.
    if unsafe { now_tick.saturating_sub(USB_NET_LAST_LINK_TICK) } >= 100 {
        unsafe { USB_NET_LAST_LINK_TICK = now_tick; }
        if let Some(xhci) = crate::xhci::xhci_mut() {
            if let Some(NicBackend::UsbNet(ref mut usb_dev)) = card.as_mut() {
                let old_link = usb_dev.is_link_up();
                let new_link = usb_dev.refresh_link(xhci);
                if old_link != new_link {
                    if new_link {
                        crate::log_info!("[USB-NET] link changed UP");
                        *ticks = 4; // Gui ngay DHCP DISCOVER o chu poll ke tiep
                        *arp_probe_sent = false;
                    } else {
                        crate::log_info!("[USB-NET] link changed DOWN");
                    }
                }
            }
        }
    }

    // Luôn tiến hành quét kênh MLME và nhận Beacon / Auth / Assoc / EAPOL nền cho Wi-Fi nếu có.
    let wifi_before = wifi.as_ref().map(|w| (w.state(), w.scan_revision()));
    if let Some(w) = wifi.as_mut() {
        w.poll_mlme(now_tick);
        if !*wifi_selected || !w.is_link_up() {
            for _ in 0..32 {
                if w.receive(rx).is_err() {
                    break;
                }
            }
        }
        if Some((w.state(), w.scan_revision())) != wifi_before {
            wifi_mlme_changed = true;
        }
    }

    let dev: &mut dyn NetDevice = if *wifi_selected {
        if let Some(w) = wifi.as_mut() {
            w
        } else if let Some(backend) = card.as_mut() {
            *wifi_selected = false;
            backend.as_dev_mut()
        } else {
            if wifi_mlme_changed {
                bump_generation();
            }
            return wifi_mlme_changed;
        }
    } else if let Some(backend) = card.as_mut() {
        backend.as_dev_mut()
    } else if let Some(w) = wifi.as_mut() {
        w
    } else {
        let mut smb = SMB.lock();
        if smb.is_busy() {
            let (_, smb_changed) = smb.poll_tx([0; 6], None, [0; 4], [0; 4], tx, now_tick);
            if smb_changed || wifi_mlme_changed {
                bump_generation();
            }
            return smb_changed || wifi_mlme_changed;
        }
        if wifi_mlme_changed {
            bump_generation();
        }
        return wifi_mlme_changed;
    };

    let mut expired_change = false;
    if let Some(t) = now {
        let second = t.hour as u32 * 3600 + t.minute as u32 * 60 + t.second as u32;
        let elapsed = match *last_second {
            None => 1,
            Some(prev) => ((second + 86400 - prev) % 86400).max(1),
        };
        *last_second = Some(second);
        *ticks = ticks.saturating_add(elapsed);
        *discovery_ticks = discovery_ticks.saturating_add(elapsed);
        if bound.is_some() {
            *lease = lease.saturating_sub(elapsed);
            if *lease == 0 {
                *bound = None;
                *offered = None;
                *ticks = 4;
                *peer_count = 0;
                *discovery_ticks = 30;
                expired_change = true;
                crate::log_warn!("Mạng DHCP đã hết hạn; đang cấp lại");
            }
        }
    }

    let mut changed = poll_network(
        dev,
        rx,
        tx,
        xid,
        offered,
        bound,
        lease,
        ticks,
        discovery_ticks,
        discovery_id,
        mask,
        router,
        dns_ip,
        scan_cursor,
        scan_poll_div,
        peers,
        peer_count,
        arp_table,
        arp_count,
        arp_probe_sent,
        raw_rx_logged,
        last_link_up,
        now,
        now_tick,
    ) || expired_change
        || wifi_mlme_changed;

    if let Some(w) = state.wifi.as_ref() {
        if Some((w.state(), w.scan_revision())) != wifi_before {
            changed = true;
        }
    }

    if changed {
        bump_generation();
    }
    changed
}
