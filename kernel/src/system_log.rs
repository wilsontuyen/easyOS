//! Viewer for the RAM log, including recovered fatal records from disk.
use core::fmt::{self, Write};
use crate::canvas::GuiCanvas;
use crate::log::{self, LogLevel, LOG_CAPACITY, LOG_MSG_MAX};
use crate::ps2::KeyEvent;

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
    scroll: crate::scrollbar::ScrollState,
}

impl SystemLog {
    pub fn new() -> Self {
        log::log_info("System Log viewer opened");
        Self {
            filter: None,
            offset: 0,
            follow: true,
            seen_revision: u64::MAX,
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
            _ => {}
        }
        false
    }

    fn set_filter(&mut self, filter: Option<LogLevel>) {
        self.filter = filter;
        self.offset = 0;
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
        let ink = (0x1E, 0x29, 0x3B);
        let white = (0xFF, 0xFF, 0xFF);
        canvas.fill_rect(x, y, w, h, (0xF1, 0xF5, 0xF9));
        canvas.draw_border(x, y, w, h, (0x47, 0x55, 0x69));
        canvas.fill_rect(x, y, w, 34, (0x33, 0x41, 0x55));
        canvas.draw_text(x + 14, y + 9, "System Log - Easy OS", white, (0x33, 0x41, 0x55));
        canvas.fill_rect(x + w - 28, y + 5, 22, 22, (0xDC, 0x26, 0x26));
        canvas.draw_text(x + w - 22, y + 8, "X", white, (0xDC, 0x26, 0x26));
        for (offset, width, label, filter) in [
            (14, 82, "All [A]", None), (104, 82, "Info [I]", Some(LogLevel::Info)),
            (194, 82, "Warn [W]", Some(LogLevel::Warn)), (284, 92, "Error [E]", Some(LogLevel::Error)),
        ] {
            Self::button(canvas, x + offset, y + 42, width, label, self.filter == filter);
        }
        Self::button(canvas, x + w - 116, y + 42, 100, "Refresh[R]", false);
        let mut summary = Label::new();
        let first = if page.count == 0 { 0 } else { page.start + 1 };
        let _ = write!(summary, "Info {}  Warn {}  Error {}    Showing {}-{} / {}    Kept {}/{}",
            page.levels[0], page.levels[1], page.levels[2], first, page.start + page.count,
            page.matching, page.total, LOG_CAPACITY);
        canvas.draw_text(x + 14, y + 78, summary.text(), ink, (0xF1, 0xF5, 0xF9));
        canvas.fill_rect(x + 14, y + 102, w - 28, h - 192, white);
        canvas.draw_border(x + 14, y + 102, w - 28, h - 192, (0xCB, 0xD5, 0xE1));
        canvas.draw_text(
            x + 22,
            y + 108,
            "Date / Time          Seq    Level   Message",
            (0x64, 0x74, 0x8B),
            white,
        );
        if page.count == 0 {
            canvas.draw_text(x + 28, y + 150, "No matching log events.", (0x64, 0x74, 0x8B), white);
        }
        for (index, entry) in page.entries[..page.count].iter().enumerate() {
            let row_y = y + 132 + index * Self::row_height(w);
            let background = if index % 2 == 0 { (0xF8, 0xFA, 0xFC) } else { white };
            canvas.fill_rect(x + 18, row_y - 4, w.saturating_sub(48), Self::row_height(w), background);
            let mut ts = Label::new();
            let t = entry.timestamp;
            let _ = write!(
                ts,
                "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
                t.year, t.month, t.day, t.hour, t.minute, t.second
            );
            canvas.draw_text(x + 22, row_y, ts.text(), (0x33, 0x41, 0x55), background);
            let mut sequence = Label::new();
            let _ = write!(sequence, "#{}", entry.seq);
            canvas.draw_text(x + 206, row_y, sequence.text(), ink, background);
            let color = match entry.level {
                LogLevel::Info => (0x03, 0x69, 0xA1), LogLevel::Warn => (0xA1, 0x62, 0x07),
                LogLevel::Error => (0xB9, 0x1C, 0x1C),
            };
            canvas.draw_text(x + 262, row_y, entry.level.as_str(), color, background);
            let mut message = Label::new();
            for ch in entry.message().chars() { let _ = write!(message, "{}", if ch.is_control() { ' ' } else { ch }); }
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
        Self::button(canvas, x + 14, y + h - 74, 120, "Prev [PgUp]", false);
        Self::button(canvas, x + 144, y + h - 74, 120, "Next [PgDn]", false);
        Self::button(canvas, x + w - 174, y + h - 74, 158,
            if self.follow { "Follow [F]: ON" } else { "Follow [F]: OFF" }, self.follow);
        let retention = if crate::crash_log::available() {
            "256 su kien RAM; co bo luu loi tren dia. Home/End: dau/cuoi. Esc: dong."
        } else {
            "256 su kien RAM; chua co o FAT32 Easy OS de luu loi. Esc: dong."
        };
        canvas.draw_text(x + 14, y + h - 34, retention,
            (0x64, 0x74, 0x8B), (0xF1, 0xF5, 0xF9));
    }

    fn button(canvas: &mut GuiCanvas, x: usize, y: usize, w: usize, label: &str, active: bool) {
        let bg = if active { (0x25, 0x63, 0xEB) } else { (0xFF, 0xFF, 0xFF) };
        canvas.fill_rect(x, y, w, 26, bg);
        canvas.draw_border(x, y, w, 26, (0x94, 0xA3, 0xB8));
        canvas.draw_text(x + 6, y + 5, label,
            if active { (0xFF, 0xFF, 0xFF) } else { (0x1E, 0x29, 0x3B) }, bg);
    }
}
