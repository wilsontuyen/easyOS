//! Menu bật lên (popup / context menu) dùng chung cho `crate::ui`.
//!
//! Không heap, không `spin::Mutex`: `PopupMenuState` là struct `Copy` do caller
//! giữ bên ngoài (giống `WindowFrameState`), widget này chỉ là pure function của
//! `(items, state, event)`. Mỗi app tự gọi `render` / `on_event` và ánh xạ
//! `PopupMenuEvent` vào hành động của mình.

#![allow(dead_code)]

use crate::canvas::GuiCanvas;
use crate::i18n::tr;
use crate::ps2::{InputEvent, KeyEvent};
use crate::text;
use crate::theme;
use crate::ui::{Rect, SurfaceTone};

// ---------------------------------------------------------------------------
// Hằng số bố cục
// ---------------------------------------------------------------------------

/// Padding trên/dưới khung menu.
const PAD_V: usize = 4;
/// Padding trái/phải nội dung mỗi mục.
const PAD_X: usize = 12;
/// Cột dấu check bên trái (chứa mark khoảng 18px).
const CHECK_COL: usize = 20;
/// Khoảng từ cột check đến nhãn.
const CHECK_GAP: usize = 6;
/// Khoảng giữa nhãn và phím shortcut (cùng làm lề bên phải).
const ITEM_GAP: usize = 10;
/// Chiều rộng tự động kẹp vào [MIN_W, MAX_W].
const MIN_W: usize = 140;
const MAX_W: usize = 320;

/// Chiều cao mỗi mục `Action`.
const ACTION_H: usize = 26;
/// Chiều cao mỗi mục `Separator`.
const SEPARATOR_H: usize = 9;
/// Bo góc khung menu và hàng mục đang chọn.
const RADIUS: usize = theme::RADIUS_CONTROL;

// ---------------------------------------------------------------------------
// Kiểu dữ liệu
// ---------------------------------------------------------------------------

/// Một mục trong menu popup.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MenuItem {
    Action {
        id: u32,
        label: &'static str,
        shortcut: Option<&'static str>,
        enabled: bool,
        checked: bool,
    },
    Separator,
}

impl MenuItem {
    pub const fn action(id: u32, label: &'static str) -> Self {
        Self::Action {
            id,
            label,
            shortcut: None,
            enabled: true,
            checked: false,
        }
    }

    pub const fn action_shortcut(id: u32, label: &'static str, shortcut: &'static str) -> Self {
        Self::Action {
            id,
            label,
            shortcut: Some(shortcut),
            enabled: true,
            checked: false,
        }
    }

    pub const fn separator() -> Self {
        Self::Separator
    }
}

/// Sự kiện mà menu popup phát ra (caller ánh xạ vào hành động của app).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PopupMenuEvent {
    /// Không có sự kiện nghiệp vụ.
    None,
    /// Người dùng kích hoạt mục `Action` có `id`.
    Triggered(u32),
    /// Người dùng bấm ra ngoài khung menu hoặc nhấn `Esc`.
    Dismissed,
}

/// Kết quả xử lý một sự kiện đầu vào của menu popup.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PopupMenuResult {
    pub event: PopupMenuEvent,
    pub consumed: bool,
    pub redraw: bool,
}

impl PopupMenuResult {
    pub fn none() -> Self {
        Self { event: PopupMenuEvent::None, consumed: false, redraw: false }
    }

    pub fn event(ev: PopupMenuEvent) -> Self {
        Self { event: ev, consumed: true, redraw: true }
    }

    /// Sự kiện đã bị dùng (menu "ăn" sự kiện, không lan xuống lớp dưới) nhưng
    /// không cần vẽ lại.
    pub fn consumed_only() -> Self {
        Self { event: PopupMenuEvent::None, consumed: true, redraw: false }
    }
}

/// Trạng thái trực quan của menu popup — caller giữ bên ngoài, truyền vào mỗi
/// khung hình qua `render` / `on_event`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct PopupMenuState {
    pub open: bool,
    pub anchor_x: usize,
    pub anchor_y: usize,
    pub hovered: Option<usize>,
}

impl PopupMenuState {
    /// Mở menu neo tại điểm `(x, y)` (góc trên-trái tạm thời; `rect` sẽ dịch
    /// khung nếu cần để không tràn màn hình).
    pub fn open_at(&mut self, x: usize, y: usize) {
        self.open = true;
        self.anchor_x = x;
        self.anchor_y = y;
        self.hovered = None;
    }

    /// Đóng menu và bỏ chọn hovered.
    pub fn close(&mut self) {
        self.open = false;
        self.hovered = None;
    }
}

/// Namespace cho menu popup dùng chung (không dữ liệu mỗi instance).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct PopupMenu;

// ---------------------------------------------------------------------------
// Bố cục
// ---------------------------------------------------------------------------

impl PopupMenu {
    /// Chiều cao của một mục.
    const fn item_height(item: &MenuItem) -> usize {
        match item {
            MenuItem::Separator => SEPARATOR_H,
            MenuItem::Action { .. } => ACTION_H,
        }
    }

    /// Tổng chiều cao khung menu (đã tính padding trên/dưới).
    fn height(items: &[MenuItem]) -> usize {
        let mut h = 2 * PAD_V;
        for item in items {
            h = h.saturating_add(Self::item_height(item));
        }
        h
    }

    /// Chiều rộng tự nhiên (mục rộng nhất), chưa kẹp vào [MIN_W, MAX_W].
    /// Đo từng ký tự UTF-8 qua `text::cells` — tuyệt đối không dùng `.len()`
    /// theo byte (viết tiếng Việt sẽ sai số byte).
    fn natural_width(items: &[MenuItem]) -> usize {
        let mut best = 0;
        for item in items {
            if let MenuItem::Action { label, shortcut, .. } = item {
                let mut w = PAD_X * 2 + CHECK_COL + CHECK_GAP;
                w = w.saturating_add(GuiCanvas::text_width(tr(label)));
                if let Some(sc) = shortcut {
                    w = w.saturating_add(ITEM_GAP).saturating_add(GuiCanvas::text_width(sc));
                }
                best = best.max(w);
            }
        }
        best
    }

    /// Chiều rộng menu, kẹp vào [MIN_W, MAX_W].
    fn width(items: &[MenuItem]) -> usize {
        Self::natural_width(items).clamp(MIN_W, MAX_W)
    }

    /// Khung menu neo tại `(anchor_x, anchor_y)`, tự lật sang trái / lên trên
    /// và dùng arithmetic saturating cuối cùng để không bao giờ vượt màn hình
    /// `(screen_w, screen_h)`.
    pub fn rect(
        items: &[MenuItem],
        anchor_x: usize,
        anchor_y: usize,
        screen_w: usize,
        screen_h: usize,
    ) -> Rect {
        let w = Self::width(items);
        let h = Self::height(items);

        let mut x = anchor_x;
        if anchor_x.saturating_add(w) > screen_w {
            x = anchor_x.saturating_sub(w);
        }
        let mut y = anchor_y;
        if anchor_y.saturating_add(h) > screen_h {
            y = anchor_y.saturating_sub(h);
        }
        // Clamp cuối cùng: Ecke phải/dưới không vượt màn hình.
        x = x.min(screen_w.saturating_sub(w));
        y = y.min(screen_h.saturating_sub(h));

        Rect::new(x, y, w, h)
    }

    /// Khung của mục thứ `index` trong khung menu `menu` (toàn bộ hàng, từ cột
    /// check đến lề phải), hoặc `None` nếu chỉ số vượt quá số mục.
    pub fn item_rect(menu: &Rect, items: &[MenuItem], index: usize) -> Option<Rect> {
        let mut y = menu.y.saturating_add(PAD_V);
        let inner_w = menu.w.saturating_sub(2 * PAD_X);
        for (i, item) in items.iter().enumerate() {
            let h = Self::item_height(item);
            if i == index {
                return Some(Rect::new(menu.x.saturating_add(PAD_X), y, inner_w, h));
            }
            y = y.saturating_add(h);
        }
        None
    }

    /// Mục (chỉ số + giá trị) nằm dưới con trỏ `(mx, my)` trong khung menu,
    /// hoặc `None` nếu con trỏ nằm ngoài menu / giữa các mục.
    fn item_at(menu: &Rect, items: &[MenuItem], mx: usize, my: usize) -> Option<(usize, MenuItem)> {
        if !menu.contains(mx, my) {
            return None;
        }
        let mut y = menu.y.saturating_add(PAD_V);
        for (i, item) in items.iter().enumerate() {
            let h = Self::item_height(item);
            if my < y.saturating_add(h) {
                return Some((i, *item));
            }
            y = y.saturating_add(h);
        }
        None
    }

    /// Chỉ số mục `Action { enabled: true }` kế tiếp (dùng `Down`: xuống, `Up`:
    /// lên), vòng tròn qua danh sách, bỏ qua `Separator` và mục `!enabled`.
    /// `current == None`: `Down` chọn mục đầu, `Up` chọn mục cuối.
    fn next_enabled(items: &[MenuItem], current: Option<usize>, forward: bool) -> Option<usize> {
        let n = items.len();
        if n == 0 {
            return None;
        }
        let mut i: isize = match current {
            Some(c) => c as isize,
            None => {
                if forward {
                    -1
                } else {
                    n as isize
                }
            }
        };
        for _ in 0..n {
            i = if forward { i.saturating_add(1) } else { i.saturating_sub(1) };
            if i < 0 {
                i = n.saturating_sub(1) as isize;
            } else if i >= n as isize {
                i = 0;
            }
            let idx = i as usize;
            if matches!(items[idx], MenuItem::Action { enabled: true, .. }) {
                return Some(idx);
            }
        }
        None
    }

    // ------------------------------------------------------------------
    // Vẽ
    // ------------------------------------------------------------------

    /// Vẽ menu popup. Nếu menu đang đóng thì không làm gì và trả `None`.
    /// Trả về `Some(khung menu)` để caller biết vùng cần vẽ lại / present.
    pub fn render(
        canvas: &mut GuiCanvas,
        items: &[MenuItem],
        state: &PopupMenuState,
        tone: SurfaceTone,
        screen_w: usize,
        screen_h: usize,
    ) -> Option<Rect> {
        if !state.open {
            return None;
        }
        let menu = Self::rect(items, state.anchor_x, state.anchor_y, screen_w, screen_h);
        if menu.is_empty() {
            return None;
        }

        let (surface, text_fg, muted_fg, divider, hover_bg, stroke) = match tone {
            SurfaceTone::Light => (
                theme::WINDOW_BG,
                theme::CONTROL_TEXT,
                theme::NEUTRAL_500,
                theme::NEUTRAL_200,
                theme::CAPTION_HOVER,
                theme::WINDOW_STROKE,
            ),
            SurfaceTone::Dark => (
                theme::FLYOUT_BG,
                theme::DLG_TEXT,
                theme::DLG_MUTED,
                theme::DLG_DIVIDER,
                theme::FLYOUT_HOVER,
                theme::DLG_BORDER,
            ),
        };

        // Nền bo góc của toàn khung.
        canvas.fill_round_rect(menu.x, menu.y, menu.w, menu.h, RADIUS, surface);

        let mut y = menu.y.saturating_add(PAD_V);
        let inner_x = menu.x.saturating_add(PAD_X);
        let inner_w = menu.w.saturating_sub(2 * PAD_X);
        let text_x = inner_x.saturating_add(CHECK_COL).saturating_add(CHECK_GAP);
        let max_right = menu.x.saturating_add(menu.w).saturating_sub(PAD_X);

        for (i, item) in items.iter().enumerate() {
            let h = Self::item_height(item);
            let ir = Rect::new(inner_x, y, inner_w, h);
            let active = state.hovered == Some(i);
            match item {
                MenuItem::Separator => {
                    if h >= 2 {
                        let cy = y.saturating_add(h / 2);
                        canvas.fill_rect(inner_x, cy, inner_w, 1, divider);
                    }
                }
                MenuItem::Action {
                    id: _,
                    label,
                    shortcut,
                    enabled,
                    checked,
                } => {
                    let hot = *enabled && active;
                    if hot {
                        canvas.fill_round_rect(ir.x, ir.y, ir.w, ir.h, RADIUS, hover_bg);
                    }

                    // Dấu check/chấm nhỏ ở cột trái (~18px).
                    if *checked {
                        Self::render_check(canvas, ir.x, y, h, if hot {
                            theme::WHITE
                        } else {
                            theme::ACCENT
                        });
                    }

                    let label = tr(label);
                    let mut avail = inner_w.saturating_sub(CHECK_COL).saturating_sub(CHECK_GAP);
                    if let Some(sc) = shortcut {
                        avail = avail.saturating_sub(ITEM_GAP).saturating_sub(GuiCanvas::text_width(sc));
                    }
                    let ty = y.saturating_add(h.saturating_sub(text::FONT_HEIGHT) / 2);
                    let bg = if hot { hover_bg } else { surface };
                    let fg = if !enabled { muted_fg } else { text_fg };
                    canvas.draw_text_clipped(text_x, ty, label, fg, bg, avail);

                    // Phím shortcut căn phải, màu muted.
                    if let Some(sc) = shortcut {
                        let sc_w = GuiCanvas::text_width(sc);
                        let sc_x = max_right.saturating_sub(sc_w);
                        canvas.draw_text(sc_x, ty, sc, muted_fg, surface);
                    }
                }
            }
            y = y.saturating_add(h);
        }

        // Viền ngoài vẽ CUỐI CÙNG (sau khi tô các mục) để không bị đè góc bo.
        canvas.stroke_round_rect(menu.x, menu.y, menu.w, menu.h, RADIUS, stroke);

        Some(menu)
    }

    /// Vẽ dấu check nhỏ (bitmap 7×5, mỗi bit là block 2×2 pixel) tại cột trái
    /// của hàng mục.
    fn render_check(canvas: &mut GuiCanvas, x: usize, y: usize, row_h: usize, fg: theme::Rgb) {
        const BITMAP: [[bool; 7]; 5] = [
            [false, false, false, false, false, false, true],
            [false, false, false, false, true, true, false],
            [false, false, false, true, false, false, false],
            [false, false, true, false, false, false, false],
            [false, true, false, false, false, false, false],
        ];
        const MARK_W: usize = 14;
        const MARK_H: usize = 10; // 5 hàng bitmap × 2px
        let cx = x.saturating_add(CHECK_COL.saturating_sub(MARK_W) / 2);
        let cy = y.saturating_add(row_h.saturating_sub(MARK_H) / 2);
        for (row, bits) in BITMAP.iter().enumerate() {
            for (col, &bit) in bits.iter().enumerate() {
                if bit {
                    canvas.fill_rect(cx.saturating_add(col * 2), cy.saturating_add(row * 2), 2, 2, fg);
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Sự kiện
    // ------------------------------------------------------------------

    /// Xử lý một sự kiện đầu vào, cập nhật `state` và trả về
    /// `(sự kiện, consumed, redraw)`.
    pub fn on_event(
        event: InputEvent,
        items: &[MenuItem],
        state: &mut PopupMenuState,
        screen_w: usize,
        screen_h: usize,
    ) -> PopupMenuResult {
        if !state.open {
            return PopupMenuResult::none();
        }
        let menu = Self::rect(items, state.anchor_x, state.anchor_y, screen_w, screen_h);

        match event {
            InputEvent::MouseMove(mx, my) => {
                let hovered = if menu.contains(mx, my) {
                    Self::item_at(&menu, items, mx, my)
                        .filter(|(_, item)| matches!(*item, MenuItem::Action { enabled: true, .. }))
                        .map(|(i, _)| i)
                } else {
                    None
                };
                if hovered != state.hovered {
                    state.hovered = hovered;
                    PopupMenuResult { event: PopupMenuEvent::None, consumed: true, redraw: true }
                } else {
                    PopupMenuResult { event: PopupMenuEvent::None, consumed: true, redraw: false }
                }
            }
            InputEvent::MouseLeftClick(mx, my) => {
                if let Some((_i, item)) = Self::item_at(&menu, items, mx, my) {
                    match item {
                        MenuItem::Action { id, enabled: true, .. } => {
                            state.close();
                            PopupMenuResult::event(PopupMenuEvent::Triggered(id))
                        }
                        // Separator hoặc mục disable trong khung: giữ menu mở,
                        // nuốt cú click (không lan xuống widget bên dưới).
                        _ => PopupMenuResult::consumed_only(),
                    }
                } else {
                    // Click ra ngoài khung: đóng menu, nuốt click để không bấm
                    // nhầm xuống cửa sổ/app bên dưới.
                    state.close();
                    PopupMenuResult::event(PopupMenuEvent::Dismissed)
                }
            }
            InputEvent::Key(KeyEvent::Esc) => {
                state.close();
                PopupMenuResult::event(PopupMenuEvent::Dismissed)
            }
            InputEvent::Key(KeyEvent::Down) => {
                let next = Self::next_enabled(items, state.hovered, true);
                let changed = next != state.hovered;
                state.hovered = next;
                PopupMenuResult { event: PopupMenuEvent::None, consumed: true, redraw: changed }
            }
            InputEvent::Key(KeyEvent::Up) => {
                let next = Self::next_enabled(items, state.hovered, false);
                let changed = next != state.hovered;
                state.hovered = next;
                PopupMenuResult { event: PopupMenuEvent::None, consumed: true, redraw: changed }
            }
            InputEvent::Key(KeyEvent::Enter) => {
                let id = state.hovered.and_then(|i| match items.get(i) {
                    Some(item) => match *item {
                        MenuItem::Action { id, enabled: true, .. } => Some(id),
                        _ => None,
                    },
                    None => None,
                });
                if let Some(id) = id {
                    state.close();
                    PopupMenuResult::event(PopupMenuEvent::Triggered(id))
                } else {
                    PopupMenuResult { event: PopupMenuEvent::None, consumed: true, redraw: false }
                }
            }
            _ => PopupMenuResult::none(),
        }
    }
}

// ---------------------------------------------------------------------------
// Menu bar: nhóm các mục trên thanh bar, mỗi mục mở một PopupMenu.
// ---------------------------------------------------------------------------

/// Chiều cao thanh menu bar.
pub const MENU_BAR_H: usize = 24;
/// Padding ngang bên trái/phải của mỗi mục trên bar.
const MENU_PAD_X: usize = 10;

/// Một mục trên menu bar: nhãn (được dịch qua `i18n::tr` khi vẽ) và danh sách
/// mục popup hiện khi mục này được nhấn / rê chuột.
#[derive(Clone, Copy, Debug)]
pub struct MenuBarEntry<'a> {
    pub label: &'static str,
    pub items: &'a [MenuItem],
}

/// Trạng thái trực quan của menu bar — caller giữ bên ngoài.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct MenuBarState {
    /// Chỉ số mục trên bar đang được rê chuột.
    pub hovered: Option<usize>,
    /// Chỉ số mục trên bar đang mở popup, hoặc `None`.
    pub open_menu: Option<usize>,
    /// Trạng thái popup của mục đang mở.
    pub popup: PopupMenuState,
}

impl MenuBarState {
    /// `true` nếu có popup đang mở.
    pub fn is_open(&self) -> bool {
        self.open_menu.is_some()
    }

    /// Đóng popup và reset toàn bộ trạng thái bar.
    pub fn close(&mut self) {
        self.open_menu = None;
        self.popup.close();
    }
}

/// Sự kiện mà menu bar phát ra.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MenuBarEvent {
    /// Không có sự kiện nghiệp vụ.
    None,
    /// Một mục trong popup được kích hoạt: `id` của mục đó.
    Triggered(u32),
}

/// Kết quả xử lý một sự kiện đầu vào của menu bar.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MenuBarResult {
    pub event: MenuBarEvent,
    pub consumed: bool,
    pub redraw: bool,
}

impl MenuBarResult {
    pub fn none() -> Self {
        Self { event: MenuBarEvent::None, consumed: false, redraw: false }
    }
}

/// Namespace cho menu bar dùng chung (không dữ liệu mỗi instance).
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct MenuBar;

impl MenuBar {
    /// Chiều rộng của một mục trên bar: nhãn (đã `tr`) + padding 2 ×
    /// `MENU_PAD_X`. Đo qua UTF-8 cells (cùng hàm với `PopupMenu`), không dùng
    /// `.len()` theo byte.
    fn item_width(label: &'static str) -> usize {
        GuiCanvas::text_width(tr(label)).saturating_add(2 * MENU_PAD_X)
    }

    /// Khung của mục thứ `index` trên bar (các mục xếp ngang từ trái sang
    /// phải, dừng nếu vượt quá ranh phải của `bar`). `None` nếu chỉ số không
    /// hợp lệ hoặc không còn chỗ trong `bar`.
    pub fn item_rect(bar: Rect, entries: &[MenuBarEntry], index: usize) -> Option<Rect> {
        let mut x = bar.x;
        let right = bar.x.saturating_add(bar.w);
        for (i, entry) in entries.iter().enumerate() {
            let w = Self::item_width(entry.label);
            if x.saturating_add(w) > right {
                break;
            }
            if i == index {
                return Some(Rect::new(x, bar.y, w, bar.h));
            }
            x = x.saturating_add(w);
        }
        None
    }

    /// Chỉ số mục trên bar nằm dưới con trỏ `(mx, my)`, hoặc `None`.
    pub fn item_at(bar: Rect, entries: &[MenuBarEntry], mx: usize, my: usize) -> Option<usize> {
        if my < bar.y || my >= bar.y.saturating_add(bar.h) {
            return None;
        }
        let mut x = bar.x;
        let right = bar.x.saturating_add(bar.w);
        for (i, entry) in entries.iter().enumerate() {
            let w = Self::item_width(entry.label);
            if Rect::new(x, bar.y, w, bar.h).contains(mx, my) {
                return Some(i);
            }
            if x.saturating_add(w) > right {
                break;
            }
            x = x.saturating_add(w);
        }
        None
    }

    /// Ánh xạ kết quả của `PopupMenu::on_event` sang `MenuBarResult`, đồng
    /// thời đóng bar khi popup bị kích hoạt hoặc bấm ra ngoài / `Esc`.
    fn popup_outcome(res: PopupMenuResult, state: &mut MenuBarState) -> MenuBarResult {
        match res.event {
            PopupMenuEvent::Triggered(id) => {
                state.close();
                MenuBarResult { event: MenuBarEvent::Triggered(id), consumed: true, redraw: true }
            }
            PopupMenuEvent::Dismissed => {
                state.close();
                MenuBarResult { event: MenuBarEvent::None, consumed: true, redraw: true }
            }
            _ => MenuBarResult { event: MenuBarEvent::None, consumed: res.consumed, redraw: res.redraw },
        }
    }

    // ------------------------------------------------------------------
    // Vẽ
    // ------------------------------------------------------------------

    /// Vẽ thanh menu bar: nền, đường phân cách dưới và nhãn các mục. Mục đang
    /// được rê hoặc đang mở popup được tô nền highlight.
    pub fn render_bar(
        canvas: &mut GuiCanvas,
        bar: Rect,
        entries: &[MenuBarEntry],
        state: &MenuBarState,
        tone: SurfaceTone,
    ) {
        let (bg, divider, text_fg, muted_fg, hover_bg) = match tone {
            SurfaceTone::Light => (
                theme::WINDOW_BG,
                theme::NEUTRAL_200,
                theme::CONTROL_TEXT,
                theme::NEUTRAL_500,
                theme::CAPTION_HOVER,
            ),
            SurfaceTone::Dark => (
                theme::DLG_SURFACE,
                theme::DLG_DIVIDER,
                theme::DLG_TEXT,
                theme::DLG_MUTED,
                theme::FLYOUT_HOVER,
            ),
        };

        canvas.fill_rect(bar.x, bar.y, bar.w, bar.h, bg);
        canvas.fill_rect(
            bar.x,
            bar.y.saturating_add(bar.h.saturating_sub(1)),
            bar.w,
            1,
            divider,
        );

        let mut x = bar.x;
        let right = bar.x.saturating_add(bar.w);
        for (i, entry) in entries.iter().enumerate() {
            let w = Self::item_width(entry.label);
            if x.saturating_add(w) > right {
                break;
            }
            let hot = state.hovered == Some(i) || state.open_menu == Some(i);
            if hot {
                canvas.fill_rect(x, bar.y, w, bar.h, hover_bg);
            }
            let label = tr(entry.label);
            let tx = x.saturating_add(MENU_PAD_X);
            let ty = bar.y.saturating_add(bar.h.saturating_sub(text::FONT_HEIGHT) / 2);
            canvas.draw_text(
                tx,
                ty,
                label,
                if hot { text_fg } else { muted_fg },
                if hot { hover_bg } else { bg },
            );
            x = x.saturating_add(w);
        }
    }

    /// Vẽ popup overlay của mục đang mở (nếu có). Caller gọi hàm này ở bước
    /// vẽ overlay CUỐI CÙNG để popup luôn nằm trên cùng z-order.
    pub fn render_popup(
        canvas: &mut GuiCanvas,
        _bar: Rect,
        entries: &[MenuBarEntry],
        state: &MenuBarState,
        tone: SurfaceTone,
        screen_w: usize,
        screen_h: usize,
    ) -> Option<Rect> {
        let idx = state.open_menu?;
        if idx >= entries.len() {
            return None;
        }
        PopupMenu::render(canvas, entries[idx].items, &state.popup, tone, screen_w, screen_h)
    }

    // ------------------------------------------------------------------
    // Sự kiện
    // ------------------------------------------------------------------

    /// Xử lý một sự kiện đầu vào, cập nhật `state` và trả về
    /// `(sự kiện, consumed, redraw)`.
    pub fn on_event(
        event: InputEvent,
        bar: Rect,
        entries: &[MenuBarEntry],
        state: &mut MenuBarState,
        screen_w: usize,
        screen_h: usize,
    ) -> MenuBarResult {
        // Chuẩn hóa: nếu `open_menu` trỏ ngoài danh sách (entries đã thay đổi)
        // thì coi như chưa mở gì.
        if state.open_menu.is_some_and(|i| i >= entries.len()) {
            state.open_menu = None;
        }

        if let Some(idx) = state.open_menu {
            // ============== Đang mở popup của mục `idx` ==============
            match event {
                InputEvent::MouseMove(mx, my) => {
                    // Rê trúng mục KHÁC trên bar → chuyển ngay sang mục đó.
                    if let Some(new_idx) = Self::item_at(bar, entries, mx, my) {
                        if new_idx != idx {
                            state.open_menu = Some(new_idx);
                            state.popup.close();
                            let rect = Self::item_rect(bar, entries, new_idx).unwrap();
                            state.popup.open_at(rect.x, bar.y.saturating_add(bar.h));
                            return MenuBarResult { event: MenuBarEvent::None, consumed: true, redraw: true };
                        }
                    }
                    // Còn lại: chuyển tiếp sự kiện xuống popup.
                    let res = PopupMenu::on_event(event, entries[idx].items, &mut state.popup, screen_w, screen_h);
                    Self::popup_outcome(res, state)
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    if let Some(new_idx) = Self::item_at(bar, entries, mx, my) {
                        if new_idx == idx {
                            // Bấm lại mục đang mở → đóng.
                            state.close();
                            return MenuBarResult { event: MenuBarEvent::None, consumed: true, redraw: true };
                        }
                        // Mở mục khác.
                        state.open_menu = Some(new_idx);
                        state.popup.close();
                        let rect = Self::item_rect(bar, entries, new_idx).unwrap();
                        state.popup.open_at(rect.x, bar.y.saturating_add(bar.h));
                        return MenuBarResult { event: MenuBarEvent::None, consumed: true, redraw: true };
                    }
                    // Click ngoài bar → chuyển tiếp xuống popup (click ngoài
                    // popup sẽ bị popup dismiss).
                    let res = PopupMenu::on_event(event, entries[idx].items, &mut state.popup, screen_w, screen_h);
                    Self::popup_outcome(res, state)
                }
                InputEvent::Key(KeyEvent::Left) => {
                    let n = entries.len();
                    if n == 0 {
                        state.close();
                        return MenuBarResult::none();
                    }
                    let new_idx = if idx == 0 { n.saturating_sub(1) } else { idx.saturating_sub(1) };
                    state.open_menu = Some(new_idx);
                    state.popup.close();
                    let rect = Self::item_rect(bar, entries, new_idx).unwrap();
                    state.popup.open_at(rect.x, bar.y.saturating_add(bar.h));
                    MenuBarResult { event: MenuBarEvent::None, consumed: true, redraw: true }
                }
                InputEvent::Key(KeyEvent::Right) => {
                    let n = entries.len();
                    if n == 0 {
                        state.close();
                        return MenuBarResult::none();
                    }
                    let new_idx = if idx.saturating_add(1) >= n { 0 } else { idx.saturating_add(1) };
                    state.open_menu = Some(new_idx);
                    state.popup.close();
                    let rect = Self::item_rect(bar, entries, new_idx).unwrap();
                    state.popup.open_at(rect.x, bar.y.saturating_add(bar.h));
                    MenuBarResult { event: MenuBarEvent::None, consumed: true, redraw: true }
                }
                // Các phím điều khiển popup: chuyển tiếp xuống popup.
                InputEvent::Key(KeyEvent::Up)
                | InputEvent::Key(KeyEvent::Down)
                | InputEvent::Key(KeyEvent::Enter)
                | InputEvent::Key(KeyEvent::Esc) => {
                    let res = PopupMenu::on_event(event, entries[idx].items, &mut state.popup, screen_w, screen_h);
                    Self::popup_outcome(res, state)
                }
                _ => MenuBarResult::none(),
            }
        } else {
            // ============== Chưa có popup nào mở ==============
            match event {
                InputEvent::MouseMove(mx, my) => {
                    let hovered = Self::item_at(bar, entries, mx, my);
                    if hovered != state.hovered {
                        state.hovered = hovered;
                        MenuBarResult { event: MenuBarEvent::None, consumed: true, redraw: true }
                    } else {
                        MenuBarResult::none()
                    }
                }
                InputEvent::MouseLeftClick(mx, my) => {
                    if let Some(i) = Self::item_at(bar, entries, mx, my) {
                        let rect = Self::item_rect(bar, entries, i).unwrap();
                        state.open_menu = Some(i);
                        state.popup.close();
                        state.popup.open_at(rect.x, bar.y.saturating_add(bar.h));
                        MenuBarResult { event: MenuBarEvent::None, consumed: true, redraw: true }
                    } else {
                        // Ngoài bar: không dùng sự kiện, để lớp dưới xử lý.
                        MenuBarResult::none()
                    }
                }
                _ => MenuBarResult::none(),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Unit tests (logic thuần, không cần phần cứng)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use bootloader_api::info::{FrameBufferInfo, PixelFormat};

    const SW: usize = 800;
    const SH: usize = 600;

    fn test_items() -> [MenuItem; 6] {
        [
            MenuItem::action(1, "Mở"),
            MenuItem::action_shortcut(2, "Mở mới...", "Ctrl+N"),
            MenuItem::separator(),
            MenuItem::Action { id: 3, label: "Lưu", shortcut: None, enabled: false, checked: false },
            MenuItem::Action { id: 4, label: "Sao chép", shortcut: Some("Ctrl+C"), enabled: true, checked: true },
            MenuItem::Action { id: 5, label: "Thoát", shortcut: Some("Alt+F4"), enabled: true, checked: false },
        ]
    }

    #[test]
    fn layout_height_mixed_items() {
        let it = &test_items();
        let r = PopupMenu::rect(it, 100, 100, SW, SH);
        // 4 Action × 26 + 1 Separator × 9 + padding 2 × 4 = 121.
        assert_eq!(r.h, 4 * ACTION_H + SEPARATOR_H + 2 * PAD_V);
    }

    #[test]
    fn layout_width_counts_utf8_cells_not_bytes() {
        let it = &test_items();
        let r = PopupMenu::rect(it, 100, 100, SW, SH);
        // Widest là mục 4 ("Sao chép" = 8 cells × 7px = 56, KHÔNG phải 9 byte,
        // plus shortcut "Ctrl+C" 8 cells): PAD_X*2 + CHECK_COL + CHECK_GAP
        // + 56 + ITEM_GAP + 56 = 172.
        assert_eq!(r.w, 172);
        assert!(r.w >= MIN_W && r.w <= MAX_W);
    }

    #[test]
    fn rect_clamped_inside_screen() {
        let it = &test_items();
        // Vượt ranh phải -> lật sang trái.
        let r = PopupMenu::rect(it, 790, 580, SW, SH);
        assert_eq!(r.x, SW.saturating_sub(r.w));
        assert_eq!(r.x, 790.saturating_sub(r.w));
        assert!(r.x + r.w <= SW);
        // Vượt ranh dưới -> lật lên trên.
        assert_eq!(r.y, 580.saturating_sub(r.h));
        assert!(r.y + r.h <= SH);

        // Menu rộng hơn màn hình: clamp về 0, không panic (saturating).
        let tiny = PopupMenu::rect(it, 0, 0, 50, 50);
        assert_eq!(tiny.x, 0);
        assert_eq!(tiny.y, 0);
    }

    #[test]
    fn item_rect_tiles_without_overlap() {
        let it = &test_items();
        let menu = PopupMenu::rect(it, 100, 100, SW, SH);
        let mut y = menu.y.saturating_add(PAD_V);
        for (i, item) in it.iter().enumerate() {
            let ir = PopupMenu::item_rect(&menu, it, i).unwrap();
            assert_eq!(ir.y, y);
            assert_eq!(
                ir.h,
                match item {
                    MenuItem::Separator => SEPARATOR_H,
                    MenuItem::Action { .. } => ACTION_H,
                }
            );
            assert!(ir.x >= menu.x);
            assert!(ir.x.saturating_add(ir.w) <= menu.x.saturating_add(menu.w));
            y = y.saturating_add(ir.h);
        }
        assert_eq!(PopupMenu::item_rect(&menu, it, it.len()), None);
    }

    #[test]
    fn click_enabled_triggers_and_closes() {
        let it = &test_items();
        let mut state = PopupMenuState::default();
        state.open_at(100, 100);
        let menu = PopupMenu::rect(it, 100, 100, SW, SH);
        let ir = PopupMenu::item_rect(&menu, it, 0).unwrap();
        let res = PopupMenu::on_event(InputEvent::MouseLeftClick(ir.x + 5, ir.y + 10), it, &mut state, SW, SH);
        assert!(!state.open);
        assert_eq!(res.event, PopupMenuEvent::Triggered(1));
        assert!(res.consumed && res.redraw);
    }

    #[test]
    fn click_disabled_and_separator_keep_menu_open() {
        let it = &test_items();
        let mut state = PopupMenuState::default();
        state.open_at(100, 100);
        let menu = PopupMenu::rect(it, 100, 100, SW, SH);

        // Separator (chỉ số 2).
        let ir = PopupMenu::item_rect(&menu, it, 2).unwrap();
        let res = PopupMenu::on_event(InputEvent::MouseLeftClick(ir.x + 5, ir.y + 4), it, &mut state, SW, SH);
        assert_eq!(res.event, PopupMenuEvent::None);
        assert!(res.consumed && !res.redraw);
        assert!(state.open);

        // Mục disable (chỉ số 3).
        let ir = PopupMenu::item_rect(&menu, it, 3).unwrap();
        let res = PopupMenu::on_event(InputEvent::MouseLeftClick(ir.x + 5, ir.y + 10), it, &mut state, SW, SH);
        assert_eq!(res.event, PopupMenuEvent::None);
        assert!(res.consumed && !res.redraw);
        assert!(state.open);
    }

    #[test]
    fn click_outside_dismisses_and_consumes() {
        let it = &test_items();
        let mut state = PopupMenuState::default();
        state.open_at(100, 100);
        let menu = PopupMenu::rect(it, 100, 100, SW, SH);
        let res = PopupMenu::on_event(
            InputEvent::MouseLeftClick(menu.x.saturating_add(menu.w).saturating_add(20), menu.y + 10),
            it,
            &mut state,
            SW,
            SH,
        );
        assert!(!state.open);
        assert_eq!(res.event, PopupMenuEvent::Dismissed);
        assert!(res.consumed && res.redraw);
    }

    #[test]
    fn key_nav_skips_disabled_and_separator() {
        let it = &test_items();
        let mut state = PopupMenuState::default();
        state.open_at(100, 100);

        // Down từ None -> mục đầu khả dụng (0); Up từ None -> mục cuối khả dụng (5).
        assert_eq!(PopupMenu::next_enabled(it, None, true), Some(0));
        assert_eq!(PopupMenu::next_enabled(it, None, false), Some(5));

        let res = PopupMenu::on_event(InputEvent::Key(KeyEvent::Down), it, &mut state, SW, SH);
        assert_eq!(state.hovered, Some(0));
        assert!(res.consumed && res.redraw);

        // Down: 0 -> 1 (bỏ qua 2 Separator, 3 disable, đến 4).
        let res = PopupMenu::on_event(InputEvent::Key(KeyEvent::Down), it, &mut state, SW, SH);
        assert_eq!(state.hovered, Some(1));
        let res = PopupMenu::on_event(InputEvent::Key(KeyEvent::Down), it, &mut state, SW, SH);
        assert_eq!(state.hovered, Some(4));
        let res = PopupMenu::on_event(InputEvent::Key(KeyEvent::Down), it, &mut state, SW, SH);
        assert_eq!(state.hovered, Some(5));
        // Down từ 5 vòng lại 0.
        let res = PopupMenu::on_event(InputEvent::Key(KeyEvent::Down), it, &mut state, SW, SH);
        assert_eq!(state.hovered, Some(0));

        // Up từ 0 vòng lại 5, sau đó 4 (bỏ qua 3 disable, 2 separator).
        let res = PopupMenu::on_event(InputEvent::Key(KeyEvent::Up), it, &mut state, SW, SH);
        assert_eq!(state.hovered, Some(5));
        let res = PopupMenu::on_event(InputEvent::Key(KeyEvent::Up), it, &mut state, SW, SH);
        assert_eq!(state.hovered, Some(4));

        // Enter kích hoạt mục hovered (id 4) và đóng menu.
        let res = PopupMenu::on_event(InputEvent::Key(KeyEvent::Enter), it, &mut state, SW, SH);
        assert!(!state.open);
        assert_eq!(res.event, PopupMenuEvent::Triggered(4));
        assert!(res.consumed && res.redraw);
    }

    #[test]
    fn esc_dismisses_and_closes() {
        let it = &test_items();
        let mut state = PopupMenuState::default();
        state.open_at(100, 100);
        state.hovered = Some(0);
        let res = PopupMenu::on_event(InputEvent::Key(KeyEvent::Esc), it, &mut state, SW, SH);
        assert!(!state.open);
        assert_eq!(res.event, PopupMenuEvent::Dismissed);
        assert!(res.consumed && res.redraw);
    }

    #[test]
    fn closed_menu_ignores_input() {
        let it = &test_items();
        let mut state = PopupMenuState::default(); // open = false
        let res = PopupMenu::on_event(InputEvent::Key(KeyEvent::Enter), it, &mut state, SW, SH);
        assert_eq!(res, PopupMenuResult::none());
    }

    #[test]
    fn render_draws_background_and_check() {
        static mut VRAM: [u8; 640 * 480 * 4] = [0; 640 * 480 * 4];
        static mut BACK: [u8; 640 * 480 * 4] = [0; 640 * 480 * 4];
        let info = FrameBufferInfo {
            byte_len: 640 * 480 * 4,
            width: 640,
            height: 480,
            stride: 640 * 4,
            pixel_format: PixelFormat::Rgb,
            bytes_per_pixel: 4,
        };
        let mut canvas = GuiCanvas::new(
            unsafe { &mut VRAM },
            unsafe { &mut BACK },
            info,
            false,
            None,
            None,
            None,
        );

        let it = &test_items();
        let mut state = PopupMenuState::default();
        state.open_at(100, 100);

        let out = PopupMenu::render(&mut canvas, it, &state, SurfaceTone::Dark, SW, SH);
        assert!(out.is_some());
        // Nơi bên trong khung menu phải là màu nền dark.
        assert_eq!(canvas.get_pixel(110, 110), theme::FLYOUT_BG);

        // Di chuột vào mục 4 (checked): nền hàng mục thành FLYOUT_HOVER.
        state.hovered = Some(4);
        let menu = PopupMenu::rect(it, 100, 100, SW, SH);
        let ir = PopupMenu::item_rect(&menu, it, 4).unwrap();
        // Điểm (ir.x + 30, giữa hàng) nằm trong khoảng trống giữa cột check và
        // nhãn, không bị glyph chữ hoặc dấu check vẽ đè.
        let _ = PopupMenu::render(&mut canvas, it, &state, SurfaceTone::Dark, SW, SH);
        assert_eq!(canvas.get_pixel(ir.x + 30, ir.y + ir.h / 2), theme::FLYOUT_HOVER);

        // Tương tự tone light: nền WINDOW_BG.
        let mut s2 = PopupMenuState::default();
        s2.open_at(10, 10);
        let _ = PopupMenu::render(&mut canvas, it, &s2, SurfaceTone::Light, SW, SH);
        assert_eq!(canvas.get_pixel(20, 20), theme::WINDOW_BG);

        // Menu đóng -> không vẽ gì (trả None).
        state.close();
        assert!(PopupMenu::render(&mut canvas, it, &state, SurfaceTone::Dark, SW, SH).is_none());
    }

    // ------------------------------------------------------------------
    // MenuBar tests
    // ------------------------------------------------------------------

    static FILE_ITEMS: [MenuItem; 2] = [
        MenuItem::action(10, "Mở"),
        MenuItem::action(11, "Thoát"),
    ];
    static EDIT_ITEMS: [MenuItem; 2] = [
        MenuItem::action(20, "Sao chép"),
        MenuItem::action(21, "Dán"),
    ];
    static EMPTY_ITEMS: [MenuItem; 0] = [];

    fn test_entries() -> [MenuBarEntry<'static>; 3] {
        [
            MenuBarEntry { label: "Tập tin", items: &FILE_ITEMS },
            MenuBarEntry { label: "Sửa đổi", items: &EDIT_ITEMS },
            MenuBarEntry { label: "Trợ giúp", items: &EMPTY_ITEMS },
        ]
    }

    #[test]
    fn bar_item_rect_utf8_no_overlap() {
        let entries = &test_entries();
        let bar = Rect::new(0, 0, SW, MENU_BAR_H);
        // "Tập tin": 8 cells × 7 + 20 = 76; "Sửa đổi": 7 cells × 7 + 20 = 69;
        // "Trợ giúp": 8 cells × 7 + 20 = 76. Đo qua cells UTF-8, KHÔNG phải
        // byte ("Sửa đổi" dài 9 byte nhưng 7 cells → rộng 69, không phải 83).
        let expected = [
            Rect::new(0, 0, 76, MENU_BAR_H),
            Rect::new(76, 0, 69, MENU_BAR_H),
            Rect::new(145, 0, 76, MENU_BAR_H),
        ];
        let mut prev_right = bar.x;
        for (i, &exp) in expected.iter().enumerate() {
            let ir = MenuBar::item_rect(bar, entries, i).unwrap();
            assert_eq!(ir, exp);
            assert_eq!(ir.x, prev_right);
            assert_eq!(ir.y, bar.y);
            assert_eq!(ir.h, bar.h);
            prev_right = ir.x.saturating_add(ir.w);
            assert!(prev_right <= bar.x.saturating_add(bar.w));
        }
        assert_eq!(MenuBar::item_rect(bar, entries, entries.len()), None);
    }

    #[test]
    fn bar_item_rect_stops_at_bar_edge() {
        let entries = &test_entries();
        // Mục đầu cần 76px > bar 50px → không còn chỗ.
        assert_eq!(MenuBar::item_rect(Rect::new(0, 0, 50, MENU_BAR_H), entries, 0), None);
    }

    #[test]
    fn bar_click_toggle_same_item() {
        let entries = &test_entries();
        let bar = Rect::new(0, 0, SW, MENU_BAR_H);
        let mut state = MenuBarState::default();
        let ir0 = MenuBar::item_rect(bar, entries, 0).unwrap();

        let res = MenuBar::on_event(
            InputEvent::MouseLeftClick(ir0.x + 10, ir0.y + 10),
            bar,
            entries,
            &mut state,
            SW,
            SH,
        );
        assert!(state.is_open());
        assert_eq!(state.open_menu, Some(0));
        assert_eq!(state.popup.anchor_x, ir0.x);
        assert_eq!(state.popup.anchor_y, bar.y.saturating_add(bar.h));
        assert!(state.popup.open);
        assert!(res.consumed && res.redraw);

        // Bấm lại mục 0 → đóng sạch.
        let res = MenuBar::on_event(
            InputEvent::MouseLeftClick(ir0.x + 10, ir0.y + 10),
            bar,
            entries,
            &mut state,
            SW,
            SH,
        );
        assert!(!state.is_open());
        assert_eq!(state.open_menu, None);
        assert!(!state.popup.open);
        assert!(res.consumed && res.redraw);
    }

    #[test]
    fn bar_mousemove_switches_open_item() {
        let entries = &test_entries();
        let bar = Rect::new(0, 0, SW, MENU_BAR_H);
        let mut state = MenuBarState::default();
        let ir0 = MenuBar::item_rect(bar, entries, 0).unwrap();
        let ir1 = MenuBar::item_rect(bar, entries, 1).unwrap();

        let _ = MenuBar::on_event(
            InputEvent::MouseLeftClick(ir0.x + 10, ir0.y + 10),
            bar,
            entries,
            &mut state,
            SW,
            SH,
        );
        assert_eq!(state.open_menu, Some(0));

        // Rê chuột sang mục 1 → tự chuyển open_menu và neo popup theo mục mới.
        let res = MenuBar::on_event(
            InputEvent::MouseMove(ir1.x + 10, ir1.y + 10),
            bar,
            entries,
            &mut state,
            SW,
            SH,
        );
        assert_eq!(state.open_menu, Some(1));
        assert_eq!(state.popup.anchor_x, ir1.x);
        assert_eq!(state.popup.anchor_y, bar.y.saturating_add(bar.h));
        assert!(res.consumed && res.redraw);
    }

    #[test]
    fn bar_key_left_right_switches_when_open() {
        let entries = &test_entries();
        let bar = Rect::new(0, 0, SW, MENU_BAR_H);
        let mut state = MenuBarState::default();
        let ir0 = MenuBar::item_rect(bar, entries, 0).unwrap();
        let ir1 = MenuBar::item_rect(bar, entries, 1).unwrap();
        let ir2 = MenuBar::item_rect(bar, entries, 2).unwrap();

        let _ = MenuBar::on_event(
            InputEvent::MouseLeftClick(ir0.x + 10, ir0.y + 10),
            bar,
            entries,
            &mut state,
            SW,
            SH,
        );
        assert_eq!(state.open_menu, Some(0));

        let res = MenuBar::on_event(InputEvent::Key(KeyEvent::Right), bar, entries, &mut state, SW, SH);
        assert_eq!(state.open_menu, Some(1));
        assert_eq!(state.popup.anchor_x, ir1.x);
        assert!(res.consumed && res.redraw);

        let res = MenuBar::on_event(InputEvent::Key(KeyEvent::Right), bar, entries, &mut state, SW, SH);
        assert_eq!(state.open_menu, Some(2));
        assert_eq!(state.popup.anchor_x, ir2.x);

        // Vòng lại từ mục 2 sang 0.
        let res = MenuBar::on_event(InputEvent::Key(KeyEvent::Right), bar, entries, &mut state, SW, SH);
        assert_eq!(state.open_menu, Some(0));
        assert_eq!(state.popup.anchor_x, ir0.x);

        // Trái từ mục 0 về mục 2.
        let res = MenuBar::on_event(InputEvent::Key(KeyEvent::Left), bar, entries, &mut state, SW, SH);
        assert_eq!(state.open_menu, Some(2));
        assert_eq!(state.popup.anchor_x, ir2.x);
        assert!(res.consumed && res.redraw);
    }

    #[test]
    fn bar_popup_triggered_closes_all() {
        let entries = &test_entries();
        let bar = Rect::new(0, 0, SW, MENU_BAR_H);
        let mut state = MenuBarState::default();
        let ir0 = MenuBar::item_rect(bar, entries, 0).unwrap();

        // Mở popup của mục "Tập tin" (có 2 mục: id 10 "Mở", id 11 "Thoát").
        let res = MenuBar::on_event(
            InputEvent::MouseLeftClick(ir0.x + 10, ir0.y + 10),
            bar,
            entries,
            &mut state,
            SW,
            SH,
        );
        assert_eq!(state.open_menu, Some(0));
        assert!(state.popup.open);

        // Di chuột trong popup xuống mục đầu (id 10), rồi Enter.
        let res = MenuBar::on_event(InputEvent::Key(KeyEvent::Down), bar, entries, &mut state, SW, SH);
        assert_eq!(state.popup.hovered, Some(0));
        assert!(res.consumed && res.redraw);

        let res = MenuBar::on_event(InputEvent::Key(KeyEvent::Enter), bar, entries, &mut state, SW, SH);
        assert_eq!(res.event, MenuBarEvent::Triggered(10));
        assert!(!state.is_open());
        assert!(!state.popup.open);
        assert!(res.consumed && res.redraw);
    }

    #[test]
    fn bar_click_outside_ignored_when_closed() {
        let entries = &test_entries();
        let bar = Rect::new(0, 0, SW, MENU_BAR_H);
        let mut state = MenuBarState::default();

        let res = MenuBar::on_event(
            InputEvent::MouseLeftClick(SW - 1, MENU_BAR_H + 10),
            bar,
            entries,
            &mut state,
            SW,
            SH,
        );
        assert_eq!(res, MenuBarResult::none());
        assert!(!state.is_open());
    }

    #[test]
    fn bar_hovered_tracking_when_closed() {
        let entries = &test_entries();
        let bar = Rect::new(0, 0, SW, MENU_BAR_H);
        let mut state = MenuBarState::default();
        let ir1 = MenuBar::item_rect(bar, entries, 1).unwrap();

        let res = MenuBar::on_event(
            InputEvent::MouseMove(ir1.x + 10, ir1.y + 10),
            bar,
            entries,
            &mut state,
            SW,
            SH,
        );
        assert_eq!(state.hovered, Some(1));
        assert!(res.consumed && res.redraw);

        // Rê ra ngoài bar.
        let res = MenuBar::on_event(
            InputEvent::MouseMove(SW - 1, SH - 1),
            bar,
            entries,
            &mut state,
            SW,
            SH,
        );
        assert_eq!(state.hovered, None);
        assert!(res.consumed && res.redraw);
    }
}
