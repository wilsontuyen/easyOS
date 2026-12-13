//! Module kênh TCP Relay (Giai đoạn 4A): mở kết nối TCP thứ hai tới Relay
//! server, gửi header `RELAY_HOST:<session_id>\n`, xác thực mật khẩu tạm
//! thời qua kênh mã hóa ChaCha20-Poly1305, rồi giữ kết nối sống bằng ping/pong.
//!
//! `#![no_std]`, không alloc/heap, stack ≤ 16 KiB. Tất cả buffer lớn nằm trong
//! `static Mutex<Session>`. Không giữ spin::Mutex khi gọi `network::*`.

use crate::log;
use crate::netwire::FRAME_SIZE;
use crate::remote_crypto;
use crate::remote_desktop;
use crate::smb::build_tcp_frame;
use crate::timer;
use spin::Mutex;

/// Cổng nguồn TCP cho kênh phiên (tách biệt với cổng signaling 49152).
const SESSION_PORT_BASE: u16 = 52000;
const SESSION_PORT_MAX: u16 = 52999;

/// Kích thước buffer RX/TX của phiên (dưới MSS 1460, an toàn stack).
const SESSION_MSG_MAX: usize = 512;
const SESSION_RX_BUF: usize = 2048;

/// Khóa mã hóa fallback (APP_KEY) dùng khi temp_password chưa có.
const APP_KEY: &str = "q3tu0y7j";

/// Cờ TCP.
const FLAG_FIN: u8 = 0x01;
const FLAG_SYN: u8 = 0x02;
const FLAG_RST: u8 = 0x04;
const FLAG_ACK: u8 = 0x10;
const FLAG_PSH_ACK: u8 = 0x18;

/// Timing (tính theo 100 Hz ticks).
const CONNECT_TIMEOUT_TICKS: u64 = 400;    // 4s chờ SYN-ACK
const AUTH_TIMEOUT_TICKS: u64 = 3000;      // 30s chờ auth
const PING_TICKS: u64 = 2000;              // 20s gửi ping
const PONG_TIMEOUT_TICKS: u64 = 5000;      // 50s không pong thì ngắt

/// Header relay gửi thô (plaintext) sau khi TCP bắt tay xong.
const RELAY_HEADER_PREFIX: &str = "RELAY_HOST:";

/// Trạng thái kênh phiên.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SessionState {
    Idle,
    Connecting,      // TCP 3-way handshake
    SendingRelayHeader, // Đã ACK, chờ gửi RELAY_HOST header
    WaitAuth,        // Đã gửi header, chờ gói auth từ Viewer
    Authenticated,   // Xác thực thành công, truyền ảnh/điều khiển
    Closing,         // Đang đóng kết nối
}

impl Default for SessionState {
    fn default() -> Self {
        SessionState::Idle
    }
}

/// Trạng thái nội bộ của kênh phiên.
struct Session {
    state: SessionState,
    our_port: u16,
    our_mac: [u8; 6],
    our_ip: [u8; 4],
    dst_mac: [u8; 6],
    have_dst_mac: bool,
    server_ip: [u8; 4],
    server_port: u16,
    session_id: [u8; 64],
    session_id_len: usize,
    ip_id: u16,
    our_seq: u32,
    srv_seq: u32,
    /// Khóa mã hóa phiên (derive từ temp_password sau auth OK).
    session_key: [u8; 32],
    has_session_key: bool,
    /// Nonce counter cho gửi (bắt đầu từ 1).
    tx_counter: u64,
    /// Cờ cần gửi SYN.
    need_syn: bool,
    /// Cờ cần gửi ACK.
    need_ack: bool,
    /// Cờ đã nhận RST/FIN.
    reset_received: bool,
    fin_received: bool,
    /// Cờ cần gửi header RELAY_HOST.
    need_relay_hdr: bool,
    /// Cờ cần gửi pong.
    need_pong: bool,
    /// Cờ cần gửi auth OK.
    need_send_auth_ok: bool,
    /// Cờ cần gửi auth lỗi.
    need_send_auth_err: bool,
    /// Cờ cần gửi ARP cho gateway (khi chưa biết dst_mac).
    need_arp_server: bool,
    /// IP mục tiêu ARP (server IP hoặc gateway).
    arp_server_ip: [u8; 4],
    /// Tick chờ ARP response.
    arp_wait_tick: u64,
    /// Buffer RX (stream chưa tách khung).
    rx_buf: [u8; SESSION_RX_BUF],
    rx_len: usize,
    /// Buffer TX tĩnh (dùng cho build frame trước khi gửi).
    tx_buf: [u8; FRAME_SIZE],
    /// Tick liên quan.
    connect_tick: u64,
    auth_tick: u64,
    ping_tick: u64,
    last_activity_tick: u64,
    last_tick: u64,
    initialized: bool,
}

/// Helper: chuyển u32 sang chuỗiDecimal vào buffer, trả về độ dài.
fn u32_to_str(val: u32, buf: &mut [u8]) -> usize {
    if val == 0 {
        if buf.is_empty() { return 0; }
        buf[0] = b'0';
        return 1;
    }
    let mut digits = [0u8; 10];
    let mut d = 0;
    let mut v = val;
    while v > 0 {
        digits[d] = b'0' + (v % 10) as u8;
        v /= 10;
        d += 1;
    }
    let n = d.min(buf.len());
    for i in 0..n {
        buf[i] = digits[d - 1 - i];
    }
    n
}

static SESSION: Mutex<Session> = Mutex::new(Session {
    state: SessionState::Idle,
    our_port: SESSION_PORT_BASE,
    our_mac: [0; 6],
    our_ip: [0; 4],
    dst_mac: [0xff; 6],
    have_dst_mac: false,
    server_ip: [0; 4],
    server_port: 8765,
    session_id: [0; 64],
    session_id_len: 0,
    ip_id: 1,
    our_seq: 1000,
    srv_seq: 0,
    session_key: [0; 32],
    has_session_key: false,
    tx_counter: 1,
    need_syn: false,
    need_ack: false,
    reset_received: false,
    fin_received: false,
    need_relay_hdr: false,
    need_pong: false,
    need_send_auth_ok: false,
    need_send_auth_err: false,
    need_arp_server: false,
    arp_server_ip: [0; 4],
    arp_wait_tick: 0,
    rx_buf: [0; SESSION_RX_BUF],
    rx_len: 0,
    tx_buf: [0; FRAME_SIZE],
    connect_tick: 0,
    auth_tick: 0,
    ping_tick: 0,
    last_activity_tick: 0,
    last_tick: 0,
    initialized: false,
});

/// Ghi log `[REMOTE-SESSION]` ra serial + SystemLog.
macro_rules! session_log {
    ($fmt:literal $(, $args:expr)* $(,)?) => {{
        use core::fmt::Write;
        let mut buf = log::LogBuf::new();
        let _ = write!(buf, $fmt $(, $args)*);
        let msg = buf.text();
        crate::serial_println!("{}", msg);
        log::log_raw(crate::log::LogLevel::Info, msg);
    }};
}

/// Khởi tạo module kênh phiên. Gọi một lần sau khi `remote_desktop::init()`.
pub fn init() {
    let mut s = SESSION.lock();
    if s.initialized {
        return;
    }
    s.initialized = true;
    s.state = SessionState::Idle;
    s.have_dst_mac = false;
    s.dst_mac = [0xff; 6];
    s.rx_len = 0;
    s.tx_counter = 1;
    s.need_syn = false;
    s.need_ack = false;
    s.reset_received = false;
    s.fin_received = false;
    s.need_relay_hdr = false;
    s.need_pong = false;
    s.need_send_auth_ok = false;
    s.need_send_auth_err = false;
    s.need_arp_server = false;
    s.arp_server_ip = [0; 4];
    s.arp_wait_tick = 0;
    // Lấy MAC/IP từ network.
    if let Some((mac, ip_mask, _, _)) = crate::network::status_detail() {
        s.our_mac = mac;
        if let Some((ip, _)) = ip_mask {
            s.our_ip = ip;
        }
    }
    // Đăng ký TCP hook cho cổng phiên.
    let _ = crate::network::register_tcp_hook(on_tcp_frame);
    session_log!("[REMOTE-SESSION] init ok");
}

/// Trả về `true` nếu phiên đã xác thực thành công.
pub fn is_authenticated() -> bool {
    SESSION.lock().state == SessionState::Authenticated
}

/// Bắt đầu kết nối relay tới server.
/// Gọi từ `remote_signaling` khi nhận `relay_request` (NGOÀI lock SIGNALING).
pub fn start_relay(server_ip: [u8; 4], server_port: u16, session_id: &str) {
    let mut s = SESSION.lock();
    if s.state != SessionState::Idle {
        return;
    }
    s.server_ip = server_ip;
    s.server_port = server_port;
    let bytes = session_id.as_bytes();
    let n = bytes.len().min(64);
    s.session_id[..n].copy_from_slice(&bytes[..n]);
    s.session_id_len = n;
    s.state = SessionState::Connecting;
    s.our_port = if s.our_port < SESSION_PORT_MAX {
        s.our_port + 1
    } else {
        SESSION_PORT_BASE
    };
    s.our_seq = timer::ticks() as u32;
    s.connect_tick = timer::ticks();
    s.last_activity_tick = s.connect_tick;
    s.have_dst_mac = false;
    s.dst_mac = [0xff; 6];
    s.need_syn = true;
    session_log!(
        "[REMOTE-SESSION] Relay start session={} -> {}.{}.{}.{}:{}",
        core::str::from_utf8(&s.session_id[..s.session_id_len]).unwrap_or("?"),
        server_ip[0], server_ip[1], server_ip[2], server_ip[3],
        server_port
    );
}

/// `network::TCP_HOOK` gọi khi có frame TCP đến chúng ta.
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
    // Biến thu thập sự kiện cần log NGOÀI lock (sau khi thả SESSION.lock).
    let mut log_rst_fin: Option<u8> = None;
    let mut log_synack = [0u8; 64];
    let mut log_synack_len = 0usize;
    let mut log_payload: Option<(usize, usize, SessionState)> = None;

    {
        let mut s = SESSION.lock();
        if !s.initialized {
            return;
        }
        // 1. Lọc cổng/trạng thái TRƯỚC KHI log: bỏ qua gói của remote_signaling
        // (dst_port=49152) và các gói lẻ khi phiên chưa khởi động.
        if s.state == SessionState::Idle {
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

        // Xử lý RST trước.
        if tcp_flags & FLAG_RST != 0 {
            s.reset_received = true;
            log_rst_fin = Some(tcp_flags);
        }

        // Lưu payload vào rx_buf chỉ sau khi handshake xong (WaitAuth/Authenticated).
        // Ở Connecting KHÔNG lưu payload và KHÔNG thiết lập need_ack: tránh gửi
        // ACK/dữ liệu trước khi nhận SYN-ACK (gây RST từ phía relay server).
        if !payload.is_empty()
            && (s.state == SessionState::WaitAuth || s.state == SessionState::Authenticated)
            && tcp_seq == s.srv_seq
        {
            let len = payload.len().min(SESSION_RX_BUF - s.rx_len);
            if len > 0 {
                let start = s.rx_len;
                let end = start + len;
                s.rx_buf[start..end].copy_from_slice(&payload[..len]);
                s.rx_len = end;
            }
            s.srv_seq = tcp_seq.wrapping_add(len as u32);
            s.need_ack = true;
            log_payload = Some((len, s.rx_len, s.state));
        }

        // Xử lý FIN.
        if tcp_flags & FLAG_FIN != 0 {
            s.srv_seq = s.srv_seq.wrapping_add(1);
            s.need_ack = true;
            s.fin_received = true;
            if log_rst_fin.is_none() {
                log_rst_fin = Some(tcp_flags);
            }
        }

        // Trong trạng thái Connecting, nhận SYN-ACK hoàn tất bắt tay 3 bước.
        // Chỉ gán s.our_seq = tcp_ack 1 lần duy nhất ở đây.
        if s.state == SessionState::Connecting
            && tcp_flags & (FLAG_SYN | FLAG_ACK) == (FLAG_SYN | FLAG_ACK)
        {
            s.srv_seq = tcp_seq.wrapping_add(1);
            s.our_seq = tcp_ack;
            s.state = SessionState::SendingRelayHeader;
            s.need_relay_hdr = true;
            s.connect_tick = timer::ticks();
            let n = s.session_id_len.min(64);
            log_synack[..n].copy_from_slice(&s.session_id[..n]);
            log_synack_len = n;
        }
        // Nếu Connecting nhưng chưa nhận SYN-ACK: bỏ qua gói (không ACK, không lưu).
    } // ← thả SESSION.lock() trước khi log

    // ---- Log 4 mốc NGOÀI lock, chỉ cho cổng s.our_port ----
    if let Some(flags) = log_rst_fin {
        session_log!("[REMOTE-SESSION] RX RST/FIN flags=0x{:02x}", flags);
    }
    if log_synack_len > 0 {
        let sid = core::str::from_utf8(&log_synack[..log_synack_len]).unwrap_or("?");
        session_log!("[REMOTE-SESSION] RX SYN-ACK -> sending RELAY_HOST:{}", sid);
    }
    if let Some((len, buf_total, state)) = log_payload {
        session_log!("[REMOTE-SESSION] RX payload len={} buf_total={} state={:?}", len, buf_total, state);
    }
}

/// Vòng lặp chính của kênh phiên. Gọi từ `main.rs` mỗi khung hình.
pub fn poll(now_ticks: u64) -> bool {
    let mut changed = false;
    let mut tx = [0u8; FRAME_SIZE];

    // ---- Phase 1: khóa SESSION, đọc/cập nhật trạng thái ----
    let mut syn = false;
    let mut ack = false;
    let mut send_header = false;
    let mut send_auth_ok = false;
    let mut send_auth_err = false;
    let mut send_pong = false;

    {
        let mut s = SESSION.lock();
        if !s.initialized {
            return false;
        }

        // Cập nhật MAC/IP nếu thay đổi.
        if let Some((mac, ip_mask, _, _)) = crate::network::status_detail() {
            if mac != s.our_mac {
                s.our_mac = mac;
                s.have_dst_mac = false;
                s.dst_mac = [0xff; 6];
                changed = true;
            }
            if let Some((ip, _)) = ip_mask {
                if ip != s.our_ip {
                    s.our_ip = ip;
                    changed = true;
                }
            }
        }

        // Xử lý RST/FIN.
        if s.reset_received || s.fin_received {
            s.state = SessionState::Idle;
            s.have_dst_mac = false;
            s.dst_mac = [0xff; 6];
            s.rx_len = 0;
            s.has_session_key = false;
            s.tx_counter = 1;
            s.need_syn = false;
            s.need_ack = false;
            s.need_relay_hdr = false;
            s.need_send_auth_ok = false;
            s.need_send_auth_err = false;
            s.need_pong = false;
            s.reset_received = false;
            s.fin_received = false;
            session_log!("[REMOTE-SESSION] Session closed");
            changed = true;
        }

        // Xử lý timeout.
        match s.state {
            SessionState::Connecting => {
                if now_ticks.saturating_sub(s.connect_tick) >= CONNECT_TIMEOUT_TICKS {
                    s.state = SessionState::Idle;
                    s.have_dst_mac = false;
                    s.dst_mac = [0xff; 6];
                    s.rx_len = 0;
                    session_log!("[REMOTE-SESSION] Kết nối relay timeout");
                    changed = true;
                }
            }
            SessionState::WaitAuth => {
                if now_ticks.saturating_sub(s.auth_tick) >= AUTH_TIMEOUT_TICKS {
                    s.state = SessionState::Idle;
                    s.have_dst_mac = false;
                    s.dst_mac = [0xff; 6];
                    s.rx_len = 0;
                    session_log!("[REMOTE-SESSION] Xác thực relay timeout");
                    changed = true;
                }
            }
            SessionState::Authenticated => {
                if now_ticks.saturating_sub(s.last_activity_tick) >= PONG_TIMEOUT_TICKS {
                    s.state = SessionState::Idle;
                    s.have_dst_mac = false;
                    s.dst_mac = [0xff; 6];
                    s.rx_len = 0;
                    s.has_session_key = false;
                    s.tx_counter = 1;
                    session_log!("[REMOTE-SESSION] Relay phiên mất kết nối");
                    changed = true;
                } else if now_ticks.saturating_sub(s.ping_tick) >= PING_TICKS {
                    send_pong = true;
                    s.ping_tick = now_ticks;
                }
            }
            _ => {}
        }

        // Chuẩn bị gửi SYN nếu cần.
        if s.need_syn {
            // Trước khi gửi SYN, thử phân giải MAC next-hop (giống remote_signaling).
            let Some((_mac, ip_mask, _, _)) = crate::network::status_detail() else {
                s.need_syn = false;
                s.state = SessionState::Idle;
                session_log!("[REMOTE-SESSION] Không có card mạng");
                return false;
            };
            let (our_ip, mask) = match ip_mask {
                Some((ip, mask)) => (ip, mask),
                None => {
                    s.need_syn = false;
                    s.state = SessionState::Idle;
                    session_log!("[REMOTE-SESSION] Không có IP LAN");
                    changed = true;
                    return false;
                }
            };
            s.our_ip = our_ip;
            let gateway = crate::network::gateway_ip().unwrap_or([0; 4]);
            let same_subnet = u32::from_be_bytes(s.server_ip) & u32::from_be_bytes(mask)
                == u32::from_be_bytes(our_ip) & u32::from_be_bytes(mask);
            let next_hop = if same_subnet { s.server_ip } else { gateway };
            if next_hop == [0; 4] {
                s.need_syn = false;
                s.state = SessionState::Idle;
                session_log!("[REMOTE-SESSION] Chưa có Gateway");
                changed = true;
                return false;
            }
            match crate::network::resolve_next_hop(s.server_ip, our_ip, mask, gateway) {
                Some(mac) => {
                    s.dst_mac = mac;
                    s.have_dst_mac = true;
                    s.need_arp_server = false;
                    syn = true;
                    s.need_syn = false;
                }
                None => {
                    // Chưa biết MAC: gửi ARP, giữ need_syn, thử lại vòng sau.
                    s.need_arp_server = true;
                    s.arp_server_ip = next_hop;
                    if now_ticks >= s.arp_wait_tick {
                        // Phase 2 sẽ gửi ARP request.
                        s.arp_wait_tick = now_ticks + 30; // ~0.3s trước khi tra lại ARP
                    }
                }
            }
        }

        // Xử lý buffer RX: tách khung 4-byte + giải mã.
        if s.state == SessionState::WaitAuth || s.state == SessionState::Authenticated {
            while s.rx_len >= 4 {
                let msg_len =
                    u32::from_be_bytes([s.rx_buf[0], s.rx_buf[1], s.rx_buf[2], s.rx_buf[3]])
                        as usize;
                if msg_len < 16 || msg_len > SESSION_MSG_MAX || s.rx_len < 4 + msg_len {
                    break;
                }

                // Lấy temp_password từ remote_desktop (snapshot, không giữ lock)
                // để thử khóa tạm trước khi fallback sang APP_KEY.
                let (temp_pass, temp_pass_len) = {
                    let sess = remote_desktop::session();
                    let len = sess.password_len.min(8);
                    let mut buf = [0u8; 8];
                    buf[..len].copy_from_slice(&sess.password[..len]);
                    (buf, len)
                }; // lock remote_desktop đã thả
                let temp_pass_str =
                    core::str::from_utf8(&temp_pass[..temp_pass_len]).unwrap_or("");

                let mut plain = [0u8; SESSION_MSG_MAX];
                let n: Option<usize> = if s.has_session_key {
                    // Sau auth OK: dùng session_key (đã derive từ temp_password).
                    remote_crypto::decrypt_payload(
                        &s.rx_buf[4..4 + msg_len],
                        &s.session_key,
                        &mut plain,
                    )
                } else if temp_pass_len > 0 {
                    // Chưa auth: ưu tiên derive_key(temp_password), fallback APP_KEY.
                    match remote_crypto::decrypt_payload(
                        &s.rx_buf[4..4 + msg_len],
                        &remote_crypto::derive_key(temp_pass_str),
                        &mut plain,
                    ) {
                        Some(k) => Some(k),
                        None => remote_crypto::decrypt_payload(
                            &s.rx_buf[4..4 + msg_len],
                            &remote_crypto::derive_key(APP_KEY),
                            &mut plain,
                        ),
                    }
                } else {
                    remote_crypto::decrypt_payload(
                        &s.rx_buf[4..4 + msg_len],
                        &remote_crypto::derive_key(APP_KEY),
                        &mut plain,
                    )
                };

                let n = match n {
                    Some(n) => n,
                    None => {
                        session_log!(
                            "[REMOTE-SESSION] Auth DECRYPT failed (pw_len={})",
                            temp_pass_len
                        );
                        let rx_len = s.rx_len;
                        s.rx_len = s.rx_len.saturating_sub(4);
                        if s.rx_len > 0 {
                            s.rx_buf.copy_within(4..4 + rx_len, 0);
                        }
                        continue;
                    }
                };
                s.rx_len = s.rx_len.saturating_sub(4 + msg_len);
                if s.rx_len > 0 {
                    let rx_len = s.rx_len;
                    s.rx_buf.copy_within(4 + msg_len..4 + msg_len + rx_len, 0);
                }

                let json = match core::str::from_utf8(&plain[..n]) {
                    Ok(t) => t,
                    Err(_) => continue,
                };

                s.last_activity_tick = now_ticks;

                if s.state == SessionState::WaitAuth {
                    // Xác thực: kiểm tra trường "password".
                    let password = extract_json_str(json, "password");

                    if let Some(pw) = password {
                        if pw == temp_pass_str {
                            // Auth OK.
                            s.session_key = remote_crypto::derive_key(temp_pass_str);
                            s.has_session_key = true;
                            s.tx_counter = 1;
                            s.state = SessionState::Authenticated;
                            s.need_send_auth_ok = true;
                            session_log!("[REMOTE-SESSION] Auth OK! Sending status=ok");
                        } else {
                            // Sai mật khẩu.
                            s.need_send_auth_err = true;
                            session_log!(
                                "[REMOTE-SESSION] Auth PASS mismatch (extracted=ok, frame_len={})",
                                msg_len
                            );
                        }
                    } else {
                        // Không tách được trường password.
                        s.need_send_auth_err = true;
                        session_log!(
                            "[REMOTE-SESSION] Auth PASS mismatch (extracted=none, frame_len={})",
                            msg_len
                        );
                    }
                } else if s.state == SessionState::Authenticated {
                    // Xử lý ping/pong và các lệnh điều khiển (để lại cho Giai đoạn 4C).
                    let msg_type = extract_json_str(json, "type");
                    if msg_type == Some("ping") {
                        send_pong = true;
                        s.ping_tick = now_ticks;
                    }
                }
            }
        }

        // Gửi ACK nếu cần (hoàn tất bắt tay 3 bước / xác nhận dữ liệu đã nhận).
        if s.need_ack {
            ack = true;
            s.need_ack = false;
        }

        // Chuẩn bị gửi header nếu vừa chuyển sang SendingRelayHeader.
        // `need_relay_hdr` chỉ được xóa sau khi tcp_send thành công (xem Phase 2),
        // để có thể gửi lại nếu lần gửi trước thất bại.
        if s.state == SessionState::SendingRelayHeader && s.need_relay_hdr {
            send_header = true;
        }

        s.last_tick = now_ticks;
    } // ← thả SESSION.lock()

    // ---- Phase 2: xây dựng và gửi khung TCP NGOÀI lock SESSION ----
    if syn {
        let (server_ip, server_port, sport, len) = {
            let mut s = SESSION.lock();
            let len = build_syn(&mut s, &mut tx);
            (s.server_ip, s.server_port, s.our_port, len)
        };
        if len > 0 {
            session_log!(
                "[REMOTE-SESSION] TX SYN -> {}.{}.{}.{}:{} (sport={})",
                server_ip[0], server_ip[1], server_ip[2], server_ip[3], server_port, sport
            );
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }

    // Gửi ARP cho gateway nếu chưa có dst_mac (giống remote_signaling Phase 2).
    let need_arp = {
        let s = SESSION.lock();
        s.need_arp_server
    };
    if need_arp {
        let arp_target = {
            let mut s = SESSION.lock();
            let target = s.arp_server_ip;
            target
        };
        if arp_target != [0; 4] {
            session_log!(
                "[REMOTE-SESSION] ARP wait for {}.{}.{}.{}",
                arp_target[0], arp_target[1], arp_target[2], arp_target[3]
            );
            let _ = crate::network::arp_send_request(arp_target);
            let mut s = SESSION.lock();
            s.need_arp_server = false;
        }
    }

    if ack {
        let len = {
            let mut s = SESSION.lock();
            build_ack(&mut s, &mut tx)
        };
        if len > 0 {
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }

    if send_header {
        let (hdr_len, seq, len) = {
            let mut s = SESSION.lock();
            // Copy session_id ra buffer stack trước khi ghi frame.
            let sid_len = s.session_id_len.min(64);
            let mut sid_buf = [0u8; 64];
            sid_buf[..sid_len].copy_from_slice(&s.session_id[..sid_len]);
            // Sao ch các trường cần thiết ra local để tránh vay chồng với `tx`.
            let our_mac = s.our_mac;
            let have_dst_mac = s.have_dst_mac;
            let dst_mac = s.dst_mac;
            let our_ip = s.our_ip;
            let server_ip = s.server_ip;
            let ip_id = s.ip_id;
            let our_port = s.our_port;
            let server_port = s.server_port;
            let our_seq = s.our_seq;
            let srv_seq = s.srv_seq;
            // Xây dựng header RELAY_HOST:<session_id>\n (raw plaintext, KHÔNG khung 4-byte, KHÔNG mã hóa).
            let prefix = RELAY_HEADER_PREFIX.as_bytes();
            let newline = b"\n";
            let total = prefix.len() + sid_len + newline.len();
            let mut header_payload = [0u8; FRAME_SIZE];
            header_payload[0..prefix.len()].copy_from_slice(prefix);
            let mut pos = prefix.len();
            header_payload[pos..pos + sid_len].copy_from_slice(&sid_buf[..sid_len]);
            pos += sid_len;
            header_payload[pos..pos + newline.len()].copy_from_slice(newline);
            // Gửi header như payload TCP. Frame ghi trực tiếp vào `tx` (buffer mà tcp_send sẽ gửi).
            let len = build_tcp_frame(
                &mut tx,
                our_mac,
                if have_dst_mac { dst_mac } else { [0xff; 6] },
                our_ip,
                server_ip,
                ip_id,
                our_port,
                server_port,
                our_seq,
                srv_seq,
                FLAG_PSH_ACK,
                &header_payload[..total],
            );
            (total, our_seq, len)
        };
        // Chỉ khi tcp_send trả true mới khóa trạng thái (tăng seq, chuyển WaitAuth).
        let ok = len > 0 && crate::network::tcp_send(&tx[..len]);
        if ok {
            let mut s = SESSION.lock();
            s.ip_id = s.ip_id.wrapping_add(1);
            s.our_seq = s.our_seq.wrapping_add(hdr_len as u32);
            s.state = SessionState::WaitAuth;
            s.auth_tick = timer::ticks();
            s.need_relay_hdr = false;
        }
        session_log!(
            "[REMOTE-SESSION] TX RELAY_HOST ok={} len={} seq={}",
            ok,
            hdr_len,
            seq
        );
    }

    if send_auth_ok {
        let len = {
            let mut s = SESSION.lock();
            // Sao chép các trường cần thiết ra local để tránh vay chồng với tx_buf.
            let session_key = s.session_key;
            let tx_counter = s.tx_counter;
            let our_mac = s.our_mac;
            let have_dst_mac = s.have_dst_mac;
            let dst_mac = s.dst_mac;
            let our_ip = s.our_ip;
            let server_ip = s.server_ip;
            let ip_id = s.ip_id;
            let our_port = s.our_port;
            let server_port = s.server_port;
            let our_seq = s.our_seq;
            let srv_seq = s.srv_seq;
            let session = remote_desktop::snapshot();
            let id_str = core::str::from_utf8(&session.id).unwrap_or("?");
            drop(session);
            // Xây dựng JSON auth OK vào buffer tĩnh.
            let mut json_buf = [0u8; SESSION_MSG_MAX];
            let mut jpos = 0;
            let prefix = b"{\"status\":\"ok\",\"width\":";
            json_buf[..prefix.len()].copy_from_slice(prefix);
            jpos += prefix.len();
            let w = 1024u32;
            let mut w_buf = [0u8; 10];
            let w_len = u32_to_str(w, &mut w_buf);
            json_buf[jpos..jpos + w_len].copy_from_slice(&w_buf[..w_len]);
            jpos += w_len;
            let mid = b"\",\"height\":";
            json_buf[jpos..jpos + mid.len()].copy_from_slice(mid);
            jpos += mid.len();
            let h = 768u32;
            let mut h_buf = [0u8; 10];
            let h_len = u32_to_str(h, &mut h_buf);
            json_buf[jpos..jpos + h_len].copy_from_slice(&h_buf[..h_len]);
            jpos += h_len;
            let rest = b"\",\"monitor_count\":1,\"monitors\":[{\"left\":0,\"top\":0,\"width\":";
            json_buf[jpos..jpos + rest.len()].copy_from_slice(rest);
            jpos += rest.len();
            let mut w_buf2 = [0u8; 10];
            let w_len2 = u32_to_str(w, &mut w_buf2);
            json_buf[jpos..jpos + w_len2].copy_from_slice(&w_buf2[..w_len2]);
            jpos += w_len2;
            let rest2 = b"\",\"height\":";
            json_buf[jpos..jpos + rest2.len()].copy_from_slice(rest2);
            jpos += rest2.len();
            let mut h_buf2 = [0u8; 10];
            let h_len2 = u32_to_str(h, &mut h_buf2);
            json_buf[jpos..jpos + h_len2].copy_from_slice(&h_buf2[..h_len2]);
            jpos += h_len2;
            let rest3 = b"\"}],\"computer_name\":\"EasyOS\",\"zalo_phone\":\"\",\"is_domain\":false,\"chk_reason\":\"\",\"os_release\":\"EasyOS\",\"is_android\":false,\"macs\":[],\"hwid\":\"";
            json_buf[jpos..jpos + rest3.len()].copy_from_slice(rest3);
            jpos += rest3.len();
            let id_bytes = id_str.as_bytes();
            let id_len = id_bytes.len().min(json_buf.len() - jpos - 2);
            json_buf[jpos..jpos + id_len].copy_from_slice(&id_bytes[..id_len]);
            jpos += id_len;
            let suffix = b"\"}";
            json_buf[jpos..jpos + suffix.len()].copy_from_slice(suffix);
            jpos += suffix.len();
            let json_str = core::str::from_utf8(&json_buf[..jpos]).unwrap_or("");

            // Mã hóa vào local tx buffer (không dùng s.tx_buf để tránh vay chồng).
            let enc_len = match remote_crypto::encrypt_payload(
                json_str.as_bytes(),
                &session_key,
                tx_counter,
                &mut tx[4..],
            ) {
                Some(n) => n,
                None => 0,
            };
            if enc_len == 0 {
                0
            } else {
                tx[0..4].copy_from_slice(&(enc_len as u32).to_be_bytes());
                let payload_len = 4 + enc_len;
                // Copy payload ra local buffer trước khi gọi build_tcp_frame.
                let mut payload = [0u8; FRAME_SIZE];
                payload[..payload_len].copy_from_slice(&tx[..payload_len]);
                let len = build_tcp_frame(
                    &mut tx,
                    our_mac,
                    if have_dst_mac { dst_mac } else { [0xff; 6] },
                    our_ip,
                    server_ip,
                    ip_id,
                    our_port,
                    server_port,
                    our_seq,
                    srv_seq,
                    FLAG_PSH_ACK,
                    &payload[..payload_len],
                );
                // Ghi lại các trường đã đổi vào s.
                s.ip_id = s.ip_id.wrapping_add(1);
                s.our_seq = s.our_seq.wrapping_add(payload_len as u32);
                s.tx_counter = tx_counter.wrapping_add(1);
                s.need_send_auth_ok = false;
                len
            }
        };
        if len > 0 {
            session_log!("[REMOTE-SESSION] Sent auth OK");
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }

    if send_auth_err {
        let len = {
            let mut s = SESSION.lock();
            // Sao chép các trường cần thiết ra local.
            let has_session_key = s.has_session_key;
            let session_key = s.session_key;
            let tx_counter = s.tx_counter;
            let our_mac = s.our_mac;
            let have_dst_mac = s.have_dst_mac;
            let dst_mac = s.dst_mac;
            let our_ip = s.our_ip;
            let server_ip = s.server_ip;
            let ip_id = s.ip_id;
            let our_port = s.our_port;
            let server_port = s.server_port;
            let our_seq = s.our_seq;
            let srv_seq = s.srv_seq;
            let json = r#"{"status":"error","message":"Sai mat khau ket noi!"}"#;
            let json_bytes = json.as_bytes();
            let key = if has_session_key {
                &session_key
            } else {
                &remote_crypto::derive_key(APP_KEY)
            };
            let enc_len = match remote_crypto::encrypt_payload(
                json_bytes,
                key,
                tx_counter,
                &mut tx[4..],
            ) {
                Some(n) => n,
                None => 0,
            };
            if enc_len == 0 {
                0
            } else {
                tx[0..4].copy_from_slice(&(enc_len as u32).to_be_bytes());
                let payload_len = 4 + enc_len;
                // Copy payload ra local buffer trước khi gọi build_tcp_frame.
                let mut payload = [0u8; FRAME_SIZE];
                payload[..payload_len].copy_from_slice(&tx[..payload_len]);
                let len = build_tcp_frame(
                    &mut tx,
                    our_mac,
                    if have_dst_mac { dst_mac } else { [0xff; 6] },
                    our_ip,
                    server_ip,
                    ip_id,
                    our_port,
                    server_port,
                    our_seq,
                    srv_seq,
                    FLAG_PSH_ACK,
                    &payload[..payload_len],
                );
                s.ip_id = s.ip_id.wrapping_add(1);
                s.our_seq = s.our_seq.wrapping_add(payload_len as u32);
                s.tx_counter = tx_counter.wrapping_add(1);
                s.need_send_auth_err = false;
                s.state = SessionState::Idle;
                s.have_dst_mac = false;
                s.dst_mac = [0xff; 6];
                s.rx_len = 0;
                len
            }
        };
        if len > 0 {
            session_log!("[REMOTE-SESSION] Sent auth error");
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }

    if send_pong {
        let len = {
            let mut s = SESSION.lock();
            // Sao chép các trường cần thiết ra local.
            let session_key = s.session_key;
            let tx_counter = s.tx_counter;
            let our_mac = s.our_mac;
            let have_dst_mac = s.have_dst_mac;
            let dst_mac = s.dst_mac;
            let our_ip = s.our_ip;
            let server_ip = s.server_ip;
            let ip_id = s.ip_id;
            let our_port = s.our_port;
            let server_port = s.server_port;
            let our_seq = s.our_seq;
            let srv_seq = s.srv_seq;
            let json = r#"{"type":"pong"}"#;
            let json_bytes = json.as_bytes();
            let enc_len = match remote_crypto::encrypt_payload(
                json_bytes,
                &session_key,
                tx_counter,
                &mut tx[4..],
            ) {
                Some(n) => n,
                None => 0,
            };
            if enc_len == 0 {
                0
            } else {
                tx[0..4].copy_from_slice(&(enc_len as u32).to_be_bytes());
                s.tx_counter = tx_counter.wrapping_add(1);
                let payload_len = 4 + enc_len;
                // Copy payload ra local buffer trước khi gọi build_tcp_frame.
                let mut payload = [0u8; FRAME_SIZE];
                payload[..payload_len].copy_from_slice(&tx[..payload_len]);
                let len = build_tcp_frame(
                    &mut tx,
                    our_mac,
                    if have_dst_mac { dst_mac } else { [0xff; 6] },
                    our_ip,
                    server_ip,
                    ip_id,
                    our_port,
                    server_port,
                    our_seq,
                    srv_seq,
                    FLAG_PSH_ACK,
                    &payload[..payload_len],
                );
                s.ip_id = s.ip_id.wrapping_add(1);
                s.our_seq = s.our_seq.wrapping_add(payload_len as u32);
                len
            }
        };
        if len > 0 {
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }

    changed
}

/// Helper: lấy giá trị chuỗi từ JSON đơn giản.
/// Cho phép khoảng trắng (space, tab, CR, LF) xung quanh dấu ':' sau khóa,
/// tương thích với đầu ra của Python json.dumps() (ví dụ: "password": "6276").
fn extract_json_str<'a>(json: &'a str, key: &str) -> Option<&'a str> {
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
        let mut rest = &json[start..];
        // Bỏ qua khoảng trắng trước dấu ':'.
        rest = rest.trim_start();
        if !rest.starts_with(':') {
            pos = start;
            continue;
        }
        // Bỏ qua dấu ':' rồi bỏ qua khoảng trắng sau nó.
        rest = &rest[1..];
        rest = rest.trim_start();
        if !rest.starts_with('"') {
            return None;
        }
        let rest = &rest[1..];
        let end = rest.find('"')?;
        return Some(&rest[..end]);
    }
    None
}

/// Xây dựng khung TCP SYN cho phiên.
fn build_syn(s: &mut Session, tx: &mut [u8; FRAME_SIZE]) -> usize {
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

/// Xây dựng khung TCP ACK cho phiên.
fn build_ack(s: &mut Session, tx: &mut [u8; FRAME_SIZE]) -> usize {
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
