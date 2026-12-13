//! Module điều khiển từ xa (Easy Remote Desktop) cho Easy OS Installer — Giai đoạn 2.
//! Chạy trong kernel-side (Ring 0), tạo ID 12 số + mật khẩu phiên tạm thời.
//! Không ghi dữ liệu phiên vào disk. Kết nối signaling được để Giai đoạn 3.

use crate::canvas::GuiCanvas;
use crate::clipboard;
use crate::i18n;
use crate::network;
use crate::ps2::InputEvent;
use crate::theme;
use crate::timer;
use crate::ui::{Button, ButtonEvent, ButtonKind, ButtonState, Rect, SurfaceTone};
use crate::ui::{draw_panel, draw_readonly_field, draw_status_pill};
use spin::Mutex;

/// Trạng thái phiên điều khiển từ xa.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SessionState {
    /// Chưa khởi tạo hoặc chưa có mạng.
    Disabled,
    /// Đang chờ kỹ sư kết nối qua viewer cũ.
    Waiting,
    /// Kỹ sư đang kết nối và điều khiển (Giai đoạn 3+).
    Active,
    /// Đã ngắt kết nối.
    Disconnected,
}

/// Thông tin phiên điều khiển từ xa.
pub struct RemoteDesktopSession {
    /// 12 chữ số ID hiển thị cho kỹ sư.
    pub id: [u8; 12],
    /// Mật khẩu phiên tạm thời (tối đa 8 ký tự ASCII).
    pub password: [u8; 8],
    pub password_len: usize,
    /// Địa chỉ IP LAN (nếu có).
    pub ip: [u8; 4],
    pub ip_valid: bool,
    /// MAC address của card mạng (dùng để tạo ID).
    pub mac: [u8; 6],
    pub state: SessionState,
    /// Tick lần cập nhật cuối.
    pub last_tick: u64,
}

static REMOTE_DESKTOP: Mutex<RemoteDesktopSession> = Mutex::new(RemoteDesktopSession {
    id: [0; 12],
    password: [0; 8],
    password_len: 0,
    ip: [0, 0, 0, 0],
    ip_valid: false,
    mac: [0; 6],
    state: SessionState::Disabled,
    last_tick: 0,
});

/// Trạng thái trực quan của hai nút "Sao chép" (hover / pressed / normal).
/// Lưu tách biệt khỏi `RemoteDesktopSession` vì đây là trạng thái giao diện, không phải dữ liệu phiên.
static COPY_ID_STATE: Mutex<ButtonState> = Mutex::new(ButtonState::Normal);
static COPY_PW_STATE: Mutex<ButtonState> = Mutex::new(ButtonState::Normal);

/// Tick lần sao chép gần nhất (dùng để hiện thông báo "Đã sao chép" ngắn trong panel).
static LAST_COPY_TICK: Mutex<u64> = Mutex::new(0);

/// Xorshift64* PRNG đơn giản, không phụ thuộc crate ngoài.
struct XorShift64 {
    state: u64,
}

impl XorShift64 {
    fn new(seed: u64) -> Self {
        let state = if seed == 0 {
            0x1234_5678_9abc_def0
        } else {
            seed
        };
        Self { state }
    }

    fn next(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD13)
    }
}

/// Lấy chuỗi brand của CPU qua CPUID (x86_64). Trả về None nếu không đọc được.
fn cpu_brand() -> Option<[u8; 48]> {
    let mut brand = [0u8; 48];
    let mut idx = 0usize;
    for leaf in 0x8000_0002u32..=0x8000_0004u32 {
        let regs = unsafe { core::arch::x86_64::__cpuid(leaf) };
        for reg in [regs.eax, regs.ebx, regs.ecx, regs.edx] {
            for b in 0..4u8 {
                if idx < 48 {
                    brand[idx] = (reg >> (b * 8)) as u8;
                    idx += 1;
                }
            }
        }
    }
    if brand.iter().all(|&b| b == 0) {
        None
    } else {
        Some(brand)
    }
}

/// Hash FNV-1a 64-bit.
fn fnv1a_64(data: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in data {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

/// Tạo ID 12 số từ phần cứng (MAC + CPU brand + tick).
fn generate_hardware_id(mac: &[u8; 6], cpu_brand: Option<[u8; 48]>, tick: u64) -> [u8; 12] {
    let mut data = [0u8; 64];
    data[..6].copy_from_slice(mac);
    if let Some(brand) = cpu_brand {
        data[6..54].copy_from_slice(&brand);
    }
    data[54..62].copy_from_slice(&tick.to_le_bytes());
    let hash = fnv1a_64(&data);
    let mut val = (hash % 900_000_000_000) + 100_000_000_000;
    let mut id = [b'0'; 12];
    for i in (0..12).rev() {
        id[i] = b'0' + ((val % 10) as u8);
        val /= 10;
    }
    id
}

/// Sinh mật khẩu phiên 4 chữ số từ PRNG.
fn generate_session_password(rng: &mut XorShift64) -> [u8; 4] {
    let mut pw = [b'0'; 4];
    for i in 0..4 {
        let digit = (rng.next() % 10) as u8;
        pw[i] = b'0' + digit;
    }
    pw
}

/// Khởi tạo phiên remote desktop cho Installer (gọi sau khi network::init).
pub fn init() {
    let (mac, ip, ip_valid) = match network::status_detail() {
        Some((mac, Some((ip, _mask)), _, _)) => (mac, ip, ip != [0, 0, 0, 0]),
        Some((mac, None, _, _)) => (mac, [0, 0, 0, 0], false),
        None => ([0; 6], [0, 0, 0, 0], false),
    };

    let brand = cpu_brand(); // Đã dùng để vào hash ID
    let tick = timer::ticks();
    let id = generate_hardware_id(&mac, brand, tick);

    let mut rng = XorShift64::new(tick.wrapping_add(u64::from_le_bytes([
        mac[0], mac[1], mac[2], 0, 0, 0, 0, 0,
    ])));
    let pw = generate_session_password(&mut rng);

    let state = if ip_valid {
        SessionState::Waiting
    } else {
        SessionState::Disabled
    };

    let mut session = REMOTE_DESKTOP.lock();
    session.id = id;
    session.password = [pw[0], pw[1], pw[2], pw[3], 0, 0, 0, 0];
    session.password_len = 4;
    session.ip = ip;
    session.ip_valid = ip_valid;
    session.mac = mac;
    session.state = state;
    session.last_tick = tick;

    // Khởi tạo client signaling (Giai đoạn 3) — idempotent, chạy lần đầu tiên.
    crate::remote_signaling::init();

    crate::serial_println!(
        "[REMOTE] ID={} Pass={} IP={}.{}.{}.{} state={:?}",
        core::str::from_utf8(&session.id).unwrap_or("?"),
        core::str::from_utf8(&session.password[..session.password_len]).unwrap_or("?"),
        session.ip[0],
        session.ip[1],
        session.ip[2],
        session.ip[3],
        session.state
    );
}

/// Trả về lock chỉ đọc đến phiên hiện tại.
pub fn session() -> spin::MutexGuard<'static, RemoteDesktopSession> {
    REMOTE_DESKTOP.lock()
}

/// Kiểm tra phiên đã được khởi tạo (ID khác 0) hay chưa.
pub fn is_initialized() -> bool {
    let s = REMOTE_DESKTOP.lock();
    s.id != [0; 12]
}

/// Kích hoạt trạng thái đang chờ kỹ sư (gọi khi installer sẵn sàng).
pub fn set_waiting() {
    let mut s = REMOTE_DESKTOP.lock();
    s.state = SessionState::Waiting;
    s.last_tick = timer::ticks();
}

/// Đánh dấu phiên đang active (kỹ sư đã kết nối — Giai đoạn 3).
pub fn set_active() {
    let mut s = REMOTE_DESKTOP.lock();
    s.state = SessionState::Active;
    s.last_tick = timer::ticks();
}

/// Ngắt kết nối phiên.
pub fn disconnect() {
    let mut s = REMOTE_DESKTOP.lock();
    s.state = SessionState::Disconnected;
    s.last_tick = timer::ticks();
}

/// Format ID thành chuỗi hiển thị (ví dụ: "123 456 789 012").
pub fn format_id_display(id: &[u8; 12]) -> [u8; 15] {
    let mut out = [b' '; 15];
    out[0..3].copy_from_slice(&id[0..3]);
    out[4..7].copy_from_slice(&id[3..6]);
    out[8..11].copy_from_slice(&id[6..9]);
    out[12..15].copy_from_slice(&id[9..12]);
    out
}

/// Vẽ khung ID/pass/IP LAN lên canvas (Giai đoạn 2).
/// Kích thước khung điều khiển từ xa (vẽ canh giữa màn hình).
const PANEL_W: usize = 320;
const PANEL_H: usize = 265;
const BTN_W: usize = 78;

/// Tính góc trên trái của panel để canh giữa màn hình (trên toàn bộ màn hình,
/// không bao gồm taskbar — panel luôn vẽ trên taskbar nếu overlap).
pub fn panel_position(screen_w: usize, screen_h: usize) -> (usize, usize) {
    (
        screen_w.saturating_sub(PANEL_W) / 2,
        screen_h.saturating_sub(PANEL_H) / 2,
    )
}

/// Tính toán vị trí hai nút "Sao chép" trong khung panel (deterministic, dùng chung
/// bởi `render_panel` và `handle_event`).
fn button_rects(panel: Rect) -> (Rect, Rect) {
    let pad = 16;
    let mut c = panel.inset(pad);
    let (_, rest) = c.split_top(18);
    c = rest; // nhãn ID
    let (_, rest) = c.split_top(30);
    c = rest; // hàng ID
    let (_, id_btn) = c.split_right(BTN_W);
    let (_, rest) = c.split_top(8);
    c = rest; // khoảng trống
    let (_, rest) = c.split_top(18);
    c = rest; // nhãn mật khẩu
    let (_, rest) = c.split_top(30);
    c = rest; // hàng mật khẩu
    let (_, pw_btn) = c.split_right(BTN_W);
    (id_btn, pw_btn)
}

/// Xử lý sự kiện chuột cho hai nút "Sao chép" trên panel điều khiển từ xa.
/// Trả `true` nếu cần vẽ lại panel (hover / nhấn / sao chép).
pub fn handle_event(event: InputEvent, screen_w: usize, screen_h: usize) -> bool {
    if !is_initialized() {
        return false;
    }
    let (x, y) = panel_position(screen_w, screen_h);
    let panel = Rect::new(x, y, PANEL_W, PANEL_H);
    let (id_btn, pw_btn) = button_rects(panel);

    let reset_states = || -> bool {
        let mut changed = false;
        let mut s = COPY_ID_STATE.lock();
        if *s != ButtonState::Normal {
            *s = ButtonState::Normal;
            changed = true;
        }
        drop(s);
        let mut s = COPY_PW_STATE.lock();
        if *s != ButtonState::Normal {
            *s = ButtonState::Normal;
            changed = true;
        }
        drop(s);
        changed
    };

    match event {
        InputEvent::MouseMove(mx, my) => {
            if !panel.contains(mx, my) {
                return reset_states();
            }
            let mut changed = false;
            let mut btn = Button::new(1, "", ButtonKind::Secondary);
            btn.set_state(*COPY_ID_STATE.lock());
            let out = btn.on_event(event, id_btn);
            *COPY_ID_STATE.lock() = btn.state;
            changed |= out.redraw;
            let mut btn = Button::new(2, "", ButtonKind::Secondary);
            btn.set_state(*COPY_PW_STATE.lock());
            let out = btn.on_event(event, pw_btn);
            *COPY_PW_STATE.lock() = btn.state;
            changed |= out.redraw;
            changed
        }
        InputEvent::MouseLeftClick(mx, my) => {
            if !panel.contains(mx, my) {
                return false;
            }
            let mut handled = false;
            let mut btn = Button::new(1, "", ButtonKind::Secondary);
            btn.set_state(*COPY_ID_STATE.lock());
            let out = btn.on_event(event, id_btn);
            *COPY_ID_STATE.lock() = btn.state;
            if out.event.is_some() {
                handle_copy(1);
                handled = true;
            }
            let mut btn = Button::new(2, "", ButtonKind::Secondary);
            btn.set_state(*COPY_PW_STATE.lock());
            let out = btn.on_event(event, pw_btn);
            *COPY_PW_STATE.lock() = btn.state;
            if out.event.is_some() {
                handle_copy(2);
                handled = true;
            }
            handled
        }
        InputEvent::MouseLeftUp(_, _) => {
            let mut changed = false;
            let mut btn = Button::new(1, "", ButtonKind::Secondary);
            btn.set_state(*COPY_ID_STATE.lock());
            let out = btn.on_event(event, id_btn);
            *COPY_ID_STATE.lock() = btn.state;
            changed |= out.redraw;
            let mut btn = Button::new(2, "", ButtonKind::Secondary);
            btn.set_state(*COPY_PW_STATE.lock());
            let out = btn.on_event(event, pw_btn);
            *COPY_PW_STATE.lock() = btn.state;
            changed |= out.redraw;
            changed
        }
        _ => false,
    }
}

/// Sao chép giá trị của nút `button_id` (1 = ID, 2 = mật khẩu) vào clipboard
/// và đánh dấu hiện thông báo "Đã sao chép" trong 1 giây.
fn handle_copy(button_id: u32) {
    let s = session();
    match button_id {
        1 => {
            let disp = format_id_display(&s.id);
            let value = core::str::from_utf8(&disp).unwrap_or("?");
            let _ = clipboard::set(value);
        }
        2 => {
            let value = core::str::from_utf8(&s.password[..s.password_len]).unwrap_or("?");
            let _ = clipboard::set(value);
        }
        _ => return,
    }
    drop(s);
    *LAST_COPY_TICK.lock() = timer::ticks();
}

/// Vẽ khung điều khiển từ xa (Easy Remote Desktop — Giai đoạn 2/3) bằng thư viện
/// `crate::ui` dùng chung. Thay thế vẽ tay `fill_rect` / `draw_border` vuông góc.
/// `sig_state` là trạng thái kết nối đến signaling server (Giai đoạn 3).
pub fn render_panel(
    canvas: &mut GuiCanvas,
    x: usize,
    y: usize,
    _w: usize,
    session: &RemoteDesktopSession,
    sig_state: crate::remote_signaling::SignalingState,
) {
    let panel = Rect::new(x, y, PANEL_W, PANEL_H);
    draw_panel(canvas, panel, SurfaceTone::Dark);

    let pad = 16;
    let mut c = panel.inset(pad);

    // ---------- ID của bạn ----------
    let (id_label, rest) = c.split_top(18);
    c = rest;
    canvas.draw_text_blend(id_label.x, id_label.y, i18n::tr("ID của bạn:"), theme::DLG_MUTED);

    let (id_row, rest) = c.split_top(30);
    c = rest;
    let (id_field, id_btn) = id_row.split_right(BTN_W);
    let id_disp = format_id_display(&session.id);
    let id_str = core::str::from_utf8(&id_disp).unwrap_or("?");
    draw_readonly_field(canvas, id_field, id_str, SurfaceTone::Dark);
    let mut id_button = Button::new(1, i18n::tr("Sao chép"), ButtonKind::Secondary);
    id_button.set_state(*COPY_ID_STATE.lock());
    id_button.render(canvas, id_btn);

    // ---------- Mật khẩu tạm thời ----------
    let (_, rest) = c.split_top(8);
    c = rest; // khoảng trống giữa hai hàng
    let (pw_label, rest) = c.split_top(18);
    c = rest;
    canvas.draw_text_blend(pw_label.x, pw_label.y, i18n::tr("Mật khẩu tạm thời:"), theme::DLG_MUTED);

    let (pw_row, rest) = c.split_top(30);
    c = rest;
    let (pw_field, pw_btn) = pw_row.split_right(BTN_W);
    let pw_str = core::str::from_utf8(&session.password[..session.password_len]).unwrap_or("?");
    draw_readonly_field(canvas, pw_field, pw_str, SurfaceTone::Dark);
    let mut pw_button = Button::new(2, i18n::tr("Sao chép"), ButtonKind::Secondary);
    pw_button.set_state(*COPY_PW_STATE.lock());
    pw_button.render(canvas, pw_btn);

    // ---------- Đường phân cách ----------
    let (_, rest) = c.split_top(8);
    c = rest;
    let (div, rest) = c.split_top(1);
    c = rest;
    canvas.fill_rect(div.x, div.y, div.w, 1, theme::DLG_DIVIDER);

    // ---------- IP LAN ----------
    let (ip_label, rest) = c.split_top(16);
    c = rest;
    canvas.draw_text_blend(ip_label.x, ip_label.y, i18n::tr("IP LAN:"), theme::DLG_MUTED);

    let (ip_value, _) = c.split_top(16);
    if session.ip_valid {
        let (ip_buf, ip_len) = format_ip(&session.ip);
        let ip_str = core::str::from_utf8(&ip_buf[..ip_len]).unwrap_or("0.0.0.0");
        canvas.draw_text_blend(ip_value.x, ip_value.y, ip_str, theme::DLG_TEXT);
    } else {
        canvas.draw_text_blend(ip_value.x, ip_value.y, i18n::tr("Chưa có mạng"), theme::DLG_TEXT);
    }

    // ---------- Trạng thái ----------
    let (status, _) = c.split_top(28);
    let (sig_text, sig_bg, sig_border, sig_fg) = match sig_state {
        crate::remote_signaling::SignalingState::Disconnected => (
            i18n::tr("Chưa kết nối signaling"),
            theme::DLG_FOOTER,
            theme::DLG_BORDER,
            theme::DLG_MUTED,
        ),
        crate::remote_signaling::SignalingState::Connecting => (
            i18n::tr("Đang kết nối signaling..."),
            theme::ICON_WARN_BG,
            theme::DLG_BORDER,
            theme::ICON_WARN_FG,
        ),
        crate::remote_signaling::SignalingState::Connected => (
            i18n::tr("Đã kết nối signaling"),
            theme::SUCCESS_PALE,
            theme::SUCCESS,
            theme::SUCCESS,
        ),
        crate::remote_signaling::SignalingState::Registered => (
            i18n::tr("Đã đăng ký ID phiên"),
            theme::SUCCESS_PALE,
            theme::SUCCESS,
            theme::SUCCESS,
        ),
    };
    draw_status_pill(canvas, status, sig_text, sig_bg, sig_border, sig_fg);

    // Thông báo tắt "Đã sao chép" hiện 1 giây sau khi nhấn nút.
    let copied = {
        let lc = LAST_COPY_TICK.lock();
        timer::ticks().saturating_sub(*lc) < 100
    };
    if copied {
        canvas.draw_text_blend(
            panel.x.saturating_add(pad),
            panel.y.saturating_add(panel.h).saturating_sub(16),
            i18n::tr("Đã sao chép"),
            theme::SUCCESS,
        );
    }
}

/// Format địa chỉ IPv4 thành mảng bytes trên stack (không dùng static mut).
fn format_ip(ip: &[u8; 4]) -> ([u8; 16], usize) {
    let mut buf = [0u8; 16];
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
                digits[d] = b'0' + (tmp % 10);
                tmp /= 10;
                d += 1;
            }
        }
        for k in (0..d).rev() {
            buf[n] = digits[k];
            n += 1;
        }
    }
    (buf, n)
}
