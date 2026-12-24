//! Module kênh TCP Relay (Giai đoạn 4A): mở kết nối TCP thứ hai tới Relay
//! server, gửi header `RELAY_HOST:<session_id>\n`, xác thực mật khẩu tạm
//! thời qua kênh mã hóa ChaCha20-Poly1305, rồi giữ kết nối sống bằng ping/pong.
//!
//! `#![no_std]`, không alloc/heap, stack ≤ 16 KiB. Tất cả buffer lớn nằm trong
//! `static Mutex<Session>`. Không giữ spin::Mutex khi gọi `network::*`.

use crate::log;
use crate::netwire::FRAME_SIZE;
use crate::ps2::{InputEvent, KeyEvent};
use crate::remote::{crypto, desktop, jpeg};
use crate::smb::build_tcp_frame;
use crate::timer;
use spin::Mutex;

/// Cổng nguồn TCP cho kênh phiên (tách biệt với cổng signaling 49152).
const SESSION_PORT_BASE: u16 = 52000;
const SESSION_PORT_MAX: u16 = 52999;

/// Kích thước buffer RX/TX của phiên (static trong Mutex/BSS, không nằm trên stack).
const SESSION_MSG_MAX: usize = 2048;
const SESSION_RX_BUF: usize = 16384;

/// Sức chứa hàng đợi sự kiện phím/chuột điều khiển từ xa.
const REMOTE_INPUT_CAP: usize = 64;

/// Chu kỳ truyền khung hình chuẩn khi màn hình thay đổi (10 ticks @100 Hz = 100 ms ≈ 10 FPS).
const FRAME_INTERVAL_TICKS: u64 = 10;
/// Chu kỳ truyền khung hình nhanh ngay sau thao tác chuột/phím (4 ticks @100 Hz = 40 ms).
const FRAME_INPUT_MIN_TICKS: u64 = 4;
/// Chu kỳ làm tươi định kỳ khi màn hình đứng yên hoàn toàn (150 ticks @100 Hz = 1.5 giây).
const FRAME_IDLE_REFRESH_TICKS: u64 = 150;
/// Kích thước MSS cho truyền khung hình JPEG (TCP sliding window).
const FRAME_MSS: usize = 1200;
/// Cửa sổ gửi tối đa (tối đa 12 phân đoạn đang bay, mỗi nhịp poll() gửi tối đa 4).
const FRAME_WIN: usize = 14400;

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
    /// Chế độ nén JPEG: false = "quality" (bảng Q85 sắc nét), true = "speed" (bảng Q60–65 nén nhẹ).
    quality_mode_speed: bool,
    /// Chiều rộng Viewer mong muốn (từ gói resize_viewer), hoặc 0 nếu chưa có.
    viewer_w: usize,
    /// Chiều cao Viewer mong muốn (từ gói resize_viewer), hoặc 0 nếu chưa có.
    viewer_h: usize,
    /// Có kích thước Viewer hợp lệ hay không.
    has_viewer_size: bool,
    /// Chiều rộng framebuffer đã gửi gần nhất trong status=ok.
    last_fb_w: usize,
    /// Chiều cao framebuffer đã gửi gần nhất trong status=ok.
    last_fb_h: usize,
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
    /// Đã log ACK của Frame #1 (chống spam SystemLog ở các frame tiếp theo).
    f1_ack_logged: bool,
    /// Số khung hình đã gửi thành công.
    frame_count: u32,
    /// Hash nhanh của khung hình đã gửi gần nhất (phát hiện màn hình đứng yên).
    last_fb_hash: u64,
    /// Tick gửi thực tế khung hình gần nhất (dùng cho làm tươi định kỳ khi idle).
    last_sent_frame_tick: u64,
    /// Bắt buộc chụp và gửi khung hình kế tiếp ngay sau khi GUI render thao tác input.
    force_next_frame: bool,
    /// Số byte còn phải xả bỏ nếu nhận gói tin phụ vượt SESSION_MSG_MAX (chống kẹt stream).
    rx_skip_remaining: usize,
    /// Tọa độ con trỏ chuột điều khiển từ xa gần nhất.
    remote_mouse_x: usize,
    remote_mouse_y: usize,
    /// Trạng thái nút chuột trái từ xa đang giữ (tự nhả khi mất kết nối).
    remote_left_down: bool,
    /// Trạng thái các phím modifier từ xa đang giữ (tự nhả khi mất kết nối).
    remote_shift: bool,
    remote_lshift: bool,
    remote_ctrl: bool,
    remote_alt: bool,
    remote_caps_lock: bool,
    remote_sysmenu_fired: bool,
    /// Hàng đợi vòng chứa sự kiện phím/chuột từ Viewer đẩy sang main.rs.
    input_queue: [InputEvent; REMOTE_INPUT_CAP],
    input_head: usize,
    input_tail: usize,
    input_len: usize,
    initialized: bool,
}

impl Session {
    /// Đẩy một sự kiện điều khiển vào hàng đợi vòng.
    /// Gộp (coalesce) các sự kiện `MouseMove` liên tiếp ở cuối hàng đợi để kéo chuột mượt,
    /// không làm đầy hàng đợi hay rơi sự kiện click/phím.
    fn push_input(&mut self, ev: InputEvent) {
        if let InputEvent::MouseMove(nx, ny) = ev {
            if self.input_len > 0 {
                let last_idx = if self.input_tail == 0 {
                    REMOTE_INPUT_CAP - 1
                } else {
                    self.input_tail - 1
                };
                if matches!(self.input_queue[last_idx], InputEvent::MouseMove(_, _)) {
                    self.input_queue[last_idx] = InputEvent::MouseMove(nx, ny);
                    return;
                }
            }
        }
        if self.input_len >= REMOTE_INPUT_CAP {
            // Hàng đợi đầy: nếu đầu hàng là MouseMove thì bỏ qua nó để nhường chỗ cho sự kiện mới.
            if matches!(self.input_queue[self.input_head], InputEvent::MouseMove(_, _)) {
                self.input_head = (self.input_head + 1) % REMOTE_INPUT_CAP;
                self.input_len -= 1;
            } else {
                return;
            }
        }
        self.input_queue[self.input_tail] = ev;
        self.input_tail = (self.input_tail + 1) % REMOTE_INPUT_CAP;
        self.input_len += 1;
    }

    fn pop_input(&mut self) -> Option<InputEvent> {
        if self.input_len == 0 {
            return None;
        }
        let ev = self.input_queue[self.input_head];
        self.input_head = (self.input_head + 1) % REMOTE_INPUT_CAP;
        self.input_len -= 1;
        Some(ev)
    }

    /// Tự động nhả toàn bộ phím modifier và nút chuột đang giữ khi phiên bị ngắt
    /// (RST / FIN / timeout), tránh kẹt phím hoặc kẹt kéo cửa sổ trên Easy OS.
    fn release_remote_inputs(&mut self) {
        self.remote_shift = false;
        self.remote_lshift = false;
        self.remote_ctrl = false;
        self.remote_alt = false;
        self.remote_sysmenu_fired = false;
        self.rx_skip_remaining = 0;
        if self.remote_left_down {
            self.remote_left_down = false;
            let mx = self.remote_mouse_x;
            let my = self.remote_mouse_y;
            self.push_input(InputEvent::MouseLeftUp(mx, my));
        }
    }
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
    quality_mode_speed: false,
    viewer_w: 0,
    viewer_h: 0,
    has_viewer_size: false,
    last_fb_w: 0,
    last_fb_h: 0,
    f1_logged: false,
    last_frame_tick: 0,
    tx_frame_base_seq: 0,
    tx_frame_len: 0,
    tx_frame_sent: 0,
    tx_frame_acked_frame: 0,
    tx_frame_last_tx_tick: 0,
    frame_just_acked: false,
    f1_ack_logged: false,
    frame_count: 0,
    last_fb_hash: 0,
    last_sent_frame_tick: 0,
    force_next_frame: false,
    rx_skip_remaining: 0,
    remote_mouse_x: 512,
    remote_mouse_y: 384,
    remote_left_down: false,
    remote_shift: false,
    remote_lshift: false,
    remote_ctrl: false,
    remote_alt: false,
    remote_caps_lock: false,
    remote_sysmenu_fired: false,
    input_queue: [InputEvent::MouseMove(0, 0); REMOTE_INPUT_CAP],
    input_head: 0,
    input_tail: 0,
    input_len: 0,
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
static mut FB_IS_BGR: bool = true;

/// Cấp đặt thông tin framebuffer (gọi từ main.rs sau khi khởi tạo GUI hoặc đổi độ phân giải).
/// `stride` là số pixel mỗi hàng; chuyển sang byte bên trong.
pub fn set_framebuffer_info(
    ptr: *const u8,
    w: usize,
    h: usize,
    stride_pixels: usize,
    bpp: usize,
    is_bgr: bool,
) {
    unsafe {
        FB_PTR = ptr;
        FB_W = w;
        FB_H = h;
        FB_STRIDE_BYTES = stride_pixels * bpp;
        FB_BPP = bpp;
        FB_IS_BGR = is_bgr;
    }
}

/// Buffer JPEG đầu ra (static, không cấp phát stack).
static mut JPEG_OUT: [u8; crate::remote::jpeg::JPEG_OUT_MAX] = [0; crate::remote::jpeg::JPEG_OUT_MAX];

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
static mut WIRE_BUF: [u8; crate::remote::jpeg::JPEG_OUT_MAX + 64] = [0; crate::remote::jpeg::JPEG_OUT_MAX + 64];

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

/// Khởi tạo module kênh phiên. Gọi một lần sau khi `desktop::init()`.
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
    s.quality_mode_speed = false;
    s.viewer_w = 0;
    s.viewer_h = 0;
    s.has_viewer_size = false;
    s.last_fb_w = 0;
    s.last_fb_h = 0;
    s.f1_logged = false;
    s.last_frame_tick = 0;
    s.tx_frame_base_seq = 0;
    s.tx_frame_len = 0;
    s.tx_frame_sent = 0;
    s.tx_frame_acked_frame = 0;
    s.tx_frame_last_tx_tick = 0;
    s.frame_just_acked = false;
    s.f1_ack_logged = false;
    s.frame_count = 0;
    s.last_fb_hash = 0;
    s.last_sent_frame_tick = 0;
    s.force_next_frame = false;
    s.rx_skip_remaining = 0;
    s.remote_left_down = false;
    s.remote_shift = false;
    s.remote_lshift = false;
    s.remote_ctrl = false;
    s.remote_alt = false;
    s.remote_caps_lock = false;
    s.remote_sysmenu_fired = false;
    s.input_head = 0;
    s.input_tail = 0;
    s.input_len = 0;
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

/// Lấy một sự kiện phím/chuột điều khiển từ xa từ hàng đợi phiên (gọi từ `main.rs`).
pub fn poll_input() -> Option<InputEvent> {
    SESSION.lock().pop_input()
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
    s.rx_len = 0;
    s.f1_logged = false;
    s.f1_ack_logged = false;
    s.frame_count = 0;
    s.last_fb_hash = 0;
    s.last_fb_w = 0;
    s.last_fb_h = 0;
    s.last_sent_frame_tick = 0;
    s.force_next_frame = false;
    s.release_remote_inputs();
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
                        if !s.f1_ack_logged {
                            s.f1_ack_logged = true;
                            log_frame_acked_hook = true;
                        }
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
            // Chỉ log gói RX ở bước WaitAuth để tránh spam UART/SystemLog khi di chuột 60+ Hz.
            if s.state == SessionState::WaitAuth {
                log_payload = Some((len, s.rx_len, s.state));
            }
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
    let mut auth_ok_fb_w: usize = 0;
    let mut auth_ok_fb_h: usize = 0;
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
    let mut capture_fb_is_bgr: bool = true;
    let mut capture_force: bool = false;
    let mut capture_speed_mode: bool = false;
    let mut capture_has_viewer_size: bool = false;
    let mut capture_viewer_w: usize = 0;
    let mut capture_viewer_h: usize = 0;
    let mut send_resolution_change: bool = false;
    let mut resolution_fb_w: usize = 0;
    let mut resolution_fb_h: usize = 0;
    let mut received_input_this_poll: bool = false;
    let mut mark_desktop_active: bool = false;
    let mut mark_desktop_waiting: bool = false;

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
            let was_auth = s.state == SessionState::Authenticated;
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
            s.f1_ack_logged = false;
            s.tx_frame_len = 0;
            s.tx_frame_sent = 0;
            s.tx_frame_acked_frame = 0;
            s.frame_jpeg_total = 0;
            s.frame_jpeg_sent = 0;
            s.tx_frame_acked = 0;
            s.frame_scale = 0;
            s.quality_mode_speed = false;
            s.viewer_w = 0;
            s.viewer_h = 0;
            s.has_viewer_size = false;
            s.last_fb_w = 0;
            s.last_fb_h = 0;
            s.frame_count = 0;
            s.last_fb_hash = 0;
            s.force_next_frame = false;
            s.release_remote_inputs();
            s.reset_received = false;
            s.fin_received = false;
            if was_auth {
                mark_desktop_waiting = true;
            }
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
                    s.tx_frame_active = false;
                    s.frame_encoding = false;
                    s.release_remote_inputs();
                    mark_desktop_waiting = true;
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
            loop {
                // Nếu đang xả bỏ phần còn lại của một gói quá lớn (> SESSION_MSG_MAX),
                // rút cạn trước để luồng TCP không bao giờ bị nghẽn.
                if s.rx_skip_remaining > 0 {
                    if s.rx_len == 0 {
                        break;
                    }
                    let drop_n = s.rx_skip_remaining.min(s.rx_len);
                    s.rx_skip_remaining -= drop_n;
                    s.rx_len -= drop_n;
                    if s.rx_len > 0 {
                        let rem = s.rx_len;
                        s.rx_buf.copy_within(drop_n..drop_n + rem, 0);
                    }
                    if s.rx_skip_remaining > 0 {
                        break;
                    }
                    continue;
                }

                if s.rx_len < 4 {
                    break;
                }
                let msg_len =
                    u32::from_be_bytes([s.rx_buf[0], s.rx_buf[1], s.rx_buf[2], s.rx_buf[3]])
                        as usize;
                if msg_len < 16 {
                    // Khung hỏng (nhỏ hơn nonce+tag): bỏ 4 byte đầu để dò lại.
                    s.rx_len -= 4;
                    if s.rx_len > 0 {
                        let rem = s.rx_len;
                        s.rx_buf.copy_within(4..4 + rem, 0);
                    }
                    continue;
                }
                if msg_len > SESSION_MSG_MAX {
                    // Gói phụ vượt ngưỡng (ví dụ đồng bộ clipboard lớn): xả bỏ toàn bộ 4 + msg_len byte.
                    let total_skip = 4usize.saturating_add(msg_len);
                    let drop_now = total_skip.min(s.rx_len);
                    s.rx_skip_remaining = total_skip - drop_now;
                    s.rx_len -= drop_now;
                    if s.rx_len > 0 {
                        let rem = s.rx_len;
                        s.rx_buf.copy_within(drop_now..drop_now + rem, 0);
                    }
                    s.last_activity_tick = now_ticks;
                    continue;
                }
                if s.rx_len < 4 + msg_len {
                    break;
                }

                // Lấy temp_password từ remote_desktop (snapshot, không giữ lock)
                // để thử khóa tạm trước khi fallback sang APP_KEY.
                let (temp_pass, temp_pass_len) = {
                    let sess = desktop::session();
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
                    crypto::decrypt_payload(
                        &s.rx_buf[4..4 + msg_len],
                        &s.session_key,
                        &mut *plain,
                    )
                } else if temp_pass_len > 0 {
                    // Chưa auth: ưu tiên derive_key(temp_password), fallback APP_KEY.
                    match crypto::decrypt_payload(
                        &s.rx_buf[4..4 + msg_len],
                        &crypto::derive_key(temp_pass_str),
                        &mut *plain,
                    ) {
                        Some(k) => Some(k),
                        None => crypto::decrypt_payload(
                            &s.rx_buf[4..4 + msg_len],
                            &crypto::derive_key(APP_KEY),
                            &mut *plain,
                        ),
                    }
                } else {
                    crypto::decrypt_payload(
                        &s.rx_buf[4..4 + msg_len],
                        &crypto::derive_key(APP_KEY),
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
                            s.session_key = crypto::derive_key(temp_pass_str);
                            s.has_session_key = true;
                            s.tx_counter = 1;
                            s.state = SessionState::Authenticated;
                            s.need_send_auth_ok = true;
                            s.auth_ok_retries = 0;
                            let sw = unsafe { FB_W }.max(1);
                            let sh = unsafe { FB_H }.max(1);
                            s.remote_mouse_x = sw / 2;
                            s.remote_mouse_y = sh / 2;
                            mark_desktop_active = true;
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
                    } else if let Some(ev_type) = msg_type {
                        if ev_type == "ping" {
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
                        } else {
                            // Nhận gói điều khiển từ Viewer -> chắc chắn phiên đã qua speed test.
                            if !s.speed_test_done {
                                s.bw_remaining = 0;
                                s.bw_in_flight = 0;
                                s.speed_test_done = true;
                            }
                            let screen_w = unsafe { FB_W }.max(1);
                            let screen_h = unsafe { FB_H }.max(1);
                            if handle_remote_control_json(&mut s, ev_type, json, screen_w, screen_h) {
                                s.force_next_frame = true;
                                received_input_this_poll = true;
                            }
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

        // Kích hoạt truyền khung hình liên tục (~10 FPS khi màn hình đổi, phản hồi tức thì khi có input).
        // Nếu nhịp này vừa nhận input từ Viewer (`received_input_this_poll`), nhường 1 vòng để
        // `main.rs` xử lý input và vẽ ngay lên `BACK_BUFFER` rồi mới chụp ở nhịp kế tiếp.
        // Kiểm tra thay đổi độ phân giải framebuffer: nếu FB_W/FB_H khác lần cuối gửi trong
        // status=ok, xóa kích thước Viewer cũ và gửi gói resolution_change trước khung mới.
        let fb_w_check = unsafe { FB_W };
        let fb_h_check = unsafe { FB_H };
        if s.state == SessionState::Authenticated
            && s.speed_test_done
            && s.bw_remaining == 0
            && s.bw_in_flight == 0
            && !s.tx_frame_active
            && !s.frame_encoding
            && fb_w_check > 0
            && fb_h_check > 0
            && (fb_w_check != s.last_fb_w || fb_h_check != s.last_fb_h)
        {
            s.has_viewer_size = false;
            s.viewer_w = 0;
            s.viewer_h = 0;
            send_resolution_change = true;
            resolution_fb_w = fb_w_check;
            resolution_fb_h = fb_h_check;
        }
        let min_gap = if s.force_next_frame {
            FRAME_INPUT_MIN_TICKS
        } else {
            FRAME_INTERVAL_TICKS
        };
        if s.state == SessionState::Authenticated
            && s.speed_test_done
            && s.bw_remaining == 0
            && s.bw_in_flight == 0
            && !s.tx_frame_active
            && !s.frame_encoding
            && !received_input_this_poll
            && !send_resolution_change
            && (s.frame_count == 0 || now_ticks.saturating_sub(s.last_frame_tick) >= min_gap)
        {
            s.tx_frame_active = true;
            s.frame_encoding = true;
            s.frame_jpeg_total = 0;
            s.frame_jpeg_sent = 0;
            s.tx_frame_acked = 0;
            // Chụp trạng thái phiên cần cho việc encode NGOÀI lock.
            capture_force = s.force_next_frame || s.frame_count == 0;
            capture_speed_mode = s.quality_mode_speed;
            capture_has_viewer_size = s.has_viewer_size;
            capture_viewer_w = s.viewer_w;
            capture_viewer_h = s.viewer_h;
            s.force_next_frame = false;

            // Sao chép thông tin framebuffer ra local để encode NGOÀI lock.
            let fb_ptr = unsafe { FB_PTR };
            let fb_w = unsafe { FB_W };
            let fb_h = unsafe { FB_H };
            let fb_stride_bytes = unsafe { FB_STRIDE_BYTES };
            let fb_bpp = unsafe { FB_BPP };
            let fb_is_bgr = unsafe { FB_IS_BGR };

            // Log chẩn đoán ngay trước khi nén (được in NGOÀI lock sau khi thả lock).
            capture_fb_w = fb_w;
            capture_fb_h = fb_h;
            capture_fb_stride = fb_stride_bytes;
            capture_fb_ptr = fb_ptr;
            capture_fb_bpp = fb_bpp;
            capture_fb_is_bgr = fb_is_bgr;
            do_capture = true;
        }

        s.last_tick = now_ticks;
    } // ← thả SESSION.lock()

    if mark_desktop_active {
        desktop::set_active();
    }
    if mark_desktop_waiting {
        desktop::set_waiting();
    }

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
            let session = desktop::snapshot();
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
            auth_ok_fb_w = w as usize;
            let mut w_buf = [0u8; 10];
            let w_len = u32_to_str(w, &mut w_buf);
            json_buf[jpos..jpos + w_len].copy_from_slice(&w_buf[..w_len]);
            jpos += w_len;
            let mid = b",\"height\":";
            json_buf[jpos..jpos + mid.len()].copy_from_slice(mid);
            jpos += mid.len();
            let h = unsafe { FB_H }.max(1) as u32;
            auth_ok_fb_h = h as usize;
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
            let enc_len = match crypto::encrypt_payload(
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
                let dec_result = crypto::decrypt_payload(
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
                s.last_fb_w = auth_ok_fb_w;
                s.last_fb_h = auth_ok_fb_h;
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
                &crypto::derive_key(APP_KEY)
            };
            let enc_len = match crypto::encrypt_payload(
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
            let enc_len = match crypto::encrypt_payload(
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
            let enc_len = match crypto::encrypt_payload(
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
            let enc_len = match crypto::encrypt_payload(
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

    // ---- Gửi gói resolution_change khi độ phân giải framebuffer thay đổi ----
    if send_resolution_change {
        let (len, payload_len) = {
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
            // Xây dựng JSON resolution_change vào buffer tĩnh JSON_BUF.
            let json_buf = unsafe { &mut *core::ptr::addr_of_mut!(JSON_BUF) };
            let prefix = b"{\"type\":\"resolution_change\",\"w\":";
            json_buf[..prefix.len()].copy_from_slice(prefix);
            let mut pos = prefix.len();
            let mut w_buf = [0u8; 10];
            let w_len = u32_to_str(resolution_fb_w as u32, &mut w_buf);
            json_buf[pos..pos + w_len].copy_from_slice(&w_buf[..w_len]);
            pos += w_len;
            let mid1 = b"\",\"h\":";
            json_buf[pos..pos + mid1.len()].copy_from_slice(mid1);
            pos += mid1.len();
            let mut h_buf = [0u8; 10];
            let h_len = u32_to_str(resolution_fb_h as u32, &mut h_buf);
            json_buf[pos..pos + h_len].copy_from_slice(&h_buf[..h_len]);
            pos += h_len;
            let mid2 = b"\",\"monitor_count\":1,\"monitors\":[{\"left\":0,\"top\":0,\"width\":";
            json_buf[pos..pos + mid2.len()].copy_from_slice(mid2);
            pos += mid2.len();
            let mut w_buf2 = [0u8; 10];
            let w_len2 = u32_to_str(resolution_fb_w as u32, &mut w_buf2);
            json_buf[pos..pos + w_len2].copy_from_slice(&w_buf2[..w_len2]);
            pos += w_len2;
            let mid3 = b"\",\"height\":";
            json_buf[pos..pos + mid3.len()].copy_from_slice(mid3);
            pos += mid3.len();
            let mut h_buf2 = [0u8; 10];
            let h_len2 = u32_to_str(resolution_fb_h as u32, &mut h_buf2);
            json_buf[pos..pos + h_len2].copy_from_slice(&h_buf2[..h_len2]);
            pos += h_len2;
            let suffix = b"\"}]}";
            json_buf[pos..pos + suffix.len()].copy_from_slice(suffix);
            pos += suffix.len();
            let json_str = core::str::from_utf8(&json_buf[..pos]).unwrap_or("");
            // Mã hóa vào local tx buffer.
            let enc_len = match crypto::encrypt_payload(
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
        // Gửi khung NGOÀI lock SESSION.
        let ok = len > 0 && crate::network::tcp_send(&tx[..len]);
        // Cập nhật trạng thái và log NGOÀI lock (khóa lại SESSION ngắn).
        {
            let mut s = SESSION.lock();
            if ok {
                s.ip_id = s.ip_id.wrapping_add(1);
                s.our_seq = s.our_seq.wrapping_add(payload_len as u32);
                s.tx_counter = s.tx_counter.wrapping_add(1);
                s.last_fb_w = resolution_fb_w;
                s.last_fb_h = resolution_fb_h;
                s.last_fb_hash = 0;
                s.force_next_frame = true;
            }
        }
        if ok {
            session_log!(
                "[REMOTE-SESSION] TX resolution_change {}x{}",
                resolution_fb_w,
                resolution_fb_h
            );
        }
    }

    // ---- Encode JPEG (ngoài lock, chỉ chạy một lần khi do_capture) ----
    if do_capture {
        let fb_ptr = capture_fb_ptr;
        let fb_w = capture_fb_w;
        let fb_h = capture_fb_h;
        let fb_stride_bytes = capture_fb_stride;
        let fb_bpp = capture_fb_bpp;
        let fb_is_bgr = capture_fb_is_bgr;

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
            // So sánh nhanh FNV-1a mẫu trên BACK_BUFFER: nếu màn hình đứng yên hoàn toàn
            // và chưa tới chu kỳ làm tươi định kỳ thì bỏ qua nén để tiết kiệm CPU + băng thông.
            let fb_hash = fast_fb_hash(fb_ptr, fb_w, fb_h, fb_stride_bytes, fb_bpp);
            let skip_unchanged = {
                let mut s = SESSION.lock();
                if !capture_force
                    && s.frame_count > 0
                    && fb_hash == s.last_fb_hash
                    && now_ticks.saturating_sub(s.last_sent_frame_tick) < FRAME_IDLE_REFRESH_TICKS
                {
                    // Yên lặng và chưa tới giờ làm tươi định kỳ: bỏ qua khung này.
                    s.tx_frame_active = false;
                    s.frame_encoding = false;
                    s.last_frame_tick = now_ticks;
                    true
                } else {
                    s.last_fb_hash = fb_hash;
                    false
                }
            };

            if !skip_unchanged {
            // --- Tính kích thước đích (out_w, out_h) trước khi encode ---
            // Mặc định 1:1 (fb_w, fb_h). Nếu Viewer yêu cầu kích thước nhỏ hơn,
            // tính kích thước vừa khít giữ tỉ lệ khung hình gốc (không FPU).
            let mut out_w = fb_w;
            let mut out_h = fb_h;
            if capture_has_viewer_size
                && (capture_viewer_w < fb_w || capture_viewer_h < fb_h)
            {
                // So sánh tỉ lệ khung hình gốc và Viewer (dùng số nguyên, tránh FPU):
                // fb_w/fb_h vs viewer_w/viewer_h <=> fb_w * viewer_h vs fb_h * viewer_w
                let lhs = (fb_w as u64) * (capture_viewer_h as u64);
                let rhs = (fb_h as u64) * (capture_viewer_w as u64);
                let dev = if lhs > rhs { lhs - rhs } else { rhs - lhs };
                let threshold = lhs / 40; // 2.5% = 1/40
                if dev < threshold {
                    // Tỉ lệ gần như nhau: dùng thẳng kích thước Viewer, kẹp <= fb.
                    out_w = capture_viewer_w.min(fb_w);
                    out_h = capture_viewer_h.min(fb_h);
                } else if lhs > rhs {
                    // Framebuffer rộng hơn Viewer tương đối: căn theo chiều rộng.
                    out_w = capture_viewer_w.min(fb_w);
                    out_h = ((out_w as u64) * (fb_h as u64) / (fb_w as u64)) as usize;
                    if out_h > capture_viewer_h {
                        out_h = capture_viewer_h;
                        out_w = ((out_h as u64) * (fb_w as u64) / (fb_h as u64)) as usize;
                    }
                } else {
                    // Framebuffer cao hơn (hoặc bằng) Viewer tương đối: căn theo chiều cao.
                    out_h = capture_viewer_h.min(fb_h);
                    out_w = ((out_h as u64) * (fb_w as u64) / (fb_h as u64)) as usize;
                    if out_w > capture_viewer_w {
                        out_w = capture_viewer_w;
                        out_h = ((out_w as u64) * (fb_h as u64) / (fb_w as u64)) as usize;
                    }
                }
                out_w = out_w.min(fb_w).max(1);
                out_h = out_h.min(fb_h).max(1);
            }

            let mut jpeg_len: Option<usize> = None;
            loop {
                if do_f1_log {
                    session_log!(
                        "[REMOTE-SESSION] F1 enc_before out_w={} out_h={} speed={}",
                        out_w,
                        out_h,
                        if capture_speed_mode { 1 } else { 0 }
                    );
                }
                jpeg_len = jpeg::encode_rgbx_to_jpeg(
                    fb_ptr,
                    fb_w,
                    fb_h,
                    fb_stride_bytes,
                    fb_is_bgr,
                    out_w,
                    out_h,
                    unsafe { &mut *core::ptr::addr_of_mut!(JPEG_OUT) },
                    fb_bpp,
                    capture_speed_mode,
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
                        "[REMOTE-SESSION] F1 enc_ok={} out_w={} out_h={} jlen={} soi={:02x}{:02x} eoi={:02x}{:02x}",
                        if jpeg_len.is_some() { "true" } else { "false" },
                        out_w,
                        out_h,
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
                    // JPEG không hợp lệ (tràn buffer), giảm thêm nửa kích thước làm fallback.
                    jpeg_len = None;
                }
                if out_w <= 1 || out_h <= 1 {
                    break;
                }
                out_w = out_w / 2;
                out_h = out_h / 2;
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
                                crate::remote::jpeg::JPEG_OUT_MAX + 64,
                            )
                        };
                        crypto::encrypt_payload(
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
                                    crate::remote::jpeg::JPEG_OUT_MAX + 64,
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
                            s.last_sent_frame_tick = now_ticks;
                            s.tx_counter = s.tx_counter.wrapping_add(1);
                            s.frame_encoding = false;
                            s.frame_jpeg_total = len;
                            s.frame_scale = if out_w == fb_w && out_h == fb_h { 1 } else { 2 };
                            s.tx_frame_active = true;
                            log_frame_scale = s.frame_scale;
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
    }

    // ---- Gửi khung hình JPEG (TX sliding window, tối đa 2 phân đoạn mỗi nhịp poll) ----
    // Chuẩn bị trong lock, gửi NGOÀI lock.
    let mut frame_scale_val: usize = log_frame_scale;
    let mut frame_jpeg_val: usize = log_frame_jpeg_len;
    let mut tx_frame_len_val: usize = 0;
    let mut frame_our_seq_val: u32 = 0;

    for _ in 0..4 {
        let mut send_frame_seg = false;
        let mut frame_seg_offset: usize = 0;
        let mut frame_seg_len: usize = 0;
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

        if !send_frame_seg {
            break;
        }

        let seg_ptr = unsafe { (core::ptr::addr_of!(WIRE_BUF) as *const u8).add(frame_seg_offset) };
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
        let is_first_frame = {
            let s = SESSION.lock();
            s.frame_count <= 1
        };
        if frame_seg_offset == 0 && is_first_frame {
            // Chỉ log seg0 cho Frame #1 để không spam SystemLog khi truyền 10 FPS.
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
            s.our_seq = s.tx_frame_base_seq.wrapping_add(s.tx_frame_sent as u32);

            // Lưu các giá trị cần log cho phân đoạn đầu của Frame #1 rồi thả lock.
            if frame_seg_offset == 0 && s.frame_count <= 1 {
                log_frame_start = true;
                frame_scale_val = s.frame_scale;
                frame_jpeg_val = s.frame_jpeg_total;
                tx_frame_len_val = s.tx_frame_len;
                frame_our_seq_val = frame_seg_our_seq;
            }
        } else {
            break;
        }
    }

    // ---- Log sự kiện frame #1 NGOÀI lock ----
    if log_frame_start {
        session_log!(
            "[REMOTE-SESSION] F1 wire={} seq={}",
            tx_frame_len_val,
            frame_our_seq_val
        );
        let scale_str = match frame_scale_val {
            1 => "1",
            2 => "2",
            _ => "3",
        };
        session_log!(
            "[REMOTE-SESSION] TX frame #1 scale={} jpeg={} wire={} seq={}",
            scale_str,
            frame_jpeg_val,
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

/// Hash FNV-1a lấy mẫu nhanh trên framebuffer (mỗi 2 hàng, bước nhảy 8 pixel) để phát hiện thay đổi.
fn fast_fb_hash(
    fb_ptr: *const u8,
    fb_w: usize,
    fb_h: usize,
    fb_stride_bytes: usize,
    fb_bpp: usize,
) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let bpp = fb_bpp.max(3);
    let step_bytes = 8 * bpp;
    let row_limit = fb_w.saturating_mul(bpp).min(fb_stride_bytes);
    let total = fb_stride_bytes.saturating_mul(fb_h);
    let mut y = 0usize;
    while y < fb_h {
        let row_base = y * fb_stride_bytes;
        let mut x_off = 0usize;
        while x_off + 3 <= row_limit {
            let off = row_base + x_off;
            if off + 3 <= total {
                let px = unsafe {
                    (*fb_ptr.add(off) as u64)
                        | ((*fb_ptr.add(off + 1) as u64) << 8)
                        | ((*fb_ptr.add(off + 2) as u64) << 16)
                };
                hash ^= px;
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            x_off += step_bytes;
        }
        y += 2;
    }
    hash
}

/// Tìm vị trí bắt đầu của giá trị trường JSON sau dấu `:` (đã bỏ khoảng trắng đầu).
fn extract_json_raw_val<'a>(json: &'a str, key: &str) -> Option<&'a str> {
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
        let rest = json[start..].trim_start();
        if !rest.starts_with(':') {
            pos = start;
            continue;
        }
        return Some(rest[1..].trim_start());
    }
    None
}

/// Giải mã chuỗi JSON có hỗ trợ ký tự escape (`\"`, `\\`, `\n`, `\t`, `\r`, `\uXXXX`)
/// vào buffer tĩnh trên stack (tối đa 32 byte cho tên phím).
fn extract_json_unescaped<'a>(json: &str, key: &str, out: &'a mut [u8; 32]) -> Option<&'a str> {
    let rest = extract_json_raw_val(json, key)?;
    if !rest.starts_with('"') {
        return None;
    }
    let bytes = &rest.as_bytes()[1..];
    let mut i = 0usize;
    let mut w = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'"' {
            return core::str::from_utf8(&out[..w]).ok();
        }
        if b == b'\\' {
            i += 1;
            if i >= bytes.len() {
                return None;
            }
            let esc = bytes[i];
            match esc {
                b'"' | b'\\' | b'/' => {
                    if w < out.len() {
                        out[w] = esc;
                        w += 1;
                    }
                }
                b'n' => {
                    if w < out.len() {
                        out[w] = b'\n';
                        w += 1;
                    }
                }
                b'r' => {
                    if w < out.len() {
                        out[w] = b'\r';
                        w += 1;
                    }
                }
                b't' => {
                    if w < out.len() {
                        out[w] = b'\t';
                        w += 1;
                    }
                }
                b'u' if i + 4 < bytes.len() => {
                    let hex = core::str::from_utf8(&bytes[i + 1..i + 5]).ok()?;
                    let cp = u32::from_str_radix(hex, 16).ok()?;
                    if let Some(ch) = char::from_u32(cp) {
                        let mut cbuf = [0u8; 4];
                        let enc = ch.encode_utf8(&mut cbuf).as_bytes();
                        if w + enc.len() <= out.len() {
                            out[w..w + enc.len()].copy_from_slice(enc);
                            w += enc.len();
                        }
                    }
                    i += 4;
                }
                _ => {
                    if w < out.len() {
                        out[w] = esc;
                        w += 1;
                    }
                }
            }
            i += 1;
        } else {
            if w < out.len() {
                out[w] = b;
                w += 1;
            }
            i += 1;
        }
    }
    None
}

/// Đọc giá trị boolean từ JSON (`true` / `false` / `1` / `0`).
fn extract_json_bool(json: &str, key: &str) -> Option<bool> {
    let val = extract_json_raw_val(json, key)?;
    if val.starts_with("true") || val.starts_with("\"true\"") || val.starts_with('1') {
        Some(true)
    } else if val.starts_with("false") || val.starts_with("\"false\"") || val.starts_with('0') {
        Some(false)
    } else {
        None
    }
}

/// Đọc số nguyên có dấu từ JSON (hỗ trợ cả dạng `120`, `-1`, `-120.0`).
fn extract_json_i32(json: &str, key: &str) -> Option<i32> {
    let mut val = extract_json_raw_val(json, key)?;
    if val.starts_with('"') {
        val = &val[1..];
    }
    let bytes = val.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    let mut neg = false;
    if bytes[0] == b'-' {
        neg = true;
        idx += 1;
    } else if bytes[0] == b'+' {
        idx += 1;
    }
    let mut acc: i64 = 0;
    let mut any = false;
    while idx < bytes.len() {
        let b = bytes[idx];
        if b.is_ascii_digit() {
            acc = acc.saturating_mul(10).saturating_add((b - b'0') as i64);
            any = true;
            idx += 1;
        } else {
            break;
        }
    }
    if !any {
        return None;
    }
    let signed = if neg { -acc } else { acc };
    Some(signed.clamp(i32::MIN as i64, i32::MAX as i64) as i32)
}

/// Đọc số thực chuẩn hóa `0.0..=1.0` từ JSON sang fixed-point `0..=1_000_000` (ppm),
/// thuần số nguyên (không dùng FPU trong Ring 0), hỗ trợ cả ký hiệu khoa học `4.2e-05`.
fn extract_json_norm_ppm(json: &str, key: &str) -> Option<u32> {
    let mut val = extract_json_raw_val(json, key)?;
    if val.starts_with('"') {
        val = &val[1..];
    }
    let bytes = val.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    if bytes[0] == b'-' {
        // Mọi số âm đều kẹp về 0.0 -> 0 ppm (vẫn kiểm tra có chữ số hợp lệ phía sau).
        idx += 1;
        let mut has_digit = false;
        while idx < bytes.len() {
            let b = bytes[idx];
            if b.is_ascii_digit() {
                has_digit = true;
                idx += 1;
            } else if b == b'.' || b == b'e' || b == b'E' || b == b'-' || b == b'+' {
                idx += 1;
            } else {
                break;
            }
        }
        return if has_digit { Some(0) } else { None };
    }
    if bytes[0] == b'+' {
        idx += 1;
    }

    let mut int_part: u64 = 0;
    let mut any_digit = false;
    while idx < bytes.len() && bytes[idx].is_ascii_digit() {
        int_part = int_part.saturating_mul(10).saturating_add((bytes[idx] - b'0') as u64);
        any_digit = true;
        idx += 1;
    }

    let mut frac_ppm: u64 = 0;
    let mut frac_scale: u64 = 100_000;
    let mut round_up = false;
    if idx < bytes.len() && bytes[idx] == b'.' {
        idx += 1;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            let d = (bytes[idx] - b'0') as u64;
            any_digit = true;
            if frac_scale > 0 {
                frac_ppm += d * frac_scale;
                frac_scale /= 10;
            } else if !round_up && d >= 5 {
                round_up = true;
                frac_ppm = frac_ppm.saturating_add(1);
            }
            idx += 1;
        }
    }

    if !any_digit {
        return None;
    }

    let mut ppm: u64 = int_part.saturating_mul(1_000_000).saturating_add(frac_ppm);

    // Hỗ trợ ký hiệu khoa học của Python (ví dụ: 4.5e-05 khi chuột sát mép trái/trên).
    if idx < bytes.len() && (bytes[idx] == b'e' || bytes[idx] == b'E') {
        idx += 1;
        let mut exp_neg = false;
        if idx < bytes.len() && bytes[idx] == b'-' {
            exp_neg = true;
            idx += 1;
        } else if idx < bytes.len() && bytes[idx] == b'+' {
            idx += 1;
        }
        let mut exp: u32 = 0;
        let mut has_exp = false;
        while idx < bytes.len() && bytes[idx].is_ascii_digit() {
            exp = exp.saturating_mul(10).saturating_add((bytes[idx] - b'0') as u32);
            has_exp = true;
            idx += 1;
        }
        if has_exp {
            let steps = exp.min(12);
            for _ in 0..steps {
                if exp_neg {
                    ppm = (ppm + 5) / 10;
                } else {
                    ppm = ppm.saturating_mul(10);
                }
            }
        }
    }

    Some(ppm.min(1_000_000) as u32)
}

/// Quy đổi tọa độ chuột từ gói JSON (`rx`/`ry` 0.0..=1.0 hoặc `x`/`y` tuyệt đối).
fn resolve_remote_mouse_coords(
    json: &str,
    screen_w: usize,
    screen_h: usize,
) -> Option<(usize, usize)> {
    let max_x = screen_w.saturating_sub(1);
    let max_y = screen_h.saturating_sub(1);
    if let (Some(rx_ppm), Some(ry_ppm)) = (
        extract_json_norm_ppm(json, "rx"),
        extract_json_norm_ppm(json, "ry"),
    ) {
        let ax = (((rx_ppm as u64) * (max_x as u64) + 500_000) / 1_000_000) as usize;
        let ay = (((ry_ppm as u64) * (max_y as u64) + 500_000) / 1_000_000) as usize;
        return Some((ax.min(max_x), ay.min(max_y)));
    }
    if let (Some(x), Some(y)) = (extract_json_i32(json, "x"), extract_json_i32(json, "y")) {
        let ax = x.max(0) as usize;
        let ay = y.max(0) as usize;
        return Some((ax.min(max_x), ay.min(max_y)));
    }
    None
}

/// Ánh xạ ký tự ASCII thường sang ký tự khi giữ phím Shift (bố cục US-QWERTY chuẩn).
fn shift_ascii_symbol(ch: char) -> char {
    match ch {
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        ';' => ':',
        '\'' => '"',
        '`' => '~',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        other => other,
    }
}

/// Xử lý các gói JSON điều khiển chuột/phím từ Viewer trong trạng thái `Authenticated`.
/// Trả về `true` nếu có sự kiện input hợp lệ được đẩy vào hàng đợi.
fn handle_remote_control_json(
    s: &mut Session,
    ev_type: &str,
    json: &str,
    screen_w: usize,
    screen_h: usize,
) -> bool {
    match ev_type {
        "mouse_move" => {
            if let Some((mx, my)) = resolve_remote_mouse_coords(json, screen_w, screen_h) {
                if mx != s.remote_mouse_x || my != s.remote_mouse_y {
                    s.remote_mouse_x = mx;
                    s.remote_mouse_y = my;
                    s.push_input(InputEvent::MouseMove(mx, my));
                    return true;
                }
            }
            false
        }
        "mouse_click" => {
            if let Some((mx, my)) = resolve_remote_mouse_coords(json, screen_w, screen_h) {
                s.remote_mouse_x = mx;
                s.remote_mouse_y = my;
            }
            let mx = s.remote_mouse_x.min(screen_w.saturating_sub(1));
            let my = s.remote_mouse_y.min(screen_h.saturating_sub(1));
            let button = extract_json_str(json, "button").unwrap_or("left");
            let pressed = extract_json_bool(json, "pressed")
                .or_else(|| extract_json_bool(json, "down"))
                .unwrap_or_else(|| extract_json_str(json, "state") != Some("up"));

            if button.eq_ignore_ascii_case("right") {
                if pressed {
                    s.push_input(InputEvent::MouseRightClick(mx, my));
                    return true;
                }
                false
            } else if button.eq_ignore_ascii_case("left") {
                if pressed {
                    s.remote_left_down = true;
                    s.push_input(InputEvent::MouseLeftClick(mx, my));
                } else {
                    s.remote_left_down = false;
                    s.push_input(InputEvent::MouseLeftUp(mx, my));
                }
                true
            } else {
                false
            }
        }
        "mouse_scroll" => {
            if let Some((mx, my)) = resolve_remote_mouse_coords(json, screen_w, screen_h) {
                s.remote_mouse_x = mx;
                s.remote_mouse_y = my;
            }
            let raw_dy = extract_json_i32(json, "dy").unwrap_or(0);
            if raw_dy == 0 {
                return false;
            }
            // Trên Windows/Viewer: dy > 0 (+1 hoặc +120) là cuộn lên; Easy OS MouseWheel: delta > 0 là cuộn xuống.
            let steps = if raw_dy.abs() >= 60 {
                raw_dy / 120
            } else {
                raw_dy
            };
            let delta = (-steps).clamp(-5, 5) as i8;
            if delta == 0 {
                return false;
            }
            let mx = s.remote_mouse_x.min(screen_w.saturating_sub(1));
            let my = s.remote_mouse_y.min(screen_h.saturating_sub(1));
            s.push_input(InputEvent::MouseWheel(mx, my, delta));
            true
        }
        "key_event" => {
            let mut key_buf = [0u8; 32];
            let Some(key_raw) = extract_json_unescaped(json, "key", &mut key_buf) else {
                return false;
            };
            if key_raw.is_empty() {
                return false;
            }
            let pressed = extract_json_bool(json, "pressed")
                .or_else(|| extract_json_bool(json, "down"))
                .unwrap_or_else(|| extract_json_str(json, "state") != Some("up"));

            // Chuẩn hóa chữ thường ASCII cho tên phím đặc biệt (nhưng giữ nguyên key_raw cho ký tự đơn).
            let mut low_buf = [0u8; 32];
            let kb = key_raw.as_bytes();
            let klen = kb.len().min(32);
            for i in 0..klen {
                low_buf[i] = kb[i].to_ascii_lowercase();
            }
            let low = core::str::from_utf8(&low_buf[..klen]).unwrap_or("");

            // 1. Cập nhật các phím modifier (Shift, Ctrl, Alt, CapsLock).
            match low {
                "shift" | "left shift" | "shift_l" | "lshift" | "key.shift" | "key.shift_l" => {
                    s.remote_lshift = pressed;
                    s.remote_shift = pressed;
                    if !pressed {
                        s.remote_sysmenu_fired = false;
                    } else if s.remote_ctrl && s.remote_alt && !s.remote_sysmenu_fired {
                        s.remote_sysmenu_fired = true;
                        s.push_input(InputEvent::Key(KeyEvent::SystemMenuRescue));
                        return true;
                    }
                    return false;
                }
                "right shift" | "shift_r" | "rshift" | "key.shift_r" => {
                    s.remote_shift = pressed || s.remote_lshift;
                    return false;
                }
                "ctrl" | "control" | "left ctrl" | "right ctrl" | "control_l" | "control_r"
                | "lctrl" | "rctrl" | "key.ctrl" | "key.ctrl_l" | "key.ctrl_r" => {
                    s.remote_ctrl = pressed;
                    if !pressed {
                        s.remote_sysmenu_fired = false;
                    } else if s.remote_alt && s.remote_lshift && !s.remote_sysmenu_fired {
                        s.remote_sysmenu_fired = true;
                        s.push_input(InputEvent::Key(KeyEvent::SystemMenuRescue));
                        return true;
                    }
                    return false;
                }
                "alt" | "left alt" | "right alt" | "alt_l" | "alt_r" | "lalt" | "ralt"
                | "altgr" | "alt_gr" | "key.alt" | "key.alt_l" | "key.alt_r" | "key.alt_gr" => {
                    s.remote_alt = pressed;
                    if !pressed {
                        s.remote_sysmenu_fired = false;
                    } else if s.remote_ctrl && s.remote_lshift && !s.remote_sysmenu_fired {
                        s.remote_sysmenu_fired = true;
                        s.push_input(InputEvent::Key(KeyEvent::SystemMenuRescue));
                        return true;
                    }
                    return false;
                }
                "caps lock" | "capslock" | "caps_lock" | "key.caps_lock" => {
                    if pressed {
                        s.remote_caps_lock = !s.remote_caps_lock;
                    }
                    return false;
                }
                _ => {}
            }

            // Các phím thường/điều hướng chỉ phát sự kiện khi nhấn xuống (pressed == true).
            if !pressed {
                return false;
            }

            // 2. Các phím chức năng & điều hướng đặc biệt.
            let mapped: Option<KeyEvent> = match low {
                "enter" | "return" | "kp_enter" | "numpadenter" | "key.enter" => {
                    Some(KeyEvent::Enter)
                }
                "backspace" | "back" | "key.backspace" => Some(KeyEvent::Backspace),
                "delete" | "del" | "kp_delete" | "key.delete" => Some(KeyEvent::Delete),
                "escape" | "esc" | "key.esc" => Some(KeyEvent::Esc),
                "tab" | "iso_left_tab" | "key.tab" => Some(if s.remote_alt {
                    KeyEvent::AltTab
                } else {
                    KeyEvent::Char('\t')
                }),
                "space" | "spacebar" | "key.space" => Some(KeyEvent::Char(' ')),
                "up" | "arrowup" | "kp_up" | "key.up" => Some(KeyEvent::Up),
                "down" | "arrowdown" | "kp_down" | "key.down" => Some(KeyEvent::Down),
                "left" | "arrowleft" | "kp_left" | "key.left" => Some(KeyEvent::Left),
                "right" | "arrowright" | "kp_right" | "key.right" => Some(KeyEvent::Right),
                "home" | "kp_home" | "key.home" => Some(if s.remote_ctrl {
                    KeyEvent::CtrlHome
                } else {
                    KeyEvent::Home
                }),
                "end" | "kp_end" | "key.end" => Some(if s.remote_ctrl {
                    KeyEvent::CtrlEnd
                } else {
                    KeyEvent::End
                }),
                "page up" | "pageup" | "page_up" | "prior" | "kp_prior" | "pgup"
                | "key.page_up" => Some(KeyEvent::PageUp),
                "page down" | "pagedown" | "page_down" | "next" | "kp_next" | "pgdn"
                | "key.page_down" => Some(KeyEvent::PageDown),
                "f4" | "key.f4" => {
                    if s.remote_alt {
                        Some(KeyEvent::AltF4)
                    } else {
                        None
                    }
                }
                "f10" | "key.f10" | "win" | "super" | "meta" | "left windows"
                | "right windows" | "super_l" | "super_r" | "win_l" | "win_r" | "lwin"
                | "rwin" | "key.cmd" | "key.cmd_r" => Some(KeyEvent::SystemMenu),
                // Hỗ trợ thêm tên phím dấu câu kiểu Tkinter keysym (nếu có).
                "minus" => Some(KeyEvent::Char(if s.remote_shift { '_' } else { '-' })),
                "underscore" => Some(KeyEvent::Char('_')),
                "equal" => Some(KeyEvent::Char(if s.remote_shift { '+' } else { '=' })),
                "plus" => Some(KeyEvent::Char('+')),
                "bracketleft" => Some(KeyEvent::Char(if s.remote_shift { '{' } else { '[' })),
                "braceleft" => Some(KeyEvent::Char('{')),
                "bracketright" => Some(KeyEvent::Char(if s.remote_shift { '}' } else { ']' })),
                "braceright" => Some(KeyEvent::Char('}')),
                "backslash" => Some(KeyEvent::Char(if s.remote_shift { '|' } else { '\\' })),
                "bar" => Some(KeyEvent::Char('|')),
                "semicolon" => Some(KeyEvent::Char(if s.remote_shift { ':' } else { ';' })),
                "colon" => Some(KeyEvent::Char(':')),
                "apostrophe" | "quoteright" => {
                    Some(KeyEvent::Char(if s.remote_shift { '"' } else { '\'' }))
                }
                "quotedbl" => Some(KeyEvent::Char('"')),
                "grave" | "quoteleft" => {
                    Some(KeyEvent::Char(if s.remote_shift { '~' } else { '`' }))
                }
                "asciitilde" => Some(KeyEvent::Char('~')),
                "comma" => Some(KeyEvent::Char(if s.remote_shift { '<' } else { ',' })),
                "less" => Some(KeyEvent::Char('<')),
                "period" => Some(KeyEvent::Char(if s.remote_shift { '>' } else { '.' })),
                "greater" => Some(KeyEvent::Char('>')),
                "slash" => Some(KeyEvent::Char(if s.remote_shift { '?' } else { '/' })),
                "question" => Some(KeyEvent::Char('?')),
                _ => {
                    // 3. Ký tự đơn (ASCII hoặc UTF-8 Unicode).
                    let mut chars = key_raw.chars();
                    let first = chars.next();
                    if let (Some(ch), None) = (first, chars.next()) {
                        if s.remote_ctrl && ch.is_ascii() {
                            Some(KeyEvent::Ctrl(ch.to_ascii_lowercase()))
                        } else if ch.is_ascii_lowercase() {
                            let final_c = if s.remote_shift ^ s.remote_caps_lock {
                                ch.to_ascii_uppercase()
                            } else {
                                ch
                            };
                            Some(KeyEvent::Char(final_c))
                        } else if ch.is_ascii_uppercase() {
                            Some(KeyEvent::Char(ch))
                        } else if s.remote_shift && ch.is_ascii() {
                            Some(KeyEvent::Char(shift_ascii_symbol(ch)))
                        } else {
                            Some(KeyEvent::Char(ch))
                        }
                    } else {
                        None
                    }
                }
            };

            if let Some(kev) = mapped {
                s.push_input(InputEvent::Key(kev));
                true
            } else {
                false
            }
        }
        "quality_mode" => {
            if let Some(mode) = extract_json_str(json, "mode") {
                match mode {
                    "speed" => {
                        s.quality_mode_speed = true;
                        s.last_fb_hash = 0;
                        return true;
                    }
                    "quality" => {
                        s.quality_mode_speed = false;
                        s.last_fb_hash = 0;
                        return true;
                    }
                    _ => {}
                }
            }
            false
        }
        "resize_viewer" => {
            let w = extract_json_u32(json, "w").unwrap_or(0) as usize;
            let h = extract_json_u32(json, "h").unwrap_or(0) as usize;
            if w >= 320 && h >= 240 {
                s.viewer_w = w;
                s.viewer_h = h;
                s.has_viewer_size = true;
                s.last_fb_hash = 0;
                return true;
            }
            false
        }
        _ => false,
    }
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
