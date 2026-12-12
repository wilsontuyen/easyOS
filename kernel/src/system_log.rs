//! Viewer for the RAM log, including recovered fatal records from disk.
use core::fmt::{self, Write};
use crate::canvas::GuiCanvas;
use crate::log::{self, LogLevel, LOG_CAPACITY, LOG_MSG_MAX};
use crate::ps2::KeyEvent;
use crate::ui::geom::Rect;
use crate::ui::widgets::{Button, ButtonKind, ButtonState};

struct Label { bytes: [u8; 160], len: usize }
impl Label {
    fn new() -> Self { Self { bytes: [0; 160], len: 0 } }
    fn text(&self) -> &str { core::str::from_utf8(&self.bytes[..self.len]).unwrap_or("") }
}
impl Write for Label {
    fn write_str(&mut self, value: &str) -> fmt::Result {
        if self.len + value.len() > self.bytes.len() { return Err(fmt::Error); }
        self.bytes[self.len..self.len + value.len()].copy_from_slice(value.as_bytes());
        self.len += value.len();
        Ok(())
    }
}

pub struct SystemLog {
    filter: Option<LogLevel>,
    offset: usize,
    follow: bool,
    seen_revision: u64,
    focused: Option<usize>,   // Chi so nut dang focus bang Tab (None = chua focus)
    scroll: crate::scrollbar::ScrollState,
}

const BTN_COUNT: usize = 4; // Chi trong 4 nut loc: Tat ca / Tin / Bao / Loi

impl SystemLog {
    pub fn new() -> Self {
        crate::log_info!("Trình xem Nhật ký hệ thống đã mở");
        Self {
            filter: None,
            offset: 0,
            follow: true,
            seen_revision: u64::MAX,
            focused: None,
            scroll: crate::scrollbar::ScrollState::new(),
        }
    }

    fn columns(width: usize) -> usize { (width.saturating_sub(326) / 9).max(1) }
    fn row_height(width: usize) -> usize {
        let columns = Self::columns(width);
        ((LOG_MSG_MAX - 1 + columns - 1) / columns) * 18 + 8
    }
    fn rows(width: usize, height: usize) -> usize {
        (height.saturating_sub(218) / Self::row_height(width)).clamp(1, log::LOG_PAGE_SIZE)
    }

    pub fn poll(&self) -> bool {
        #[cfg(feature = "log-self-test")]
        log::test_live_update();
        self.seen_revision != log::revision()
    }

    pub fn handle_key(&mut self, key: KeyEvent, width: usize, height: usize) -> bool {
        let rows = Self::rows(width, height);
        let mut page = const { log::LogPage::empty() };
        log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
        self.offset = page.start;
        match key {
            KeyEvent::Esc => return true,
            KeyEvent::Char('a') | KeyEvent::Char('A') => self.set_filter(None),
            KeyEvent::Char('i') | KeyEvent::Char('I') => self.set_filter(Some(LogLevel::Info)),
            KeyEvent::Char('w') | KeyEvent::Char('W') => self.set_filter(Some(LogLevel::Warn)),
            KeyEvent::Char('e') | KeyEvent::Char('E') => self.set_filter(Some(LogLevel::Error)),
            KeyEvent::Char('x') | KeyEvent::Char('X') => {
                // Export log to FAT32 USB
                let _ = crate::log::export_log_to_any_fat32();
            }
            KeyEvent::Home | KeyEvent::CtrlHome => { self.follow = false; self.offset = 0; }
            KeyEvent::End | KeyEvent::CtrlEnd => self.follow = true,
            KeyEvent::Up | KeyEvent::PageUp => {
                self.follow = false;
                self.offset = self.offset.saturating_sub(if key == KeyEvent::Up { 1 } else { rows });
            }
            KeyEvent::Down | KeyEvent::PageDown => {
                self.follow = false;
                self.offset = self.offset.saturating_add(if key == KeyEvent::Down { 1 } else { rows })
                    .min(page.matching.saturating_sub(rows));
            }
            KeyEvent::Char('f') | KeyEvent::Char('F') => self.follow = !self.follow,
            KeyEvent::Char('r') | KeyEvent::Char('R') => {} // Force a fresh snapshot at render time.
            KeyEvent::Char('\t') => {
                let i = match self.focused {
                    None => 0,
                    Some(i) => (i + 1) % BTN_COUNT,
                };
                self.focused = Some(i);
                Self::activate_button(self, i, width, height);
            }
            _ => {}
        }
        false
    }

    fn set_filter(&mut self, filter: Option<LogLevel>) {
        self.filter = filter;
        self.offset = 0;
    }

    /// Kich hoat nut dang focus (giong nhan nut bo phim tuong ung).
    fn activate_button(&mut self, index: usize, width: usize, height: usize) {
        match index {
            0 => self.set_filter(None),           // Tất cả [A]
            1 => self.set_filter(Some(LogLevel::Info)),   // Tin [I]
            2 => self.set_filter(Some(LogLevel::Warn)),   // Báo [W]
            3 => self.set_filter(Some(LogLevel::Error)),  // Lỗi [E]
            4 => {}                                // Làm mới [R] — doc lai trang
            5 => {                                 // Trước [PgUp]
                let rows = Self::rows(width, height);
                self.follow = false;
                self.offset = self.offset.saturating_sub(rows);
            }
            6 => {                                 // Sau [PgDn]
                let rows = Self::rows(width, height);
                let mut page = const { log::LogPage::empty() };
                log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
                self.follow = false;
                self.offset = self.offset.saturating_add(rows).min(page.matching.saturating_sub(rows));
            }
            7 => self.follow = !self.follow,       // Theo dõi [F]
            _ => {}
        }
    }

    pub fn handle_up(&mut self) {
        self.scroll.on_up();
    }

    pub fn clear_hover(&mut self) -> bool {
        self.scroll.clear_hover()
    }

    pub fn poll_hover(&mut self, w: usize, h: usize) -> bool {
        let rows = Self::rows(w, h);
        let mut page = const { log::LogPage::empty() };
        log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
        if let Some(next) = self.scroll.poll_hover(page.start, page.matching, rows) {
            self.follow = false;
            self.offset = next;
            true
        } else {
            false
        }
    }

    pub fn handle_move(&mut self, mx: usize, my: usize, x: usize, y: usize, w: usize, h: usize) -> bool {
        let rows = Self::rows(w, h);
        let mut page = const { log::LogPage::empty() };
        log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
        let sb_x = x + w.saturating_sub(29);
        let (moved, hover_changed) = self.scroll.on_move(
            mx, my, sb_x, y + 104, h.saturating_sub(196), page.start, page.matching, rows,
        );
        if let Some(next) = moved {
            self.follow = false;
            self.offset = next;
            return true;
        }
        hover_changed
    }

    pub fn handle_click(&mut self, mx: usize, my: usize, x: usize, y: usize, w: usize, h: usize) -> bool {
        if mx < x || my < y || mx >= x + w || my >= y + h { return false; }
        let rows = Self::rows(w, h);
        let mut page = const { log::LogPage::empty() };
        log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
        let sb_x = x + w.saturating_sub(29);
        if let Some(next) = self.scroll.on_click(
            mx, my, sb_x, y + 104, h.saturating_sub(196), page.start, page.matching, rows,
        ) {
            self.follow = false;
            self.offset = next;
            return false;
        }
        let (rx, ry) = (mx - x, my - y);
        let key = if rx >= w.saturating_sub(28) && ry >= 5 && ry <= 27 {
            Some(KeyEvent::Esc)
        } else if ry >= 42 && ry <= 68 {
            match rx {
                14..=96 => Some(KeyEvent::Char('a')),
                104..=186 => Some(KeyEvent::Char('i')),
                194..=276 => Some(KeyEvent::Char('w')),
                284..=376 => Some(KeyEvent::Char('e')),
                _ if rx >= w.saturating_sub(116) && rx <= w.saturating_sub(16) => Some(KeyEvent::Char('r')),
                _ => None,
            }
        } else if ry >= h.saturating_sub(74) && ry <= h.saturating_sub(48) {
            match rx {
                14..=134 => Some(KeyEvent::PageUp),
                144..=264 => Some(KeyEvent::PageDown),
                _ if rx >= w.saturating_sub(174) && rx <= w.saturating_sub(16) => Some(KeyEvent::Char('f')),
                _ => None,
            }
        } else { None };
        key.map_or(false, |key| self.handle_key(key, w, h))
    }

    pub fn render(&mut self, canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, h: usize) {
        let rows = Self::rows(w, h);
        let mut page = const { log::LogPage::empty() };
        log::read_page(self.filter, self.offset, rows, self.follow, &mut page);
        self.offset = page.start;
        self.seen_revision = page.revision;
        let ink = crate::theme::NEUTRAL_800;
        let white = crate::theme::WHITE;
        canvas.fill_rect(x, y, w, h, crate::theme::NEUTRAL_100);
        canvas.draw_border(x, y, w, h, crate::theme::NEUTRAL_600);
        canvas.fill_rect(x, y, w, 34, crate::theme::NEUTRAL_700);
        canvas.draw_text(x + 14, y + 9, crate::i18n::tr("Nhật ký hệ thống - Easy OS"), white, crate::theme::NEUTRAL_700);
        canvas.fill_rect(x + w - 28, y + 5, 22, 22, crate::theme::CRITICAL);
        canvas.draw_text(x + w - 22, y + 8, "X", white, crate::theme::CRITICAL);
        let btn_h = 26;
        for (i, (offset, width, label, filter)) in [
            (14, 82, crate::i18n::tr("Tất cả [A]"), None), (104, 82, "Tin [I]", Some(LogLevel::Info)),
            (194, 82, crate::i18n::tr("Báo [W]"), Some(LogLevel::Warn)), (284, 92, crate::i18n::tr("Lỗi [E]"), Some(LogLevel::Error)),
        ].into_iter().enumerate() {
            let active = self.filter == filter || self.focused == Some(i);
            Button::new(i as u32, label, if active { ButtonKind::Primary } else { ButtonKind::Secondary })
                .with_state(if active { ButtonState::Hover } else { ButtonState::Normal })
                .render(canvas, Rect::new(x + offset, y + 42, width, btn_h));
        }
        Button::new(4, crate::i18n::tr("Làm mới[R]"), ButtonKind::Secondary)
            .with_state(if self.focused == Some(4) { ButtonState::Hover } else { ButtonState::Normal })
            .render(canvas, Rect::new(x + w - 116, y + 42, 100, btn_h));
        let mut summary = Label::new();
        let first = if page.count == 0 { 0 } else { page.start + 1 };
        let _ = crate::tr_write!(summary, "Tin {}  Báo {}  Lỗi {}   Xem {}-{} / {}   Lưu {}/{}",
            page.levels[0], page.levels[1], page.levels[2], first, page.start + page.count,
            page.matching, page.total, LOG_CAPACITY);
        canvas.draw_text(x + 14, y + 78, summary.text(), ink, crate::theme::NEUTRAL_100);
        canvas.fill_rect(x + 14, y + 102, w - 28, h - 192, white);
        canvas.draw_border(x + 14, y + 102, w - 28, h - 192, crate::theme::NEUTRAL_300);
        for (offset, heading) in [(22, crate::i18n::tr("Ngày / Giờ")), (206, "STT"), (262, crate::i18n::tr("Mức")), (314, crate::i18n::tr("Nội dung"))] {
            canvas.draw_text(x + offset, y + 108, crate::i18n::tr(heading), crate::theme::NEUTRAL_500, white);
        }
        if page.count == 0 {
            canvas.draw_text(x + 28, y + 150, crate::i18n::tr("Không có sự kiện phù hợp."), crate::theme::NEUTRAL_500, white);
        }
        for (index, entry) in page.entries[..page.count].iter().enumerate() {
            let row_y = y + 132 + index * Self::row_height(w);
            let background = if index % 2 == 0 { crate::theme::NEUTRAL_50 } else { white };
            canvas.fill_rect(x + 18, row_y - 4, w.saturating_sub(48), Self::row_height(w), background);
            let mut ts = Label::new();
            let t = entry.timestamp;
            let _ = write!(
                ts,
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                t.year, t.month, t.day, t.hour, t.minute, t.second
            );
            canvas.draw_text(x + 22, row_y, ts.text(), crate::theme::NEUTRAL_700, background);
            let mut sequence = Label::new();
            let _ = write!(sequence, "#{}", entry.seq);
            canvas.draw_text(x + 206, row_y, sequence.text(), ink, background);
            let color = match entry.level {
                LogLevel::Info => crate::theme::SKY_700, LogLevel::Warn => crate::theme::CAUTION_TEXT,
                LogLevel::Error => crate::theme::CRITICAL_DARK,
            };
            let level = match entry.level {
            LogLevel::Info => crate::i18n::tr("Tin"), LogLevel::Warn => crate::i18n::tr("Báo"), LogLevel::Error => crate::i18n::tr("Lỗi"),
            };
            canvas.draw_text(x + 262, row_y, level, color, background);
            let mut message = Label::new();
            // Dich o render time: tr(template) + thay the tham so tu args_buf.
            let _ = entry.render_into(&mut message);
            let mut remaining = message.text();
            let mut line = 0;
            while !remaining.is_empty() {
                let end = remaining.char_indices().nth(Self::columns(w)).map_or(remaining.len(), |(index, _)| index);
                canvas.draw_text(x + 314, row_y + line * 18, &remaining[..end], ink, background);
                remaining = &remaining[end..];
                line += 1;
            }
        }
        crate::scrollbar::draw_with_state(
            canvas,
            x + w.saturating_sub(29),
            y + 104,
            h.saturating_sub(196),
            self.offset,
            page.matching,
            rows,
            self.scroll.hover,
        );
        let btn_y = y + h - 74;
        let btn_h = 26;
        let btn_state = |focused: Option<usize>, idx: usize| {
            if focused == Some(idx) { ButtonState::Hover } else { ButtonState::Normal }
        };
        Button::new(1, crate::i18n::tr("Trước [PgUp]"), ButtonKind::Secondary)
            .with_state(btn_state(self.focused, 5))
            .render(canvas, Rect::new(x + 14, btn_y, 120, btn_h));
        Button::new(2, "Sau [PgDn]", ButtonKind::Secondary)
            .with_state(btn_state(self.focused, 6))
            .render(canvas, Rect::new(x + 144, btn_y, 120, btn_h));
        let follow_label = if self.follow {
            crate::i18n::tr("Theo dõi [F]: Bật")
        } else {
            crate::i18n::tr("Theo dõi [F]: Tắt")
        };
        Button::new(3, follow_label, if self.follow { ButtonKind::Primary } else { ButtonKind::Secondary })
            .with_state(btn_state(self.focused, 7))
            .render(canvas, Rect::new(x + w - 174, btn_y, 158, btn_h));
        let retention = if crate::crash_log::available() {
            crate::i18n::tr("256 sự kiện RAM; có bộ lưu lỗi trên đĩa. Home/End: đầu/cuối. Esc: đóng.")
        } else {
            crate::i18n::tr("256 sự kiện RAM; chưa có ổ FAT32 Easy OS để lưu lỗi. Esc: đóng.")
        };
        canvas.draw_text(x + 14, y + h - 34, crate::i18n::tr(retention),
            crate::theme::NEUTRAL_500, crate::theme::NEUTRAL_100);
    }

}
