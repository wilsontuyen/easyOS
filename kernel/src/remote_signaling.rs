//! Signaling client cho Easy Remote Desktop (Giai đoạn 3).
//! Kết nối TCP đến signaling server, đăng ký ID phiên, giữ kết nối và
//! xử lý reconnect khi mất IP/link. Không cấp phát heap, không dùng alloc.
//!
//! Luồng:
//!   1. Có IP LAN → trạng thái `Connecting`, gởi TCP SYN (dst MAC broadcast
//!      lần đầu, học MAC server từ SYN-ACK).
//!   2. Nhận SYN-ACK → gởi ACK, trạng thái `Connected`, gợi REGISTER
//!      (chứa ID + mật khẩu phiên).
//!   3. Server xác nhận → `Registered`, gửi heartbeat định kỳ, chờ kỹ sư gọi.
//!   4. Mất IP/link hoặc timeout → `Disconnected`, backoff rồi kết nối lại.

use crate::network;
use crate::ps2::{InputEvent, KeyEvent};
use crate::remote_desktop;
use crate::smb::build_tcp_frame;
use crate::timer;
use spin::Mutex;

const FRAME_SIZE: usize = 1536;
const OUR_PORT: u16 = 49152;

/// Kích thước tối đa payload mỗi khung TCP gửi (giữ dưới MSS 1460).
const TCP_PAYLOAD_MAX: usize = 1200;

/// Khoảng ticks giữa hai lần chụp màn hình (~5 fps @ ~100 Hz).
const CAPTURE_INTERVAL_TICKS: u64 = 20;

pub const DEFAULT_SERVER_IP: [u8; 4] = [10, 0, 2, 2]; // QEMU host qua NAT — đổi tùy môi trường
pub const DEFAULT_SERVER_PORT: u16 = 8080;

const FLAG_SYN: u8 = 0x02;
const FLAG_ACK: u8 = 0x10;
const FLAG_PSH_ACK: u8 = 0x18;

const CONNECT_TIMEOUT_TICKS: u64 = 200; // ~2 s @ ~100 Hz
const RECONNECT_BACKOFF_TICKS: u64 = 400; // ~4 s
const HEARTBEAT_TICKS: u64 = 100; // ~1 s

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum SignalingState {
    #[default]
    Disconnected,
    Connecting,
    Connected,
    Registered,
}

pub struct SignalingClient {
    server_ip: [u8; 4],
    server_port: u16,
    state: SignalingState,
    our_ip: [u8; 4],
    our_mac: [u8; 6],
    dst_mac: [u8; 6],
    have_dst_mac: bool,
    ip_id: u16,
    our_seq: u32,
    srv_seq: u32,
    initialized: bool,
    last_tick: u64,
    connect_tick: u64,
    reconnect_tick: u64,
    heartbeat_tick: u64,
    last_activity_tick: u64,
    incoming_seq: u32,
    incoming_ack: u32,
    incoming_flags: u8,
    incoming_payload: [u8; FRAME_SIZE],
    incoming_len: usize,
    have_incoming: bool,
    error: Option<&'static str>,
    registered: bool,
    /// Đã gửi REGISTER và đang chờ server xác nhận.
    register_pending: bool,
}

static SIGNALING: Mutex<SignalingClient> = Mutex::new(SignalingClient {
    server_ip: DEFAULT_SERVER_IP,
    server_port: DEFAULT_SERVER_PORT,
    state: SignalingState::Disconnected,
    our_ip: [0; 4],
    our_mac: [0; 6],
    dst_mac: [0xff; 6],
    have_dst_mac: false,
    ip_id: 1,
    our_seq: 1000,
    srv_seq: 0,
    initialized: false,
    last_tick: 0,
    connect_tick: 0,
    reconnect_tick: 0,
    heartbeat_tick: 0,
    last_activity_tick: 0,
    incoming_seq: 0,
    incoming_ack: 0,
    incoming_flags: 0,
    incoming_payload: [0; FRAME_SIZE],
    incoming_len: 0,
    have_incoming: false,
    error: None,
    registered: false,
    register_pending: false,
});

/// Thông tin màn hình để chụp (w, h, stride, bytes_per_pixel). Đặt từ main.rs
/// sau khi canvas đã tạo.
static mut SCREEN_INFO: Option<(usize, usize, usize, usize)> = None;

/// Tick lần chụp màn hình gần nhất, dùng giới hạn FPS.
static mut LAST_CAPTURE_TICK: u64 = 0;

/// Hash khung hình gần nhất đã gửi (phát hiện màn hình không đổi -> bỏ qua).
static mut LAST_FRAME_HASH: u64 = 0;

/// Hàng đợi sự kiện điều khiển ngược từ kỹ sư (mouse/keyboard), gửi qua signaling.
static mut INPUT_Q: [Option<InputEvent>; 32] = [None; 32];
static mut INPUT_Q_HEAD: usize = 0;
static mut INPUT_Q_TAIL: usize = 0;
static mut INPUT_Q_COUNT: usize = 0;

/// Vị trí chuột từ xa gần nhất (dùng cho LCL/LUP).
static mut REMOTE_MOUSE_X: usize = 0;
static mut REMOTE_MOUSE_Y: usize = 0;

/// Đặt thông tin màn hình (gọi từ main.rs sau khi tạo canvas).
pub fn set_screen_info(w: usize, h: usize, stride: usize, bpp: usize) {
    unsafe {
        SCREEN_INFO = Some((w, h, stride, bpp));
    }
}

/// Đẩy một sự kiện điều khiển ngược vào hàng đợi (gọi từ on_tcp_frame).
fn push_input(event: InputEvent) {
    unsafe {
        if INPUT_Q_COUNT >= 32 {
            return; // Hàng đợi đầy, bỏ sự kiện.
        }
        INPUT_Q[INPUT_Q_TAIL] = Some(event);
        INPUT_Q_TAIL = (INPUT_Q_TAIL + 1) % 32;
        INPUT_Q_COUNT += 1;
    }
}

/// Lấy một sự kiện điều khiển ngược (gọi từ main.rs mỗi khung hình).
pub fn poll_input() -> Option<InputEvent> {
    unsafe {
        if INPUT_Q_COUNT == 0 {
            return None;
        }
        let ev = INPUT_Q[INPUT_Q_HEAD].take();
        INPUT_Q_HEAD = (INPUT_Q_HEAD + 1) % 32;
        INPUT_Q_COUNT -= 1;
        ev
    }
}

/// Khởi tạo client signaling (máy chủ mặc định). Gọi một lần; gọi lại lần sau
/// là no-op (tránh reset kết nối đang chạy khi người dùng bấm lại “Hỗ trợ từ xa”).
pub fn init() {
    let mut s = SIGNALING.lock();
    if s.initialized {
        return;
    }
    s.initialized = true;
    s.state = SignalingState::Disconnected;
    s.error = None;
    s.registered = false;
    s.register_pending = false;
    s.have_incoming = false;
    let _ = crate::network::register_tcp_hook(on_tcp_frame);
}

/// Thay đổi máy chủ signaling (mặc định `DEFAULT_SERVER_IP:DEFAULT_SERVER_PORT`).
pub fn set_server(ip: [u8; 4], port: u16) {
    let mut s = SIGNALING.lock();
    s.server_ip = ip;
    s.server_port = port;
}

/// Trả về địa chỉ máy chủ signaling hiện tại (dùng hiển thị trên panel).
pub fn server_addr() -> ([u8; 4], u16) {
    let s = SIGNALING.lock();
    (s.server_ip, s.server_port)
}

/// Trả về trạng thái hiện tại để hiển thị trên panel.
pub fn state() -> SignalingState {
    SIGNALING.lock().state
}

/// `true` sau khi server xác nhận đăng ký ID.
pub fn is_registered() -> bool {
    SIGNALING.lock().registered
}

/// Chuỗi hiển thị trạng thái (tiếng Việt, qua i18n ở panel).
pub fn state_label() -> &'static str {
    let s = SIGNALING.lock();
    match s.state {
        SignalingState::Disconnected => {
            if s.error.is_some() { "Lỗi kết nối" } else { "Chưa kết nối" }
        }
        SignalingState::Connecting => "Đang kết nối...",
        SignalingState::Connected => "Đã kết nối",
        SignalingState::Registered => "Đã đăng ký ID",
    }
}

/// Lỗi gần nhất (nếu có).
pub fn last_error() -> Option<&'static str> {
    SIGNALING.lock().error
}

/// Nén RLE đơn giản: mỗi cặp (giá trị_byte, số_lần_lặp). Tốt cho màn hình có
/// nhiều vùng màu đồng nhất (desktop, cửa sổ).
fn rle_compress(src: &[u8], dst: &mut [u8]) -> usize {
    let mut di = 0usize;
    let mut si = 0usize;
    while si < src.len() {
        let run = src[si];
        let mut count: u8 = 1;
        while (si + count as usize) < src.len()
            && src.get(si + count as usize).copied().unwrap_or(0) == run
            && count < 255
        {
            count += 1;
        }
        if di + 2 > dst.len() {
            return di;
        }
        dst[di] = run;
        dst[di + 1] = count;
        di += 2;
        si += count as usize;
    }
    di
}

/// Tính hash nhanh (FNV-1a mẫu mỗi 4 byte) để phát hiện màn hình không đổi.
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

/// Gởi một khung TCP PSH+ACK chứa `payload` (tối đa TCP_PAYLOAD_MAX).
fn send_psh_ack(s: &mut SignalingClient, payload: &[u8]) -> bool {
    let mut tx = [0u8; FRAME_SIZE];
    let dst = if s.have_dst_mac { s.dst_mac } else { [0xff; 6] };
    let payload = &payload[..payload.len().min(TCP_PAYLOAD_MAX)];
    let len = build_tcp_frame(
        &mut tx,
        s.our_mac,
        dst,
        s.our_ip,
        s.server_ip,
        s.ip_id,
        OUR_PORT,
        s.server_port,
        s.our_seq,
        s.incoming_seq.wrapping_add(s.incoming_len as u32),
        0x18, // PSH+ACK
        payload,
    );
    s.ip_id = s.ip_id.wrapping_add(1);
    s.our_seq = s.our_seq.wrapping_add(payload.len() as u32);
    crate::network::tcp_send(&tx[..len])
}

/// Chụp màn hình và gởi qua TCP nếu màn hình đã đổi và chúng ta ở trạng thái
/// Registered (kỹ sư đang xem). Trả `true` nếu đã gởi ít nhất một khung.
pub fn capture_and_send() -> bool {
    let screen_info = unsafe { SCREEN_INFO };
    let Some((w, h, stride, bpp)) = screen_info else {
        return false;
    };
    let mut s = SIGNALING.lock();
    if s.state != SignalingState::Registered || !s.have_dst_mac {
        drop(s);
        return false;
    }

    let now = timer::ticks();
    if now.saturating_sub(unsafe { LAST_CAPTURE_TICK }) < CAPTURE_INTERVAL_TICKS {
        drop(s);
        return false;
    }

    let hash = frame_hash(w, h, stride, bpp);
    if hash == unsafe { LAST_FRAME_HASH } {
        drop(s);
        return false; // Màn hình không đổi, bỏ qua.
    }

    // RLE nén toàn bộ khung hình vào buffer tĩnh.
    static mut COMP_BUF: [u8; 16384] = [0; 16384];
    let row_pix = w * bpp;
    let mut ci = 0usize;
    let bb = unsafe { crate::canvas::BACK_BUFFER };
    unsafe {
        for y in 0..h {
            let row_off = y * stride;
            let mut x = 0usize;
            while x < row_pix {
                let v = bb.get(row_off + x).copied().unwrap_or(0);
                if ci + 2 > 16384 {
                    break;
                }
                COMP_BUF[ci] = v;
                // đếm run ngang
                let mut run: u8 = 1;
                let mut nx = x + 1;
                while nx < row_pix
                    && run < 255
                    && bb.get(row_off + nx).copied().unwrap_or(0) == v
                {
                    run += 1;
                    nx += 1;
                }
                COMP_BUF[ci + 1] = run;
                ci += 2;
                x = nx;
            }
            if ci + 2 > 16384 {
                break;
            }
        }
    }
    let comp_len = ci;
    unsafe { LAST_FRAME_HASH = hash; }
    unsafe { LAST_CAPTURE_TICK = now; }
    drop(s);

    // Gởi theo các khung TCP nhỏ.
    let mut sent = false;
    let mut off = 0usize;
    while off < comp_len {
        let mut s = SIGNALING.lock();
        if s.state != SignalingState::Registered || !s.have_dst_mac {
            drop(s);
            break;
        }
        let chunk = unsafe { &COMP_BUF[off..off + (comp_len - off).min(TCP_PAYLOAD_MAX)] };
        let ok = send_psh_ack(&mut s, chunk);
        drop(s);
        if !ok {
            break;
        }
        sent = true;
        off += chunk.len();
    }
    sent
}

/// Phân tích một lệnh điều khiển ngược từ payload text (mỗi frame một lệnh,
/// kết thúc '\n'). Các lệnh hỗ trợ:
///   `MOV <x> <y>\n`   — di chuột (cập nhật vị trí chuột từ xa)
///   `LCL\n`           — nhấn chuột trái tại vị trí hiện tại
///   `LUP\n`           — thả chuột trái tại vị trí hiện tại
///   `KDN <c>\n`       — nhấn phím (ký tự in hoặc tên: Enter, Backspace, Esc, …)
///   `KUP <c>\n`       — thả phím (giống KDN, hiện tại traité như nhấn–thả)
fn parse_input_command(payload: &[u8]) {
    let text = match core::str::from_utf8(payload) {
        Ok(t) => t,
        Err(_) => return,
    };
    let text = text.trim_end_matches(['\n', '\r']);
    if text.is_empty() {
        return;
    }
    let mut parts = text.split_whitespace();
    let cmd = parts.next().unwrap_or("");
    match cmd {
        "MOV" => {
            let x = parts
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            let y = parts
                .next()
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(0);
            unsafe {
                REMOTE_MOUSE_X = x;
                REMOTE_MOUSE_Y = y;
            }
            push_input(InputEvent::MouseMove(x, y));
        }
        "LCL" => {
            let (x, y) = unsafe { (REMOTE_MOUSE_X, REMOTE_MOUSE_Y) };
            push_input(InputEvent::MouseLeftClick(x, y));
        }
        "LUP" => {
            let (x, y) = unsafe { (REMOTE_MOUSE_X, REMOTE_MOUSE_Y) };
            push_input(InputEvent::MouseLeftUp(x, y));
        }
        "KDN" | "KUP" => {
            if let Some(token) = parts.next() {
                let key = parse_key(token);
                if key != KeyEvent::Char('\0') {
                    push_input(InputEvent::Key(key));
                }
            }
        }
        _ => {}
    }
}

/// Chuyển một chuỗi ngắn thành `KeyEvent`. Hỗ trợ ký tự in và một số phím đặc
/// biệt. Trả `Char('\0')` nếu không nhận dạng được.
fn parse_key(token: &str) -> KeyEvent {
    let bytes = token.as_bytes();
    if bytes.len() == 1 {
        return KeyEvent::Char(bytes[0] as char);
    }
    match token {
        "Enter" => KeyEvent::Enter,
        "Backspace" => KeyEvent::Backspace,
        "Delete" => KeyEvent::Delete,
        "Esc" => KeyEvent::Esc,
        "Tab" => KeyEvent::Char('\t'),
        "Up" => KeyEvent::Up,
        "Down" => KeyEvent::Down,
        "Left" => KeyEvent::Left,
        "Right" => KeyEvent::Right,
        "Home" => KeyEvent::Home,
        "End" => KeyEvent::End,
        "PageUp" => KeyEvent::PageUp,
        "PageDown" => KeyEvent::PageDown,
        "AltTab" => KeyEvent::AltTab,
        "AltF4" => KeyEvent::AltF4,
        "SystemMenu" => KeyEvent::SystemMenu,
        _ => KeyEvent::Char('\0'),
    }
}

/// Được `network.rs` gọi khi có frame TCP đến chúng ta (ngoài lock STATE).
pub fn on_tcp_frame(
    src_mac: [u8; 6],
    src_ip: [u8; 4],
    _dst_ip: [u8; 4],
    src_port: u16,
    dst_port: u16,
    payload: &[u8],
) {
    let mut s = SIGNALING.lock();
    if !s.initialized {
        return;
    }
    // Chỉ quan tâm frame từ server signaling đến cổng của chúng ta.
    if dst_port != OUR_PORT {
        return;
    }
    if src_ip != s.server_ip && src_port != s.server_port {
        return;
    }

    // Học MAC server từ bất kỳ frame hợp lệ nào (để gửi ACK/data unicast).
    s.dst_mac = src_mac;
    s.have_dst_mac = true;

    let len = payload.len().min(FRAME_SIZE);
    s.incoming_payload[..len].copy_from_slice(&payload[..len]);
    s.incoming_len = len;
    s.incoming_flags = 0; // hook không cung cấp flags; chúng ta suy luận bên dưới
    s.incoming_seq = 0;
    s.incoming_ack = 0;
    s.have_incoming = true;
    s.last_activity_tick = timer::ticks();
}

/// Xây dựng và gởi TCP SYN (hoặc SYN+MSS option).
fn send_syn(s: &mut SignalingClient, now: u64) -> bool {
    let mut tx = [0u8; FRAME_SIZE];
    let dst_mac = if s.have_dst_mac { s.dst_mac } else { [0xff; 6] };
    let len = build_tcp_frame(
        &mut tx,
        s.our_mac,
        dst_mac,
        s.our_ip,
        s.server_ip,
        s.ip_id,
        OUR_PORT,
        s.server_port,
        s.our_seq,
        0,
        FLAG_SYN,
        &[],
    );
    s.ip_id = s.ip_id.wrapping_add(1);
    if !crate::network::tcp_send(&tx[..len]) {
        return false;
    }
    s.connect_tick = now;
    s.last_activity_tick = now;
    true
}

/// Gởi TCP ACK rỗng (xác nhận handshake hoặc dữ liệu đến).
fn send_ack(s: &mut SignalingClient) -> bool {
    let mut tx = [0u8; FRAME_SIZE];
    let len = build_tcp_frame(
        &mut tx,
        s.our_mac,
        if s.have_dst_mac { s.dst_mac } else { [0xff; 6] },
        s.our_ip,
        s.server_ip,
        s.ip_id,
        OUR_PORT,
        s.server_port,
        s.our_seq,
        s.incoming_seq.wrapping_add(s.incoming_len as u32),
        FLAG_ACK,
        &[],
    );
    s.ip_id = s.ip_id.wrapping_add(1);
    crate::network::tcp_send(&tx[..len])
}

/// Gợi gói REGISTER chứa ID + mật khẩu phiên (PSH+ACK).
fn send_register(s: &mut SignalingClient) -> bool {
    let rd = remote_desktop::session();
    let id_disp = remote_desktop::format_id_display(&rd.id);
    let id_str = core::str::from_utf8(&id_disp).unwrap_or("?");
    let pw_str = core::str::from_utf8(&rd.password[..rd.password_len]).unwrap_or("?");
    // `rd` được thả lock cuối hàm (sau khi xong đọc id/password).

    // Payload: "REGISTER <id> <pass>\n"
    let mut payload = [0u8; 128];
    let mut pi = 0usize;
    let prefix = b"REGISTER ";
    for &b in prefix {
        if pi < payload.len() { payload[pi] = b; pi += 1; }
    }
    for &b in id_str.as_bytes() {
        if pi < payload.len() { payload[pi] = b; pi += 1; }
    }
    if pi < payload.len() { payload[pi] = b' '; pi += 1; }
    for &b in pw_str.as_bytes() {
        if pi < payload.len() { payload[pi] = b; pi += 1; }
    }
    if pi < payload.len() { payload[pi] = b'\n'; pi += 1; }

    s.our_seq = s.our_seq.wrapping_add(1); // SYN đã tiêu thụ 1 seq
    let mut tx = [0u8; FRAME_SIZE];
    let len = build_tcp_frame(
        &mut tx,
        s.our_mac,
        if s.have_dst_mac { s.dst_mac } else { [0xff; 6] },
        s.our_ip,
        s.server_ip,
        s.ip_id,
        OUR_PORT,
        s.server_port,
        s.our_seq,
        s.incoming_seq.wrapping_add(s.incoming_len as u32),
        FLAG_PSH_ACK,
        &payload[..pi],
    );
    s.ip_id = s.ip_id.wrapping_add(1);
    s.our_seq = s.our_seq.wrapping_add(pi as u32);
    let ok = crate::network::tcp_send(&tx[..len]);
    if ok {
        s.register_pending = true;
        s.last_activity_tick = timer::ticks();
    }
    ok
}

/// Gợi heartbeat rỗng (PSH+ACK không payload) để giữ kết nối.
fn send_heartbeat(s: &mut SignalingClient) -> bool {
    let mut tx = [0u8; FRAME_SIZE];
    let len = build_tcp_frame(
        &mut tx,
        s.our_mac,
        if s.have_dst_mac { s.dst_mac } else { [0xff; 6] },
        s.our_ip,
        s.server_ip,
        s.ip_id,
        OUR_PORT,
        s.server_port,
        s.our_seq,
        s.incoming_seq.wrapping_add(s.incoming_len as u32),
        FLAG_ACK,
        &[],
    );
    s.ip_id = s.ip_id.wrapping_add(1);
    crate::network::tcp_send(&tx[..len])
}

/// Xử lý một frame đến đã buffer (gọi trong lock STATE từ `poll`; frame chỉ
/// được đọc, không gởi từ đây). Phân tích phản hồi text từ signaling server
/// để tiến trình handshake và nhận lệnh điều khiển ngược.
fn process_incoming(s: &mut SignalingClient) {
    if !s.have_incoming {
        return;
    }
    s.have_incoming = false;

    let text = core::str::from_utf8(&s.incoming_payload[..s.incoming_len]).unwrap_or("");

    // Xác định hành động từ text trước khi gọi send_ack (cần mutable borrow s).
    let is_syn_ack = s.state == SignalingState::Connecting
        && (s.incoming_len == 0
            || text == "ACK"
            || text == "SYN-ACK"
            || text == "OK");
    let is_registered_ack = s.state == SignalingState::Connected
        && s.register_pending
        && (text == "REGISTERED" || text == "OK");
    let is_control_cmd = s.state == SignalingState::Registered
        && !text.is_empty()
        && !text.starts_with("ACK")
        && !text.starts_with("PONG")
        && !text.starts_with("OK");

    drop(text);

    // Gởi ACK xác nhận đã nhận được mọi gói hợp lệ từ server.
    let _ = send_ack(s);
    s.incoming_seq = s.incoming_seq.wrapping_add(s.incoming_len as u32);
    s.last_activity_tick = timer::ticks();

    if is_syn_ack {
        s.state = SignalingState::Connected;
        // Nếu đã từng gửi REGISTER trước đó (re-connect nhanh), gửi lại ngay.
        if s.register_pending {
            let _ = send_register(s);
        }
    } else if is_registered_ack {
        s.registered = true;
        s.register_pending = false;
    } else if is_control_cmd {
        // Lệnh điều khiển ngược từ kỹ sư (MOV/LCL/LUP/KDN/KUP).
        parse_input_command(&s.incoming_payload[..s.incoming_len]);
    }
}

/// Vòng lặp chính, gọi mỗi khung hình từ `main.rs` (sau `network::poll`).
/// Trả `true` nếu có gì đó thay đổi (trạng thái, gửi màn hình, nhận lệnh) để
/// caller biết cần vẽ lại panel.
pub fn poll() -> bool {
    let now = timer::ticks();
    let mut s = &mut *SIGNALING.lock();
    if !s.initialized {
        return false;
    }
    let mut changed = false;

    // Nếu chưa có IP/link → ngắt kết nối, chờ.
    let (mac, ip_mask, _, _) = match crate::network::status_detail() {
        Some(v) => v,
        None => {
            if s.state != SignalingState::Disconnected {
                s.state = SignalingState::Disconnected;
                s.error = Some("Mất liên kết mạng");
                s.registered = false;
                s.have_incoming = false;
                changed = true;
            }
            return changed;
        }
    };
    s.our_mac = mac;
    let current_ip = match ip_mask {
        Some((ip, _)) => ip,
        None => {
            if s.state != SignalingState::Disconnected {
                s.state = SignalingState::Disconnected;
                s.error = Some("Chưa có IP");
                s.registered = false;
                s.have_incoming = false;
                changed = true;
            }
            return changed;
        }
    };

    // IP thay đổi → đóng kết nối cũ và kết nối lại.
    if current_ip != s.our_ip {
        s.our_ip = current_ip;
        s.state = SignalingState::Disconnected;
        s.have_dst_mac = false;
        s.dst_mac = [0xff; 6];
        s.registered = false;
        s.have_incoming = false;
        s.error = None;
        s.connect_tick = now;
        s.reconnect_tick = now;
        changed = true;
    }

    // Xử lý frame đến (trong lock; chỉ đọc buffer, không gợi từ đây).
    let had_incoming = s.have_incoming;
    process_incoming(s);
    if had_incoming {
        changed = true;
    }

    match s.state {
        SignalingState::Disconnected => {
            // Chờ đến lúc kết nối lại (backoff).
            if now.saturating_sub(s.reconnect_tick) >= RECONNECT_BACKOFF_TICKS {
                s.state = SignalingState::Connecting;
                s.error = None;
                changed = true;
                send_syn(s, now);
            }
        }
        SignalingState::Connecting => {
            if now.saturating_sub(s.connect_tick) >= CONNECT_TIMEOUT_TICKS {
                s.state = SignalingState::Disconnected;
                s.error = Some("Hết giờ kết nối");
                s.reconnect_tick = now;
                changed = true;
            }
        }
        SignalingState::Connected | SignalingState::Registered => {
            // Gởi heartbeat định kỳ.
            if now.saturating_sub(s.heartbeat_tick) >= HEARTBEAT_TICKS {
                let _ = send_heartbeat(s);
                s.heartbeat_tick = now;
                changed = true;
            }
            // Chụp màn hình và gởi khi ở trạng thái Registered.
            if s.state == SignalingState::Registered {
                if capture_and_send() {
                    changed = true;
                }
            }
            // Ngắt nếu quá lâu không có hoạt động.
            if now.saturating_sub(s.last_activity_tick) >= CONNECT_TIMEOUT_TICKS * 5 {
                s.state = SignalingState::Disconnected;
                s.error = Some("Hết giờ không hoạt động");
                s.reconnect_tick = now;
                s.registered = false;
                changed = true;
            }
        }
    }

    s.last_tick = now;
    changed
}

/// Format "IP:PORT" (ví dụ "10.0.2.2:8080") vào buffer trên stack, không alloc.
pub fn format_server_addr(ip: [u8; 4], port: u16) -> ([u8; 40], usize) {
    let mut buf = [0u8; 40];
    let mut n = 0;
    for (i, &octet) in ip.iter().enumerate() {
        if i > 0 && n < buf.len() {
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
