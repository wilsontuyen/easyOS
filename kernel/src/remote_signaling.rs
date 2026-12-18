//! Signaling client cho Easy Remote Desktop (Giai đoạn 3).
//! Kết nối TCP đến signaling server, đăng ký ID phiên, giữ kết nối và
//! xử lý reconnect khi mất IP/link. Không cấp phát heap, không dùng alloc.
//!
//! Giao thức: framing 4-byte big-endian + mã hóa ChaCha20-Poly1305 (RFC 8439)
//! với APP_KEY = "q3tu0y7j", JSON tối giản.
//!   - Gửi: [len:4][nonce:12][ciphertext][tag:16]
//!   - Nhận: stream buffer rx_buf, tách khung khi đủ 4 + len byte.
//!
//! Luồng:
//!   1. Có IP LAN → trạng thái Connecting, gửi TCP SYN đến target đầu tiên.
//!   2. Nhận SYN-ACK → gửi ACK, chuyển Connected, gửi register + ping.
//!   3. Nhận pong → chuyển Registered, gửi heartbeat định kỳ.
//!   4. Mất IP/link hoặc timeout → Disconnected, xoay host tiếp theo.

use crate::log;
use crate::ps2::InputEvent;
use crate::remote_crypto;
use crate::remote_desktop;
use crate::smb::build_tcp_frame;
use crate::timer;
use core::sync::atomic::{AtomicU16, Ordering};
use spin::Mutex;

const FRAME_SIZE: usize = 1536;

/// Kích thước tối đa payload JSON mỗi khung TCP (giữ dưới MSS 1460, an toàn stack).
const SIGNALING_MSG_MAX: usize = 512;

/// Cổng signaling mặc định ban đầu.
pub const DEFAULT_SERVER_PORT: u16 = 8765;

/// Biến cổng máy chủ signaling hiện hành — có thể thay đổi trực tiếp trong code
/// hoặc nhập từ ô "Cổng" trong hộp thoại "Cài đặt máy chủ".
pub static SERVER_PORT: AtomicU16 = AtomicU16::new(DEFAULT_SERVER_PORT);

/// Đọc giá trị cổng signaling hiện đang cấu hình.
pub fn configured_port() -> u16 {
    let p = SERVER_PORT.load(Ordering::Relaxed);
    if p == 0 { DEFAULT_SERVER_PORT } else { p }
}

/// IP dự phòng dùng khi servers chứa tên miền không phân giải được.
pub const DEFAULT_SERVER_IP: [u8; 4] = [10, 0, 2, 2];

/// Danh sách máy chủ signaling mặc định (phân cách bằng dấu phẩy).
pub const DEFAULT_SERVERS: &str = "homed.auavn.com";

/// Số target tối đa (static, không alloc).
const MAX_TARGETS: usize = 4;

/// Kích thước stream RX buffer (dùng để tách khung 4-byte framing).
const RX_BUF_SIZE: usize = 2048;

/// Chuỗi khóa mã hóa (dùng cho remote_crypto::derive_key).
const APP_KEY: &str = "q3tu0y7j";

/// Cờ TCP.
const FLAG_FIN: u8 = 0x01;
const FLAG_SYN: u8 = 0x02;
const FLAG_RST: u8 = 0x04;
const FLAG_ACK: u8 = 0x10;
const FLAG_PSH_ACK: u8 = 0x18;

/// Timing (tính theo 100 Hz ticks).
const CONNECT_TIMEOUT_TICKS: u64 = 400;   // 4s chờ SYN-ACK
const VERIFY_TIMEOUT_TICKS: u64 = 400;    // 4s chờ pong sau register+ping
const HEARTBEAT_TICKS: u64 = 2000;        // 20s gửi {"action":"ping"}
const PONG_TIMEOUT_TICKS: u64 = 5000;     // 50s không pong thì ngắt
const HOST_RETRY_DELAY_TICKS: u64 = 200;  // 2s giữa các host
const CYCLE_RETRY_DELAY_TICKS: u64 = 1200; // 12s sau khi thử hết danh sách
const DNS_TIMEOUT_TICKS: u64 = 300;       // 3s chờ DNS response
const DNS_MAX_RETRIES: u8 = 3;            // Tối đa 3 lần gửi lại DNS query
const DNS_PORT: u16 = 53;                 // Cổng DNS

/// Throttle log `[REMOTE] Start DNS` / `ARP wait`: chỉ in lại khi đổi trạng thái
/// hoặc mỗi 30 giây (3000 ticks @ 100 Hz) để không làm trôi log boot.
const REMOTE_LOG_THROTTLE_TICKS: u64 = 3000;

/// Ghi log `[REMOTE]` đồng thời ra serial và SystemLog (không alloc, an toàn stack).
macro_rules! remote_log {
    ($fmt:literal $(, $args:expr)* $(,)?) => {{
        use core::fmt::Write;
        let mut buf = log::LogBuf::new();
        let _ = write!(buf, $fmt $(, $args)*);
        let msg = buf.text();
        crate::serial_println!("{}", msg);
        log::log_raw(crate::log::LogLevel::Info, msg);
    }};
}

/// Trạng thái phiên signaling (dùng cho UI / public API).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SignalingState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Registered,
}

/// Trạng thái worker nội bộ (state machine, không thread).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WorkerState {
    Idle,
    DnsResolving,
    Connecting,
    Connected,
    Registered,
}

impl Default for WorkerState {
    fn default() -> Self {
        WorkerState::Idle
    }
}

/// Một target signaling (IP hoặc hostname, cổng).
#[derive(Clone, Copy, Debug)]
struct Target {
    ip: [u8; 4],           // IP nếu chỉ định trực tiếp, [0;4] nếu là hostname
    port: u16,
    hostname: [u8; 64],    // Hostname nếu là tên miền
    hostname_len: usize,   // 0 nếu là IP-based
    resolved: Option<[u8; 4]>, // IP đã phân giải (Some nếu IP-based hoặc sau DNS)
}

impl Default for Target {
    fn default() -> Self {
        Target {
            ip: [0; 4],
            port: 0,
            hostname: [0; 64],
            hostname_len: 0,
            resolved: None,
        }
    }
}

/// Trạng thái worker (state machine, không thread).
pub struct SignalingClient {
    /// Chuỗi servers thô (phân cách ',') để hiển thị trên dialog.
    servers: [u8; 128],
    servers_len: usize,
    /// Targets đã parse (tối đa MAX_TARGETS).
    targets: [Target; MAX_TARGETS],
    targets_len: usize,
    target_idx: usize,
    gen: u32,
    /// Trạng thái worker nội bộ.
    wstate: WorkerState,
    /// Cổng nguồn TCP (xoay vòng mỗi phiên SYN mới).
    our_port: u16,
    /// ID giao dịch DNS (tăng mỗi lần gửi query).
    dns_id: u16,
    /// Tick gửi DNS query gần nhất.
    dns_tick: u64,
    /// Số lần thử lại DNS cho target hiện tại.
    dns_retries: u8,
    /// Tick chờ ARP next-hop cho DNS server (~30 ticks = 0.3s).
    arp_wait_tick: u64,
    /// Tick log `[REMOTE] Start DNS` gần nhất (throttle).
    last_dns_log_tick: u64,
    /// Giá trị `dns_retries` lần log DNS gần nhất (dùng để phát hiện đổi trạng thái).
    last_dns_log_retry: u8,
    /// Tick log `[REMOTE] ARP wait` gần nhất (throttle).
    last_arp_log_tick: u64,
    /// IP mục tiêu lần log ARP gần nhất (dùng để phát hiện đổi trạng thái).
    last_arp_log_target: [u8; 4],
    our_ip: [u8; 4],
    our_mac: [u8; 6],
    dst_mac: [u8; 6],
    have_dst_mac: bool,
    ip_id: u16,
    our_seq: u32,
    srv_seq: u32,
    /// Khóa mã hóa đã derive (32 byte, tính trong init).
    app_key: [u8; 32],
    /// Nonce counter cho encrypt_payload (bắt đầu từ 1, tăng mỗi lần gửi).
    send_nonce_counter: u64,
    /// Cờ: cần gửi SYN (chỉ set 1 lần khi chuyển Idle -> Connecting).
    need_syn: bool,
    /// Cờ: cần gửi ACK (sau SYN-ACK hoặc khi nhận payload có dữ liệu).
    need_ack: bool,
    /// Cờ: đã nhận RST từ server.
    reset_received: bool,
    /// Cờ: đã nhận FIN từ server.
    fin_received: bool,
    initialized: bool,
    last_tick: u64,
    connect_tick: u64,
    verify_tick: u64,
    heartbeat_tick: u64,
    last_pong_tick: u64,
    reconnect_tick: u64,
    last_activity_tick: u64,
    /// Stream RX buffer (nội dung TCP đã nhận, chưa tách khung).
    rx_buf: [u8; RX_BUF_SIZE],
    rx_len: usize,
    /// IP/Cổng hiện tại (便利 fields cho API công khai).
    server_ip: [u8; 4],
    server_port: u16,
    registered: bool,
    register_pending: bool,
    error: Option<&'static str>,
}

static SIGNALING: Mutex<SignalingClient> = Mutex::new(SignalingClient {
    servers: [0; 128],
    servers_len: 0,
    targets: [Target {
        ip: [0; 4],
        port: 0,
        hostname: [0; 64],
        hostname_len: 0,
        resolved: None,
    }; MAX_TARGETS],
    targets_len: 0,
    target_idx: 0,
    gen: 0,
    wstate: WorkerState::Idle,
    our_port: 49152,
    dns_id: 1,
    dns_tick: 0,
    dns_retries: 0,
    arp_wait_tick: 0,
    last_dns_log_tick: 0,
    last_dns_log_retry: 0,
    last_arp_log_tick: 0,
    last_arp_log_target: [0; 4],
    our_ip: [0; 4],
    our_mac: [0; 6],
    dst_mac: [0xff; 6],
    have_dst_mac: false,
    ip_id: 1,
    our_seq: 1000,
    srv_seq: 0,
    app_key: [0; 32],
    send_nonce_counter: 1,
    need_syn: false,
    need_ack: false,
    reset_received: false,
    fin_received: false,
    initialized: false,
    last_tick: 0,
    connect_tick: 0,
    verify_tick: 0,
    heartbeat_tick: 0,
    last_pong_tick: 0,
    reconnect_tick: 0,
    last_activity_tick: 0,
    rx_buf: [0; RX_BUF_SIZE],
    rx_len: 0,
    server_ip: DEFAULT_SERVER_IP,
    server_port: DEFAULT_SERVER_PORT,
    registered: false,
    register_pending: false,
    error: None,
});

// ============================================================================
// Mã hóa / giải mã khung signaling (ChaCha20-Poly1305 qua remote_crypto)
// ============================================================================

/// Mã hóa JSON payload thành khung gửi: [len:4][nonce:12][ciphertext][tag:16].
/// Trả về độ dài tổng (4 + enc_len), hoặc 0 nếu lỗi.
fn encode_framed_msg(s: &SignalingClient, json: &str, tx: &mut [u8]) -> usize {
    let enc_len = match remote_crypto::encrypt_payload(
        json.as_bytes(),
        &s.app_key,
        s.send_nonce_counter,
        &mut tx[4..],
    ) {
        Some(n) => n,
        None => return 0,
    };
    // Tăng nonce counter sau khi dùng thành công.
    // (s là &SignalingClient, không thể mutate; caller tự tăng qua s.send_nonce_counter
    //  nếu cần. Ở đây chúng ta chỉ đọc, caller sẽ tăng sau khi gửi thành công.)
    tx[0..4].copy_from_slice(&(enc_len as u32).to_be_bytes());
    4 + enc_len
}

/// Giải mã một khung đã nhận từ rx_buf.
/// Trả về Some(độ dài plaintext) hoặc None nếu lỗi.
fn decode_framed_msg(s: &SignalingClient, rx: &[u8], out: &mut [u8; SIGNALING_MSG_MAX]) -> Option<usize> {
    if rx.len() < 4 {
        return None;
    }
    let msg_len = u32::from_be_bytes([rx[0], rx[1], rx[2], rx[3]]) as usize;
    if msg_len < 28 || msg_len > SIGNALING_MSG_MAX || rx.len() < 4 + msg_len {
        return None;
    }
    remote_crypto::decrypt_payload(&rx[4..4 + msg_len], &s.app_key, out)
}

// ============================================================================
// Parse JSON tối giản (không alloc)
// ============================================================================

/// Lấy giá trị chuỗi của một key trong JSON đơn giản.
/// Tìm `"key":"value"` hoặc `"key": "value"`.
fn json_get_str<'a>(json: &'a str, key: &str) -> Option<&'a str> {
    let key_bytes = key.as_bytes();
    if key_bytes.len() + 2 > 64 {
        return None;
    }
    let mut search = [0u8; 64];
    search[0] = b'"';
    search[1..1 + key_bytes.len()].copy_from_slice(key_bytes);
    search[1 + key_bytes.len()] = b'"';
    let search_len = 2 + key_bytes.len();
    let search_str = core::str::from_utf8(&search[..search_len]).unwrap_or("");

    let mut pos = 0;
    while let Some(idx) = json[pos..].find(search_str) {
        let start = pos + idx + search_len;
        let rest = &json[start..];
        let rest = rest.trim_start();
        if !rest.starts_with(':') {
            pos = start;
            continue;
        }
        let rest = rest[1..].trim_start();
        if !rest.starts_with('"') {
            return None;
        }
        let rest = &rest[1..];
        let end = rest.find('"')?;
        return Some(&rest[..end]);
    }
    None
}

/// Lấy giá trị số nguyên (u16) của một key.
fn json_get_u16<'a>(json: &'a str, key: &str) -> Option<u16> {
    let key_bytes = key.as_bytes();
    if key_bytes.len() + 2 > 64 {
        return None;
    }
    let mut search = [0u8; 64];
    search[0] = b'"';
    search[1..1 + key_bytes.len()].copy_from_slice(key_bytes);
    search[1 + key_bytes.len()] = b'"';
    let search_len = 2 + key_bytes.len();
    let search_str = core::str::from_utf8(&search[..search_len]).unwrap_or("");

    let mut pos = 0;
    while let Some(idx) = json[pos..].find(search_str) {
        let start = pos + idx + search_len;
        let rest = &json[start..];
        let rest = rest.trim_start();
        if !rest.starts_with(':') {
            pos = start;
            continue;
        }
        let rest = rest[1..].trim_start();
        let end = rest.find(|c: char| !c.is_ascii_digit())?;
        return rest[..end].parse::<u16>().ok();
    }
    None
}

// ============================================================================
// Parse danh sách targets từ chuỗi servers
// ============================================================================

/// Kiểm tra xem chuỗi có phải là IPv4 (chỉ chữ số và dấu '.') không.
fn is_ipv4(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut dots = 0u8;
    let mut digits = 0u8;
    for &b in s.as_bytes() {
        if b == b'.' {
            dots += 1;
            digits = 0;
        } else if b.is_ascii_digit() {
            digits += 1;
            if digits > 3 {
                return false;
            }
        } else {
            return false;
        }
    }
    dots == 3 && digits > 0
}

/// Phân tích một mục "IP", "IP:PORT" hoặc "hostname:PORT" thành Target.
/// Nếu là tên miền, lưu vào `hostname` và để `resolved = None` (chưa phân giải).
fn parse_target_one(item: &str) -> Option<Target> {
    let item = item.trim();
    if item.is_empty() {
        return None;
    }

    let (name_part, port_part) = match item.rfind(':') {
        Some(colon_idx) if colon_idx > 0 => {
            let port_str = &item[colon_idx + 1..];
            let port: u16 = port_str.parse().ok()?;
            let name_part = &item[..colon_idx];
            (name_part, Some(port))
        }
        _ => (item, None),
    };

    if is_ipv4(name_part) {
        // Địa chỉ IP trực tiếp.
        let mut ip = [0u8; 4];
        let mut idx = 0usize;
        let mut num: u32 = 0;
        let mut digits = 0usize;
        for &b in name_part.as_bytes() {
            if b == b'.' {
                if num > 255 {
                    return None;
                }
                ip[idx] = num as u8;
                idx += 1;
                num = 0;
                digits = 0;
            } else {
                num = num * 10 + (b - b'0') as u32;
                digits += 1;
                if digits > 3 || num > 255 {
                    return None;
                }
            }
        }
        if num > 255 {
            return None;
        }
        ip[3] = num as u8;
        let resolved = Some(ip);
        Some(Target {
            ip,
            port: port_part.unwrap_or_else(configured_port),
            hostname: [0; 64],
            hostname_len: 0,
            resolved,
        })
    } else {
        // Tên miền: lưu hostname, chưa có IP.
        let bytes = name_part.as_bytes();
        if bytes.len() > 64 {
            return None;
        }
        let mut hostname = [0u8; 64];
        hostname[..bytes.len()].copy_from_slice(bytes);
        Some(Target {
            ip: [0; 4],
            port: port_part.unwrap_or_else(configured_port),
            hostname,
            hostname_len: bytes.len(),
            resolved: None,
        })
    }
}

/// Parse toàn bộ chuỗi servers phân cách bằng ','. Lọc trùng (ip, port).
fn parse_targets(servers: &str, targets: &mut [Target; MAX_TARGETS]) -> usize {
    let mut count = 0;
    for item in servers.split(',') {
        if count >= MAX_TARGETS {
            break;
        }
        let t = match parse_target_one(item) {
            Some(t) => t,
            None => continue,
        };
        let mut dup = false;
        for i in 0..count {
            if targets[i].ip == t.ip
                && targets[i].port == t.port
                && targets[i].hostname_len == t.hostname_len
                && targets[i].hostname[..targets[i].hostname_len] == t.hostname[..t.hostname_len]
            {
                dup = true;
                break;
            }
        }
        if !dup {
            targets[count] = t;
            count += 1;
        }
    }
    count
}

/// Lấy target hiện tại (theo target_idx), kèm IP đã phân giải nếu có.
fn current_target(s: &SignalingClient) -> Option<Target> {
    if s.target_idx < s.targets_len {
        Some(s.targets[s.target_idx])
    } else {
        None
    }
}

/// IP đích của target hiện tại (đã phân giải qua DNS nếu là hostname).
/// Trả về `None` nếu chưa biết IP (hostname chưa phân giải).
#[allow(dead_code)]
fn current_target_ip(s: &SignalingClient) -> Option<[u8; 4]> {
    current_target(s).and_then(|t| t.resolved)
}

// ============================================================================
// Helper: build frame (đóng gói TCP cho signaling)
// ============================================================================

/// Tra MAC next-hop cho `server_ip` và cập nhật `s.dst_mac` / `s.have_dst_mac`.
/// Trả về `true` nếu đã biết MAC (có thể gửi ngay), `false` nếu cần gửi ARP trước.
fn resolve_server_mac(s: &mut SignalingClient) -> bool {
    let Some((_mac, ip_mask, _, _)) = crate::network::status_detail() else {
        return false;
    };
    let (our_ip, mask) = match ip_mask {
        Some((ip, mask)) => (ip, mask),
        None => return false,
    };
    let gateway = crate::network::gateway_ip().unwrap_or([0; 4]);
    match crate::network::resolve_next_hop(s.server_ip, our_ip, mask, gateway) {
        Some(mac) => {
            s.dst_mac = mac;
            s.have_dst_mac = true;
            true
        }
        None => {
            s.have_dst_mac = false;
            false
        }
    }
}

fn build_syn(s: &mut SignalingClient, tx: &mut [u8; FRAME_SIZE]) -> usize {
    let dst = if s.have_dst_mac { s.dst_mac } else { [0xff; 6] };
    let len = build_tcp_frame(
        tx,
        s.our_mac,
        dst,
        s.our_ip,
        s.server_ip,
        s.ip_id,
        s.our_port,
        s.server_port,
        s.our_seq,
        0,
        FLAG_SYN,
        &[],
    );
    s.ip_id = s.ip_id.wrapping_add(1);
    s.our_seq = s.our_seq.wrapping_add(1);
    len
}

fn build_ack(s: &mut SignalingClient, tx: &mut [u8; FRAME_SIZE]) -> usize {
    let len = build_tcp_frame(
        tx,
        s.our_mac,
        if s.have_dst_mac { s.dst_mac } else { [0xff; 6] },
        s.our_ip,
        s.server_ip,
        s.ip_id,
        s.our_port,
        s.server_port,
        s.our_seq,
        s.srv_seq,
        FLAG_ACK,
        &[],
    );
    s.ip_id = s.ip_id.wrapping_add(1);
    len
}

fn build_json_frame(
    s: &mut SignalingClient,
    tx: &mut [u8; FRAME_SIZE],
    json: &str,
) -> usize {
    let payload_len = encode_framed_msg(s, json, tx);
    if payload_len == 0 {
        return 0;
    }
    // Tăng nonce counter cho lần gửi tiếp theo.
    s.send_nonce_counter = s.send_nonce_counter.wrapping_add(1);

    // Sao chép payload vào tạm để tránh mượn tx cùng lúc làm đối số đầu và payload.
    let mut payload = [0u8; SIGNALING_MSG_MAX];
    payload[..payload_len].copy_from_slice(&tx[..payload_len]);

    let dst = if s.have_dst_mac { s.dst_mac } else { [0xff; 6] };
    let len = build_tcp_frame(
        tx,
        s.our_mac,
        dst,
        s.our_ip,
        s.server_ip,
        s.ip_id,
        s.our_port,
        s.server_port,
        s.our_seq,
        s.srv_seq,
        FLAG_PSH_ACK,
        &payload[..payload_len],
    );
    s.ip_id = s.ip_id.wrapping_add(1);
    s.our_seq = s.our_seq.wrapping_add(payload_len as u32);
    len
}

// ============================================================================
// API công khai
// ============================================================================

/// Đặt thông tin màn hình (gọi từ main.rs sau khi tạo canvas).
pub fn set_screen_info(_w: usize, _h: usize, _stride: usize, _bpp: usize) {}

/// Khởi tạo client signaling (máy chủ mặc định). Gọi một lần; gọi lại lần sau
/// là no-op.
pub fn init() {
    let mut s = SIGNALING.lock();
    if s.initialized {
        return;
    }
    s.initialized = true;
    s.wstate = WorkerState::Idle;
    s.error = None;
    s.registered = false;
    s.register_pending = false;
    s.have_dst_mac = false;
    s.rx_len = 0;
    s.gen = 0;
    s.target_idx = 0;
    s.targets_len = 0;
    s.our_port = 49152;
    s.send_nonce_counter = 1;
    s.need_syn = false;
    s.need_ack = false;
    s.reset_received = false;
    s.fin_received = false;
    s.arp_wait_tick = 0;
    // Derive khóa mã hóa từ APP_KEY.
    s.app_key = remote_crypto::derive_key(APP_KEY);
    let default = DEFAULT_SERVERS.as_bytes();
    let n = default.len().min(128);
    s.servers[..n].copy_from_slice(&default[..n]);
    s.servers_len = n;
    // Copy servers string before mutable borrow of targets.
    let servers_str = core::str::from_utf8(&s.servers[..n]).unwrap_or("");
    let mut targets_local = [Target {
        ip: [0; 4],
        port: 0,
        hostname: [0; 64],
        hostname_len: 0,
        resolved: None,
    }; MAX_TARGETS];
    let targets_len = parse_targets(servers_str, &mut targets_local);
    s.targets = targets_local;
    s.targets_len = targets_len;
    if let Some(t) = current_target(&*s) {
        s.server_ip = t.ip;
        s.server_port = t.port;
        if t.resolved.is_some() {
            s.error = None;
        } else {
            s.error = Some("Đang phân giải tên miền");
        }
    } else {
        s.server_ip = [0, 0, 0, 0];
        s.server_port = configured_port();
        s.error = Some("Chưa có target signaling");
    }
    let _ = crate::network::register_tcp_hook(on_tcp_frame);
    let _ = crate::network::register_udp_hook(on_udp_frame);
}

/// Thay đổi danh sách máy chủ signaling (giữ nguyên cổng `SERVER_PORT` hiện hành).
pub fn set_servers(servers: &str) {
    let port = configured_port();
    set_servers_and_port(servers, port);
}

/// Thay đổi cổng máy chủ signaling (gán vào biến `SERVER_PORT` và kết nối lại).
#[allow(dead_code)]
pub fn set_server_port(port: u16) {
    if port == 0 {
        return;
    }
    SERVER_PORT.store(port, Ordering::Relaxed);
    let (buf, len) = servers_raw();
    if let Ok(servers) = core::str::from_utf8(&buf[..len]) {
        set_servers_and_port(servers, port);
    }
}

/// Thay đổi đồng thời danh sách máy chủ và biến cổng `SERVER_PORT` (từ hộp thoại "Cài đặt máy chủ").
pub fn set_servers_and_port(servers: &str, port: u16) {
    if port > 0 {
        SERVER_PORT.store(port, Ordering::Relaxed);
    }
    let active_port = configured_port();
    let mut s = SIGNALING.lock();
    let bytes = servers.as_bytes();
    let n = bytes.len().min(128);
    s.servers[..n].copy_from_slice(&bytes[..n]);
    s.servers_len = n;
    s.gen = s.gen.wrapping_add(1);
    s.target_idx = 0;
    let servers_str = core::str::from_utf8(&s.servers[..n]).unwrap_or("");
    let mut targets_local = [Target {
        ip: [0; 4],
        port: 0,
        hostname: [0; 64],
        hostname_len: 0,
        resolved: None,
    }; MAX_TARGETS];
    let targets_len = parse_targets(servers_str, &mut targets_local);
    s.targets = targets_local;
    s.targets_len = targets_len;
    if let Some(t) = current_target(&*s) {
        s.server_ip = t.ip;
        s.server_port = t.port;
        if t.resolved.is_some() {
            s.error = None;
        } else {
            s.error = Some("Đang phân giải tên miền");
        }
    } else {
        s.server_ip = [0, 0, 0, 0];
        s.server_port = active_port;
        s.error = Some("Chưa có target signaling");
    }
    s.wstate = WorkerState::Idle;
    s.have_dst_mac = false;
    s.dst_mac = [0xff; 6];
    s.registered = false;
    s.rx_len = 0;
    s.reconnect_tick = 0;
    s.our_port = 49152;
    s.dns_id = 1;
    s.dns_tick = 0;
    s.dns_retries = 0;
    s.arp_wait_tick = 0;
    s.send_nonce_counter = 1;
    s.need_syn = false;
    s.need_ack = false;
    s.reset_received = false;
    s.fin_received = false;
    // Nếu có target hợp lệ thì xóa lỗi.
    if s.targets_len > 0 {
        s.error = None;
    }
}

/// Trả về danh sách máy chủ thô (buffer + độ dài) để hiển thị trên dialog.
pub fn servers_raw() -> ([u8; 128], usize) {
    let s = SIGNALING.lock();
    (s.servers, s.servers_len)
}

/// Trả về địa chỉ máy chủ signaling hiện tại (IP đã phân tích, cổng).
#[allow(dead_code)]
pub fn server_addr() -> ([u8; 4], u16) {
    let s = SIGNALING.lock();
    (s.server_ip, s.server_port)
}

/// Trả về trạng thái hiện tại để hiển thị trên panel.
pub fn state() -> SignalingState {
    let s = SIGNALING.lock();
    match s.wstate {
        WorkerState::Idle => SignalingState::Disconnected,
        WorkerState::DnsResolving => SignalingState::Connecting,
        WorkerState::Connecting => SignalingState::Connecting,
        WorkerState::Connected => SignalingState::Connected,
        WorkerState::Registered => SignalingState::Registered,
    }
}

/// `true` sau khi server xác nhận đăng ký ID.
#[allow(dead_code)]
pub fn is_registered() -> bool {
    SIGNALING.lock().registered
}

/// Chuỗi hiển thị trạng thái (tiếng Việt, qua i18n ở panel).
#[allow(dead_code)]
pub fn state_label() -> &'static str {
    let s = SIGNALING.lock();
    match s.wstate {
        WorkerState::Idle | WorkerState::Connecting => {
            if s.error.is_some() { "Lỗi kết nối" } else { "Chưa kết nối" }
        }
        WorkerState::DnsResolving => "Đang phân giải tên miền",
        WorkerState::Connected => "Đã kết nối TCP",
        WorkerState::Registered => "Đã đăng ký ID",
    }
}

/// Lỗi gần nhất (nếu có).
#[allow(dead_code)]
pub fn last_error() -> Option<&'static str> {
    SIGNALING.lock().error
}

/// Trả về nhãn trạng thái chi tiết theo đúng bước hiện tại, dùng cho thanh
/// trạng thái cửa sổ "Hỗ trợ từ xa" (render_panel của remote_desktop).
pub fn status_detail_label() -> &'static str {
    let s = SIGNALING.lock();
    match s.wstate {
        WorkerState::DnsResolving => {
            // Đang chờ ARP response cho DNS server / Gateway?
            let now = timer::ticks();
            if now < s.arp_wait_tick {
                "Đang tìm Gateway (ARP)..."
            } else {
                "Đang phân giải DNS..."
            }
        }
        WorkerState::Connecting => "Đang mở kết nối TCP...",
        WorkerState::Connected => "Đang xác thực Signaling...",
        WorkerState::Registered => "Kết nối Signaling thành công!",
        WorkerState::Idle => {
            if let Some(e) = s.error {
                e
            } else {
                "Chưa kết nối signaling"
            }
        }
    }
}

/// Được `network.rs` gọi khi có frame TCP đến chúng ta (ngoài lock STATE).
pub fn on_tcp_frame(
    src_mac: [u8; 6],
    src_ip: [u8; 4],
    _dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    tcp_seq: u32,
    tcp_ack: u32,
    tcp_flags: u8,
    payload: &[u8],
) {
    let mut s = SIGNALING.lock();
    if !s.initialized {
        return;
    }
    if dst_port != s.our_port {
        return;
    }
    if src_ip != s.server_ip || src_port != s.server_port {
        return;
    }

    s.dst_mac = src_mac;
    s.have_dst_mac = true;
    s.last_activity_tick = timer::ticks();

    // Xử lý cờ RST trước.
    if tcp_flags & FLAG_RST != 0 {
        s.reset_received = true;
        return;
    }

    // Lưu payload vào rx_buf TRƯỚC khi kiểm tra FIN (tránh mất dữ liệu trong gói PSH+ACK+FIN).
    if !payload.is_empty() {
        // Chỉ chấp nhận nếu seq khớp (tránh gói trùng lặp).
        if tcp_seq == s.srv_seq {
            let len = payload.len().min(RX_BUF_SIZE - s.rx_len);
            if len > 0 {
                let start = s.rx_len;
                let end = start + len;
                s.rx_buf[start..end].copy_from_slice(&payload[..len]);
                s.rx_len = end;
            }
            s.srv_seq = tcp_seq.wrapping_add(len as u32);
            s.need_ack = true;
        }
        // Gói trùng lặp (tcp_seq != s.srv_seq): bỏ qua, không cập nhật srv_seq.
    }

    // Xử lý cờ FIN (sau khi đã đọc payload).
    if tcp_flags & FLAG_FIN != 0 {
        s.srv_seq = s.srv_seq.wrapping_add(1);
        s.need_ack = true;
        s.fin_received = true;
        return;
    }

    // Trong trạng thái Connecting, nhận SYN-ACK hoàn tất bắt tay 3 bước.
    if s.wstate == WorkerState::Connecting
        && tcp_flags & (FLAG_SYN | FLAG_ACK) == (FLAG_SYN | FLAG_ACK)
    {
        s.srv_seq = tcp_seq.wrapping_add(1);
        s.our_seq = tcp_ack;
        s.wstate = WorkerState::Connected;
        s.need_ack = true;
        s.register_pending = true;
        s.verify_tick = timer::ticks();
        remote_log!("[REMOTE] TCP SYN-ACK OK -> send register+ping");
        return;
    }
}

/// Được `network.rs` gọi khi có frame UDP đến cổng 53 (DNS response).
/// Phân giải A-record và lưu IP vào target hiện tại.
pub fn on_udp_frame(
    _src_mac: [u8; 6],
    _src_ip: [u8; 4],
    _dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) {
    let mut s = SIGNALING.lock();
    if !s.initialized {
        return;
    }
    // Chỉ quan tâm DNS response từ server DNS (src_port=53) trả về cổng nguồn của chúng ta.
    if src_port != DNS_PORT || dst_port != our_port_dns() {
        return;
    }
    if s.wstate != WorkerState::DnsResolving {
        return;
    }
    if payload.len() < 12 {
        return;
    }
    // Bỏ qua các response lỗi thời (transaction ID không khớp query gần nhất).
    let resp_id = u16::from_be_bytes([payload[0], payload[1]]);
    if resp_id != s.dns_id {
        remote_log!(
            "[REMOTE] DNS RX id mismatch got={} exp={}",
            resp_id,
            s.dns_id
        );
        return;
    }
    let rcode = (payload[3] & 0x0f) as u32;
    // Lấy hostname của target hiện tại để log (stack buffer, không alloc).
    let mut host_buf = [0u8; 64];
    let host_len = if s.target_idx < s.targets_len {
        let t = s.targets[s.target_idx];
        let n = t.hostname_len.min(host_buf.len());
        host_buf[..n].copy_from_slice(&t.hostname[..n]);
        n
    } else {
        0
    };
    let host_str = core::str::from_utf8(&host_buf[..host_len]).unwrap_or("?");

    if let Some(resolved_ip) = crate::network::dns_parse_a_record(payload) {
        // Lưu IP đã phân giải vào target hiện tại.
        if s.target_idx < s.targets_len {
            let idx = s.target_idx;
            let mut t = s.targets[idx];
            t.resolved = Some(resolved_ip);
            s.targets[idx] = t;
            s.server_ip = resolved_ip;
            s.have_dst_mac = false;
            s.dst_mac = [0xff; 6];
        }
        // Chuyển thẳng sang Connecting để bắt tay TCP ngay lập tức (không chờ backoff).
        let now = timer::ticks();
        s.wstate = WorkerState::Connecting;
        s.dns_retries = 0;
        s.error = None;
        s.connect_tick = now;
        s.reconnect_tick = now;
        s.need_syn = true;
        remote_log!(
            "[REMOTE] DNS OK {} -> {}.{}.{}.{}",
            host_str,
            resolved_ip[0],
            resolved_ip[1],
            resolved_ip[2],
            resolved_ip[3]
        );
    } else {
        // Không có bản ghi A, thử lại sau.
        remote_log!(
            "[REMOTE] DNS RX no A record len={} rcode={}",
            payload.len(),
            rcode
        );
        s.dns_retries = s.dns_retries.saturating_add(1);
        if s.dns_retries >= 3 {
            s.wstate = WorkerState::Idle;
            s.error = Some("DNS không có bản ghi A");
        }
    }
}

// ============================================================================
// Hash nhanh (FNV-1a mẫu mỗi 4 byte) để phát hiện màn hình không đổi.
// ============================================================================

#[allow(dead_code)]
fn frame_hash(w: usize, h: usize, stride: usize, bpp: usize) -> u64 {
    unsafe {
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let bb = crate::canvas::BACK_BUFFER;
        let row_pix = w * bpp;
        for y in 0..h {
            let row_off = y * stride;
            let mut x = 0usize;
            while x < row_pix {
                hash ^= bb.get(row_off + x).copied().unwrap_or(0) as u64;
                hash = hash.wrapping_mul(0x100000001b3);
                x += 4;
            }
        }
        hash
    }
}

/// Chụp màn hình và gửi qua TCP nếu màn hình đã đổi và ở trạng thái Registered.
pub fn capture_and_send() -> bool {
    false
}

/// Lấy một sự kiện điều khiển ngược (gọi từ main.rs mỗi khung hình).
#[allow(dead_code)]
pub fn poll_input() -> Option<InputEvent> {
    None
}

// ============================================================================
// Xử lý frame đến (trong lock STATE từ poll)
// ============================================================================

struct PendingFrames {
    ack: bool,
    syn: bool,
    reg: bool,
    ping: bool,
    connect_accept: bool,
    connect_accept_target: [u8; 64],
    connect_accept_target_len: usize,
    relay_start: bool,
    relay_session_id: [u8; 64],
    relay_session_id_len: usize,
    relay_port: u16,
}

impl Default for PendingFrames {
    fn default() -> Self {
        PendingFrames {
            ack: false,
            syn: false,
            reg: false,
            ping: false,
            connect_accept: false,
            connect_accept_target: [0; 64],
            connect_accept_target_len: 0,
            relay_start: false,
            relay_session_id: [0; 64],
            relay_session_id_len: 0,
            relay_port: 0,
        }
    }
}

/// Xử lý stream RX buffer: tách khung 4-byte framing, giải mã, xử lý JSON.
fn process_incoming(s: &mut SignalingClient, now: u64) -> PendingFrames {
    let mut pending = PendingFrames::default();

    while s.rx_len >= 4 {
        let msg_len = u32::from_be_bytes([s.rx_buf[0], s.rx_buf[1], s.rx_buf[2], s.rx_buf[3]]) as usize;
        if msg_len < 28 || msg_len > SIGNALING_MSG_MAX || s.rx_len < 4 + msg_len {
            break;
        }
        let mut plain = [0u8; SIGNALING_MSG_MAX];
        let n = match decode_framed_msg(s, &s.rx_buf[..4 + msg_len], &mut plain) {
            Some(n) => n,
            None => {
                // Lỗi giải mã: bỏ qua 4 byte length header và tiếp tục.
                remote_log!("[REMOTE] RX error: decode_framed_msg returned None");
                s.rx_len = s.rx_len.saturating_sub(4);
                if s.rx_len > 0 {
                    s.rx_buf.copy_within(4..4 + s.rx_len, 0);
                }
                continue;
            }
        };
        let json = match core::str::from_utf8(&plain[..n]) {
            Ok(t) => t,
            Err(_) => {
                s.rx_len = s.rx_len.saturating_sub(4 + msg_len);
                if s.rx_len > 0 {
                    s.rx_buf.copy_within(4 + msg_len..4 + msg_len + s.rx_len, 0);
                }
                continue;
            }
        };

        s.rx_len = s.rx_len.saturating_sub(4 + msg_len);
        if s.rx_len > 0 {
            s.rx_buf.copy_within(4 + msg_len..4 + msg_len + s.rx_len, 0);
        }

        let action = json_get_str(json, "action");
        remote_log!("[REMOTE] RX action={}", action.unwrap_or("?"));

        if s.wstate == WorkerState::Connecting {
            // Ở trạng thái Connecting, chỉ xử lý pong (nếu server gửi pong sớm).
            if action == Some("pong") {
                s.wstate = WorkerState::Registered;
                s.registered = true;
                s.last_pong_tick = now;
                s.last_activity_tick = s.last_pong_tick;
                s.heartbeat_tick = now;
                crate::serial_println!("[REMOTE] Registered OK");
            }
            pending.ack = true;
            continue;
        }

        if s.wstate == WorkerState::Connected || s.wstate == WorkerState::Registered {
            match action {
                Some("pong") => {
                    s.last_pong_tick = now;
                    s.last_activity_tick = s.last_pong_tick;
                    if s.wstate == WorkerState::Connected {
                        s.wstate = WorkerState::Registered;
                        s.registered = true;
                        s.heartbeat_tick = now;
                        crate::serial_println!("[REMOTE] Registered OK");
                    }
                }
                Some("incoming_request") | Some("relay_request") => {
                    let from = json_get_str(json, "from_hwid").unwrap_or("?");
                    let port = json_get_u16(json, "port").unwrap_or(0);
                    crate::serial_println!(
                        "[REMOTE] incoming_request from={} port={}",
                        from,
                        port
                    );
                    if action == Some("incoming_request") {
                        // Gửi connect_accept về cho Viewer.
                        pending.connect_accept = true;
                        let from_bytes = from.as_bytes();
                        let n = from_bytes.len().min(64);
                        pending.connect_accept_target[..n].copy_from_slice(&from_bytes[..n]);
                        pending.connect_accept_target_len = n;
                    } else if action == Some("relay_request") {
                        // Bắt đầu kết nối relay session.
                        let session_id = json_get_str(json, "session_id")
                            .or_else(|| json_get_str(json, "relay_session_id"))
                            .unwrap_or("");
                        let relay_port = json_get_u16(json, "relay_port")
                            .unwrap_or(s.server_port);
                        pending.relay_start = true;
                        let sid_bytes = session_id.as_bytes();
                        let n = sid_bytes.len().min(64);
                        pending.relay_session_id[..n].copy_from_slice(&sid_bytes[..n]);
                        pending.relay_session_id_len = n;
                        pending.relay_port = relay_port;
                    }
                }
                _ => {}
            }
            pending.ack = true;
        }
    }

    pending
}

/// Xử lý timeout và chuyển trạng thái trong lock.
fn handle_timeouts(s: &mut SignalingClient, now: u64) -> bool {
    let mut changed = false;

    // Xử lý RST/FIN nhận được.
    if s.reset_received || s.fin_received {
        next_host(s, now);
        s.reset_received = false;
        s.fin_received = false;
        return true;
    }

    match s.wstate {
        WorkerState::Idle => {
            if s.targets_len == 0 {
                return changed;
            }
            // Nếu target hiện tại là hostname chưa phân giải, vào DnsResolving trước.
            let need_dns = current_target(s).map_or(false, |t| t.hostname_len > 0 && t.resolved.is_none());
            if need_dns {
                // Kiểm tra có DNS server không.
                let have_dns = crate::network::dns_ip().is_some();
                if !have_dns {
                    s.error = Some("Chưa có DNS server");
                    return changed;
                }
                if now.saturating_sub(s.reconnect_tick) >= HOST_RETRY_DELAY_TICKS {
                    s.wstate = WorkerState::DnsResolving;
                    s.error = None;
                    s.dns_tick = 0; // Gửi query ngay ở poll kế tiếp (không chờ 3s)
                    s.dns_retries = 0;
                    changed = true;
                }
                return changed;
            }
            // IP-based target: đi thẳng Connecting.
            if s.server_ip == [0, 0, 0, 0] {
                return changed;
            }
            if now.saturating_sub(s.reconnect_tick) >= HOST_RETRY_DELAY_TICKS {
                s.our_port = if s.our_port < 65000 { s.our_port + 1 } else { 49152 };
                s.our_seq = now as u32;
                s.wstate = WorkerState::Connecting;
                s.error = None;
                s.connect_tick = now;
                s.last_activity_tick = now;
                s.need_syn = true; // Sẽ được tiêu thụ trong poll()
                changed = true;
            }
        }
        WorkerState::DnsResolving => {
            // Đã hết số lần thử lại: quay Idle, báo lỗi, xoay host tiếp theo.
            if s.dns_retries >= DNS_MAX_RETRIES {
                s.wstate = WorkerState::Idle;
                s.error = Some("DNS hết thời gian chờ");
                s.reconnect_tick = now;
                changed = true;
            }
        }
        WorkerState::Connecting => {
            if now.saturating_sub(s.connect_tick) >= CONNECT_TIMEOUT_TICKS {
                next_host(s, now);
                changed = true;
            }
        }
        WorkerState::Connected => {
            if now.saturating_sub(s.verify_tick) >= VERIFY_TIMEOUT_TICKS {
                next_host(s, now);
                changed = true;
            }
        }
        WorkerState::Registered => {
            // Không reset heartbeat_tick ở đây (để poll() gửi ping định kỳ).
            if now.saturating_sub(s.last_pong_tick) >= PONG_TIMEOUT_TICKS {
                next_host(s, now);
                changed = true;
            }
        }
    }

    changed
}

fn next_host(s: &mut SignalingClient, now: u64) {
    s.wstate = WorkerState::Idle;
    s.registered = false;
    s.have_dst_mac = false;
    s.dst_mac = [0xff; 6];
    s.rx_len = 0;
    s.dns_tick = 0;
    s.dns_retries = 0;
    s.target_idx += 1;
    if s.target_idx >= s.targets_len {
        s.target_idx = 0;
        s.reconnect_tick = now + CYCLE_RETRY_DELAY_TICKS;
    } else {
        s.reconnect_tick = now + HOST_RETRY_DELAY_TICKS;
    }
    if let Some(t) = current_target(s) {
        s.server_ip = t.resolved.unwrap_or(t.ip);
        s.server_port = t.port;
    }
}

// ============================================================================
// Vòng lặp chính (poll)
// ============================================================================

pub fn poll() -> bool {
    let now = timer::ticks();
    let mut changed = false;

    // Lấy snapshot session NGOÀI lock SIGNALING.
    let (id_buf, id_len) = {
        let rd = remote_desktop::session();
        // Lấy trực tiếp 12 byte ID ASCII (không có dấu cách như format_id_display).
        let mut id_buf = [0u8; 12];
        let mut id_len = 0;
        for (i, &b) in rd.id.iter().enumerate() {
            if i < id_buf.len() { id_buf[i] = b; id_len = i + 1; }
        }
        drop(rd);
        (id_buf, id_len)
    };
    let id_str = core::str::from_utf8(&id_buf[..id_len]).unwrap_or("?");

    let mut tx = [0u8; FRAME_SIZE];

    // ---- Phase 1: khóa SIGNALING, đọc/cập nhật state ----
    let mut syn = false;
    let mut ack = false;
    let mut reg = false;
    let mut ping = false;
    let mut need_dns_query = false;
    let mut need_arp_server = false;
    let mut arp_server_ip = [0u8; 4];
    let mut dns_hostname = [0u8; 64];
    let mut dns_hostname_len = 0;
    let mut dns_tx_id: u16 = 0;
    let mut dns_retry_for_query: u8 = 0;
    let mut connect_accept = false;
    let mut connect_accept_target = [0u8; 64];
    let mut connect_accept_target_len = 0;
    let mut relay_start = false;
    let mut relay_session_id = [0u8; 64];
    let mut relay_session_id_len = 0;
    let mut relay_port: u16 = 0;

    {
        let mut s = SIGNALING.lock();
        if !s.initialized {
            return false;
        }

        // Nếu chưa có IP/link → ngắt kết nối, chờ.
        let proceed = match crate::network::status_detail() {
            Some((mac, ip_mask, _, _)) => {
                s.our_mac = mac;
                let current_ip = match ip_mask {
                    Some((ip, _)) => Some(ip),
                    None => None,
                };
                match current_ip {
                    Some(ip) => {
                        if ip != s.our_ip {
                            s.our_ip = ip;
                            s.wstate = WorkerState::Idle;
                            s.have_dst_mac = false;
                            s.dst_mac = [0xff; 6];
                            s.registered = false;
                            s.rx_len = 0;
                            s.error = None;
                            s.reconnect_tick = now;
                            changed = true;
                        }
                        true
                    }
                    None => {
                        if s.wstate != WorkerState::Idle {
                            s.wstate = WorkerState::Idle;
                            s.registered = false;
                            s.have_dst_mac = false;
                            s.rx_len = 0;
                            changed = true;
                        }
                        false
                    }
                }
            }
            None => {
                if s.wstate != WorkerState::Idle {
                    s.wstate = WorkerState::Idle;
                    s.registered = false;
                    s.have_dst_mac = false;
                    s.rx_len = 0;
                    changed = true;
                }
                false
            }
        };

        if proceed {
            let rx_pending = process_incoming(&mut s, now);
            if rx_pending.ack || rx_pending.syn || rx_pending.reg || rx_pending.ping || rx_pending.connect_accept || rx_pending.relay_start {
                changed = true;
            }
            ack = rx_pending.ack || s.need_ack;
            if s.need_ack {
                s.need_ack = false; // Tiêu thụ cờ
            }
            connect_accept = rx_pending.connect_accept;
            connect_accept_target = rx_pending.connect_accept_target;
            connect_accept_target_len = rx_pending.connect_accept_target_len;
            relay_start = rx_pending.relay_start;
            relay_session_id = rx_pending.relay_session_id;
            relay_session_id_len = rx_pending.relay_session_id_len;
            relay_port = rx_pending.relay_port;

            changed |= handle_timeouts(&mut s, now);

            match s.wstate {
                WorkerState::DnsResolving => {
                    // Nếu đang chờ ARP response cho DNS server, bỏ qua vòng này.
                    if now >= s.arp_wait_tick && now.saturating_sub(s.dns_tick) >= DNS_TIMEOUT_TICKS {
                        need_dns_query = true;
                        s.dns_id = s.dns_id.wrapping_add(1);
                        dns_tx_id = s.dns_id;
                        if let Some(t) = current_target(&*s) {
                            dns_hostname_len = t.hostname_len;
                            dns_hostname[..dns_hostname_len].copy_from_slice(&t.hostname[..dns_hostname_len]);
                        }
                        dns_retry_for_query = s.dns_retries;
                        s.dns_tick = now;
                        // dns_retries chỉ được tăng sau khi udp_send thành công (Phase 3).
                    }
                }
                WorkerState::Connecting => {
                    if s.need_syn {
                        // Trước khi gửi SYN, thử phân giải MAC next-hop.
                        if resolve_server_mac(&mut s) {
                            syn = true;
                            s.need_syn = false; // Tiêu thụ cờ, chỉ gửi SYN 1 lần
                        } else if now >= s.arp_wait_tick {
                            // Chưa biết MAC: ARP sẽ được gửi trong Phase 2 (ngoài lock).
                            // Giữ need_syn = true, chỉ tiêu thụ khi dst_mac known và gửi SYN.
                            need_arp_server = true;
                            arp_server_ip = s.server_ip;
                            s.arp_wait_tick = now + 50; // Giới hạn ARP 1 lần/50 ticks (~0.5s)
                        }
                    }
                }
                WorkerState::Connected => {
                    if s.register_pending {
                        reg = true;
                        ping = true;
                        s.register_pending = false;
                        s.verify_tick = now;
                    }
                }
                WorkerState::Registered => {
                    if now.saturating_sub(s.heartbeat_tick) >= HEARTBEAT_TICKS {
                        ping = true;
                        s.heartbeat_tick = now;
                    }
                }
                _ => {}
            }
        }

        s.last_tick = now;
    } // ← thả SIGNALING.lock() tại đây

    // ---- Phase 2: xây dựng và gửi các khung TCP NGOÀI lock SIGNALING ----
    if need_arp_server {
        // ARP cho server_ip: cùng subnet → ARP server_ip, khác subnet → ARP gateway.
        if let Some((_mac, ip_mask, _, _)) = crate::network::status_detail() {
            if let Some((our_ip, mask)) = ip_mask {
                let gateway = crate::network::gateway_ip().unwrap_or([0; 4]);
                let same_subnet =
                    u32::from_be_bytes(arp_server_ip) & u32::from_be_bytes(mask)
                        == u32::from_be_bytes(our_ip) & u32::from_be_bytes(mask);
                let arp_target = if same_subnet { arp_server_ip } else { gateway };
                if arp_target == [0; 4] {
                    let mut s = SIGNALING.lock();
                    s.error = Some("Chưa có Gateway");
                    drop(s);
                } else {
                    // Throttle log ARP wait: chỉ in khi đổi mục tiêu hoặc mỗi 30 giây.
                    let mut s = SIGNALING.lock();
                    let log_arp = now.saturating_sub(s.last_arp_log_tick) >= REMOTE_LOG_THROTTLE_TICKS
                        || arp_target != s.last_arp_log_target;
                    if log_arp {
                        remote_log!(
                            "[REMOTE] ARP wait for {}.{}.{}.{} (gw={}.{}.{}.{})",
                            arp_target[0], arp_target[1], arp_target[2], arp_target[3],
                            gateway[0], gateway[1], gateway[2], gateway[3]
                        );
                        s.last_arp_log_tick = now;
                        s.last_arp_log_target = arp_target;
                    }
                    drop(s);
                    let _ = crate::network::arp_send_request(arp_target);
                }
            }
        }
    }
    if syn {
        let (server_ip, server_port, len) = {
            let mut s = SIGNALING.lock();
            let len = build_syn(&mut s, &mut tx);
            (s.server_ip, s.server_port, len)
        };
        if len > 0 {
            remote_log!(
                "[REMOTE] TCP SYN -> {}.{}.{}.{}:{}",
                server_ip[0], server_ip[1], server_ip[2], server_ip[3], server_port
            );
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }
    if ack {
        let mut s = SIGNALING.lock();
        let len = build_ack(&mut s, &mut tx);
        drop(s);
        if len > 0 {
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }
    if reg {
        let register_prefix = b"{\"action\":\"register\",\"hwid\":\"";
        let register_suffix = b"\"}";
        let mut json_buf = [0u8; 256];
        let mut n = 0;
        json_buf[..register_prefix.len()].copy_from_slice(register_prefix);
        n += register_prefix.len();
        let id_bytes = id_str.as_bytes();
        let copy_len = id_bytes.len().min(128).min(json_buf.len() - n - register_suffix.len());
        json_buf[n..n + copy_len].copy_from_slice(&id_bytes[..copy_len]);
        n += copy_len;
        json_buf[n..n + register_suffix.len()].copy_from_slice(register_suffix);
        n += register_suffix.len();
        let json_str = core::str::from_utf8(&json_buf[..n]).unwrap_or("");
        let mut s = SIGNALING.lock();
        let len = build_json_frame(&mut s, &mut tx, json_str);
        drop(s);
        if len > 0 {
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }
    if ping {
        let mut s = SIGNALING.lock();
        let len = build_json_frame(&mut s, &mut tx, "{\"action\":\"ping\"}");
        drop(s);
        if len > 0 {
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }

    // ---- Phase 2b: gửi connect_accept / start relay (ngoài lock SIGNALING) ----
    if connect_accept {
        let target_str = core::str::from_utf8(&connect_accept_target[..connect_accept_target_len]).unwrap_or("?");
        // Xây dựng JSON connect_accept vào buffer tĩnh.
        let mut json_buf = [0u8; 256];
        let prefix = b"{\"action\":\"connect_accept\",\"target\":\"";
        let mut n = 0;
        json_buf[..prefix.len()].copy_from_slice(prefix);
        n += prefix.len();
        let target_bytes = target_str.as_bytes();
        let copy_len = target_bytes.len().min(json_buf.len() - n - 10);
        json_buf[n..n + copy_len].copy_from_slice(&target_bytes[..copy_len]);
        n += copy_len;
        let suffix = b"\",\"port\":12345,\"local_ip\":\"0.0.0.0\",\"local_port\":12345}";
        json_buf[n..n + suffix.len()].copy_from_slice(suffix);
        n += suffix.len();
        let json_str = core::str::from_utf8(&json_buf[..n]).unwrap_or("");
        let mut s = SIGNALING.lock();
        let len = build_json_frame(&mut s, &mut tx, json_str);
        drop(s);
        if len > 0 {
            remote_log!("[REMOTE] TX connect_accept -> {}", target_str);
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }
    if relay_start {
        let sid_str = core::str::from_utf8(&relay_session_id[..relay_session_id_len]).unwrap_or("?");
        // Lấy server IP và cổng relay từ trạng thái signaling hiện tại (khóa rồi thả).
        let (srv_ip, srv_port) = {
            let s = SIGNALING.lock();
            (s.server_ip, relay_port)
        }; // ← thả SIGNALING.lock() tại đây
        // Gọi start_relay ngoài lock SIGNALING (sẽ lock SESSION).
        crate::remote_session::start_relay(srv_ip, srv_port, sid_str);
        remote_log!("[REMOTE] RX relay_request session={}", sid_str);
    }

    // ---- Phase 3: gửi DNS query (ngoài lock SIGNALING) ----
    if need_dns_query && dns_hostname_len > 0 {
        let hostname_str = core::str::from_utf8(&dns_hostname[..dns_hostname_len]).unwrap_or("");
        // Xoay DNS server theo số lần thử:
        //   retry=0 -> DNS từ DHCP (hoặc gateway, hoặc 8.8.8.8)
        //   retry=1 -> gateway (nếu khác lần 1), hoặc 8.8.8.8
        //   retry>=2 -> 1.1.1.1 (hoặc 8.8.8.8)
        let Some(dns_server) = pick_dns_server(dns_retry_for_query) else {
            // Không có DNS server khả dụng: bỏ qua vòng này.
            return changed;
        };
        // Throttle log Start DNS: chỉ in khi đổi lượt thử hoặc mỗi 30 giây.
        {
            let mut s = SIGNALING.lock();
            let log_dns = now.saturating_sub(s.last_dns_log_tick) >= REMOTE_LOG_THROTTLE_TICKS
                || dns_retry_for_query != s.last_dns_log_retry;
            if log_dns {
                remote_log!(
                    "[REMOTE] Start DNS {} via {}.{}.{}.{} (retry={})",
                    hostname_str,
                    dns_server[0],
                    dns_server[1],
                    dns_server[2],
                    dns_server[3],
                    dns_retry_for_query
                );
                s.last_dns_log_tick = now;
                s.last_dns_log_retry = dns_retry_for_query;
            }
        }
        // Tra MAC next-hop cho DNS server (cùng subnet → ARP DNS; khác subnet → gateway).
        if let Some((our_mac, ip_mask, _, _)) = crate::network::status_detail() {
            if let Some((our_ip, mask)) = ip_mask {
                let gateway = crate::network::gateway_ip().unwrap_or([0; 4]);
                if let Some(dst_mac) =
                    crate::network::resolve_next_hop(dns_server, our_ip, mask, gateway)
                {
                    let len = crate::network::dns_build_frame(
                        &mut tx,
                        our_mac,
                        our_ip,
                        dst_mac,
                        dns_server,
                        our_port_dns(),
                        dns_tx_id,
                        hostname_str,
                    );
                    if len > 0 {
                        let sent = crate::network::udp_send(&tx[..len]);
                        if sent {
                            // Chỉ tăng dns_retries khi UDP send thành công.
                            let mut s = SIGNALING.lock();
                            s.dns_retries = s.dns_retries.saturating_add(1);
                            drop(s);
                        }
                    }
                } else {
                    // Chưa biết MAC next-hop: gửi ARP, đặt chờ ngắn, thử lại vòng sau.
                    let same_subnet =
                        u32::from_be_bytes(dns_server) & u32::from_be_bytes(mask)
                            == u32::from_be_bytes(our_ip) & u32::from_be_bytes(mask);
                    let arp_target = if same_subnet { dns_server } else { gateway };
                    remote_log!(
                        "[REMOTE] ARP wait for {}.{}.{}.{} (gw={}.{}.{}.{})",
                        arp_target[0],
                        arp_target[1],
                        arp_target[2],
                        arp_target[3],
                        gateway[0],
                        gateway[1],
                        gateway[2],
                        gateway[3]
                    );
                    let _ = crate::network::arp_send_request(arp_target);
                    let mut s = SIGNALING.lock();
                    // Throttle log ARP wait: chỉ in khi đổi mục tiêu hoặc mỗi 30 giây.
                    let log_arp = now.saturating_sub(s.last_arp_log_tick) >= REMOTE_LOG_THROTTLE_TICKS
                        || arp_target != s.last_arp_log_target;
                    if log_arp {
                        remote_log!(
                            "[REMOTE] ARP wait for {}.{}.{}.{} (gw={}.{}.{}.{})",
                            arp_target[0],
                            arp_target[1],
                            arp_target[2],
                            arp_target[3],
                            gateway[0],
                            gateway[1],
                            gateway[2],
                            gateway[3]
                        );
                        s.last_arp_log_tick = now;
                        s.last_arp_log_target = arp_target;
                    }
                    s.arp_wait_tick = now + 30; // ~0.3s trước khi tra lại ARP
                    s.dns_tick = 0; // thử DNS lại ngay sau khi hết chờ
                    drop(s);
                    changed = true;
                }
            }
        }
    }

    let _ = capture_and_send();

    changed
}

/// Cổng nguồn UDP cho DNS query (dùng our_port để response quay về đúng nơi).
fn our_port_dns() -> u16 {
    49153
}

/// Chọn DNS server theo số lần thử đã gửi (`dns_retries`).
/// - retry=0: DNS từ DHCP (nếu có), hoặc gateway, hoặc 8.8.8.8.
/// - retry=1: gateway (nếu khác lần 1), hoặc 8.8.8.8.
/// - retry>=2: 1.1.1.1 (hoặc 8.8.8.8).
fn pick_dns_server(retry: u8) -> Option<[u8; 4]> {
    let dhcp_dns = crate::network::dns_ip().unwrap_or([0; 4]);
    let gateway = crate::network::gateway_ip().unwrap_or([0; 4]);
    match retry {
        0 => {
            if dhcp_dns != [0; 4] {
                Some(dhcp_dns)
            } else if gateway != [0; 4] {
                Some(gateway)
            } else {
                Some([8, 8, 8, 8])
            }
        }
        1 => {
            let first = if dhcp_dns != [0; 4] { dhcp_dns } else { gateway };
            if gateway != [0; 4] && gateway != first {
                Some(gateway)
            } else {
                Some([8, 8, 8, 8])
            }
        }
        _ => Some([1, 1, 1, 1]),
    }
}

/// Format "IP:PORT" (ví dụ "10.0.2.2:8765") vào buffer trên stack, không alloc.
#[allow(dead_code)]
pub fn format_server_addr(ip: [u8; 4], port: u16) -> ([u8; 40], usize) {
    let mut buf = [0u8; 40];
    let mut n = 0;
    for (i, &octet) in ip.iter().enumerate() {
        if i > 0 {
            buf[n] = b'.';
            n += 1;
        }
        let mut tmp = octet;
        let mut digits = [0u8; 3];
        let mut d = 0;
        if tmp == 0 {
            digits[0] = b'0';
            d = 1;
        } else {
            while tmp > 0 {
                digits[d] = b'0' + (tmp % 10) as u8;
                tmp /= 10;
                d += 1;
            }
        }
        for k in (0..d).rev() {
            if n < buf.len() {
                buf[n] = digits[k];
                n += 1;
            }
        }
    }
    if n < buf.len() {
        buf[n] = b':';
        n += 1;
    }
    let mut tmp = port;
    let mut digits = [0u8; 5];
    let mut d = 0;
    if tmp == 0 {
        digits[0] = b'0';
        d = 1;
    } else {
        while tmp > 0 {
            digits[d] = b'0' + (tmp % 10) as u8;
            tmp /= 10;
            d += 1;
        }
    }
    for k in (0..d).rev() {
        if n < buf.len() {
            buf[n] = digits[k];
            n += 1;
        }
    }
    (buf, n)
}

// ============================================================================
// Unit tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_targets_valid_ip() {
        let mut targets = [Target::default(); MAX_TARGETS];
        let n = parse_targets("192.168.10.100", &mut targets);
        assert_eq!(n, 1);
        assert_eq!(targets[0].ip, [192, 168, 10, 100]);
        assert_eq!(targets[0].port, DEFAULT_SERVER_PORT);
        assert_eq!(targets[0].hostname_len, 0);
        assert_eq!(targets[0].resolved, Some([192, 168, 10, 100]));
    }

    #[test]
    fn parse_targets_ip_with_port() {
        let mut targets = [Target::default(); MAX_TARGETS];
        let n = parse_targets("192.168.10.100:9090", &mut targets);
        assert_eq!(n, 1);
        assert_eq!(targets[0].ip, [192, 168, 10, 100]);
        assert_eq!(targets[0].port, 9090);
        assert_eq!(targets[0].resolved, Some([192, 168, 10, 100]));
    }

    #[test]
    fn parse_targets_multiple_comma_separated() {
        let mut targets = [Target::default(); MAX_TARGETS];
        let n = parse_targets("192.168.10.100,10.0.0.1:8765", &mut targets);
        assert_eq!(n, 2);
        assert_eq!(targets[0].ip, [192, 168, 10, 100]);
        assert_eq!(targets[1].ip, [10, 0, 0, 1]);
        assert_eq!(targets[1].port, 8765);
    }

    #[test]
    fn parse_targets_dedup() {
        let mut targets = [Target::default(); MAX_TARGETS];
        let n = parse_targets("192.168.10.100,192.168.10.100", &mut targets);
        assert_eq!(n, 1);
    }

    #[test]
    fn parse_targets_octet_over_255() {
        let mut targets = [Target::default(); MAX_TARGETS];
        let n = parse_targets("300.0.0.1", &mut targets);
        assert_eq!(n, 0);
    }

    #[test]
    fn parse_targets_domain_name_stored() {
        let mut targets = [Target::default(); MAX_TARGETS];
        let n = parse_targets("homed.auavn.com", &mut targets);
        assert_eq!(n, 1);
        assert_eq!(targets[0].hostname_len, 15);
        assert_eq!(&targets[0].hostname[..15], b"homed.auavn.com");
        assert_eq!(targets[0].ip, [0; 4]);
        assert_eq!(targets[0].resolved, None);
        assert_eq!(targets[0].port, DEFAULT_SERVER_PORT);
    }

    #[test]
    fn parse_targets_mixed_domain_and_ip() {
        let mut targets = [Target::default(); MAX_TARGETS];
        let n = parse_targets("homed.auavn.com,10.0.0.1", &mut targets);
        assert_eq!(n, 2);
        assert_eq!(targets[0].hostname_len, 15);
        assert_eq!(&targets[0].hostname[..15], b"homed.auavn.com");
        assert_eq!(targets[0].resolved, None);
        assert_eq!(targets[1].ip, [10, 0, 0, 1]);
        assert_eq!(targets[1].resolved, Some([10, 0, 0, 1]));
        assert_eq!(targets[1].hostname_len, 0);
    }

    #[test]
    fn parse_targets_empty_string() {
        let mut targets = [Target::default(); MAX_TARGETS];
        let n = parse_targets("", &mut targets);
        assert_eq!(n, 0);
    }

    #[test]
    fn json_get_str_basic() {
        let r = json_get_str(r#"{"action":"pong"}"#, "action");
        assert_eq!(r, Some("pong"));
    }

    #[test]
    fn json_get_str_hwid() {
        let r = json_get_str(r#"{"action":"register","hwid":"123456789012"}"#, "hwid");
        assert_eq!(r, Some("123456789012"));
    }

    #[test]
    fn json_get_u16_basic() {
        let r = json_get_u16(r#"{"action":"relay_request","port":8765}"#, "port");
        assert_eq!(r, Some(8765));
    }

    #[test]
    fn json_get_str_missing() {
        let r = json_get_str(r#"{"action":"pong"}"#, "hwid");
        assert_eq!(r, None);
    }

    // Helper: tạo client test với app_key known.
    fn test_client() -> SignalingClient {
        let mut c = SignalingClient {
            servers: [0; 128],
            servers_len: 0,
            targets: [Target::default(); MAX_TARGETS],
            targets_len: 0,
            target_idx: 0,
            gen: 0,
            wstate: WorkerState::Idle,
            our_port: 49152,
            our_ip: [0; 4],
            our_mac: [0; 6],
            dst_mac: [0xff; 6],
            have_dst_mac: false,
            ip_id: 1,
            our_seq: 1000,
            srv_seq: 0,
            app_key: remote_crypto::derive_key(APP_KEY),
            send_nonce_counter: 1,
            dns_id: 1,
            dns_tick: 0,
            dns_retries: 0,
            arp_wait_tick: 0,
            need_syn: false,
            need_ack: false,
            reset_received: false,
            fin_received: false,
            initialized: true,
            last_tick: 0,
            connect_tick: 0,
            verify_tick: 0,
            heartbeat_tick: 0,
            last_pong_tick: 0,
            reconnect_tick: 0,
            last_activity_tick: 0,
            rx_buf: [0; RX_BUF_SIZE],
            rx_len: 0,
            server_ip: DEFAULT_SERVER_IP,
            server_port: DEFAULT_SERVER_PORT,
            registered: false,
            register_pending: false,
            error: None,
        };
        c
    }

    #[test]
    fn encode_decode_frame_roundtrip() {
        let s = test_client();
        let json = r#"{"action":"ping"}"#;
        let mut tx = [0u8; FRAME_SIZE];
        let total = encode_framed_msg(&s, json, &mut tx);
        assert!(total > 4);
        let mut out = [0u8; SIGNALING_MSG_MAX];
        let n = decode_framed_msg(&s, &tx[..total], &mut out).unwrap();
        assert_eq!(n, json.len());
        assert_eq!(core::str::from_utf8(&out[..n]).unwrap(), json);
    }

    #[test]
    fn decode_two_frames_consecutive() {
        let s = test_client();
        let mut rx = [0u8; RX_BUF_SIZE];
        let mut rx_len = 0;

        // Frame 1: {"action":"ping"}
        let json1 = r#"{"action":"ping"}"#;
        let mut tx1 = [0u8; FRAME_SIZE];
        let total1 = encode_framed_msg(&s, json1, &mut tx1);
        rx[..total1].copy_from_slice(&tx1[..total1]);
        rx_len += total1;

        // Frame 2: {"action":"pong"}
        let json2 = r#"{"action":"pong"}"#;
        let mut tx2 = [0u8; FRAME_SIZE];
        let total2 = encode_framed_msg(&s, json2, &mut tx2);
        rx[total1..total1 + total2].copy_from_slice(&tx2[..total2]);
        rx_len += total2;

        // Tách frame 1
        let mut out = [0u8; SIGNALING_MSG_MAX];
        let msg_len = u32::from_be_bytes([rx[0], rx[1], rx[2], rx[3]]) as usize;
        let n1 = decode_framed_msg(&s, &rx[..4 + msg_len], &mut out).unwrap();
        assert_eq!(n1, json1.len());
        assert_eq!(core::str::from_utf8(&out[..n1]).unwrap(), json1);

        // Dịch phần còn lại lên đầu
        let remaining = rx_len - (4 + msg_len);
        rx[..remaining].copy_from_slice(&rx[4 + msg_len..4 + msg_len + remaining]);

        // Tách frame 2
        let msg_len2 = u32::from_be_bytes([rx[0], rx[1], rx[2], rx[3]]) as usize;
        let n2 = decode_framed_msg(&s, &rx[..4 + msg_len2], &mut out).unwrap();
        assert_eq!(n2, json2.len());
        assert_eq!(core::str::from_utf8(&out[..n2]).unwrap(), json2);
    }

    #[test]
    fn our_port_wraps_at_65000() {
        let mut port: u16 = 65000;
        port = if port < 65000 { port + 1 } else { 49152 };
        assert_eq!(port, 49152);

        let mut port: u16 = 64999;
        port = if port < 65000 { port + 1 } else { 49152 };
        assert_eq!(port, 65000);
    }

    #[test]
    fn state_machine_idle_to_connecting_sets_need_syn_once() {
        let mut s = test_client();
        s.targets_len = 1;
        s.targets[0] = Target { ip: [10, 0, 2, 2], port: 8765, resolved: Some([10, 0, 2, 2]), ..Target::default() };
        s.server_ip = [10, 0, 2, 2];
        s.server_port = 8765;
        s.reconnect_tick = 0;
        s.wstate = WorkerState::Idle;

        // handle_timeouts ở Idle: reconnect_tick = 0, now = 1000 -> đã quá HOST_RETRY_DELAY_TICKS (200)
        let changed = handle_timeouts(&mut s, 1000);
        assert!(changed);
        assert_eq!(s.wstate, WorkerState::Connecting);
        assert!(s.need_syn);

        // Gọi lại handle_timeouts, need_syn vẫn true (chỉ được tiêu thụ trong poll)
        let changed2 = handle_timeouts(&mut s, 2000);
        assert!(!changed2); // Không thay đổi gì thêm (vẫn Connecting, chưa hết timeout)
        assert!(s.need_syn); // Vẫn true, chưa bị tiêu thụ
    }

    #[test]
    fn dns_encode_query_homed_auavn_com() {
        let mut out = [0u8; 64];
        let n = crate::network::dns_encode_query("homed.auavn.com", 0x1234, &mut out);
        assert_eq!(n, 33);
        // Header: ID, flags 0x0100, QDCOUNT=1, remaining 0
        assert_eq!(&out[0..2], &[0x12, 0x34]);
        assert_eq!(&out[2..4], &[0x01, 0x00]);
        assert_eq!(&out[4..6], &[0x00, 0x01]);
        assert_eq!(&out[6..12], &[0, 0, 0, 0, 0, 0]);
        // Question: \x05homed\x05auavn\x03com\x00 + type A + class IN
        assert_eq!(
            &out[12..n],
            b"\x05homed\x05auavn\x03com\x00\x00\x01\x00\x01"
        );
    }

    #[test]
    fn dns_encode_query_empty_hostname() {
        let mut out = [0u8; 64];
        let n = crate::network::dns_encode_query("", 1, &mut out);
        assert_eq!(n, 18); // header 12 + label rỗng 0x00 + root 0x00 + type + class
        assert_eq!(&out[12..n], b"\x00\x00\x00\x01\x00\x01");
    }

    #[test]
    fn dns_parse_a_record_direct_name() {
        // Response: header + question (homed.auavn.com) + answer với tên trực tiếp.
        let mut resp = [0u8; 80];
        resp[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // id
        resp[2..4].copy_from_slice(&0x8180u16.to_be_bytes()); // flags
        resp[4..6].copy_from_slice(&0x0001u16.to_be_bytes()); // qdcount
        resp[6..8].copy_from_slice(&0x0001u16.to_be_bytes()); // ancount
        resp[8..12].copy_from_slice(&[0, 0, 0, 0]);
        // Question name: \x05homed\x05auavn\x03com\x00
        let q = b"\x05homed\x05auavn\x03com\x00\x00\x01\x00\x01";
        resp[12..12 + q.len()].copy_from_slice(q);
        let mut i = 12 + q.len(); // = 33
        // Answer name trực tiếp (giống question)
        resp[i..i + q.len() - 4].copy_from_slice(&b"\x05homed\x05auavn\x03com\x00"[..]);
        i += 17; // name bytes
        resp[i..i + 2].copy_from_slice(&0x0001u16.to_be_bytes()); // type A
        i += 2;
        resp[i..i + 2].copy_from_slice(&0x0001u16.to_be_bytes()); // class IN
        i += 2;
        resp[i..i + 4].copy_from_slice(&0u32.to_be_bytes()); // ttl = 0
        i += 4;
        resp[i..i + 2].copy_from_slice(&0x0004u16.to_be_bytes()); // rdlength = 4
        i += 2;
        resp[i..i + 4].copy_from_slice(&[192, 168, 1, 5]); // rdata
        let ip = crate::network::dns_parse_a_record(&resp[..i + 4]);
        assert_eq!(ip, Some([192, 168, 1, 5]));
    }

    #[test]
    fn dns_parse_a_record_pointer() {
        // Response với con trỏ nén 0xC0 0x0C trỏ về offset 12 (tên trong Question).
        let mut resp = [0u8; 80];
        resp[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // id
        resp[2..4].copy_from_slice(&0x8180u16.to_be_bytes()); // flags
        resp[4..6].copy_from_slice(&0x0001u16.to_be_bytes()); // qdcount
        resp[6..8].copy_from_slice(&0x0001u16.to_be_bytes()); // ancount
        resp[8..12].copy_from_slice(&[0, 0, 0, 0]);
        // Question name: \x05homed\x05auavn\x03com\x00 (bắt đầu offset 12)
        let qname = b"\x05homed\x05auavn\x03com\x00\x00\x01\x00\x01";
        resp[12..12 + qname.len()].copy_from_slice(qname);
        let mut i = 12 + qname.len(); // = 33
        // Answer name = con trỏ 0xC0 0x0C (offset 12)
        resp[i] = 0xC0;
        resp[i + 1] = 0x0C;
        i += 2;
        resp[i..i + 2].copy_from_slice(&0x0001u16.to_be_bytes()); // type A
        i += 2;
        resp[i..i + 2].copy_from_slice(&0x0001u16.to_be_bytes()); // class IN
        i += 2;
        resp[i..i + 4].copy_from_slice(&0u32.to_be_bytes()); // ttl = 0
        i += 4;
        resp[i..i + 2].copy_from_slice(&0x0004u16.to_be_bytes()); // rdlength = 4
        i += 2;
        resp[i..i + 4].copy_from_slice(&[10, 0, 0, 42]); // rdata
        let ip = crate::network::dns_parse_a_record(&resp[..i + 4]);
        assert_eq!(ip, Some([10, 0, 0, 42]));
    }

    #[test]
    fn dns_parse_a_record_no_answer() {
        let resp = [
            0x00, 0x01, // id
            0x81, 0x80, // flags
            0x00, 0x01, // qdcount
            0x00, 0x00, // ancount = 0
            0, 0, 0, 0,
            0x05, b'h', b'o', b'm', b'e', 0x05, b'a', b'u', b'a', b'v', b'n', 0x03, b'c', b'o', b'm', 0x00,
            0x00, 0x01, // type A
            0x00, 0x01, // class IN
        ];
        assert_eq!(crate::network::dns_parse_a_record(&resp), None);
    }

    #[test]
    fn dns_build_frame_ttl_and_checksum() {
        let mut out = [0u8; crate::netwire::FRAME_SIZE];
        let len = crate::network::dns_build_frame(
            &mut out,
            [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff],
            [10, 0, 2, 15],
            [0xff; 6],
            [8, 8, 8, 8],
            49153,
            0x1234,
            "homed.auavn.com",
        );
        // Đủ khung Ethernet tối thiểu 60 byte.
        assert!(len >= 60, "frame len={}", len);
        // Ethernet type = IPv4.
        assert_eq!(&out[12..14], &[0x08, 0x00]);
        // IPv4: version_ihl = 0x45, TTL = 64, protocol = UDP (17).
        assert_eq!(out[14], 0x45);
        assert_eq!(out[22], 64);
        assert_eq!(out[23], 17);
        // UDP dst_port = 53.
        assert_eq!(&out[36..38], &[0x00, 0x35]);
        // IPv4 header checksum verify lại phải == 0.
        let c = crate::netwire::checksum(&out[14..34]);
        assert_eq!(c, 0, "IPv4 header checksum should verify to 0, got {}", c);
        // Total length = 20 (IP) + 8 (UDP) + 33 (DNS query).
        let total = u16::from_be_bytes([out[16], out[17]]) as usize;
        assert_eq!(total, 20 + 8 + 33);
        assert_eq!(len, total.max(60));
    }

    #[test]
    fn dns_parse_a_record_cname_then_a() {
        // Response: header + question (homed.auavn.com) + CNAME answer + A answer.
        let mut resp = [0u8; 120];
        resp[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // id
        resp[2..4].copy_from_slice(&0x8180u16.to_be_bytes()); // flags QR=1, RD
        resp[4..6].copy_from_slice(&0x0001u16.to_be_bytes()); // qdcount = 1
        resp[6..8].copy_from_slice(&0x0002u16.to_be_bytes()); // ancount = 2
        resp[8..12].copy_from_slice(&[0, 0, 0, 0]);
        // Question: homed.auavn.com (bắt đầu offset 12)
        let q = b"\x05homed\x05auavn\x03com\x00\x00\x01\x00\x01";
        resp[12..12 + q.len()].copy_from_slice(q);
        let mut i = 12 + q.len(); // = 33
        // Answer 1: CNAME, tên = con trỏ 0xC0 0x0C (offset 12)
        resp[i] = 0xC0;
        resp[i + 1] = 0x0C;
        i += 2;
        resp[i..i + 2].copy_from_slice(&0x0005u16.to_be_bytes()); // type CNAME
        i += 2;
        resp[i..i + 2].copy_from_slice(&0x0001u16.to_be_bytes()); // class IN
        i += 2;
        resp[i..i + 4].copy_from_slice(&0u32.to_be_bytes()); // ttl = 0
        i += 4;
        let cname = b"\x05alias\x05auavn\x03com\x00"; // 17 byte
        resp[i..i + 2].copy_from_slice(&17u16.to_be_bytes()); // rdlength
        i += 2;
        resp[i..i + 17].copy_from_slice(cname);
        i += 17;
        // Answer 2: A record -> 14.161.24.163, tên = con trỏ 0xC0 0x0C
        resp[i] = 0xC0;
        resp[i + 1] = 0x0C;
        i += 2;
        resp[i..i + 2].copy_from_slice(&0x0001u16.to_be_bytes()); // type A
        i += 2;
        resp[i..i + 2].copy_from_slice(&0x0001u16.to_be_bytes()); // class IN
        i += 2;
        resp[i..i + 4].copy_from_slice(&0u32.to_be_bytes()); // ttl = 0
        i += 4;
        resp[i..i + 2].copy_from_slice(&0x0004u16.to_be_bytes()); // rdlength = 4
        i += 2;
        resp[i..i + 4].copy_from_slice(&[14, 161, 24, 163]); // rdata
        i += 4;
        let ip = crate::network::dns_parse_a_record(&resp[..i]);
        assert_eq!(ip, Some([14, 161, 24, 163]));
    }

    #[test]
    fn dns_parse_a_record_not_response() {
        // Query (không phải response): QR=0 -> phải bị chặn.
        let mut resp = [0u8; 12];
        resp[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // id
        resp[2..4].copy_from_slice(&0x0100u16.to_be_bytes()); // flags QR=0
        resp[4..6].copy_from_slice(&0x0001u16.to_be_bytes()); // qdcount = 1
        resp[6..8].copy_from_slice(&0x0000u16.to_be_bytes()); // ancount = 0
        assert_eq!(crate::network::dns_parse_a_record(&resp), None);
    }

    #[test]
    fn dns_parse_a_record_rcode_error() {
        // Response với RCODE=3 (NXDomain) -> phải bị chặn.
        let mut resp = [0u8; 12];
        resp[0..2].copy_from_slice(&0x0001u16.to_be_bytes()); // id
        resp[2..4].copy_from_slice(&0x8183u16.to_be_bytes()); // flags QR=1, RCODE=3
        resp[4..6].copy_from_slice(&0x0001u16.to_be_bytes()); // qdcount = 1
        resp[6..8].copy_from_slice(&0x0000u16.to_be_bytes()); // ancount = 0
        assert_eq!(crate::network::dns_parse_a_record(&resp), None);
    }
}
