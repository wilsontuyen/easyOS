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
use crate::ps2::InputEvent;
use crate::theme;
use crate::timer;
use crate::ui::{
    Button, ButtonKind, ButtonState, Rect, SurfaceTone, TITLE_BAR_H, WindowChromeButton,
    WindowChromeFlags, WindowFrame, WindowFrameEvent, WindowFrameLayout, WindowFrameState,
    draw_readonly_field, draw_status_pill,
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

/// Kích thước cửa sổ hỗ trợ từ xa: vừa khít nội dung + `TITLE_BAR_H`, padding
/// đối xứng `CONTENT_PAD` trên/trái/phải/dưới, không dư khoảng trống lớn ở đáy.
const WIN_W: usize = 360;
const BTN_W: usize = 92;
/// Lề padding đối xứng (trái / phải / trên / dưới) trong vùng nội dung cửa sổ.
const CONTENT_PAD: usize = 16;
// Tổng chiều cao các hàng + khoảng cách trong nội dung (không kể padding trên/dưới):
// 18(label ID) + 30(hàng ID) + 8 + 18(label MK) + 30(hàng MK) + 8 + 1(đường phân cách)
// + 16(label IP) + 20(gía trị IP) + 16(label Server) + 6 + 28(thanh trạng thái) = 199.
const CONTENT_ROWS_H: usize = 199;
/// Chiều cao cửa sổ = thanh tiêu đề + 2 viền + padding trên/dưới + các hàng nội dung.
const WIN_H: usize = TITLE_BAR_H + 2 + 2 * CONTENT_PAD + CONTENT_ROWS_H; // 34 + 2 + 32 + 199 = 267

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
    let tick = timer::ticks();
    let id = generate_hardware_id(&mac, brand, tick);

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
    crate::remote_signaling::init();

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

/// Tính toán vị trí hai nút "Sao chép" trong vùng nội dung (deterministic, dùng
/// chung bởi `render_panel` và `handle_event`).
fn copy_button_rects(content: Rect) -> (Rect, Rect) {
    let pad = 16;
    let mut c = content.inset(pad);
    let (_, rest) = c.split_top(18);
    c = rest; // nhãn ID
    let (id_row, rest) = c.split_top(30);
    c = rest; // hàng ID
    let (_, id_btn) = split_copy_row(id_row); // nút tách từ chính id_row, không từ phần dư c
    let (_, rest) = c.split_top(8);
    c = rest; // khoảng trống giữa hai hàng
    let (_, rest) = c.split_top(18);
    c = rest; // nhãn mật khẩu (phải khớp 100% với render_panel)
    let (pw_row, rest) = c.split_top(30);
    c = rest; // hàng mật khẩu
    let (_, pw_btn) = split_copy_row(pw_row);
    (id_btn, pw_btn)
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
    let (id_btn, pw_btn) = copy_button_rects(layout.content);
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
    let (id_btn, pw_btn) = copy_button_rects(layout.content);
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
    let (id_btn, pw_btn) = copy_button_rects(layout.content);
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

/// Ghi trạng thái giao diện cửa sổ (khung, thu nhỏ, nút) về static.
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
    let (mut frame, mut visible, mut minimized, mut chrome, mut placed) = {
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
                let mut drag = REMOTE_DRAG.lock();
                if let Some((ox, oy)) = drag.as_ref() {
                    let offset = (*ox, *oy); // copy ra, rồi thả lock REMOTE_DRAG
                    drop(drag);
                    let mut ui = REMOTE_UI.lock();
                    ui.frame.x = mx.saturating_sub(offset.0).min(screen_w.saturating_sub(frame.w));
                    ui.frame.y = my.saturating_sub(offset.1).min(screen_h.saturating_sub(frame.h));
                    frame = ui.frame;
                    drop(ui);
                    return true;
                }
            }

            if !minimized {
                let mut changed = false;
                let layout = WindowFrame::layout(frame, flags);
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
        _ => false,
    }
}

/// Vẽ cửa sổ điều khiển từ xa bằng `crate::ui` dùng chung. `frame` phải là
/// cùng một `Rect` truyền cho `handle_event` (mọi hit tính trên nó).
/// `sig_state` là trạng thái kết nối đến signaling server (Giai đoạn 3).
pub fn render_panel(
    canvas: &mut GuiCanvas,
    frame: Rect,
    session: &RemoteDesktopSession,
    sig_state: crate::remote_signaling::SignalingState,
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

    let pad = CONTENT_PAD;
    let mut c = layout.content.inset(pad);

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
    let (ip_label, rest) = c.split_top(16);
    c = rest;
    canvas.draw_text_blend(ip_label.x, ip_label.y, i18n::tr("IP LAN:"), theme::DLG_MUTED);

    // FIX: lấy đủ 20px cho giá trị IP và giữ phần dư `c` (code cũ bỏ phần dư
    // làm lệch toàn bộ các hàng dưới).
    let (ip_value, rest) = c.split_top(20);
    c = rest;
    if session.ip_valid {
        let (ip_buf, ip_len) = format_ip(&session.ip);
        let ip_str = core::str::from_utf8(&ip_buf[..ip_len]).unwrap_or("0.0.0.0");
        canvas.draw_text_blend(ip_value.x, ip_value.y, ip_str, theme::DLG_TEXT);
    } else {
        canvas.draw_text_blend(ip_value.x, ip_value.y, i18n::tr("Chưa có mạng"), theme::DLG_TEXT);
    }

    // ---------- Server signaling ----------
    let (srv_label, rest) = c.split_top(16);
    c = rest;
    canvas.draw_text_blend(srv_label.x, srv_label.y, i18n::tr("Server:"), theme::DLG_MUTED);
    let (srv_addr, rest) = c.split_top(16);
    c = rest;
    let (ip, port) = crate::remote_signaling::server_addr();
    let (srv_buf, srv_len) = crate::remote_signaling::format_server_addr(ip, port);
    let srv_str = core::str::from_utf8(&srv_buf[..srv_len]).unwrap_or("?");
    canvas.draw_text_blend(srv_addr.x, srv_addr.y, srv_str, theme::DLG_TEXT);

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
        }
    };
    draw_status_pill(canvas, status, sig_text, sig_bg, sig_border, sig_fg);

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
