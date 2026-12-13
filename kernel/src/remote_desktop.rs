//! Module điều khiển từ xa (Easy Remote Desktop) cho Easy OS Installer — Giai đoạn 2.
//! Chạy trong kernel-side (Ring 0), tạo ID 12 số + mật khẩu phiên tạm thời.
//! Không ghi dữ liệu phiên vào disk. Kết nối signaling được để Giai đoạn 3.

use crate::canvas::GuiCanvas;
use crate::i18n;
use crate::network;
use crate::theme;
use crate::timer;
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
pub fn render_panel(
    canvas: &mut GuiCanvas,
    x: usize,
    y: usize,
    w: usize,
    session: &RemoteDesktopSession,
) {
    let pal_bg = theme::NEUTRAL_900;
    let pal_card = theme::NEUTRAL_800;
    let pal_border = theme::NEUTRAL_600;
    let pal_fg = theme::WHITE;
    let pal_sub = theme::NEUTRAL_400;
    let pal_accent = theme::ACCENT;

    const PANEL_H: usize = 204;

    // Vẽ card nền
    canvas.fill_rect(x, y, w, PANEL_H, pal_card);
    canvas.draw_border(x, y, w, PANEL_H, pal_border);

    let mut cy = y + 12;

    // Nhãn ID
    let label_id = i18n::tr("ID của bạn:");
    draw_text(canvas, x + 16, cy, label_id, pal_sub);
    cy += 20;

    // ID 12 số (format: 123 456 789 012)
    let id_disp = format_id_display(&session.id);
    let id_str = core::str::from_utf8(&id_disp).unwrap_or("?");
    canvas.fill_rect(x + 16, cy, w.saturating_sub(32), 24, pal_bg);
    canvas.draw_border(x + 16, cy, w.saturating_sub(32), 24, pal_accent);
    draw_text(canvas, x + 24, cy + 4, id_str, pal_fg);
    cy += 34;

    // Nhãn mật khẩu
    let label_pw = i18n::tr("Mật khẩu tạm thời:");
    draw_text(canvas, x + 16, cy, label_pw, pal_sub);
    cy += 20;

    // Mật khẩu
    let pw_str = core::str::from_utf8(&session.password[..session.password_len]).unwrap_or("?");
    canvas.fill_rect(x + 16, cy, w.saturating_sub(32), 24, pal_bg);
    canvas.draw_border(x + 16, cy, w.saturating_sub(32), 24, pal_accent);
    draw_text(canvas, x + 24, cy + 4, pw_str, pal_fg);
    cy += 34;

    // IP LAN
    let label_ip = i18n::tr("IP LAN:");
    draw_text(canvas, x + 16, cy, label_ip, pal_sub);
    cy += 16;

    if session.ip_valid {
        let (ip_buf, ip_len) = format_ip(&session.ip);
        let ip_str = core::str::from_utf8(&ip_buf[..ip_len]).unwrap_or("0.0.0.0");
        draw_text(canvas, x + 16, cy + 2, ip_str, pal_fg);
    } else {
        draw_text(canvas, x + 16, cy + 2, i18n::tr("Chưa có mạng"), pal_fg);
    }

    // Trạng thái
    cy += 22;
    let label_status = i18n::tr("Trạng thái:");
    draw_text(canvas, x + 16, cy, label_status, pal_sub);
    cy += 16;
    let status_text = match session.state {
        SessionState::Waiting => i18n::tr("Đang chờ kỹ sư kết nối..."),
        SessionState::Active => i18n::tr("Đang được điều khiển từ xa"),
        SessionState::Disconnected => i18n::tr("Đã ngắt kết nối"),
        SessionState::Disabled => i18n::tr("Chưa khởi tạo"),
    };
    let status_color = match session.state {
        SessionState::Waiting => theme::CAUTION,
        SessionState::Active => theme::SUCCESS,
        _ => theme::NEUTRAL_500,
    };
    draw_text(canvas, x + 16, cy + 2, status_text, status_color);
}

fn draw_text(canvas: &mut GuiCanvas, x: usize, y: usize, text: &str, color: (u8, u8, u8)) {
    canvas.draw_text_blend(x, y, text, color);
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
