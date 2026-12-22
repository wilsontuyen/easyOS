//! Module điều khiển từ xa (Easy Remote Desktop) cho Easy OS Installer — Giai đoạn 2.
//! Chạy trong kernel-side (Ring 0), tạo ID 12 số + mật khẩu phiên tạm thời.
//! Không ghi dữ liệu phiên vào disk. Kết nối signaling được để Giai đoạn 3.
//!
//! Cửa sổ điều khiển vẽ bằng `crate::ui::WindowFrame` (thanh tiêu đề + nút
//! Đóng / Thu nhỏ + kéo thả) thay vì thẻ nổi `draw_panel` như trước. Trạng
//! thái cửa sổ (vị trí, hiển thị, thu nhỏ, hover/pressed nút) được lưu trong
//! static `REMOTE_UI` dưới dạng giá trị `Copy` — các hàm vẽ/xử lý sự kiện
//! chụp snapshot rồi thả lock trước khi gọi module khác, tuân thủ quy tắc
//! "không giữ spin::Mutex trong suốt vẽ UI".

use crate::canvas::GuiCanvas;
use crate::clipboard;
use crate::i18n;
use crate::network;
use crate::ps2::{InputEvent, KeyEvent};
use crate::remote::session;
use crate::text;
use crate::theme;
use crate::timer;
use crate::ui::{
    Button, ButtonKind, ButtonState, Rect, SurfaceTone, TITLE_BAR_H, WindowChromeFlags,
    WindowFrame, WindowFrameEvent, WindowFrameLayout, WindowFrameState, draw_readonly_field,
    draw_status_pill,
};
use crate::ui::menu::{
    MenuBar, MenuBarEntry, MenuBarEvent, MenuBarState, MenuItem, MENU_BAR_H, PopupMenuState,
};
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
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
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
/// Lưu tách biệt khỏi `RemoteDesktopSession` vì đây là trạng thái giao diện,
/// không phải dữ liệu phiên.
static COPY_ID_STATE: Mutex<ButtonState> = Mutex::new(ButtonState::Normal);
static COPY_PW_STATE: Mutex<ButtonState> = Mutex::new(ButtonState::Normal);

/// Tick lần sao chép gần nhất (dùng để hiện thông báo "Đã sao chép" ngắn trong
/// cửa sổ). `None` khi chưa bao giờ sao chép — tránh hiện thông báo ngay khi
/// khởi động vì `timer::ticks()` gần 0.
static LAST_COPY_TICK: Mutex<Option<u64>> = Mutex::new(None);

/// Trạng thái cửa sổ hỗ trợ từ xa (giao diện, không phải dữ liệu phiên).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct RemoteDesktopUi {
    /// Vùng cửa sổ (bao gồm thanh tiêu đề).
    pub frame: Rect,
    /// Cửa sổ có đang hiển thị không.
    pub visible: bool,
    /// Cửa sổ đang thu nhỏ (vẫn giữ phiên signaling chạy nền).
    pub minimized: bool,
    /// Đã canh cửa sổ vào vị trí mặc định ít nhất một lần.
    pub placed: bool,
    /// Trạng thái nút điều khiển thanh tiêu đề (hover / pressed).
    pub chrome: WindowFrameState,
}

/// Trạng thái cửa sổ (snapshot giá trị, không giữ lock).
static REMOTE_UI: Mutex<RemoteDesktopUi> = Mutex::new(RemoteDesktopUi {
    frame: Rect::new(0, 0, WIN_W, WIN_H),
    visible: false,
    minimized: false,
    placed: false,
    chrome: WindowFrameState {
        hovered: None,
        pressed: None,
        maximized: false,
    },
});

/// Offset (x, y) từ con trỏ đến góc trên-trái cửa sổ trong khi đang kéo;
/// `None` nếu không kéo.
static REMOTE_DRAG: Mutex<Option<(usize, usize)>> = Mutex::new(None);

/// Trạng thái menu bar (dùng chung bởi `render_panel` và `handle_event`).
static REMOTE_MENU: Mutex<MenuBarState> = Mutex::new(MenuBarState {
    hovered: None,
    open_menu: None,
    popup: PopupMenuState {
        open: false,
        anchor_x: 0,
        anchor_y: 0,
        hovered: None,
    },
});

/// Trạng thái dialog nổi (Copy, không giữ lock khi vẽ UI).
/// `kind`: 1 = cài đặt máy chủ, 2 = giới thiệu.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct DlgState {
    open: bool,
    kind: u32,
    /// Ô nhập đang focus trong dialog Cài đặt máy chủ: 0 = Máy chủ, 1 = Cổng.
    active_field: u8,
    /// Văn bản nhập (máy chủ signaling, ASCII).
    buf: [u8; 128],
    buf_len: usize,
    /// Con trỏ trong buf (byte offset, ASCII only).
    cursor: usize,
    /// Văn bản nhập cổng signaling (chữ số ASCII, tối đa 5 chữ số: 1..=65535).
    port_buf: [u8; 8],
    port_len: usize,
    /// Con trỏ trong port_buf.
    port_cursor: usize,
    /// 0 = OK / Đồng ý, 1 = Hủy.
    selected: usize,
    confirmed: bool,
    cancelled: bool,
}

static REMOTE_DLG: Mutex<DlgState> = Mutex::new(DlgState {
    open: false,
    kind: 0,
    active_field: 0,
    buf: [0; 128],
    buf_len: 0,
    cursor: 0,
    port_buf: [0; 8],
    port_len: 0,
    port_cursor: 0,
    selected: 0,
    confirmed: false,
    cancelled: false,
});

/// ID mục menu.
const MENU_ID_SERVER_SETTINGS: u32 = 100;
const MENU_ID_ABOUT: u32 = 200;

/// Các mục trong popup "Tùy chọn".
const TUY_CHON_ITEMS: [MenuItem; 1] = [MenuItem::action(MENU_ID_SERVER_SETTINGS, "Cài đặt máy chủ")];

/// Các mục trong popup "Giúp".
const GIUP_ITEMS: [MenuItem; 1] = [MenuItem::action(MENU_ID_ABOUT, "Giới thiệu")];

/// Các mục trên menu bar.
const MENU_ENTRIES: [MenuBarEntry; 2] = [
    MenuBarEntry {
        label: "Tùy chọn",
        items: &TUY_CHON_ITEMS,
    },
    MenuBarEntry {
        label: "Giúp",
        items: &GIUP_ITEMS,
    },
];

/// Kích thước cửa sổ hỗ trợ từ xa: vừa khít nội dung + `TITLE_BAR_H`, padding
/// đối xứng `CONTENT_PAD` trên/trái/phải/dưới, không dư khoảng trống lớn ở đáy.
const WIN_W: usize = 360;
const BTN_W: usize = 92;
/// Ch rộng cột nhãn (IP LAN:, Server:) để cả hai hàng giá trị nằm ngang nhau.
const LABEL_W: usize = 70;
/// Lề padding đối xứng (trái / phải / trên / dưới) trong vùng nội dung cửa sổ.
const CONTENT_PAD: usize = 16;
// Tổng chiều cao các hàng + khoảng cách trong nội dung (không kể padding trên/dưới):
// 18(label ID) + 30(hàng ID) + 8 + 18(label MK) + 30(hàng MK) + 8 + 1(đường phân cách)
// + 20(hàng IP: nhãn+giá trị ngang hàng) + 20(hàng Server: nhãn+giá trị ngang hàng)
// + 6(khoảng cách) + 28(status đáy) = 187.
const CONTENT_ROWS_H: usize = 187;
/// Chiều cao cửa sổ = thanh tiêu đề + 2 viền + padding trên/dưới + các hàng nội dung + menu bar.
const WIN_H: usize = TITLE_BAR_H + 2 + 2 * CONTENT_PAD + CONTENT_ROWS_H + MENU_BAR_H; // 34 + 2 + 32 + 187 + 24 = 279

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
/// Tra MAX_EXT trước để không gọi `__cpuid` với leaf không được hỗ trợ
/// (gây lỗi lệnh `#UD` trên một số CPU).
fn cpu_brand() -> Option<[u8; 48]> {
    let max_ext = unsafe { core::arch::x86_64::__cpuid(0x8000_0000) }.eax;
    if max_ext < 0x8000_0004 {
        return None;
    }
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

/// Tạo ID 12 số từ phần cứng (danh sách MAC của tất cả card + CPU brand).
/// `macs`: danh sách MAC từ `network::all_macs()` (tối đa 4 MAC = 24 byte),
/// đã được lọc trùng và sắp xếp tăng dần, nên thứ tự truyền vào không ảnh hưởng.
/// Nếu `macs` rỗng, băm với `[0; 6]` + `cpu_brand` như cũ.
/// Không đưa tick vào hash, nên ID ổn định trên cùng 1 máy giữa các lần reboot.
fn generate_hardware_id(macs: &[[u8; 6]], cpu_brand: Option<[u8; 48]>) -> [u8; 12] {
    const MAX_MAC: usize = 4; // 4 MAC × 6 byte = 24 byte
    let mut data = [0u8; 96];
    let mut len = 0usize;

    if macs.is_empty() {
        data[..6].copy_from_slice(&[0u8; 6]);
        len = 6;
    } else {
        let n = macs.len().min(MAX_MAC);
        for m in &macs[..n] {
            data[len..len + 6].copy_from_slice(m);
            len += 6;
        }
    }
    if let Some(brand) = cpu_brand {
        data[len..len + 48].copy_from_slice(&brand);
        len += 48;
    }
    // data[len..] để toàn 0 — không còn dùng tick vào hash ID.
    let hash = fnv1a_64(&data[..len]);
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

/// Trả về trạng thái phiên hiện tại (không giữ lock).
pub fn state() -> SessionState {
    REMOTE_DESKTOP.lock().state
}

/// Khởi tạo phiên remote desktop cho Installer (gọi sau khi network::init).
/// Lock `REMOTE_DESKTOP` được thả *trước* khi gọi `remote_signaling::init()`
/// để tránh giữ spinlock xuyên module.
pub fn init() {
    let (mac, ip, ip_valid) = match network::status_detail() {
        Some((mac, Some((ip, _mask)), _, _)) => (mac, ip, ip != [0, 0, 0, 0]),
        Some((mac, None, _, _)) => (mac, [0, 0, 0, 0], false),
        None => ([0; 6], [0, 0, 0, 0], false),
    };

    let brand = cpu_brand(); // Đã dùng để vào hash ID
    let tick = timer::ticks(); // Giữ lại cho PRNG seed và last_tick, không vào hash ID.
    let id = {
        let (macs, mac_count) = network::all_macs();
        generate_hardware_id(&macs[..mac_count], brand)
    };

    // Trộn đủ 6 byte MAC vào seed PRNG (không chỉ 2 byte đầu).
    let mut rng = XorShift64::new(tick.wrapping_add(u64::from_le_bytes([
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5], 0, 0,
    ])));
    let pw = generate_session_password(&mut rng);

    let state = if ip_valid {
        SessionState::Waiting
    } else {
        SessionState::Disabled
    };

    {
        let mut session = REMOTE_DESKTOP.lock();
        session.id = id;
        session.password = [pw[0], pw[1], pw[2], pw[3], 0, 0, 0, 0];
        session.password_len = 4;
        session.ip = ip;
        session.ip_valid = ip_valid;
        session.mac = mac;
        session.state = state;
        session.last_tick = tick;
    } // <--- thả lock REMOTE_DESKTOP trước khi gọi module khác

    // Khởi tạo client signaling (Giai đoạn 3) — idempotent, chạy lần đầu tiên.
    // Không được gọi khi đang giữ lock REMOTE_DESKTOP (tránh deadlock Ring 0).
    crate::remote::signaling::init();

    // Khởi tạo module kênh TCP Relay (Giai đoạn 4A) — idempotent.
    crate::remote::session::init();

    let session = REMOTE_DESKTOP.lock();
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

/// Chụp ảnh dữ liệu phiên (giá trị `Copy`) — dùng để vẽ/in log mà không giữ
/// lock xuyên gọi canvas hay các module khác.
pub fn snapshot() -> RemoteDesktopSession {
    *REMOTE_DESKTOP.lock()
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

/// Hiện cửa sổ hỗ trợ từ xa (hoặc khôi phục nếu đang thu nhỏ), đưa lên trên
/// cùng. Không tạo lại phiên/ID/mật khẩu.
pub fn show() {
    let mut ui = REMOTE_UI.lock();
    ui.visible = true;
    ui.minimized = false;
}

/// Ẩn cửa sổ khỏi màn hình và Taskbar; phiên signaling vẫn chạy nền (đóng
/// hoàn toàn gọi `disconnect()` từ bên ngoài khi cần).
pub fn hide() {
    // Đóng menu bar và dialog khi ẩn cửa sổ, tránh popup/dialog còn dính trên màn hình.
    REMOTE_MENU.lock().close();
    REMOTE_DLG.lock().open = false;

    // Reset trạng thái nút điều khiển và hủy kéo khi ẩn cửa sổ,
    // tránh nút bị kẹt Hover / Pressed và con trỏ vẫn dính kéo.
    *REMOTE_DRAG.lock() = None;
    let mut ui = REMOTE_UI.lock();
    ui.visible = false;
    ui.minimized = false;
    ui.chrome.hovered = None;
    ui.chrome.pressed = None;
}

/// Cửa sổ có đang hiển thị không.
pub fn is_visible() -> bool {
    REMOTE_UI.lock().visible
}

/// Cửa sổ đang thu nhỏ không.
pub fn is_minimized() -> bool {
    REMOTE_UI.lock().minimized
}

/// Đang trong quá trình kéo thả cửa sổ không.
pub fn is_dragging() -> bool {
    REMOTE_DRAG.lock().is_some()
}

/// Cửa sổ có menu popup hoặc dialog nổi (vẽ tràn ra ngoài `ui.frame`) không.
pub fn has_overlay() -> bool {
    REMOTE_MENU.lock().is_open() || REMOTE_DLG.lock().open
}

/// Vùng cửa sổ hiện tại (snapshot).
pub fn frame_rect() -> Rect {
    REMOTE_UI.lock().frame
}

/// Canh cửa sổ giữa màn hình logic lần đầu tiên hiển thị.
/// Idempotent: chỉ canh khi cửa sổ chưa từng được đặt vị trí.
pub fn place_centered(screen_w: usize, screen_h: usize) {
    let mut ui = REMOTE_UI.lock();
    if !ui.placed {
        let (x, y) = panel_position(screen_w, screen_h);
        ui.frame.x = x;
        ui.frame.y = y;
        ui.placed = true;
    }
}

/// Chụp toàn bộ trạng thái giao diện cửa sổ (giá trị `Copy`).
pub fn ui_snapshot() -> RemoteDesktopUi {
    *REMOTE_UI.lock()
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

/// Vị trí mặc định của cửa sổ: canh giữa màn hình logic.
pub fn panel_position(screen_w: usize, screen_h: usize) -> (usize, usize) {
    (
        screen_w.saturating_sub(WIN_W) / 2,
        screen_h.saturating_sub(WIN_H) / 2,
    )
}

/// Chia một hàng `[trường giá trị][khoảng 8px][nút BTN_W]` (nút bám lề phải).
/// Trả về (vùng ô giá trị, vùng nút "Sao chép"). Khoảng 8px nằm GIỮA ô và nút,
/// không dính sát, và nút luôn bám lề phải của hàng.
fn split_copy_row(row: Rect) -> (Rect, Rect) {
    let (field_area, btn_area) = row.split_right(BTN_W + 8);
    let (_gap, btn) = btn_area.split_right(BTN_W);
    (field_area, btn)
}

/// Vùng nội dung bên dưới menu bar (đã trừ padding). Dùng chung bởi
/// `render_panel` (vẽ các trường) và `copy_button_rects` (hit-test nút).
/// Trả về vùng menu bar (tràn ngang ngay dưới thanh tiêu đề, KHÔNG inset).
fn menu_bar_rect(layout: &WindowFrameLayout) -> Rect {
    let (bar, _) = layout.content.split_top(MENU_BAR_H);
    bar
}

/// Trả về vùng nội dung nằm bên dưới menu bar, đã inset đối xứng.
fn content_below_menu(layout: &WindowFrameLayout) -> Rect {
    let (_, body) = layout.content.split_top(MENU_BAR_H); // bỏ qua menu bar
    body.inset(CONTENT_PAD)
}

/// Tính toán vị trí hai nút "Sao chép" trong vùng nội dung (deterministic, dùng
/// chung bởi `render_panel` và `handle_event`).
fn copy_button_rects(layout: &WindowFrameLayout) -> (Rect, Rect) {
    let mut c = content_below_menu(layout);
    let (_, rest) = c.split_top(18);
    c = rest; // nhãn ID
    let (id_row, rest) = c.split_top(30);
    c = rest; // hàng ID
    let (_, id_btn) = split_copy_row(id_row); // nút tách từ chính id_row, không từ phần dư c
    let (_, rest) = c.split_top(8);
    c = rest; // khoảng trống giữa hai hàng
    let (_, rest) = c.split_top(18);
    c = rest; // nhãn mật khẩu (phải khớp 100% với render_panel)
    let (pw_row, _rest) = c.split_top(30);
    let (_, pw_btn) = split_copy_row(pw_row);
    (id_btn, pw_btn)
}

/// Khung dialog nổi (canh giữa màn hình; dialog Cài đặt máy chủ cao hơn để chứa thêm ô Cổng).
fn dlg_layout(kind: u32, screen_w: usize, screen_h: usize) -> Rect {
    let w = 520usize.min(screen_w.saturating_sub(32));
    let target_h = if kind == 1 { 290usize } else { 220usize };
    let h = target_h.min(screen_h.saturating_sub(32));
    Rect::new(
        screen_w.saturating_sub(w) / 2,
        screen_h.saturating_sub(h) / 2,
        w,
        h,
    )
}

/// Tọa độ 2 ô nhập (Máy chủ, Cổng) trong dialog `kind == 1`, dùng chung cho vẽ và hit-test chuột.
fn dlg_input_rects(dlg_rect: Rect) -> (Rect, Rect) {
    let box_h = 30usize;
    let server_w = dlg_rect.w.saturating_sub(48);
    let port_w = 140usize.min(server_w);
    let server_rect = Rect::new(dlg_rect.x + 24, dlg_rect.y + 94, server_w, box_h);
    let port_rect = Rect::new(dlg_rect.x + 24, dlg_rect.y + 170, port_w, box_h);
    (server_rect, port_rect)
}

/// Tìm vị trí con trỏ ASCII gần tọa độ click `mx` nhất bên trong ô nhập bắt đầu chữ tại `text_x`.
fn hit_test_ascii_cursor(bytes: &[u8], text_x: usize, mx: usize) -> usize {
    let Ok(s) = core::str::from_utf8(bytes) else {
        return bytes.len();
    };
    if mx <= text_x {
        return 0;
    }
    let rel = mx - text_x;
    let mut best_idx = 0usize;
    let mut best_dist = rel;
    for i in 1..=s.len() {
        let w = GuiCanvas::text_width(&s[..i]);
        let dist = if rel >= w { rel - w } else { w - rel };
        if dist <= best_dist {
            best_dist = dist;
            best_idx = i;
        }
    }
    best_idx
}

/// Chuyển cổng `u16` sang chuỗi thập phân ASCII vào mảng 8 byte.
fn format_u16_ascii(mut val: u16, out: &mut [u8; 8]) -> usize {
    if val == 0 {
        out[0] = b'0';
        return 1;
    }
    let mut tmp = [0u8; 5];
    let mut n = 0usize;
    while val > 0 {
        tmp[n] = b'0' + (val % 10) as u8;
        val /= 10;
        n += 1;
    }
    for i in 0..n {
        out[i] = tmp[n - 1 - i];
    }
    n
}

/// Đọc số cổng hợp lệ `1..=65535` từ chuỗi ASCII; trả `None` nếu trống hoặc ngoài phạm vi.
fn parse_port_ascii(bytes: &[u8]) -> Option<u16> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: u32 = 0;
    let mut any = false;
    for &b in bytes {
        if b == b' ' {
            continue;
        }
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.saturating_mul(10).saturating_add((b - b'0') as u32);
        if acc > 65535 {
            return None;
        }
        any = true;
    }
    if any && acc >= 1 {
        Some(acc as u16)
    } else {
        None
    }
}

/// Tính toán vị trí nút OK / Hủy của dialog. Trả (ok_rect, cancel_rect_opt)
/// dùng chung cho `dlg_buttons()` (vẽ) và `dlg_handle_event()` (hit-test).
/// `show_cancel = false` chỉ có nút OK sát phải (dùng cho dialog Giới thiệu).
fn dlg_button_rects(rect: Rect, show_cancel: bool) -> (Rect, Option<Rect>) {
    let btn_w = 96usize;
    let btn_h = 32usize;
    let gap = 10usize;
    let total_w = if show_cancel { btn_w * 2 + gap } else { btn_w };
    let start_x = rect.x + rect.w.saturating_sub(24).saturating_sub(total_w);
    let btn_y = rect.y + rect.h.saturating_sub(24).saturating_sub(btn_h);
    let ok_rect = Rect::new(start_x, btn_y, btn_w, btn_h);
    let cancel_rect = if show_cancel {
        Some(Rect::new(start_x + btn_w + gap, btn_y, btn_w, btn_h))
    } else {
        None
    };
    (ok_rect, cancel_rect)
}

/// Vẽ nút OK / Hủy của dialog. Trả (ok_rect, cancel_rect_opt) dùng cho hit-test.
/// `show_cancel` = false chỉ vẽ nút OK (dùng cho dialog Giới thiệu).
fn dlg_buttons(
    canvas: &mut GuiCanvas,
    x: usize,
    y: usize,
    w: usize,
    h: usize,
    selected: usize,
    show_cancel: bool,
) -> (Rect, Option<Rect>) {
    let rect = Rect::new(x, y, w, h);
    let (ok_rect, cancel_rect) = dlg_button_rects(rect, show_cancel);
    let buttons: &[(Rect, &str, bool)] = if show_cancel {
        &[
            (ok_rect, i18n::tr("OK"), selected == 0),
            (cancel_rect.unwrap(), i18n::tr("Hủy"), selected == 1),
        ]
    } else {
        &[(ok_rect, i18n::tr("OK"), selected == 0)]
    };
    for (rect, label, focused) in buttons.iter() {
        let bg = if *focused { theme::BTN_PRIMARY } else { theme::BTN_SECONDARY };
        let fg = if *focused { theme::WHITE } else { theme::DLG_TEXT };
        canvas.fill_round_rect(rect.x, rect.y, rect.w, rect.h, theme::RADIUS_CONTROL, bg);
        canvas.stroke_round_rect(rect.x, rect.y, rect.w, rect.h, theme::RADIUS_CONTROL, theme::NEUTRAL_600);
        let tw = GuiCanvas::text_width(label);
        canvas.draw_text(
            rect.x + (rect.w.saturating_sub(tw)) / 2,
            rect.y + (rect.h.saturating_sub(text::FONT_HEIGHT)) / 2,
            label,
            fg,
            bg,
        );
    }
    (ok_rect, cancel_rect)
}

/// Xử lý sự kiện cho dialog nổi. Trả `(consumed, redraw)`: consumed = sự kiện
/// đã bị chặn (không lọt xuống cửa sổ nền), redraw = cần vẽ lại giao diện.
/// Khi dialog mở, `MouseMove` trả `(true, false)` để chặn chuột nhưng không
/// gây vẽ lại thừa mỗi pixel.
fn dlg_handle_event(event: InputEvent, screen_w: usize, screen_h: usize) -> (bool, bool) {
    let mut dlg = REMOTE_DLG.lock();
    if !dlg.open {
        return (false, false);
    }
    let mut redraw = false;

    match event {
        InputEvent::Key(KeyEvent::Esc) => {
            dlg.cancelled = true;
            dlg.open = false;
            redraw = true;
        }
        InputEvent::Key(KeyEvent::Enter) => {
            if dlg.selected == 0 {
                dlg.confirmed = true;
            }
            dlg.open = false;
            redraw = true;
        }
        InputEvent::Key(KeyEvent::Char('\t')) => {
            if dlg.kind == 1 {
                // Chuyển qua lại giữa ô Máy chủ (0) và ô Cổng (1).
                dlg.active_field = 1 - dlg.active_field;
                dlg.selected = 0;
            }
            redraw = true;
        }
        InputEvent::Key(KeyEvent::Up) | InputEvent::Key(KeyEvent::Down) => {
            if dlg.kind == 1 {
                dlg.active_field = 1 - dlg.active_field;
                dlg.selected = 0;
            }
            redraw = true;
        }
        InputEvent::Key(KeyEvent::Home) => {
            if dlg.kind == 1 {
                if dlg.active_field == 0 {
                    dlg.cursor = 0;
                } else {
                    dlg.port_cursor = 0;
                }
            }
            redraw = true;
        }
        InputEvent::Key(KeyEvent::End) => {
            if dlg.kind == 1 {
                if dlg.active_field == 0 {
                    dlg.cursor = dlg.buf_len;
                } else {
                    dlg.port_cursor = dlg.port_len;
                }
            }
            redraw = true;
        }
        InputEvent::Key(KeyEvent::Left) => {
            if dlg.kind == 1 {
                if dlg.active_field == 0 {
                    if dlg.cursor > 0 {
                        dlg.cursor -= 1;
                    }
                } else if dlg.port_cursor > 0 {
                    dlg.port_cursor -= 1;
                }
            }
            redraw = true;
        }
        InputEvent::Key(KeyEvent::Right) => {
            if dlg.kind == 1 {
                if dlg.active_field == 0 {
                    if dlg.cursor < dlg.buf_len {
                        dlg.cursor += 1;
                    }
                } else if dlg.port_cursor < dlg.port_len {
                    dlg.port_cursor += 1;
                }
            }
            redraw = true;
        }
        InputEvent::Key(KeyEvent::Backspace) => {
            if dlg.kind == 1 {
                if dlg.active_field == 0 {
                    if dlg.cursor > 0 && dlg.buf_len > 0 {
                        let cursor = dlg.cursor;
                        let cut = cursor - 1;
                        let n = dlg.buf_len - cursor;
                        for i in 0..n {
                            let src = dlg.buf[cursor + i];
                            dlg.buf[cut + i] = src;
                        }
                        dlg.buf_len -= 1;
                        dlg.cursor = cut;
                    }
                } else if dlg.port_cursor > 0 && dlg.port_len > 0 {
                    let cursor = dlg.port_cursor;
                    let cut = cursor - 1;
                    let n = dlg.port_len - cursor;
                    for i in 0..n {
                        let src = dlg.port_buf[cursor + i];
                        dlg.port_buf[cut + i] = src;
                    }
                    dlg.port_len -= 1;
                    dlg.port_cursor = cut;
                }
            }
            redraw = true;
        }
        InputEvent::Key(KeyEvent::Delete) => {
            if dlg.kind == 1 {
                if dlg.active_field == 0 {
                    if dlg.cursor < dlg.buf_len {
                        let cursor = dlg.cursor;
                        let n = dlg.buf_len - cursor - 1;
                        for i in 0..n {
                            let src = dlg.buf[cursor + 1 + i];
                            dlg.buf[cursor + i] = src;
                        }
                        dlg.buf_len -= 1;
                    }
                } else if dlg.port_cursor < dlg.port_len {
                    let cursor = dlg.port_cursor;
                    let n = dlg.port_len - cursor - 1;
                    for i in 0..n {
                        let src = dlg.port_buf[cursor + 1 + i];
                        dlg.port_buf[cursor + i] = src;
                    }
                    dlg.port_len -= 1;
                }
            }
            redraw = true;
        }
        InputEvent::Key(KeyEvent::Char(c)) => {
            if dlg.kind == 1 && c.is_ascii() && !c.is_control() {
                let b = c as u8;
                if dlg.active_field == 0 {
                    if (0x20..=0x7E).contains(&b) && dlg.buf_len < 128 {
                        let buf_len = dlg.buf_len;
                        let cursor = dlg.cursor;
                        for i in (cursor..buf_len).rev() {
                            dlg.buf[i + 1] = dlg.buf[i];
                        }
                        dlg.buf[cursor] = b;
                        dlg.buf_len = buf_len + 1;
                        dlg.cursor = cursor + 1;
                    }
                } else if b.is_ascii_digit() && dlg.port_len < 5 {
                    let port_len = dlg.port_len;
                    let cursor = dlg.port_cursor;
                    for i in (cursor..port_len).rev() {
                        dlg.port_buf[i + 1] = dlg.port_buf[i];
                    }
                    dlg.port_buf[cursor] = b;
                    dlg.port_len = port_len + 1;
                    dlg.port_cursor = cursor + 1;
                }
            }
            redraw = true;
        }
        InputEvent::MouseLeftClick(mx, my) => {
            let dlg_rect = dlg_layout(dlg.kind, screen_w, screen_h);
            if !dlg_rect.contains(mx, my) {
                dlg.cancelled = true;
                dlg.open = false;
                redraw = true;
                return (true, redraw);
            }
            if dlg.kind == 1 {
                let (server_rect, port_rect) = dlg_input_rects(dlg_rect);
                if server_rect.contains(mx, my) {
                    dlg.active_field = 0;
                    dlg.selected = 0;
                    let len = dlg.buf_len;
                    dlg.cursor = hit_test_ascii_cursor(&dlg.buf[..len], server_rect.x + 8, mx);
                    return (true, true);
                }
                if port_rect.contains(mx, my) {
                    dlg.active_field = 1;
                    dlg.selected = 0;
                    let len = dlg.port_len;
                    dlg.port_cursor = hit_test_ascii_cursor(&dlg.port_buf[..len], port_rect.x + 8, mx);
                    return (true, true);
                }
            }
            let (_ok_rect, cancel_rect) = dlg_button_rects(dlg_rect, dlg.kind == 1);
            if let Some(cancel_r) = cancel_rect {
                if cancel_r.contains(mx, my) {
                    dlg.cancelled = true;
                    dlg.open = false;
                    redraw = true;
                    return (true, redraw);
                }
            }
            // OK button is always the first/only button; check its rect.
            let ok_rect = dlg_button_rects(dlg_rect, dlg.kind == 1).0;
            if ok_rect.contains(mx, my) {
                dlg.confirmed = true;
                dlg.open = false;
                redraw = true;
            }
            return (true, redraw);
        }
        InputEvent::MouseMove(_, _) => {
            // Modal: consume chuột khi dialog mở, nhưng không cần vẽ lại.
            return (true, false);
        }
        _ => {
            // Dialog modal: consume mọi sự kiện không nhận diện để chặn cửa sổ phía sau.
            redraw = true;
        }
    }

    // `dlg` là `MutexGuard`, việc thay đổi qua `dlg` đã ghi lại vào static.
    // Không cần gán lại.
    (true, redraw)
}

/// Vẽ dialog nổi lên giữa màn hình. Caller chụp snapshot `DlgState` trước khi gọi
/// để không giữ spin::Mutex trong suốt vẽ UI.
fn dlg_render(canvas: &mut GuiCanvas, dlg: DlgState, screen_w: usize, screen_h: usize) {
    if !dlg.open {
        return;
    }
    let rect = dlg_layout(dlg.kind, screen_w, screen_h);
    let (x, y, w, h) = (rect.x, rect.y, rect.w, rect.h);

    canvas.fill_rect(x, y, w, h, theme::DLG_SURFACE);
    canvas.draw_border(x, y, w, h, theme::DLG_BORDER);
    canvas.fill_rect(x, y, w, 46, theme::DLG_FOOTER);

    if dlg.kind == 1 {
        // ---------- Cài đặt máy chủ ----------
        canvas.draw_text_clipped(x + 24, y + 12, i18n::tr("Cài đặt máy chủ"), theme::DLG_TEXT, theme::DLG_FOOTER, w.saturating_sub(48));
        let (server_rect, port_rect) = dlg_input_rects(rect);

        // 1. Ô nhập Máy chủ signaling
        canvas.draw_text_clipped(
            x + 24,
            y + 66,
            i18n::tr("Nhập máy chủ signaling (cách nhau bằng dấu phẩy):"),
            theme::DLG_MUTED,
            theme::DLG_SURFACE,
            w.saturating_sub(48),
        );
        let srv_stroke = if dlg.active_field == 0 {
            theme::ACCENT
        } else {
            theme::CONTROL_STROKE
        };
        canvas.fill_rect(server_rect.x, server_rect.y, server_rect.w, server_rect.h, theme::NEUTRAL_100);
        canvas.draw_border(server_rect.x, server_rect.y, server_rect.w, server_rect.h, srv_stroke);
        let text = core::str::from_utf8(&dlg.buf[..dlg.buf_len]).unwrap_or("");
        canvas.draw_text_clipped(
            server_rect.x + 8,
            server_rect.y + 7,
            text,
            theme::NEUTRAL_900,
            theme::NEUTRAL_100,
            server_rect.w.saturating_sub(16),
        );
        if dlg.active_field == 0 {
            let cursor_x = server_rect.x + 8 + GuiCanvas::text_width(&text[..dlg.cursor.min(text.len())]);
            if cursor_x < server_rect.x + server_rect.w - 4 {
                canvas.fill_rect(cursor_x, server_rect.y + 6, 1, 18, theme::ACCENT);
            }
        }

        // 2. Ô nhập Cổng
        canvas.draw_text_clipped(
            x + 24,
            y + 142,
            i18n::tr("Cổng:"),
            theme::DLG_MUTED,
            theme::DLG_SURFACE,
            w.saturating_sub(48),
        );
        let port_stroke = if dlg.active_field == 1 {
            theme::ACCENT
        } else {
            theme::CONTROL_STROKE
        };
        canvas.fill_rect(port_rect.x, port_rect.y, port_rect.w, port_rect.h, theme::NEUTRAL_100);
        canvas.draw_border(port_rect.x, port_rect.y, port_rect.w, port_rect.h, port_stroke);
        let port_text = core::str::from_utf8(&dlg.port_buf[..dlg.port_len]).unwrap_or("");
        canvas.draw_text_clipped(
            port_rect.x + 8,
            port_rect.y + 7,
            port_text,
            theme::NEUTRAL_900,
            theme::NEUTRAL_100,
            port_rect.w.saturating_sub(16),
        );
        if dlg.active_field == 1 {
            let pcursor_x =
                port_rect.x + 8 + GuiCanvas::text_width(&port_text[..dlg.port_cursor.min(port_text.len())]);
            if pcursor_x < port_rect.x + port_rect.w - 4 {
                canvas.fill_rect(pcursor_x, port_rect.y + 6, 1, 18, theme::ACCENT);
            }
        }

        // Nút OK / Hủy.
        dlg_buttons(canvas, x, y, w, h, dlg.selected, true);
    } else {
        // ---------- Giới thiệu ----------
        canvas.draw_text_clipped(x + 24, y + 12, i18n::tr("Giới thiệu"), theme::DLG_TEXT, theme::DLG_FOOTER, w.saturating_sub(48));
        canvas.draw_text_clipped(
            x + 24,
            y + 72,
            i18n::tr("Easy Remote Desktop — Hỗ trợ từ xa"),
            theme::DLG_TEXT,
            theme::DLG_SURFACE,
            w.saturating_sub(48),
        );
        canvas.draw_text_clipped(
            x + 24,
            y + 100,
            i18n::tr("Liên hệ: Mr. Tuyền - 0941 261 771"),
            theme::DLG_MUTED,
            theme::DLG_SURFACE,
            w.saturating_sub(48),
        );
        // Nút OK duy nhất (dùng selected=0).
        dlg_buttons(canvas, x, y, w, h, 0, false);
    }
}

/// Sao chép giá trị của nút `button_id` (1 = ID, 2 = mật khẩu) vào clipboard
/// và đánh dấu hiện thông báo "Đã sao chép" trong 1 giây.
fn handle_copy(button_id: u32) {
    let s = snapshot(); // lock REMOTE_DESKTOP chỉ trong thời gian chụp giá trị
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
    *LAST_COPY_TICK.lock() = Some(timer::ticks());
}

/// Xử lý nhấn hai nút "Sao chép" trong vùng nội dung. Trả `true` nếu một nút
/// được kích hoạt.
fn handle_copy_click(event: InputEvent, layout: &WindowFrameLayout) -> bool {
    let (id_btn, pw_btn) = copy_button_rects(layout);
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

/// Cập nhật trạng thái hover của hai nút "Sao chép" theo sự kiện chuột;
/// trả `true` nếu trạng thái nút thay đổi (cần vẽ lại).
fn update_copy_button_hover(event: InputEvent, layout: &WindowFrameLayout) -> bool {
    let (id_btn, pw_btn) = copy_button_rects(layout);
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

/// Thả trạng thái nhấn của hai nút "Sao chép" sau sự kiện `MouseLeftUp`.
fn release_copy_buttons(mx: usize, my: usize, layout: &WindowFrameLayout) -> bool {
    let (id_btn, pw_btn) = copy_button_rects(layout);
    let mut changed = false;
    let mut btn = Button::new(1, "", ButtonKind::Secondary);
    btn.set_state(*COPY_ID_STATE.lock());
    let out = btn.on_event(InputEvent::MouseLeftUp(mx, my), id_btn);
    *COPY_ID_STATE.lock() = btn.state;
    changed |= out.redraw;
    let mut btn = Button::new(2, "", ButtonKind::Secondary);
    btn.set_state(*COPY_PW_STATE.lock());
    let out = btn.on_event(InputEvent::MouseLeftUp(mx, my), pw_btn);
    *COPY_PW_STATE.lock() = btn.state;
    changed |= out.redraw;
    changed
}

/// Xử lý sự kiện khi một mục menu bar được kích hoạt: mở dialog tương ứng.
fn handle_menu_triggered(
    id: u32,
    frame: Rect,
    minimized: bool,
    chrome: WindowFrameState,
    visible: bool,
    placed: bool,
) -> bool {
    match id {
        MENU_ID_SERVER_SETTINGS => {
            // Mở dialog cài đặt máy chủ với giá trị máy chủ và biến cổng SERVER_PORT hiện tại.
            let (srv_buf, srv_len) = crate::remote::signaling::servers_raw();
            let cur_port = crate::remote::signaling::configured_port();
            let text = core::str::from_utf8(&srv_buf[..srv_len]).unwrap_or("");
            let mut dlg = REMOTE_DLG.lock();
            dlg.open = true;
            dlg.kind = 1;
            dlg.active_field = 0;
            dlg.confirmed = false;
            dlg.cancelled = false;
            dlg.selected = 0;
            let bytes = text.as_bytes();
            let n = bytes.len().min(128);
            dlg.buf[..n].copy_from_slice(&bytes[..n]);
            dlg.buf_len = n;
            dlg.cursor = n;
            let pn = format_u16_ascii(cur_port, &mut dlg.port_buf);
            dlg.port_len = pn;
            dlg.port_cursor = pn;
            drop(dlg);
            commit_ui(frame, minimized, chrome, visible, placed);
            true
        }
        MENU_ID_ABOUT => {
            let mut dlg = REMOTE_DLG.lock();
            dlg.open = true;
            dlg.kind = 2;
            dlg.confirmed = false;
            dlg.cancelled = false;
            dlg.selected = 0;
            dlg.buf_len = 0;
            dlg.cursor = 0;
            drop(dlg);
            commit_ui(frame, minimized, chrome, visible, placed);
            true
        }
        _ => {
            commit_ui(frame, minimized, chrome, visible, placed);
            false
        }
    }
}
fn commit_ui(frame: Rect, minimized: bool, chrome: WindowFrameState, visible: bool, placed: bool) {
    let mut ui = REMOTE_UI.lock();
    ui.frame = frame;
    ui.minimized = minimized;
    ui.chrome = chrome;
    ui.visible = visible;
    ui.placed = placed;
}

/// Xử lý sự kiện chuột cho cửa sổ hỗ trợ từ xa (thanh tiêu đề + hai nút
/// "Sao chép" nội dung). Trả `true` nếu cần vẽ lại cửa sổ.
///
/// `frame` dùng cho cả `render` và `handle_event` (mọi hit-test nút điều
/// khiển / Content đều tính từ cùng một `Rect`, tránh sai vùng bấm).
pub fn handle_event(event: InputEvent, screen_w: usize, screen_h: usize) -> bool {
    if !is_initialized() {
        return false;
    }

    // Chụp snapshot trạng thái cửa sổ; lock thả ngay để không giữ xuyên
    // gọi `WindowFrame` (pure) hay module khác.
    let (mut frame, visible, mut minimized, mut chrome, mut placed) = {
        let ui = REMOTE_UI.lock();
        (
            ui.frame,
            ui.visible,
            ui.minimized,
            ui.chrome,
            ui.placed,
        )
    };
    if !visible {
        return false;
    }

    // Nếu dialog đang mở, ưu tiên xử lý sự kiện cho dialog (chặn cả cửa sổ).
    {
        let (dlg_consumed, dlg_redraw) = dlg_handle_event(event, screen_w, screen_h);
        if dlg_consumed {
            // Áp dụng kết quả dialog sau khi thoát khóa (tránh nested lock).
            let dlg = *REMOTE_DLG.lock();
            if dlg.confirmed && dlg.kind == 1 {
                // Áp dụng danh sách máy chủ mới và gán cổng vào biến SERVER_PORT trong remote_signaling.
                let text = core::str::from_utf8(&dlg.buf[..dlg.buf_len]).unwrap_or("");
                let new_port = parse_port_ascii(&dlg.port_buf[..dlg.port_len])
                    .unwrap_or_else(crate::remote::signaling::configured_port);
                crate::remote::signaling::set_servers_and_port(text, new_port);
            }
            // Tra dlg_redraw thay vi return true cứng: MouseMove khi dialog mo
            // chi consume chuot (tra false), khong gui can redraw moi pixel.
            return dlg_redraw;
        }
    }

    // Lần đầu hiển thị: canh giữa màn hình.
    if !placed {
        let (x, y) = panel_position(screen_w, screen_h);
        frame.x = x;
        frame.y = y;
        placed = true;
    }
    // Giữ cửa sổ trong giới hạn màn hình (sau khi đổi độ phân giải, v.v.).
    frame.x = frame.x.min(screen_w.saturating_sub(frame.w));
    frame.y = frame.y.min(screen_h.saturating_sub(frame.h));

    let flags = WindowChromeFlags::tool_window();

    match event {
        InputEvent::MouseMove(mx, my) => {
            // Đang kéo cửa sổ: dịch theo con trỏ, clamp trong màn hình.
            {
                let drag = REMOTE_DRAG.lock();
                if let Some((ox, oy)) = drag.as_ref() {
                    let offset = (*ox, *oy); // copy ra, rồi thả lock REMOTE_DRAG
                    drop(drag);
                    let mut ui = REMOTE_UI.lock();
                    let nx = mx.saturating_sub(offset.0).min(screen_w.saturating_sub(frame.w));
                    let ny = my.saturating_sub(offset.1).min(screen_h.saturating_sub(frame.h));
                    // Chỉ vẽ lại khi cửa sổ thực sự dịch vị trí. Kéo đụng mép màn
                    // hình mà vị trí không đổi thì trả false để tránh vẽ lại thừa
                    // mỗi pixel (không để lại vệt chồng lấp trên nền Desktop).
                    if nx != ui.frame.x || ny != ui.frame.y {
                        ui.frame.x = nx;
                        ui.frame.y = ny;
                        drop(ui);
                        return true;
                    }
                    drop(ui);
                    return false;
                }
            }

            if !minimized {
                let mut changed = false;
                let layout = WindowFrame::layout(frame, flags);
                // Menu bar nằm ngay dưới thanh tiêu đề.
                let menu_bar_rect = menu_bar_rect(&layout);

                let mut menu_state = *REMOTE_MENU.lock();
                let res = MenuBar::on_event(
                    event,
                    menu_bar_rect,
                    &MENU_ENTRIES,
                    &mut menu_state,
                    screen_w,
                    screen_h,
                );
                *REMOTE_MENU.lock() = menu_state;
                match res.event {
                    MenuBarEvent::Triggered(id) => {
                        commit_ui(frame, minimized, chrome, visible, placed);
                        return handle_menu_triggered(id, frame, minimized, chrome, visible, placed);
                    }
                    _ => {}
                }
                // Chi return true khi MenuBar thuc sua thay doi hien thi (redraw).
                // Chi consume (hover nut) khong can ve lai toan bo panel.
                if res.redraw {
                    commit_ui(frame, minimized, chrome, visible, placed);
                    return true;
                }

                // Dùng WindowFrame::on_event để cập nhật hover nút điều khiển
                // thanh tiêu đề (không tự viết lại hit-test).
                let (_chrome_event, chrome_redraw) =
                    WindowFrame::on_event(event, frame, flags, &mut chrome);
                changed |= chrome_redraw;
                // Hover hai nút "Sao chép" trong nội dung.
                changed |= update_copy_button_hover(event, &layout);
                if changed {
                    commit_ui(frame, minimized, chrome, visible, placed);
                    return true;
                }
            }
            commit_ui(frame, minimized, chrome, visible, placed);
            false
        }
        InputEvent::MouseLeftClick(mx, my) => {
            if !minimized {
                let layout = WindowFrame::layout(frame, flags);
                // Menu bar nằm ngay dưới thanh tiêu đề.
                let menu_bar_rect = menu_bar_rect(&layout);

                let mut menu_state = *REMOTE_MENU.lock();
                let res = MenuBar::on_event(
                    event,
                    menu_bar_rect,
                    &MENU_ENTRIES,
                    &mut menu_state,
                    screen_w,
                    screen_h,
                );
                *REMOTE_MENU.lock() = menu_state;
                match res.event {
                    MenuBarEvent::Triggered(id) => {
                        commit_ui(frame, minimized, chrome, visible, placed);
                        return handle_menu_triggered(id, frame, minimized, chrome, visible, placed);
                    }
                    _ => {}
                }
                if res.consumed || res.redraw {
                    commit_ui(frame, minimized, chrome, visible, placed);
                    return true;
                }

                // Ưu tiên thanh tiêu đề: nút điều khiển / vùng kéo.
                let (chrome_event, _redraw) =
                    WindowFrame::on_event(event, frame, flags, &mut chrome);
                match chrome_event {
                    WindowFrameEvent::StartDrag(ox, oy) => {
                        *REMOTE_DRAG.lock() = Some((ox, oy));
                        commit_ui(frame, minimized, chrome, visible, placed);
                        return true;
                    }
                    WindowFrameEvent::Close => {
                        hide();
                        // Ngắt phiên nếu phiên chưa Active (kỹ sư đang điều
						// khiển thì giữ phiên chạy nền sau khi đóng cửa sổ).
                        if state() != SessionState::Active {
                            disconnect();
                        }
                        return true;
                    }
                    WindowFrameEvent::Minimize => {
                        minimized = true;
                        commit_ui(frame, minimized, chrome, visible, placed);
                        return true;
                    }
                    WindowFrameEvent::MaximizeToggle => {} // tool_window không có nút này
                    WindowFrameEvent::None => {}
                }
                // Hai nút "Sao chép" chỉ xử lý khi con trỏ nằm trong nội dung.
                if layout.content.contains(mx, my) && handle_copy_click(event, &layout) {
                    commit_ui(frame, minimized, chrome, visible, placed);
                    return true;
                }
            }
            commit_ui(frame, minimized, chrome, visible, placed);
            false
        }
        InputEvent::MouseLeftUp(mx, my) => {
            let mut changed = false;
            // Kết thúc kéo (nếu có).
            {
                let mut drag = REMOTE_DRAG.lock();
                if drag.is_some() {
                    *drag = None;
                    changed = true;
                }
            }
            if !minimized {
                if chrome.pressed.is_some() {
                    chrome.pressed = None;
                    changed = true;
                }
                let layout = WindowFrame::layout(frame, flags);
                // Luôn thả hai nút "Sao chép" cho dù thả chuột ngoài cửa sổ,
                // tránh nút bị kẹt trạng thái Pressed.
                changed |= release_copy_buttons(mx, my, &layout);
            }
            if changed {
                commit_ui(frame, minimized, chrome, visible, placed);
                return true;
            }
            false
        }
        InputEvent::Key(_key) => {
            // Nếu dialog đang mở, dlg_handle_event đã xử lý ở trên và cửa sổ
            // đã bị return true. Vậy Key đến đây có nghĩa dialog đã đóng
            // hoặc chưa mở — chỉ xử lý menu bar.
            if !minimized {
                let layout = WindowFrame::layout(frame, flags);
                let menu_bar_rect = menu_bar_rect(&layout);

                let mut menu_state = *REMOTE_MENU.lock();
                let res = MenuBar::on_event(
                    event,
                    menu_bar_rect,
                    &MENU_ENTRIES,
                    &mut menu_state,
                    screen_w,
                    screen_h,
                );
                *REMOTE_MENU.lock() = menu_state;
                match res.event {
                    MenuBarEvent::Triggered(id) => {
                        commit_ui(frame, minimized, chrome, visible, placed);
                        return handle_menu_triggered(id, frame, minimized, chrome, visible, placed);
                    }
                    _ => {}
                }
                if res.consumed || res.redraw {
                    commit_ui(frame, minimized, chrome, visible, placed);
                    return true;
                }
            }
            false
            }
        _ => false,
        }
    }

/// Vẽ một hàng `[label][giá trị]` song song: nhãn bên trái rộng `LABEL_W`,
/// giá trị bên phải chiếm phần còn lại. Cả hai hàng dùng cùng `LABEL_W` nên
/// các giá trị nằm ngang hàng nhau (căn thẳng cột).
fn draw_label_value_row(canvas: &mut GuiCanvas, row: Rect, label: &str, value: &str) {
    let (label_rect, value_rect) = row.split_left(LABEL_W);
    canvas.draw_text_blend(label_rect.x, label_rect.y, label, theme::DLG_MUTED);
    canvas.draw_text_clipped(value_rect.x, value_rect.y, value, theme::DLG_TEXT, theme::DLG_SURFACE, value_rect.w);
}

/// Vẽ cửa sổ điều khiển từ xa bằng `crate::ui` dùng chung. `frame` phải là
/// cùng một `Rect` truyền cho `handle_event` (mọi hit tính trên nó).
/// `sig_state` là trạng thái kết nối đến signaling server (Giai đoạn 3).
pub fn render_panel(
    canvas: &mut GuiCanvas,
    frame: Rect,
    session: &RemoteDesktopSession,
    sig_state: crate::remote::signaling::SignalingState,
    chrome: WindowFrameState,
) -> WindowFrameLayout {
    let flags = WindowChromeFlags::tool_window();
    let layout = WindowFrame::layout(frame, flags);
    WindowFrame::render(
        canvas,
        frame,
        i18n::tr("Hỗ trợ từ xa"),
        flags,
        &chrome,
        SurfaceTone::Dark,
        true, // cửa sổ overlay luôn vẽ ở trạng thái "active" (trên cùng)
    );

    // ---------- Menu bar (dưới thanh tiêu đề) ----------
    // Dùng cùng hệ tọa độ như content_below_menu để hit-test khớp vẽ.
    let menu_bar_rect = menu_bar_rect(&layout);
    {
        let menu_state = *REMOTE_MENU.lock();
        MenuBar::render_bar(canvas, menu_bar_rect, &MENU_ENTRIES, &menu_state, SurfaceTone::Dark);
    }

    // Các trường nội dung nằm bên dưới menu bar.
    let mut c = content_below_menu(&layout);

    // ---------- ID của bạn ----------
    let (id_label, rest) = c.split_top(18);
    c = rest;
    canvas.draw_text_blend(id_label.x, id_label.y, i18n::tr("ID của bạn:"), theme::DLG_MUTED);

    let (id_row, rest) = c.split_top(30);
    c = rest;
    let (id_field, id_btn) = split_copy_row(id_row);
    let id_disp = format_id_display(&session.id);
    let id_str = core::str::from_utf8(&id_disp).unwrap_or("?");
    draw_readonly_field(canvas, id_field, id_str, SurfaceTone::Dark);
    {
        let mut id_button = Button::new(1, i18n::tr("Sao chép"), ButtonKind::Secondary);
        id_button.set_state(*COPY_ID_STATE.lock());
        id_button.render(canvas, id_btn);
    }

    // ---------- Mật khẩu tạm thời ----------
    let (_, rest) = c.split_top(8);
    c = rest; // khoảng trống giữa hai hàng
    let (pw_label, rest) = c.split_top(18);
    c = rest;
    canvas.draw_text_blend(pw_label.x, pw_label.y, i18n::tr("Mật khẩu tạm thời:"), theme::DLG_MUTED);

    let (pw_row, rest) = c.split_top(30);
    c = rest;
    let (pw_field, pw_btn) = split_copy_row(pw_row);
    let pw_str = core::str::from_utf8(&session.password[..session.password_len]).unwrap_or("?");
    draw_readonly_field(canvas, pw_field, pw_str, SurfaceTone::Dark);
    {
        let mut pw_button = Button::new(2, i18n::tr("Sao chép"), ButtonKind::Secondary);
        pw_button.set_state(*COPY_PW_STATE.lock());
        pw_button.render(canvas, pw_btn);
    }

    // ---------- Đường phân cách ----------
    let (_, rest) = c.split_top(8);
    c = rest;
    let (div, rest) = c.split_top(1);
    c = rest;
    canvas.fill_rect(div.x, div.y, div.w, 1, theme::DLG_DIVIDER);

    // ---------- IP LAN ----------
    let (ip_row, rest) = c.split_top(20);
    c = rest;
    if session.ip_valid {
        let (ip_buf, ip_len) = format_ip(&session.ip);
        let ip_str = core::str::from_utf8(&ip_buf[..ip_len]).unwrap_or("0.0.0.0");
        draw_label_value_row(canvas, ip_row, i18n::tr("IP LAN:"), ip_str);
    } else {
        draw_label_value_row(canvas, ip_row, i18n::tr("IP LAN:"), i18n::tr("Chưa có mạng"));
    }

    // ---------- Server signaling ----------
    let (srv_row, rest) = c.split_top(20);
    c = rest;
    let (srv_buf, srv_len) = crate::remote::signaling::servers_raw();
    let srv_str = core::str::from_utf8(&srv_buf[..srv_len]).unwrap_or("homed.auavn.com");
    let cur_port = crate::remote::signaling::configured_port();
    let mut disp_buf = [0u8; 136];
    let disp_str = if !srv_str.is_empty() && !srv_str.contains(':') && srv_str.len() + 6 <= disp_buf.len() {
        let sb = srv_str.as_bytes();
        disp_buf[..sb.len()].copy_from_slice(sb);
        disp_buf[sb.len()] = b':';
        let mut pbuf = [0u8; 8];
        let plen = format_u16_ascii(cur_port, &mut pbuf);
        disp_buf[sb.len() + 1..sb.len() + 1 + plen].copy_from_slice(&pbuf[..plen]);
        core::str::from_utf8(&disp_buf[..sb.len() + 1 + plen]).unwrap_or(srv_str)
    } else {
        srv_str
    };
    draw_label_value_row(canvas, srv_row, i18n::tr("Server:"), disp_str);

    // Khoảng cách 6px trước thanh trạng thái.
    let (_, rest) = c.split_top(6);
    c = rest;

    // ---------- Trạng thái ----------
    // Tính "Đã sao chép" sớm để hiển thị tạm thay thế văn bản trong status pill
    // (trong 1 giây), tránh vẽ chữ lẻ lei ở đáy đè lên viền dưới cửa sổ.
    let copied = LAST_COPY_TICK
        .lock()
        .map_or(false, |lc| timer::ticks().saturating_sub(lc) < 100);
    let (status, _) = c.split_top(28);
    let (sig_text, sig_bg, sig_border, sig_fg) = if copied {
        // Thông báo tắt "Đã sao chép" ưu tiên hiển thị trong status pill.
        (
            i18n::tr("Đã sao chép"),
            theme::SUCCESS_PALE,
            theme::SUCCESS,
            theme::SUCCESS,
        )
    } else if session::is_authenticated() {
        // Kỹ sư đã kết nối qua kênh relay (Giai đoạn 4).
        (
            i18n::tr("Đang có kỹ sư kết nối!"),
            theme::BLUE_300,
            theme::BLUE_500,
            theme::WHITE,
        )
    } else if session.state == SessionState::Active {
        // Ưu tiên: kỹ sư đang điều khiển từ xa, bất kể trạng thái signaling.
        (
            i18n::tr("Đang được điều khiển từ xa"),
            theme::SUCCESS_PALE,
            theme::SUCCESS,
            theme::SUCCESS,
        )
    } else {
        match sig_state {
            crate::remote::signaling::SignalingState::Connecting => (
                i18n::tr(crate::remote::signaling::status_detail_label()),
                theme::ICON_WARN_BG,
                theme::DLG_BORDER,
                theme::ICON_WARN_FG,
            ),
            crate::remote::signaling::SignalingState::Connected
            | crate::remote::signaling::SignalingState::Registered => (
                i18n::tr(crate::remote::signaling::status_detail_label()),
                theme::SUCCESS_PALE,
                theme::SUCCESS,
                theme::SUCCESS,
            ),
            _ => (
                i18n::tr(crate::remote::signaling::status_detail_label()),
                theme::DLG_FOOTER,
                theme::DLG_BORDER,
                theme::DLG_MUTED,
            ),
        }
    };
    draw_status_pill(canvas, status, sig_text, sig_bg, sig_border, sig_fg);

    // ---------- Popup menu (nổi lên trên toàn bộ nội dung cửa sổ) ----------
    {
        let menu_state = *REMOTE_MENU.lock();
        if menu_state.is_open() {
            MenuBar::render_popup(
                canvas,
                menu_bar_rect,
                &MENU_ENTRIES,
                &menu_state,
                SurfaceTone::Dark,
                canvas.info.width,
                canvas.info.height,
            );
        }
    }

    // ---------- Dialog nội (nếu có) ----------
    let dlg = *REMOTE_DLG.lock();
    dlg_render(canvas, dlg, canvas.info.width, canvas.info.height);

    layout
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
