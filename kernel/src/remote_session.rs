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
use crate::remote_jpeg;
use crate::smb::build_tcp_frame;
use crate::timer;
use spin::Mutex;

/// Cổng nguồn TCP cho kênh phiên (tách biệt với cổng signaling 49152).
const SESSION_PORT_BASE: u16 = 52000;
const SESSION_PORT_MAX: u16 = 52999;

/// Kích thước buffer RX/TX của phiên (dưới MSS 1460, an toàn stack).
const SESSION_MSG_MAX: usize = 512;
const SESSION_RX_BUF: usize = 2048;

/// Throttle giữa các lần thử gửi Frame #1 (ticks, @100 Hz = 1 giây).
const FRAME_RETRY_TICKS: u64 = 100;

/// Kích thước MSS cho truyền khung hình JPEG (TCP sliding window).
const FRAME_MSS: usize = 1200;
/// Cửa sổ gửi tối đa (tối đa 6 phân đoạn đang bay, mỗi nhịp poll() gửi tối đa 2).
const FRAME_WIN: usize = 7200;

/// Khóa mã hóa fallback (APP_KEY) dùng khi temp_password chưa có.
const APP_KEY: &str = "q3tu0y7j";

/// Cờ TCP.
const FLAG_FIN: u8 = 0x01;
const FLAG_SYN: u8 = 0x02;
const FLAG_RST: u8 = 0x04;
const FLAG_ACK: u8 = 0x10;
const FLAG_PSH_ACK: u8 = 0x18;

/// Giới hạn stream bandwidth speed test (no_std, không alloc).
const BW_CHUNK_MAX: usize = 1024;    // Tối đa 1 KiB chunk 0x00 trên 1 khung TCP.
const BW_SIZE_DEFAULT: usize = 16384; // Mặc định khi Viewer không gửi suggested_size.
const BW_SIZE_MIN: usize = 1024;
const BW_SIZE_MAX: usize = 16384;
/// 400 ms ở nhịp 100 Hz (1 tick = 10 ms) = 40 ticks: gửi lại chunk nếu chưa thấy ACK.
const BW_RESEND_TICKS: u64 = 40;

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
    /// Số lần thử gửi status=ok chưa thành công (tối đa 5 lần, giống RELAY_HOST).
    auth_ok_retries: u8,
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
    /// Speed test đã hoàn thành (speed_test_result, hoặc ping khi LAN bỏ qua speed test).
    speed_test_done: bool,
    /// Số byte 0x00 thô còn phải gửi trong stream bandwidth.
    bw_remaining: usize,
    /// Số byte chunk hiện tại đang chờ ACK (tối đa BW_CHUNK_MAX).
    bw_in_flight: usize,
    /// Tick gửi lần cuối chunk hiện tại (dùng để gửi lại sau 400 ms).
    bw_last_tx_tick: u64,
    /// TCP seq mà peer đã ACK (cập nhật từ tcp_ack trong mọi gói có cờ ACK).
    peer_acked_seq: u32,
    /// Cờ cần gửi khung speed_test_bw_start (JSON mã hóa).
    need_bw_start: bool,
    /// Cờ đang truyền khung hình JPEG (TX frame #1).
    tx_frame_active: bool,
    /// Đang nén JPEG (chỉ một lần, NGOÀI lock).
    frame_encoding: bool,
    /// Tổng byte JPEG đã mã hóa cho frame #1.
    frame_jpeg_total: usize,
    /// Số byte JPEG đã gửi trong frame #1.
    frame_jpeg_sent: usize,
    /// Số byte JPEG đã được ACK cho frame #1.
    tx_frame_acked: usize,
    /// Scale dùng cho frame #1 (1 hoặc 2).
    frame_scale: usize,
    /// Đã log chẩn đoán Frame #1 cho phiên này (chống spam SystemLog).
    f1_logged: bool,
    /// Tick gửi frame #1 lần cuối (throttle retry ~1 giây).
    last_frame_tick: u64,
    /// Sliding window cho truyền khung hình JPEG.
    /// Base seq của khung hình đang gửi.
    tx_frame_base_seq: u32,
    /// Tổng byte wire cần truyền cho khung hình hiện tại.
    tx_frame_len: usize,
    /// Số byte wire đã gửi (không kể đã ACK).
    tx_frame_sent: usize,
    /// Số byte wire đã được ACK.
    tx_frame_acked_frame: usize,
    /// Tick gửi lần cuối phân đoạn khung hình (dùng cho retransmit).
    tx_frame_last_tx_tick: u64,
    /// Đã nhận ACK cho frame hiện tại (chống spam log).
    frame_just_acked: bool,
    /// Số khung hình đã gửi thành công.
    frame_count: u32,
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
    auth_ok_retries: 0,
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
    speed_test_done: false,
    bw_remaining: 0,
    bw_in_flight: 0,
    bw_last_tx_tick: 0,
    peer_acked_seq: 1000,
    need_bw_start: false,
    tx_frame_active: false,
    frame_encoding: false,
    frame_jpeg_total: 0,
    frame_jpeg_sent: 0,
    tx_frame_acked: 0,
    frame_scale: 0,
    f1_logged: false,
    last_frame_tick: 0,
    tx_frame_base_seq: 0,
    tx_frame_len: 0,
    tx_frame_sent: 0,
    tx_frame_acked_frame: 0,
    tx_frame_last_tx_tick: 0,
    frame_just_acked: false,
    frame_count: 0,
    initialized: false,
});

/// Chunk 0x00 dùng lại cho stream bandwidth (không cấp phát trên stack mỗi lần gửi).
static ZERO_CHUNK: [u8; BW_CHUNK_MAX] = [0u8; BW_CHUNK_MAX];

/// Thông tin framebuffer để chụp khung hình gửi Viewer (đặt bởi main.rs).
static mut FB_PTR: *const u8 = core::ptr::null();
static mut FB_W: usize = 0;
static mut FB_H: usize = 0;
static mut FB_STRIDE_BYTES: usize = 0;
static mut FB_BPP: usize = 0;

/// Cấp đặt thông tin framebuffer (gọi từ main.rs sau khi khởi tạo GUI).
/// `stride` là số pixel mỗi hàng; chuyển sang byte bên trong.
pub fn set_framebuffer_info(ptr: *const u8, w: usize, h: usize, stride_pixels: usize, bpp: usize) {
    unsafe {
        FB_PTR = ptr;
        FB_W = w;
        FB_H = h;
        FB_STRIDE_BYTES = stride_pixels * bpp;
        FB_BPP = bpp;
    }
}

/// Buffer JPEG đầu ra (static, không cấp phát stack).
static mut JPEG_OUT: [u8; crate::remote_jpeg::JPEG_OUT_MAX] = [0; crate::remote_jpeg::JPEG_OUT_MAX];

/// Buffer TX TCP (static, tránh cấp phát 1536 byte trên stack trong poll()).
static mut TX_BUF: [u8; FRAME_SIZE] = [0; FRAME_SIZE];

/// Buffer payload tạm cho build_tcp_frame (static, tránh cấp phát 1536 byte trên stack).
static mut PAYLOAD_BUF: [u8; FRAME_SIZE] = [0; FRAME_SIZE];

/// Buffer JSON tạm (static, tránh cấp phát 512 byte trên stack).
static mut JSON_BUF: [u8; SESSION_MSG_MAX] = [0; SESSION_MSG_MAX];

/// Buffer plaintext kiểm chứng (static, tránh cấp phát 512 byte trên stack).
static mut PLAIN_CHECK_BUF: [u8; SESSION_MSG_MAX] = [0; SESSION_MSG_MAX];

/// Buffer toàn bộ JSON plaintext status=ok (static, tránh cấp phát 301 byte trên stack).
static mut AUTH_OK_JSON_FULL: [u8; 301] = [0; 301];

/// Buffer plaintext RX tĩnh (tránh cấp phát 512 byte trên stack trong poll()).
static mut RX_PLAIN_BUF: [u8; SESSION_MSG_MAX] = [0; SESSION_MSG_MAX];

/// Buffer wire cho khung hình JPEG (static, hỗ trợ ~192 KiB payload + overhead).
static mut WIRE_BUF: [u8; crate::remote_jpeg::JPEG_OUT_MAX + 64] = [0; crate::remote_jpeg::JPEG_OUT_MAX + 64];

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
    s.auth_ok_retries = 0;
    s.need_send_auth_err = false;
    s.need_arp_server = false;
    s.arp_server_ip = [0; 4];
    s.arp_wait_tick = 0;
    s.speed_test_done = false;
    s.bw_remaining = 0;
    s.bw_in_flight = 0;
    s.bw_last_tx_tick = 0;
    s.need_bw_start = false;
    s.tx_frame_active = false;
    s.frame_jpeg_total = 0;
    s.frame_jpeg_sent = 0;
    s.tx_frame_acked = 0;
    s.frame_scale = 0;
    s.f1_logged = false;
    s.last_frame_tick = 0;
    s.tx_frame_base_seq = 0;
    s.tx_frame_len = 0;
    s.tx_frame_sent = 0;
    s.tx_frame_acked_frame = 0;
    s.tx_frame_last_tx_tick = 0;
    s.frame_just_acked = false;
    s.frame_count = 0;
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
    s.peer_acked_seq = s.our_seq;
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
    let mut log_rst_fin_ack: u32 = 0;
    let mut log_rst_fin_base: u32 = 0;
    let mut log_rst_fin_sent: usize = 0;
    let mut log_rst_fin_acked: usize = 0;
    let mut log_rst_fin_len: usize = 0;
    let mut log_synack = [0u8; 64];
    let mut log_synack_len = 0usize;
    let mut log_payload: Option<(usize, usize, SessionState)> = None;
    let mut log_frame_acked_hook = false;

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

        // Theo dõi seq peer đã ACK (dùng stop-and-wait cho stream speed test).
        if tcp_flags & FLAG_ACK != 0 {
            s.peer_acked_seq = tcp_ack;
            if s.bw_in_flight > 0 && s.peer_acked_seq == s.our_seq {
                s.bw_in_flight = 0;
            }
            // Xử lý ACK cho khung hình JPEG (sliding window).
            if s.tx_frame_active && s.tx_frame_len > 0 {
                let acked = tcp_ack.wrapping_sub(s.tx_frame_base_seq) as usize;
                if acked <= s.tx_frame_len && acked > s.tx_frame_acked_frame {
                    s.tx_frame_acked_frame = acked;
                    s.tx_frame_last_tx_tick = timer::ticks();
                    // Khi ACK đủ toàn bộ khung hình.
                    if s.tx_frame_acked_frame >= s.tx_frame_len {
                        s.tx_frame_active = false;
                        s.our_seq = s.tx_frame_base_seq.wrapping_add(s.tx_frame_len as u32);
                        s.last_frame_tick = timer::ticks();
                        s.frame_just_acked = true;
                        log_frame_acked_hook = true;
                    }
                }
            }
        }

        // Xử lý RST trước.
        if tcp_flags & FLAG_RST != 0 {
            s.reset_received = true;
            log_rst_fin = Some(tcp_flags);
            log_rst_fin_ack = tcp_ack;
            log_rst_fin_base = s.tx_frame_base_seq;
            log_rst_fin_sent = s.tx_frame_sent;
            log_rst_fin_acked = s.tx_frame_acked_frame;
            log_rst_fin_len = s.tx_frame_len;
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
                log_rst_fin_ack = tcp_ack;
                log_rst_fin_base = s.tx_frame_base_seq;
                log_rst_fin_sent = s.tx_frame_sent;
                log_rst_fin_acked = s.tx_frame_acked_frame;
                log_rst_fin_len = s.tx_frame_len;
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
        session_log!(
            "[REMOTE-SESSION] RX RST/FIN flags=0x{:02x} ack={} base={} sent={} acked={} len={}",
            flags,
            log_rst_fin_ack,
            log_rst_fin_base,
            log_rst_fin_sent,
            log_rst_fin_acked,
            log_rst_fin_len,
        );
    }
    if log_synack_len > 0 {
        let sid = core::str::from_utf8(&log_synack[..log_synack_len]).unwrap_or("?");
        session_log!("[REMOTE-SESSION] RX SYN-ACK -> sending RELAY_HOST:{}", sid);
    }
    if let Some((len, buf_total, state)) = log_payload {
        session_log!("[REMOTE-SESSION] RX payload len={} buf_total={} state={:?}", len, buf_total, state);
    }
    if log_frame_acked_hook {
        session_log!("[REMOTE-SESSION] Frame #1 ACKed!");
    }
}

/// Vòng lặp chính của kênh phiên. Gọi từ `main.rs` mỗi khung hình.
pub fn poll(now_ticks: u64) -> bool {
    let mut changed = false;

    // ---- Phase 1: khóa SESSION, đọc/cập nhật trạng thái ----
    let mut syn = false;
    let mut ack = false;
    let mut send_header = false;
    let mut send_auth_ok = false;
    let mut send_auth_err = false;
    let mut send_pong = false;
    let mut send_speed_pong = false;
    let mut send_bw_start = false;
    let mut send_bw_chunk = false;
    let mut send_bw_resend = false;
    let mut bw_chunk_len: usize = 0;
    let mut log_speedtest_ping = false;
    let mut log_bw_req_size: Option<usize> = None;
    let mut log_speedtest_done = false;
    let mut bw_stream_complete = false;
    // Thông tin tự kiểm chứng gói status=ok (được điền trong lock, log NGOÀI lock).
    let mut auth_pw_buf = [0u8; 8];
    let mut auth_pw_len: usize = 0;
    let mut auth_ok_wire: usize = 0;
    let mut auth_ok_self_dec: bool = false;
    // Lưu toàn bộ JSON plaintext (tối đa 300 byte + null terminator) để log JSON1/JSON2.
    let auth_ok_json_full = unsafe { &mut AUTH_OK_JSON_FULL };
    // Thông tin TX frame #1 (được điền trong lock, log NGOÀI lock).
    let mut log_frame_start = false;
    let mut log_frame_scale: usize = 0;
    let mut log_frame_jpeg_len: usize = 0;
    let mut log_frame_acked = false;
    // Biến truyền thông tin capture từ lock sang Phase 2 (ngoài lock).
    let mut do_capture = false;
    let mut capture_fb_ptr: *const u8 = core::ptr::null();
    let mut capture_fb_w: usize = 0;
    let mut capture_fb_h: usize = 0;
    let mut capture_fb_stride: usize = 0;
    let mut capture_fb_bpp: usize = 0;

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
            s.auth_ok_retries = 0;
            s.need_send_auth_err = false;
            s.need_pong = false;
            s.speed_test_done = false;
            s.bw_remaining = 0;
            s.bw_in_flight = 0;
            s.bw_last_tx_tick = 0;
            s.need_bw_start = false;
            s.tx_frame_active = false;
            s.frame_encoding = false;
            s.f1_logged = false;
            s.tx_frame_len = 0;
            s.tx_frame_sent = 0;
            s.tx_frame_acked_frame = 0;
            s.frame_jpeg_total = 0;
            s.frame_jpeg_sent = 0;
            s.tx_frame_acked = 0;
            s.frame_scale = 0;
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
                    if s.tx_frame_active {
                        s.need_pong = true;
                    } else {
                        send_pong = true;
                    }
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
                    core::str::from_utf8(&temp_pass[..temp_pass_len]).unwrap_or("").trim();

                let plain = unsafe { &mut *core::ptr::addr_of_mut!(RX_PLAIN_BUF) };
                let n: Option<usize> = if s.has_session_key {
                    // Sau auth OK: dùng session_key (đã derive từ temp_password).
                    remote_crypto::decrypt_payload(
                        &s.rx_buf[4..4 + msg_len],
                        &s.session_key,
                        &mut *plain,
                    )
                } else if temp_pass_len > 0 {
                    // Chưa auth: ưu tiên derive_key(temp_password), fallback APP_KEY.
                    match remote_crypto::decrypt_payload(
                        &s.rx_buf[4..4 + msg_len],
                        &remote_crypto::derive_key(temp_pass_str),
                        &mut *plain,
                    ) {
                        Some(k) => Some(k),
                        None => remote_crypto::decrypt_payload(
                            &s.rx_buf[4..4 + msg_len],
                            &remote_crypto::derive_key(APP_KEY),
                            &mut *plain,
                        ),
                    }
                } else {
                    remote_crypto::decrypt_payload(
                        &s.rx_buf[4..4 + msg_len],
                        &remote_crypto::derive_key(APP_KEY),
                        &mut *plain,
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
                            s.auth_ok_retries = 0;
                            // Lưu mật khẩu để tự kiểm chứng gói status=ok sau này (ngoài lock).
                            auth_pw_buf[..temp_pass_len].copy_from_slice(&temp_pass[..temp_pass_len]);
                            auth_pw_len = temp_pass_len;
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
                    // Xử lý speed test và điều khiển kênh (Giai đoạn 4C).
                    let msg_action = extract_json_str(json, "action");
                    let msg_type = extract_json_str(json, "type");

                    if let Some(action) = msg_action {
                        if action == "speed_test_ping" {
                            // Trả pong ngay, mã hóa bằng session_key (bọc 4-byte length).
                            send_speed_pong = true;
                            log_speedtest_ping = true;
                        } else if action == "speed_test_bw_req" {
                            let suggested =
                                extract_json_u32(json, "suggested_size").unwrap_or(BW_SIZE_DEFAULT as u32);
                            let dummy_size =
                                suggested.clamp(BW_SIZE_MIN as u32, BW_SIZE_MAX as u32) as usize;
                            s.bw_remaining = dummy_size;
                            s.bw_in_flight = 0;
                            s.need_bw_start = true;
                            send_bw_start = true;
                            log_bw_req_size = Some(dummy_size);
                        } else if action == "speed_test_result" {
                            // Cắt ngay stream 0x00: Viewer recv_msg đọc 4 byte 0x00
                            // làm length=0 và đóng nóng socket ngay.
                            s.bw_remaining = 0;
                            s.bw_in_flight = 0;
                            s.speed_test_done = true;
                            log_speedtest_done = true;
                        }
                    } else if msg_type == Some("ping") {
                        // Keepalive ping: nếu LAN bỏ qua speed test, vẫn đánh dấu done.
                        // Cắt ngay stream 0x00 nếu đang xả.
                        if s.tx_frame_active {
                            s.need_pong = true;
                        } else {
                            send_pong = true;
                        }
                        s.ping_tick = now_ticks;
                        if !s.speed_test_done {
                            s.bw_remaining = 0;
                            s.bw_in_flight = 0;
                            s.speed_test_done = true;
                        }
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

        // Cờ gửi speed_test_bw_start (duy trì cho đến khi khung được đẩy ra thành công).
        if s.need_bw_start {
            send_bw_start = true;
        }

        // Cờ gửi auth OK (duy trì cho đến khi tcp_send thành công, tối đa 5 lần).
        if s.need_send_auth_ok {
            send_auth_ok = true;
        }

        // Gửi pong đang chờ nếu khung hình đã truyền xong.
        if s.need_pong && !s.tx_frame_active {
            send_pong = true;
            s.need_pong = false;
        }

        // Stream bandwidth speed test: xả dummy_size byte 0x00 (stop-and-wait theo ACK).
        // Dùng static ZERO_CHUNK, KHÔNG đặt mảng lớn trên stack, KHÔNG giữ SESSION.lock khi tcp_send.
        if s.state == SessionState::Authenticated
            && (s.bw_remaining > 0 || s.bw_in_flight > 0)
        {
            if s.bw_in_flight == 0 && s.bw_remaining > 0 && !s.need_bw_start {
                let chunk_len = s.bw_remaining.min(BW_CHUNK_MAX);
                bw_chunk_len = chunk_len;
                send_bw_chunk = true;
            }
            if s.bw_in_flight > 0
                && now_ticks.saturating_sub(s.bw_last_tx_tick) >= BW_RESEND_TICKS
            {
                send_bw_resend = true;
            }
            if s.bw_remaining == 0 && s.bw_in_flight == 0 {
                bw_stream_complete = true;
            }
        }

        // Kích hoạt TX frame #1 sau khi speed test hoàn thành và stream 0x00 đã xả xong.
        // Chỉ khởi tạo một lần: sao chép thông tin FB ra local, encode sẽ chạy NGOÀI lock.
        if s.state == SessionState::Authenticated
            && s.speed_test_done
            && s.bw_remaining == 0
            && s.bw_in_flight == 0
            && !s.tx_frame_active
            && !s.frame_encoding
            && now_ticks.saturating_sub(s.last_frame_tick) >= FRAME_RETRY_TICKS
        {
            s.tx_frame_active = true;
            s.frame_encoding = true;
            s.frame_jpeg_total = 0;
            s.frame_jpeg_sent = 0;
            s.tx_frame_acked = 0;
            s.frame_scale = 0;

            // Sao chép thông tin framebuffer ra local để encode NGOÀI lock.
            let fb_ptr = unsafe { FB_PTR };
            let fb_w = unsafe { FB_W };
            let fb_h = unsafe { FB_H };
            let fb_stride_bytes = unsafe { FB_STRIDE_BYTES };
            let fb_bpp = unsafe { FB_BPP };

            // Log chẩn đoán ngay trước khi nén (được in NGOÀI lock sau khi thả lock).
            capture_fb_w = fb_w;
            capture_fb_h = fb_h;
            capture_fb_stride = fb_stride_bytes;
            capture_fb_ptr = fb_ptr;
            capture_fb_bpp = fb_bpp;
            do_capture = true;
        }

        s.last_tick = now_ticks;
    } // ← thả SESSION.lock()

    // ---- Log sự kiện speed test NGOÀI lock ----
    if log_speedtest_ping {
        session_log!("[REMOTE-SESSION] SpeedTest ping -> pong");
    }
    if let Some(size) = log_bw_req_size {
        session_log!("[REMOTE-SESSION] SpeedTest bw_req -> start size={}", size);
    }
    if log_speedtest_done {
        session_log!("[REMOTE-SESSION] SpeedTest DONE! Ready for Viewer.");
    }
    if bw_stream_complete {
        session_log!("[REMOTE-SESSION] SpeedTest bw stream complete");
    }

    // ---- Phase 2: xây dựng và gửi khung TCP NGOÀI lock SESSION ----
    let mut tx = unsafe { &mut *core::ptr::addr_of_mut!(TX_BUF) };
    if syn {
        let (server_ip, server_port, sport, len) = {
            let mut s = SESSION.lock();
            let len = build_syn(&mut s, tx);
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
            build_ack(&mut s, tx)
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
            let header_payload = unsafe { &mut *core::ptr::addr_of_mut!(PAYLOAD_BUF) };
            header_payload[0..prefix.len()].copy_from_slice(prefix);
            let mut pos = prefix.len();
            header_payload[pos..pos + sid_len].copy_from_slice(&sid_buf[..sid_len]);
            pos += sid_len;
            header_payload[pos..pos + newline.len()].copy_from_slice(newline);
            // Gửi header như payload TCP. Frame ghi trực tiếp vào `tx` (buffer mà tcp_send sẽ gửi).
            let len = build_tcp_frame(
                tx,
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
        let (len, payload_len) = {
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
            let json_buf = unsafe { &mut *core::ptr::addr_of_mut!(JSON_BUF) };
            let mut jpos = 0;
            let prefix = b"{\"status\":\"ok\",\"width\":";
            json_buf[..prefix.len()].copy_from_slice(prefix);
            jpos += prefix.len();
            // Lấy kích thước màn hình thật từ framebuffer (không gán cứng).
            let w = unsafe { FB_W }.max(1) as u32;
            let mut w_buf = [0u8; 10];
            let w_len = u32_to_str(w, &mut w_buf);
            json_buf[jpos..jpos + w_len].copy_from_slice(&w_buf[..w_len]);
            jpos += w_len;
            let mid = b",\"height\":";
            json_buf[jpos..jpos + mid.len()].copy_from_slice(mid);
            jpos += mid.len();
            let h = unsafe { FB_H }.max(1) as u32;
            let mut h_buf = [0u8; 10];
            let h_len = u32_to_str(h, &mut h_buf);
            json_buf[jpos..jpos + h_len].copy_from_slice(&h_buf[..h_len]);
            jpos += h_len;
            let rest = b",\"monitor_count\":1,\"monitors\":[{\"left\":0,\"top\":0,\"width\":";
            json_buf[jpos..jpos + rest.len()].copy_from_slice(rest);
            jpos += rest.len();
            let mut w_buf2 = [0u8; 10];
            let w_len2 = u32_to_str(w, &mut w_buf2);
            json_buf[jpos..jpos + w_len2].copy_from_slice(&w_buf2[..w_len2]);
            jpos += w_len2;
            let rest2 = b",\"height\":";
            json_buf[jpos..jpos + rest2.len()].copy_from_slice(rest2);
            jpos += rest2.len();
            let mut h_buf2 = [0u8; 10];
            let h_len2 = u32_to_str(h, &mut h_buf2);
            json_buf[jpos..jpos + h_len2].copy_from_slice(&h_buf2[..h_len2]);
            jpos += h_len2;
            // Đóng object monitor: } sau 768, rồi ] đóng mảng monitors.
            json_buf[jpos] = b'}';
            jpos += 1;
            // rest3 bây giờ bắt đầu bằng ] , để ghép thành }: 768}],"computer_name"...
            let rest3 = b"],\"computer_name\":\"EasyOS\",\"zalo_phone\":\"\",\"is_domain\":false,\"chk_reason\":\"\",\"os_release\":\"EasyOS\",\"is_android\":false,\"macs\":\"\",\"hwid\":\"";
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
            // Lưu toàn bộ JSON plaintext (tối đa 300 byte + null terminator) để log JSON1/JSON2 NGOÀI lock.
            let json_bytes = json_str.as_bytes();
            let json_copy_len = json_bytes.len().min(300);
            auth_ok_json_full[..json_copy_len].copy_from_slice(&json_bytes[..json_copy_len]);
            auth_ok_json_full[json_copy_len] = 0; // null terminator, an toàn vì mảng có 301 phần tử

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
                (0, 0)
            } else {
                tx[0..4].copy_from_slice(&(enc_len as u32).to_be_bytes());
                let payload_len = 4 + enc_len;
                // --- Tự kiểm chứng: giải mã lại gói vừa mã hóa trước khi gửi ---
                let plain_check = unsafe { &mut *core::ptr::addr_of_mut!(PLAIN_CHECK_BUF) };
                let dec_result = remote_crypto::decrypt_payload(
                    &tx[4..4 + enc_len],
                    &session_key,
                    &mut *plain_check,
                );
                auth_ok_self_dec = dec_result.is_some();
                // auth_ok_plain_len không cần thiết cho log, chỉ cần self_dec.
                let _ = dec_result.unwrap_or(0);
                auth_ok_wire = payload_len;
                // Copy payload ra local buffer trước khi gọi build_tcp_frame.
                let payload = unsafe { &mut *core::ptr::addr_of_mut!(PAYLOAD_BUF) };
                payload[..payload_len].copy_from_slice(&tx[..payload_len]);
                let len = build_tcp_frame(
                    tx,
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
                // KHÔNG ghi các trường đã đổi vào s ở đây — chờ kết quả tcp_send bên ngoài.
                (len, payload_len)
            }
        };
        // Gửi khung NGOÀI lock SESSION (giống RELAY_HOST).
        let ok = len > 0 && crate::network::tcp_send(&tx[..len]);

        // Cập nhật trạng thái và log NGOÀI lock (khóa lại SESSION ngắn).
        {
            let mut s = SESSION.lock();
            if ok {
                // Gửi thành công: hoàn tất, xóa cờ, reset retry.
                s.ip_id = s.ip_id.wrapping_add(1);
                s.our_seq = s.our_seq.wrapping_add(payload_len as u32);
                s.tx_counter = s.tx_counter.wrapping_add(1);
                s.need_send_auth_ok = false;
                s.auth_ok_retries = 0;
            } else {
                // Gửi thất bại: giữ cờ để poll() thử lại nhịp kế tiếp, tối đa 5 lần.
                s.auth_ok_retries = s.auth_ok_retries.saturating_add(1);
                if s.auth_ok_retries >= 5 {
                    // Đã hết lượt thử: bỏ gửi, tránh treo vĩnh viễn.
                    s.need_send_auth_ok = false;
                    s.auth_ok_retries = 0;
                }
            }
        }

        // Log tự kiểm chứng gói status=ok NGOÀI lock SESSION (3 dòng ngắn, < 75 ký tự/dòng).
        let pw_str = core::str::from_utf8(&auth_pw_buf[..auth_pw_len]).unwrap_or("");
        let mut wire_buf = [0u8; 10];
        let wire_len_str = u32_to_str(auth_ok_wire as u32, &mut wire_buf);
        let wire_str = core::str::from_utf8(&wire_buf[..wire_len_str]).unwrap_or("");
        let self_dec_str = if auth_ok_self_dec { "ok" } else { "fail" };
        session_log!(
            "[REMOTE-SESSION] TX status=ok pw={} wire={} self_dec={}",
            pw_str,
            wire_str,
            self_dec_str
        );
        // Tính độ dài JSON từ null terminator.
        let json_len = auth_ok_json_full.iter().position(|&b| b == 0).unwrap_or(300);
        // Dòng 2: JSON1 - 50 byte đầu (75 - 25 = 50 ký tự sẵn cho nội dung)
        let json1_len = json_len.min(50);
        let json1 = core::str::from_utf8(&auth_ok_json_full[..json1_len]).unwrap_or("");
        session_log!("[REMOTE-SESSION] JSON1: {}", json1);
        // Dòng 3: JSON2 - 50 byte cuối
        let json2_start = if json_len > 50 { json_len - 50 } else { 0 };
        let json2 = core::str::from_utf8(&auth_ok_json_full[json2_start..json_len]).unwrap_or("");
        session_log!("[REMOTE-SESSION] JSON2: {}", json2);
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
                let payload = unsafe { &mut *core::ptr::addr_of_mut!(PAYLOAD_BUF) };
                payload[..payload_len].copy_from_slice(&tx[..payload_len]);
                let len = build_tcp_frame(
                    tx,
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
            if s.tx_frame_active {
                s.need_pong = true;
                0
            } else {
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
                let payload = unsafe { &mut *core::ptr::addr_of_mut!(PAYLOAD_BUF) };
                payload[..payload_len].copy_from_slice(&tx[..payload_len]);
                let len = build_tcp_frame(
                    tx,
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
            }
        };
        if len > 0 {
            let _ = crate::network::tcp_send(&tx[..len]);
        }
    }

    if send_speed_pong {
        let len = {
            let mut s = SESSION.lock();
            // Sao chép các trường cần thiết ra local để tránh vay chồng với `tx`.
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
            let json = r#"{"action":"speed_test_pong"}"#;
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
                let payload = unsafe { &mut *core::ptr::addr_of_mut!(PAYLOAD_BUF) };
                payload[..payload_len].copy_from_slice(&tx[..payload_len]);
                let len = build_tcp_frame(
                    tx,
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

    if send_bw_start {
        let (len, payload_len) = {
            let s = SESSION.lock();
            // Sao chép các trường cần thiết ra local để tránh vay chồng với `tx`.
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
            // Xây dựng JSON {"action":"speed_test_bw_start","size":N} vào buffer cục bộ.
            let dummy_size = s.bw_remaining as u32;
            let json_buf = unsafe { &mut *core::ptr::addr_of_mut!(JSON_BUF) };
            let prefix = b"{\"action\":\"speed_test_bw_start\",\"size\":";
            json_buf[..prefix.len()].copy_from_slice(prefix);
            let mut pos = prefix.len();
            let mut size_buf = [0u8; 10];
            let size_len = u32_to_str(dummy_size, &mut size_buf);
            json_buf[pos..pos + size_len].copy_from_slice(&size_buf[..size_len]);
            pos += size_len;
            json_buf[pos] = b'}';
            pos += 1;
            let json_str = core::str::from_utf8(&json_buf[..pos]).unwrap_or("");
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
                (0, 0)
            } else {
                tx[0..4].copy_from_slice(&(enc_len as u32).to_be_bytes());
                let payload_len = 4 + enc_len;
                // Copy payload ra local buffer trước khi gọi build_tcp_frame.
                let payload = unsafe { &mut *core::ptr::addr_of_mut!(PAYLOAD_BUF) };
                payload[..payload_len].copy_from_slice(&tx[..payload_len]);
                let len = build_tcp_frame(
                    tx,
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
                (len, payload_len)
            }
        };
        let ok = len > 0 && crate::network::tcp_send(&tx[..len]);
        if ok {
            let mut s = SESSION.lock();
            s.ip_id = s.ip_id.wrapping_add(1);
            s.our_seq = s.our_seq.wrapping_add(payload_len as u32);
            s.tx_counter = s.tx_counter.wrapping_add(1);
            s.need_bw_start = false;
        }
    }

    if send_bw_chunk {
        let len = {
            let s = SESSION.lock();
            // Sao chép các trường cần thiết ra local để tránh vay chồng với `tx`.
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
            // Payload là mảnh 0x00 từ static ZERO_CHUNK (không cấp phát trên stack).
            let len = build_tcp_frame(
                tx,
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
                &ZERO_CHUNK[..bw_chunk_len],
            );
            len
        };
        let ok = len > 0 && crate::network::tcp_send(&tx[..len]);
        if ok {
            let mut s = SESSION.lock();
            s.ip_id = s.ip_id.wrapping_add(1);
            s.our_seq = s.our_seq.wrapping_add(bw_chunk_len as u32);
            s.bw_remaining = s.bw_remaining.saturating_sub(bw_chunk_len);
            s.bw_in_flight = bw_chunk_len;
            s.bw_last_tx_tick = now_ticks;
        }
    }

    if send_bw_resend {
        let len = {
            let s = SESSION.lock();
            // Sao chép các trường cần thiết ra local để tránh vay chồng với `tx`.
            let our_mac = s.our_mac;
            let have_dst_mac = s.have_dst_mac;
            let dst_mac = s.dst_mac;
            let our_ip = s.our_ip;
            let server_ip = s.server_ip;
            let ip_id = s.ip_id;
            let our_port = s.our_port;
            let server_port = s.server_port;
            let srv_seq = s.srv_seq;
            let seq = s.our_seq.wrapping_sub(s.bw_in_flight as u32);
            // Gửi lại chính chunk đang bay: seq lùi về đầu chunk, cùng độ dài.
            let len = build_tcp_frame(
                tx,
                our_mac,
                if have_dst_mac { dst_mac } else { [0xff; 6] },
                our_ip,
                server_ip,
                ip_id,
                our_port,
                server_port,
                seq,
                srv_seq,
                FLAG_PSH_ACK,
                &ZERO_CHUNK[..s.bw_in_flight],
            );
            len
        };
        let ok = len > 0 && crate::network::tcp_send(&tx[..len]);
        if ok {
            let mut s = SESSION.lock();
            s.bw_last_tx_tick = now_ticks;
        }
    }

    // ---- Encode JPEG (ngoài lock, chỉ chạy một lần khi do_capture) ----
    if do_capture {
        let fb_ptr = capture_fb_ptr;
        let fb_w = capture_fb_w;
        let fb_h = capture_fb_h;
        let fb_stride_bytes = capture_fb_stride;
        let fb_bpp = capture_fb_bpp;

        // Chống spam: chỉ log chẩn đoán Frame #1 tối đa 1 lần mỗi phiên.
        let mut do_f1_log = false;
        {
            let mut s = SESSION.lock();
            if !s.f1_logged {
                s.f1_logged = true;
                do_f1_log = true;
            }
        }

        if do_f1_log {
            let mut w_buf = [0u8; 10];
            let w_len = u32_to_str(fb_w as u32, &mut w_buf);
            let w_str = core::str::from_utf8(&w_buf[..w_len]).unwrap_or("");
            let mut h_buf = [0u8; 10];
            let h_len = u32_to_str(fb_h as u32, &mut h_buf);
            let h_str = core::str::from_utf8(&h_buf[..h_len]).unwrap_or("");
            let mut s_buf = [0u8; 10];
            let s_len = u32_to_str(fb_stride_bytes as u32, &mut s_buf);
            let s_str = core::str::from_utf8(&s_buf[..s_len]).unwrap_or("");
            let mut b_buf = [0u8; 4];
            let b_len = u32_to_str(fb_bpp as u32, &mut b_buf);
            let b_str = core::str::from_utf8(&b_buf[..b_len]).unwrap_or("");
            session_log!(
                "[REMOTE-SESSION] Capture #1 fb={}x{} stride_bytes={} bpp={}",
                w_str,
                h_str,
                s_str,
                b_str
            );
        }

        if fb_ptr.is_null() || fb_w == 0 || fb_h == 0 || fb_stride_bytes == 0 || fb_bpp == 0 {
            if do_f1_log {
                session_log!(
                    "[REMOTE-SESSION] Frame #1 FAIL: fb_invalid"
                );
            }
            let mut s = SESSION.lock();
            s.tx_frame_active = false;
            s.frame_encoding = false;
            s.last_frame_tick = now_ticks;
        } else {
            // Nén thẳng scale = 2 (scale=1 thường tràn 64 KiB). Fallback scale=3 nếu cần.
            let mut scale = 2usize;
            let mut jpeg_len: Option<usize> = None;
            while scale <= 3 {
                if do_f1_log {
                    session_log!(
                        "[REMOTE-SESSION] F1 enc_before scale={}",
                        scale
                    );
                }
                jpeg_len = remote_jpeg::encode_rgbx_to_jpeg(
                    fb_ptr,
                    fb_w,
                    fb_h,
                    fb_stride_bytes,
                    true, // is_bgr
                    scale,
                    unsafe { &mut *core::ptr::addr_of_mut!(JPEG_OUT) },
                    fb_bpp,
                );
                if do_f1_log {
                    let mut soi_buf = [0u8; 2];
                    let mut eoi_buf = [0u8; 2];
                    match jpeg_len {
                        Some(l) if l >= 2 => {
                            soi_buf[0] = unsafe { JPEG_OUT[0] };
                            soi_buf[1] = unsafe { JPEG_OUT[1] };
                            eoi_buf[0] = unsafe { JPEG_OUT[l - 2] };
                            eoi_buf[1] = unsafe { JPEG_OUT[l - 1] };
                        }
                        _ => {
                            soi_buf = [0, 0];
                            eoi_buf = [0, 0];
                        }
                    }
                    session_log!(
                        "[REMOTE-SESSION] F1 enc_ok={} scale={} jlen={} soi={:02x}{:02x} eoi={:02x}{:02x}",
                        if jpeg_len.is_some() { "true" } else { "false" },
                        scale,
                        match jpeg_len {
                            Some(l) => l,
                            None => 0,
                        },
                        soi_buf[0],
                        soi_buf[1],
                        eoi_buf[0],
                        eoi_buf[1]
                    );
                }
                if jpeg_len.is_some() {
                    let l = jpeg_len.unwrap();
                    let valid = l >= 64
                        && unsafe {
                            JPEG_OUT[0] == 0xFF
                                && JPEG_OUT[1] == 0xD8
                                && JPEG_OUT[l - 2] == 0xFF
                                && JPEG_OUT[l - 1] == 0xD9
                        };
                    if valid {
                        break;
                    }
                    // JPEG không hợp lệ (ví dụ jlen=0 hoặc marker sai), thử scale khác.
                    jpeg_len = None;
                }
                if scale == 3 {
                    break;
                }
                scale = 3;
            }
            match jpeg_len {
                Some(len) => {
                    // Mã hóa toàn bộ JPEG vào WIRE_BUF (1 lần duy nhất, không chia mảnh mã hóa).
                    // Lấy session_key trong lock ngắn.
                    let session_key = {
                        let s = SESSION.lock();
                        s.session_key
                    };
                    let enc_len: Option<usize> = {
                        // Lấy WIRE_BUF dưới dạng mutable slice (không tạo ref từ raw pointer).
                        let wire_buf: &mut [u8] = unsafe {
                            core::slice::from_raw_parts_mut(
                                core::ptr::addr_of_mut!(WIRE_BUF) as *mut u8,
                                crate::remote_jpeg::JPEG_OUT_MAX + 64,
                            )
                        };
                        remote_crypto::encrypt_payload(
                            unsafe { &JPEG_OUT[..len] },
                            &session_key,
                            {
                                let s = SESSION.lock();
                                s.tx_counter
                            },
                            &mut wire_buf[4..],
                        )
                    };
                    match enc_len {
                        Some(n) => {
                            // Ghi 4-byte length big-endian vào WIRE_BUF[0..4].
                            let wire_buf: &mut [u8] = unsafe {
                                core::slice::from_raw_parts_mut(
                                    core::ptr::addr_of_mut!(WIRE_BUF) as *mut u8,
                                    crate::remote_jpeg::JPEG_OUT_MAX + 64,
                                )
                            };
                            wire_buf[0..4].copy_from_slice(&(n as u32).to_be_bytes());
                            let tx_frame_len = 4 + n;
                            // Thiết lập trạng thái cửa sổ trượt.
                            let mut s = SESSION.lock();
                            s.tx_frame_base_seq = s.our_seq;
                            s.tx_frame_len = tx_frame_len;
                            s.tx_frame_sent = 0;
                            s.tx_frame_acked_frame = 0;
                            s.tx_frame_last_tx_tick = now_ticks;
                            s.frame_just_acked = false;
                            s.frame_count = s.frame_count.saturating_add(1);
                            s.tx_counter = s.tx_counter.wrapping_add(1);
                            s.frame_encoding = false;
                            s.frame_scale = scale;
                            s.tx_frame_active = true;
                            log_frame_start = true;
                            log_frame_scale = scale;
                            log_frame_jpeg_len = len;
                        }
                        None => {
                            if do_f1_log {
                                session_log!(
                                    "[REMOTE-SESSION] Frame #1 FAIL: crypto_err"
                                );
                            }
                            let mut s = SESSION.lock();
                            s.tx_frame_active = false;
                            s.frame_encoding = false;
                            s.last_frame_tick = now_ticks;
                        }
                    }
                }
                None => {
                    if do_f1_log {
                        session_log!(
                            "[REMOTE-SESSION] Frame #1 FAIL: jpeg_encode_none"
                        );
                    }
                    let mut s = SESSION.lock();
                    s.tx_frame_active = false;
                    s.frame_encoding = false;
                    s.last_frame_tick = now_ticks;
                }
            }
        }
    }

    // ---- Gửi khung hình JPEG (TX sliding window) ----
    // Chuẩn bị trong lock, gửi NGOÀI lock.
    let mut send_frame_seg = false;
    let mut frame_seg_offset: usize = 0;
    let mut frame_seg_len: usize = 0;
    let mut frame_seg_session_key = [0u8; 32];
    let mut frame_seg_tx_counter: u64 = 0;
    let mut frame_seg_our_mac = [0u8; 6];
    let mut frame_seg_have_dst_mac = false;
    let mut frame_seg_dst_mac = [0u8; 6];
    let mut frame_seg_our_ip = [0u8; 4];
    let mut frame_seg_server_ip = [0u8; 4];
    let mut frame_seg_ip_id: u16 = 0;
    let mut frame_seg_our_port: u16 = 0;
    let mut frame_seg_server_port: u16 = 0;
    let mut frame_seg_our_seq: u32 = 0;
    let mut frame_seg_srv_seq: u32 = 0;
    let mut frame_seg_is_last: bool = false;

    {
        let mut s = SESSION.lock();
        if s.state == SessionState::Authenticated
            && s.tx_frame_active
            && s.tx_frame_len > 0
            && s.tx_frame_acked_frame < s.tx_frame_len
        {
            // Cửa sổ trượt: chỉ gửi phân đoạn mới nếu chưa vượt cửa sổ.
            let in_flight = s.tx_frame_sent.saturating_sub(s.tx_frame_acked_frame);
            if s.tx_frame_sent < s.tx_frame_len && in_flight < FRAME_WIN {
                send_frame_seg = true;
                frame_seg_offset = s.tx_frame_sent;
                frame_seg_len = (s.tx_frame_len - s.tx_frame_sent).min(FRAME_MSS);
                frame_seg_session_key = s.session_key;
                frame_seg_tx_counter = s.tx_counter;
                frame_seg_our_mac = s.our_mac;
                frame_seg_have_dst_mac = s.have_dst_mac;
                frame_seg_dst_mac = s.dst_mac;
                frame_seg_our_ip = s.our_ip;
                frame_seg_server_ip = s.server_ip;
                frame_seg_ip_id = s.ip_id;
                frame_seg_our_port = s.our_port;
                frame_seg_server_port = s.server_port;
                frame_seg_our_seq = s.tx_frame_base_seq.wrapping_add(s.tx_frame_sent as u32);
                frame_seg_srv_seq = s.srv_seq;
                frame_seg_is_last = frame_seg_offset + frame_seg_len >= s.tx_frame_len;
            } else if now_ticks.saturating_sub(s.tx_frame_last_tx_tick) >= 40 {
                // Retransmit Go-Back-N: kéo tx_frame_sent về tx_frame_acked_frame để phát lại.
                s.tx_frame_sent = s.tx_frame_acked_frame;
                s.tx_frame_last_tx_tick = now_ticks;
            }
        }
    }

    // ---- Log sự kiện frame #1 NGOÀI lock ----
    let mut log_wire = false;
    let mut frame_scale_val: usize = 0;
    let mut tx_frame_len_val: usize = 0;
    let mut frame_our_seq_val: u32 = 0;

    if send_frame_seg {
        let seg_ptr = unsafe { WIRE_BUF.as_ptr().add(frame_seg_offset) };
        let seg_slice = unsafe { core::slice::from_raw_parts(seg_ptr, frame_seg_len) };

        // Mã hóa đã xong trước đó (WIRE_BUF chứa toàn bộ frame đã mã hóa).
        // Không cần mã hóa lại — chỉ gửi phân đoạn từ WIRE_BUF.
        let payload_len = frame_seg_len;
        // Copy payload ra PAYLOAD_BUF trước khi gọi build_tcp_frame.
        let payload = unsafe { &mut *core::ptr::addr_of_mut!(PAYLOAD_BUF) };
        payload[..payload_len].copy_from_slice(seg_slice);
        let flags = if frame_seg_is_last { FLAG_PSH_ACK } else { FLAG_ACK };
        let len = build_tcp_frame(
            tx,
            frame_seg_our_mac,
            if frame_seg_have_dst_mac { frame_seg_dst_mac } else { [0xff; 6] },
            frame_seg_our_ip,
            frame_seg_server_ip,
            frame_seg_ip_id,
            frame_seg_our_port,
            frame_seg_server_port,
            frame_seg_our_seq,
            frame_seg_srv_seq,
            flags,
            &payload[..payload_len],
        );
        let frame_ok = len > 0 && crate::network::tcp_send(&tx[..len]);
        if frame_seg_offset == 0 {
            // Log seg0 ngay sau tcp_send của phân đoạn đầu tiên.
            let ok_str = if frame_ok { "true" } else { "false" };
            let mut len_buf = [0u8; 10];
            let len_len = u32_to_str(payload_len as u32, &mut len_buf);
            let len_str = core::str::from_utf8(&len_buf[..len_len]).unwrap_or("");
            let mut seq_buf = [0u8; 10];
            let seq_len = u32_to_str(frame_seg_our_seq, &mut seq_buf);
            let seq_str = core::str::from_utf8(&seq_buf[..seq_len]).unwrap_or("");
            session_log!(
                "[REMOTE-SESSION] F1 seg0 ok={} len={} seq={}",
                ok_str,
                len_str,
                seq_str
            );
        }
        if frame_ok {
            let mut s = SESSION.lock();
            s.ip_id = s.ip_id.wrapping_add(1);
            s.tx_frame_sent = s.tx_frame_sent.saturating_add(frame_seg_len);
            s.tx_frame_last_tx_tick = now_ticks;
            s.tx_counter = frame_seg_tx_counter.wrapping_add(1);
            s.our_seq = s.tx_frame_base_seq.wrapping_add(s.tx_frame_sent as u32);

            // Lưu các giá trị cần log rồi thả lock.
            log_wire = frame_seg_offset == 0;
            frame_scale_val = s.frame_scale;
            tx_frame_len_val = s.tx_frame_len;
            frame_our_seq_val = frame_seg_our_seq;

            // Log F1 wire chỉ cho phân đoạn đầu.
            if log_wire {
                log_frame_start = true;
                log_frame_scale = frame_scale_val;
                log_frame_jpeg_len = tx_frame_len_val;
            }

            // Kiểm tra đã gửi xong toàn bộ khung hình.
            if s.tx_frame_sent >= s.tx_frame_len {
                // Chờ ACK xác nhận (được xử lý trong on_tcp_frame).
                // Không reset tx_frame_active ở đây — chờ ACK.
            }
        }
    }

    // ---- Log sự kiện frame #1 NGOÀI lock ----
    if log_frame_start {
        session_log!(
            "[REMOTE-SESSION] F1 wire={} seq={}",
            tx_frame_len_val,
            frame_our_seq_val
        );
        session_log!(
            "[REMOTE-SESSION] TX frame #1 scale={} jpeg={} wire={} seq={}",
            if frame_scale_val == 1 { "1" } else { "2" },
            tx_frame_len_val,
            tx_frame_len_val,
            frame_our_seq_val
        );
    }
    if log_frame_acked {
        session_log!("[REMOTE-SESSION] Frame #1 ACKed!");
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

/// Helper: lấy số nguyên không dấu từ trường JSON (ví dụ: `"suggested_size": 4096`).
/// Trả về None nếu trường không có hoặc không bắt đầu bằng chữ số.
fn extract_json_u32(json: &str, key: &str) -> Option<u32> {
    // Ưu tiên đọc trực tiếp số nguyên không dấu ngoặc kép.
    let key_bytes = key.as_bytes();
    if key_bytes.len() + 2 <= 64 {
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
            // Nếu giá trị không bắt đầu bằng '"', đọc trực tiếp chuỗi chữ số.
            if !rest.starts_with('"') {
                let mut v: u32 = 0;
                let mut any = false;
                for c in rest.chars() {
                    match c {
                        '0'..='9' => {
                            v = v.wrapping_mul(10).wrapping_add(c as u32 - '0' as u32);
                            any = true;
                        }
                        _ => break,
                    }
                }
                if any {
                    return Some(v);
                }
                return None;
            }
            // Có dấu ngoặc kép: bỏ vào extract_json_str.
            break;
        }
    }
    // Fallback: đọc giá trị dạng chuỗi có dấu ngoặc kép.
    let s = extract_json_str(json, key)?;
    let mut v: u32 = 0;
    let mut any = false;
    for c in s.chars() {
        match c {
            '0'..='9' => {
                v = v.wrapping_mul(10).wrapping_add(c as u32 - '0' as u32);
                any = true;
            }
            _ => break,
        }
    }
    if any { Some(v) } else { None }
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
